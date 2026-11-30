//! Acoustic echo cancellation: removes the system output (loopback, "lpb")
//! that the microphone picks up from the speakers, so "others" speech does
//! not come back as duplicate "me" words.
//!
//! Adapted from fastrepl/anarlog @3c067c0 crates/aec (MIT), see
//! PROVENANCE.md. Two-stage DTLN-aec network, 128-unit variant, 16 kHz,
//! 512-sample blocks shifted by 128. Changes from the source: tensors are
//! built with `ort` directly instead of through `anlg-onnx`/ndarray, only the
//! streaming path is kept, and the per-call output normalization is dropped
//! (it rescaled each chunk independently, which pumps ASR input gain).

use anyhow::{anyhow, Context, Result};
use ort::session::Session;
use ort::value::Tensor;
use realfft::{num_complex::Complex, ComplexToReal, RealFftPlanner, RealToComplex};
use std::sync::Arc;

const MODEL_1: &[u8] = include_bytes!("../models/model_128_1.onnx");
const MODEL_2: &[u8] = include_bytes!("../models/model_128_2.onnx");
const STATE_SIZE: usize = 128;
pub const BLOCK_LEN: usize = 512;
pub const BLOCK_SHIFT: usize = 128;
const BINS: usize = BLOCK_LEN / 2 + 1;

pub struct Aec {
    s1: Session,
    s2: Session,
    fft: Arc<dyn RealToComplex<f32>>,
    ifft: Arc<dyn ComplexToReal<f32>>,
    states_1: Vec<f32>,
    states_2: Vec<f32>,
    in_buf: Vec<f32>,
    lpb_buf: Vec<f32>,
    out_buf: Vec<f32>,
    // Samples not yet forming a full shift.
    pend_mic: Vec<f32>,
    pend_lpb: Vec<f32>,
}

fn session(bytes: &[u8]) -> Result<Session> {
    Session::builder()
        .and_then(|b| b.with_intra_threads(1))
        .and_then(|b| b.commit_from_memory(bytes))
        .map_err(|e| anyhow!("cannot load echo-cancellation model: {e}"))
}

fn take(outputs: &mut ort::session::SessionOutputs<'_>, name: &str, dst: &mut [f32]) -> Result<()> {
    let v = outputs.remove(name).with_context(|| format!("AEC model output {name} missing"))?;
    let (_, data) = v.try_extract_tensor::<f32>().map_err(|e| anyhow!("AEC output {name}: {e}"))?;
    if data.len() != dst.len() {
        return Err(anyhow!("AEC output {name}: {} values, expected {}", data.len(), dst.len()));
    }
    dst.copy_from_slice(data);
    Ok(())
}

fn shift_in(buf: &mut [f32], chunk: &[f32]) {
    buf.copy_within(BLOCK_SHIFT.., 0);
    let keep = BLOCK_LEN - BLOCK_SHIFT;
    buf[keep..].copy_from_slice(chunk);
}

impl Aec {
    pub fn new() -> Result<Self> {
        let mut planner = RealFftPlanner::<f32>::new();
        Ok(Self {
            s1: session(MODEL_1)?,
            s2: session(MODEL_2)?,
            fft: planner.plan_fft_forward(BLOCK_LEN),
            ifft: planner.plan_fft_inverse(BLOCK_LEN),
            states_1: vec![0.0; 2 * STATE_SIZE * 2],
            states_2: vec![0.0; 2 * STATE_SIZE * 2],
            in_buf: vec![0.0; BLOCK_LEN],
            lpb_buf: vec![0.0; BLOCK_LEN],
            out_buf: vec![0.0; BLOCK_LEN],
            pend_mic: Vec::new(),
            pend_lpb: Vec::new(),
        })
    }

    fn magnitude(&self, input: &[f32], spec: &mut [Complex<f32>]) -> Result<Vec<f32>> {
        let mut tmp = input.to_vec();
        self.fft.process(&mut tmp, spec).map_err(|e| anyhow!("fft: {e}"))?;
        Ok(spec.iter().map(|c| c.norm()).collect())
    }

