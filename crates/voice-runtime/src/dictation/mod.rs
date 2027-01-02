// @s5d:component comp.headset-dictation
//! Dictation by one call (feat.voxkite.headset-dictation): the first call
//! starts a recording, the next call or silence ends it, and the text is
//! pasted into the active window.
//!
//! The flow is free of OS calls. Microphone, recogniser, clipboard and sounds
//! come in through [`Host`], so the tests drive it with fakes; the macOS side
//! is in [`mac`].

pub mod access;
pub mod mac;
pub mod speech;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;
use log::{info, warn};
use meeting_capture::capture::Mic;
use meeting_capture::pipeline::ToMono16k;

use crate::voice::stt::MicClaim;
use speech::{Detector, SpeechMeter};

const RATE: f64 = 16_000.0;
/// Silence after speech that ends a dictation, in seconds.
const PAUSE: f64 = 2.5;
/// A dictation without any speech ends after this and pastes nothing.
const NO_SPEECH: f64 = 10.0;
const LONGEST: f64 = 120.0;
/// A microphone that sent sound and then nothing for this long went away.
const GONE: Duration = Duration::from_secs(3);
/// Samples kept after the last speech, so that the end of a word is not cut.
const TAIL: usize = 8_000;
/// Average level below which a microphone is muted or broken.
const SILENCE: f64 = 0.001;

/// What the user is told without a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    /// The microphone delivers sound: speak now.
    Listening,
    Failed(String),
}

/// What a dictation needs from the computer.
pub trait Host: Send + Sync {
    /// An error names the missing permission or model.
    fn check_ready(&self) -> Result<()>;
    /// None while something else records.
    fn claim_mic(&self) -> Option<MicClaim>;
    fn open_mic(&self) -> Result<Mic>;
    fn detector(&self) -> Result<Detector>;
    /// 16 kHz mono in, text out.
    fn transcribe(&self, samples: Vec<f32>) -> Result<String>;
    fn paste(&self, text: &str) -> Result<()>;
    fn signal(&self, signal: Signal);
}

pub struct Dictation {
    host: Arc<dyn Host>,
    /// The stop flag of the running recording.
    running: Arc<Mutex<Option<Arc<AtomicBool>>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Frees the slot however the recording ends, also by a panic.
struct Running(Arc<Mutex<Option<Arc<AtomicBool>>>>);

impl Drop for Running {
    fn drop(&mut self) {
        *lock(&self.0) = None;
    }
}

impl Dictation {
    pub fn new(host: Arc<dyn Host>) -> Self {
        Self { host, running: Arc::default() }
    }

    /// Start a dictation, or end the one that runs. Opens the microphone, so
    /// call it off the async runtime. The error says why it cannot start.
    pub fn toggle(&self) -> Result<()> {
        let stop = Arc::new(AtomicBool::new(false));
        {
            let mut running = lock(&self.running);
            if let Some(current) = running.as_ref() {
                current.store(true, Ordering::SeqCst);
                return Ok(());
            }
            *running = Some(stop.clone());
        }
        let slot = Running(self.running.clone());

        let Some(claim) = self.host.claim_mic() else {
            // No sound here: it would get into the recording that runs.
            anyhow::bail!("voice_listen is recording");
        };
        let fail = |e: &anyhow::Error| self.host.signal(Signal::Failed(format!("{e:#}")));
        self.host.check_ready().inspect_err(fail)?;
        // Before the microphone: the first one may download its model, and
        // nobody should speak meanwhile. Without it the dictation works, but
        // only a call or the longest time ends it.
        let meter = self
            .host
            .detector()
            .inspect_err(|e| warn!("dictation: no speech detection: {e:#}"))
            .ok()
            .map(SpeechMeter::new);
        let mic = self.host.open_mic().inspect_err(fail)?;

        let host = self.host.clone();
        std::thread::Builder::new().name("dictation".into()).spawn(move || {
            let name = mic.name.clone();
            let recorded = record(host.as_ref(), mic, meter, &stop);
            // The next dictation may start while this one is transcribed.
            drop(claim);
            drop(slot);
            if let Err(e) = recorded.and_then(|r| deliver(host.as_ref(), r, &name)) {
                warn!("dictation: {e:#}");
                host.signal(Signal::Failed(format!("{e:#}")));
            }
        })?;
        Ok(())
    }
}

#[derive(Default)]
struct Recording {
    samples: Vec<f32>,
    energy: f64,
    /// None without a verdict of the detector.
    heard_speech: Option<bool>,
    /// Where the last speech ended, in samples.
    speech_end: usize,
}

impl Recording {
    fn seconds(&self) -> f64 {
        self.samples.len() as f64 / RATE
    }

