//! Streaming ASR through the sidecar program `sidecars/meeting-asr` (TinyASR,
//! per decision.speech-tinyasr). TinyASR is GPL-3.0-or-later, so it is linked
//! only there and never into this crate (inv.no-gpl-link).
//!
//! Protocol, one sidecar process per channel:
//! - stdin: raw little-endian f32 PCM, mono, 16 kHz; EOF ends the stream.
//! - stdout: JSON lines. `{"type":"ready"}` once the models are loaded, then
//!   `{"type":"word","text":..,"start":s,"end":s,"join":b}` per final word
//!   (times in seconds of audio fed; `join` = continues the previous one),
//!   `{"type":"draft","words":[..]}` with the words that may still change,
//!   replacing the previous draft, and `{"type":"done"}` after the flush at
//!   EOF.
//! - stderr: free-form diagnostics, forwarded to the log.
//!
//! Final words are append-only and are stored as they arrive. A draft is only
//! held in memory for readers of the live text; it is never stored, exported
//! or logged (inv.draft-not-stored).

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::store::{Channel, NewWord};

pub const SAMPLE_RATE: usize = 16_000;
/// Longest wait for the models.
const READY: Duration = Duration::from_secs(60);

/// A word the model may still change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftWord {
    pub text: String,
    pub start: f64,
    pub end: f64,
    #[serde(default, rename(serialize = "joins_prev"))]
    pub join: bool,
}

/// What a stream reports.
#[derive(Debug)]
pub enum AsrEvent {
    /// A final word.
    Word(NewWord),
    /// The current draft, replacing the previous one.
    Draft(Vec<DraftWord>),
    /// The sidecar failed or exited before the stream was finished.
    Failed(String),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Line {
    Ready,
    Word { text: String, start: f64, end: f64, #[serde(default)] join: bool },
    Draft { words: Vec<DraftWord> },
    Language { language: String },
    Done,
    Error { message: String },
}

/// Locate the sidecar binary: `VOXKITE_MEETING_ASR`, then next to the running
/// executable, then the release build in this tree (built outside the governed
/// source with `--target-dir target/meeting-asr`).
pub fn sidecar_path() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("VOXKITE_MEETING_ASR") {
        return Ok(PathBuf::from(p));
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.to_path_buf())) {
        let p = dir.join("meeting-asr");
        if p.is_file() {
            return Ok(p);
        }
    }
    let dev = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/meeting-asr/release/meeting-asr");
    if dev.is_file() {
        return Ok(dev);
    }
    bail!(
        "meeting-asr sidecar not found: set VOXKITE_MEETING_ASR or build it with \
         `cargo build --release --locked --manifest-path sidecars/meeting-asr/Cargo.toml --target-dir target/meeting-asr`"
    )
}

// @s5d:decision decision.speech-tinyasr
pub struct AsrStream {
    child: Child,
    stdin: Option<ChildStdin>,
    reader: Option<JoinHandle<Result<()>>>,
}

impl AsrStream {
    /// Spawn the sidecar for one channel and wait until its models are loaded.
    /// `terms` are names and terms it should prefer. Everything the stream
    /// reports goes to `on_event`; final words are stamped with the time since
    /// `clock` (set when audio capture starts) at which they arrived.
    pub fn start<F>(
        language: &str,
        terms: &[String],
        channel: Channel,
        clock: Arc<OnceLock<Instant>>,
        mut on_event: F,
    ) -> Result<Self>
    where
        F: FnMut(AsrEvent) + Send + 'static,
    {
        let bin = sidecar_path()?;
        let mut child = Command::new(&bin)
            .arg("--language")
            .arg(language)
            .args(terms.iter().flat_map(|t| ["--term", t.as_str()]))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("cannot start ASR sidecar {}", bin.display()))?;
        let stdout = child.stdout.take().context("sidecar stdout")?;
        let stderr = child.stderr.take().context("sidecar stderr")?;
        let tag = channel.as_str();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                log::debug!("meeting-asr[{tag}]: {line}");
            }
        });

        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let reader = std::thread::spawn(move || -> Result<()> {
            let mut ready_tx = Some(ready_tx);
            for line in BufReader::new(stdout).lines() {
                let line = line?;
                let parsed: Line = match serde_json::from_str(&line) {
                    Ok(l) => l,
                    Err(e) => {
                        // Not the line itself: it can hold speech.
                        log::warn!("meeting-asr[{tag}]: unparsable line: {e}");
                        continue;
                    }
                };
                match parsed {
                    Line::Ready => {
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Ok(()));
                        }
                    }
                    Line::Word { text, start, end, join } => on_event(AsrEvent::Word(NewWord {
                        channel,
                        text,
                        audio_start: start,
                        audio_end: end,
                        emitted_at: clock.get().map(|c| c.elapsed().as_secs_f64()).unwrap_or(0.0),
                        joins_prev: join,
                    })),
                    Line::Draft { words } => on_event(AsrEvent::Draft(words)),
                    Line::Language { language } => log::info!("meeting-asr[{tag}]: language {language}"),
                    Line::Done => return Ok(()),
                    Line::Error { message } => {
                        let err = anyhow!("ASR sidecar error: {message}");
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Err(err));
                            return Ok(());
                        }
                        on_event(AsrEvent::Failed(format!("{err:#}")));
                        return Err(err);
                    }
                }
            }
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Err(anyhow!("ASR sidecar exited before it was ready")));
                return Ok(());
            }
            // No "done": the process died while it was in use.
            let err = anyhow!("ASR sidecar stopped unexpectedly");
            on_event(AsrEvent::Failed(format!("{err:#}")));
            Err(err)
        });

        let stdin = child.stdin.take();
        // The models are part of the program and load in under a second.
        match ready_rx.recv_timeout(READY) {
            Ok(Ok(())) => Ok(Self { child, stdin, reader: Some(reader) }),
            Ok(Err(e)) => {
                let _ = child.kill();
                Err(e)
            }
            Err(_) => {
                let _ = child.kill();
                bail!("ASR sidecar did not become ready within {} s", READY.as_secs())
            }
        }
    }

    /// Feed 16 kHz mono samples.
    pub fn push(&mut self, samples: &[f32]) -> Result<()> {
        let stdin = self.stdin.as_mut().context("ASR stream already finished")?;
        let mut bytes = Vec::with_capacity(samples.len() * 4);
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        stdin.write_all(&bytes).context("ASR sidecar stopped reading audio")
    }

    /// Close the audio stream, wait for the sidecar to flush its tail words
    /// and exit.
    pub fn finish(mut self) -> Result<()> {
        drop(self.stdin.take());
        let res = match self.reader.take() {
            Some(h) => h.join().map_err(|_| anyhow!("ASR reader thread panicked"))?,
            None => Ok(()),
        };
        let _ = self.child.wait();
        res
    }
}

impl Drop for AsrStream {
    fn drop(&mut self) {
        if self.reader.is_some() {
            let _ = self.child.kill();
        }
    }
}