    /// Feed time-aligned mic and loopback samples (16 kHz, any length).
    /// Returns the cleaned mic signal, delayed by whole 128-sample shifts;
    /// samples short of a full shift are kept for the next call.
    pub fn process(&mut self, mic: &[f32], lpb: &[f32]) -> Result<Vec<f32>> {
        let n = mic.len().min(lpb.len());
        self.pend_mic.extend_from_slice(&mic[..n]);
        self.pend_lpb.extend_from_slice(&lpb[..n]);
        let blocks = self.pend_mic.len() / BLOCK_SHIFT;
        let mut out = Vec::with_capacity(blocks * BLOCK_SHIFT);
        let mut in_spec = vec![Complex::new(0.0f32, 0.0); BINS];
        let mut lpb_spec = vec![Complex::new(0.0f32, 0.0); BINS];
        let mut mask = vec![0.0f32; BINS];
        let mut est = vec![0.0f32; BLOCK_LEN];
        let mut out_block = vec![0.0f32; BLOCK_LEN];
        for b in 0..blocks {
            let r = b * BLOCK_SHIFT..(b + 1) * BLOCK_SHIFT;
            shift_in(&mut self.in_buf, &self.pend_mic[r.clone()]);
            shift_in(&mut self.lpb_buf, &self.pend_lpb[r]);

            let in_mag = self.magnitude(&self.in_buf, &mut in_spec)?;
            let lpb_mag = self.magnitude(&self.lpb_buf, &mut lpb_spec)?;
            {
                let mut o = self
                    .s1
                    .run(ort::inputs![
                        Tensor::from_array(([1usize, 1, BINS], in_mag))?,
                        Tensor::from_array(([1usize, 2, STATE_SIZE, 2], self.states_1.clone()))?,
                        Tensor::from_array(([1usize, 1, BINS], lpb_mag))?
                    ])
                    .map_err(|e| anyhow!("AEC stage 1: {e}"))?;
                take(&mut o, "Identity", &mut mask)?;
                take(&mut o, "Identity_1", &mut self.states_1)?;
            }
            for (c, m) in in_spec.iter_mut().zip(&mask) {
                *c *= *m;
            }
            // realfft's inverse ignores the imaginary parts of DC/Nyquist but
            // rejects non-zero ones; zero them explicitly.
            in_spec[0].im = 0.0;
            in_spec[BINS - 1].im = 0.0;
            self.ifft.process(&mut in_spec, &mut est).map_err(|e| anyhow!("ifft: {e}"))?;
            let norm = 1.0 / BLOCK_LEN as f32;
            est.iter_mut().for_each(|x| *x *= norm);
            {
                let mut o = self
                    .s2
                    .run(ort::inputs![
                        Tensor::from_array(([1usize, 1, BLOCK_LEN], est.clone()))?,
                        Tensor::from_array(([1usize, 2, STATE_SIZE, 2], self.states_2.clone()))?,
                        Tensor::from_array(([1usize, 1, BLOCK_LEN], self.lpb_buf.clone()))?
                    ])
                    .map_err(|e| anyhow!("AEC stage 2: {e}"))?;
                take(&mut o, "Identity", &mut out_block)?;
                take(&mut o, "Identity_1", &mut self.states_2)?;
            }
            // Overlap-add.
            self.out_buf.copy_within(BLOCK_SHIFT.., 0);
            let keep = BLOCK_LEN - BLOCK_SHIFT;
            self.out_buf[keep..].fill(0.0);
            for (d, s) in self.out_buf.iter_mut().zip(&out_block) {
                *d += *s;
            }
            out.extend(self.out_buf[..BLOCK_SHIFT].iter().map(|x| x.clamp(-1.0, 1.0)));
        }
        self.pend_mic.drain(..blocks * BLOCK_SHIFT);
        self.pend_lpb.drain(..blocks * BLOCK_SHIFT);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
    }

    #[test]
    fn speech_echo_is_strongly_attenuated() {
        // The mic hears only a delayed, quieter copy of the system output.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/others_ru.wav");
        let lpb: Vec<f32> =
            hound::WavReader::open(path).unwrap().samples::<i16>().map(|s| s.unwrap() as f32 / 32768.0).collect();
        let delay = 320; // 20 ms speaker-to-mic path
        let mic: Vec<f32> = (0..lpb.len()).map(|i| if i >= delay { 0.5 * lpb[i - delay] } else { 0.0 }).collect();
        let mut aec = Aec::new().unwrap();
        let mut out = Vec::new();
        for (m, l) in mic.chunks(1280).zip(lpb.chunks(1280)) {
            out.extend(aec.process(m, l).unwrap());
        }
        // Skip the first 2 s while the model adapts.
        let (o, m) = (&out[32000..], &mic[32000..out.len()]);
        let db = 20.0 * (rms(o) / rms(m)).log10();
        assert!(db < -20.0, "echo attenuated only {db:.1} dB");
    }
}