    /// Average level; 1 is the loudest.
    fn level(&self) -> f64 {
        (self.energy / self.samples.len().max(1) as f64).sqrt()
    }

    fn is_silent(&self) -> bool {
        self.level() < SILENCE
    }
}

/// Record until the stop flag, silence or the longest time. The microphone is
/// released when this returns.
fn record(host: &dyn Host, mic: Mic, mut meter: Option<SpeechMeter>, stop: &AtomicBool) -> Result<Recording> {
    let started = Instant::now();
    let mut resampler = ToMono16k::new(mic.stream.sample_rate)?;
    let mut rec = Recording::default();
    let mut last_chunk: Option<Instant> = None;
    let mut quiet = 0.0;
    let mut checked_no_speech = false;

    loop {
        let stopping = stop.load(Ordering::SeqCst);
        let chunk = match mic.stream.rx.recv_timeout(Duration::from_millis(if stopping { 0 } else { 50 })) {
            Ok(chunk) => chunk,
            // What was said before the press is taken before the recording ends.
            Err(RecvTimeoutError::Timeout) if stopping => break,
            Err(RecvTimeoutError::Timeout) if last_chunk.is_some_and(|t| t.elapsed() >= GONE) => break,
            Err(RecvTimeoutError::Timeout) => Vec::new(),
            Err(RecvTimeoutError::Disconnected) => break,
        };

        if !chunk.is_empty() {
            last_chunk = Some(Instant::now());
        }
        let from = rec.samples.len();
        resampler.push(&chunk, &mut rec.samples)?;
        let piece = &rec.samples[from..];
        let energy: f64 = piece.iter().map(|s| f64::from(*s).powi(2)).sum();
        // A Bluetooth headset sends zeros while it switches to call mode:
        // words said before this sound would be lost.
        if rec.energy == 0.0 && energy > 0.0 {
            host.signal(Signal::Listening);
        }
        rec.energy += energy;

        let heard = match meter.as_mut() {
            Some(m) if !piece.is_empty() => Some((m.hear(piece), piece.len())),
            _ => None,
        };
        match heard {
            Some((Ok(true), _)) => {
                rec.heard_speech = Some(true);
                rec.speech_end = rec.samples.len();
                quiet = 0.0;
            }
            Some((Ok(false), samples)) => {
                rec.heard_speech.get_or_insert(false);
                quiet += samples as f64 / RATE;
            }
            Some((Err(e), _)) => {
                warn!("dictation: speech detection failed: {e:#}");
                meter = None;
                rec.heard_speech = None;
            }
            None => {}
        }

        if rec.heard_speech == Some(true) && quiet >= PAUSE {
            break;
        }
        // By the clock too, because a microphone that went away sends nothing.
        let elapsed = rec.seconds().max(started.elapsed().as_secs_f64());
        if !checked_no_speech && elapsed >= NO_SPEECH {
            checked_no_speech = true;
            if rec.heard_speech == Some(false) || (rec.heard_speech.is_none() && rec.is_silent()) {
                break;
            }
        }
        if elapsed >= LONGEST {
            break;
        }
    }
    info!("dictation: recorded {:.1} s, level {:.4}, speech: {:?}", rec.seconds(), rec.level(), rec.heard_speech);
    Ok(rec)
}

fn deliver(host: &dyn Host, mut rec: Recording, mic: &str) -> Result<()> {
    if rec.heard_speech == Some(true) {
        // Whisper makes up words in a long silence after the speech.
        rec.samples.truncate(rec.speech_end + TAIL);
    } else {
        anyhow::ensure!(!rec.is_silent(), "The microphone \"{mic}\" gives almost no sound");
        if rec.heard_speech == Some(false) {
            return Ok(());
        }
    }
    let text = host.transcribe(rec.samples)?;
    let text = text.trim();
    if text.is_empty() {
        return Ok(());
    }
    host.paste(text)
}
