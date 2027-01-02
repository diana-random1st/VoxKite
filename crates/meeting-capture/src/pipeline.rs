//! Per-meeting audio pipeline: resample both sources to 16 kHz, keep them
//! time-aligned, cancel the system output's echo in the microphone, and feed
//! each channel to its ASR stream.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::TryRecvError;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use rubato::{FftFixedIn, Resampler};

use crate::aec::Aec;
use crate::asr::{AsrStream, SAMPLE_RATE};
use crate::capture::Opened;

/// 80 ms: the unit both channels are fed in.
const FEED: usize = SAMPLE_RATE / 1000 * 80;
/// If one source runs this far ahead (a stalled device), the other is padded
/// with silence so the ahead channel keeps flowing to ASR.
const MAX_SKEW: usize = SAMPLE_RATE;

/// Mono audio at the device rate in, 16 kHz out.
pub struct ToMono16k {
    r: Option<FftFixedIn<f32>>,
    pending: Vec<f32>,
}

impl ToMono16k {
    pub fn new(rate: u32) -> Result<Self> {
        let r = if rate as usize == SAMPLE_RATE {
            None
        } else {
            Some(FftFixedIn::new(rate as usize, SAMPLE_RATE, 480, 2, 1).map_err(|e| anyhow!("resampler {rate} Hz: {e}"))?)
        };
        Ok(Self { r, pending: Vec::new() })
    }

    pub fn push(&mut self, x: &[f32], out: &mut Vec<f32>) -> Result<()> {
        let Some(r) = self.r.as_mut() else {
            out.extend_from_slice(x);
            return Ok(());
        };
        self.pending.extend_from_slice(x);
        loop {
            let need = r.input_frames_next();
            if self.pending.len() < need {
                return Ok(());
            }
            let res = r.process(&[&self.pending[..need]], None).map_err(|e| anyhow!("resample: {e}"))?;
            out.extend_from_slice(&res[0]);
            self.pending.drain(..need);
        }
    }
}

/// Drain whatever a source has delivered. Returns false once it is closed.
fn drain(rx: &std::sync::mpsc::Receiver<Vec<f32>>, rs: &mut ToMono16k, buf: &mut Vec<f32>) -> Result<bool> {
    loop {
        match rx.try_recv() {
            Ok(chunk) => rs.push(&chunk, buf)?,
            Err(TryRecvError::Empty) => return Ok(true),
            Err(TryRecvError::Disconnected) => return Ok(false),
        }
    }
}

/// Run until `stop` is set, then flush both ASR streams (their tail words are
/// stored before this returns).
pub fn run(opened: Opened, mut me: AsrStream, mut others: AsrStream, stop: Arc<AtomicBool>) -> Result<()> {
    let Opened { mic, system, guard } = opened;
    let mut aec = Aec::new()?;
    let mut rs_mic = ToMono16k::new(mic.sample_rate)?;
    let mut rs_sys = ToMono16k::new(system.sample_rate)?;
    let (mut mic_buf, mut sys_buf) = (Vec::new(), Vec::new());

    let mut feed = |mic_buf: &mut Vec<f32>, sys_buf: &mut Vec<f32>, n: usize| -> Result<()> {
        let m: Vec<f32> = mic_buf.drain(..n).collect();
        let s: Vec<f32> = sys_buf.drain(..n).collect();
        others.push(&s)?;
        let cleaned = aec.process(&m, &s)?;
        if !cleaned.is_empty() {
            me.push(&cleaned)?;
        }
        Ok(())
    };

    let result = (|| -> Result<()> {
        while !stop.load(Ordering::Acquire) {
            let mic_open = drain(&mic.rx, &mut rs_mic, &mut mic_buf)?;
            let sys_open = drain(&system.rx, &mut rs_sys, &mut sys_buf)?;
            // Pad a stalled or finished source with silence.
            if mic_buf.len() > sys_buf.len() + MAX_SKEW || (!sys_open && mic_buf.len() > sys_buf.len()) {
                sys_buf.resize(mic_buf.len(), 0.0);
            }
            if sys_buf.len() > mic_buf.len() + MAX_SKEW || (!mic_open && sys_buf.len() > mic_buf.len()) {
                mic_buf.resize(sys_buf.len(), 0.0);
            }
            let n = mic_buf.len().min(sys_buf.len());
            if n >= FEED {
                feed(&mut mic_buf, &mut sys_buf, n - n % FEED)?;
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // Stop the devices, then push what they had already delivered.
        drop(guard);
        drain(&mic.rx, &mut rs_mic, &mut mic_buf)?;
        drain(&system.rx, &mut rs_sys, &mut sys_buf)?;
        let n = mic_buf.len().max(sys_buf.len());
        mic_buf.resize(n, 0.0);
        sys_buf.resize(n, 0.0);
        if n > 0 {
            feed(&mut mic_buf, &mut sys_buf, n)?;
        }
        Ok(())
    })();
    // Always close both streams so the sidecars flush and exit.
    let r_me = me.finish();
    let r_others = others.finish();
    result.and(r_me).and(r_others)
}
