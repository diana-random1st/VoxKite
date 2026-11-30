//! Streaming ASR through the Swift sidecar (`sidecars/meeting-asr`, FluidAudio
//! Nemotron Unified 0.6B, encoder 70_2_5, per decision.meeting-realtime-stt).
//!
//! Protocol, one sidecar process per channel:
//! - stdin: raw little-endian f32 PCM, mono, 16 kHz; EOF ends the stream.
//! - stdout: JSON lines. `{"type":"ready"}` once models are loaded, then
//!   `{"type":"word","text":..,"start":s,"end":s,"join":b}` per finalized
//!   sub-word piece (times in seconds of audio fed; `join` = continues the
//!   previous piece), and `{"type":"done"}` after the flush at EOF.
//! - stderr: free-form diagnostics, forwarded to the log.
//!
//! Words are append-only on the sidecar side too (Nemotron emits finalized
//! tokens only), so each line is stored as it arrives.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;

use crate::store::{Channel, NewWord};

pub const SAMPLE_RATE: usize = 16_000;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Line {
    Ready,
    Word { text: String, start: f64, end: f64, #[serde(default)] join: bool },
    Done,
    Error { message: String },
}

/// Locate the sidecar binary: `VOXKITE_MEETING_ASR`, then next to the running
/// executable, then the SwiftPM release build in this tree (built outside the
/// governed source with `--scratch-path target/meeting-asr`).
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
         `swift build -c release --package-path sidecars/meeting-asr --scratch-path target/meeting-asr`"
    )
}

// @s5d:decision decision.meeting-realtime-stt
pub struct AsrStream {
    child: Child,
    stdin: Option<ChildStdin>,
    reader: Option<JoinHandle<Result<()>>>,
}

impl AsrStream {
    /// Spawn the sidecar for one channel and wait until its models are loaded.
    /// Every finalized word goes to `on_word`, stamped with the time since
    /// `clock` (set when audio capture starts) at which it arrived.
    pub fn start<F>(language: &str, channel: Channel, clock: Arc<OnceLock<Instant>>, mut on_word: F) -> Result<Self>
    where
        F: FnMut(NewWord) + Send + 'static,
    {
        let bin = sidecar_path()?;
        let mut child = Command::new(&bin)
            .arg("--language")
            .arg(language)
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
                        log::warn!("meeting-asr[{tag}]: unparsable line {line:?}: {e}");
                        continue;
                    }
                };
                match parsed {
                    Line::Ready => {
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Ok(()));
                        }
                    }
                    Line::Word { text, start, end, join } => on_word(NewWord {
                        channel,
                        text,
                        audio_start: start,
                        audio_end: end,
                        emitted_at: clock.get().map(|c| c.elapsed().as_secs_f64()).unwrap_or(0.0),
                        joins_prev: join,
                    }),
                    Line::Done => return Ok(()),
                    Line::Error { message } => {
                        let err = anyhow!("ASR sidecar error: {message}");
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Err(err));
                            return Ok(());
                        }
                        return Err(err);
                    }
                }
            }
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Err(anyhow!("ASR sidecar exited before it was ready")));
            }
            Ok(())
        });

        let stdin = child.stdin.take();
        // First run compiles the CoreML models, which can take minutes.
        match ready_rx.recv_timeout(Duration::from_secs(600)) {
            Ok(Ok(())) => Ok(Self { child, stdin, reader: Some(reader) }),
            Ok(Err(e)) => {
                let _ = child.kill();
                Err(e)
            }
            Err(_) => {
                let _ = child.kill();
                bail!("ASR sidecar did not become ready within 600 s")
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
