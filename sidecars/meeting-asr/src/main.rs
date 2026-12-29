// SPDX-License-Identifier: GPL-3.0-or-later
//! VoxKite speech sidecar: streaming recognition with TinyASR
//! (decision.speech-tinyasr).
//!
//! stdin:  raw little-endian f32 PCM, mono, 16 kHz. EOF ends the stream.
//! stdout: JSON lines:
//!         {"type":"ready"} once the models are loaded;
//!         {"type":"language","language":"ru"} when the language is known;
//!         {"type":"word","text","start","end","join"} per final word;
//!         {"type":"draft","words":[{"text","start","end","join"}]}: the words
//!         that may still change, replacing the previous draft;
//!         {"type":"done"}, or {"type":"error","message"}.
//! usage:  meeting-asr --language <ru|en|auto> [--term <text>]...

mod language;

use std::io::{Read, Write};
use std::sync::mpsc;
use std::time::Instant;

use flate2::read::GzDecoder;
use language::Picker;
use serde_json::{json, Value};
use tinyasr::{lid, Event, Files, Models, Options, Session, Word};

const ASR: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/en-ru-uk.tzf.gz"));
const VAD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/silero_vad.onnx.gz"));
const LID: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/tinylid.bin.gz"));

/// Two sidecars run in a meeting; two threads each keep both far ahead of
/// real time and leave the other performance cores free.
const THREADS: usize = 2;
/// Bonus per token of a dictionary term, the value measured for the decision.
const TERM_SCORE: f32 = 1.5;
const SR: usize = 16_000;
/// Silence after which the session is replaced.
const QUIET: usize = 30 * SR;
/// Audio the new session hears again.
const OVERLAP: usize = SR;
/// TinyASR ignores terms after this many.
const MAX_TERMS: usize = 64;

fn gunzip(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    GzDecoder::new(bytes).read_to_end(&mut out).map_err(|e| format!("embedded model is damaged: {e}"))?;
    Ok(out)
}

struct Args {
    language: String,
    terms: Vec<String>,
}

fn parse_args(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args { language: "auto".into(), terms: Vec::new() };
    while let Some(k) = it.next() {
        let v = it.next().ok_or_else(|| format!("{k} needs a value"))?;
        match k.as_str() {
            "--language" if ["ru", "en", "auto"].contains(&v.as_str()) => a.language = v,
            "--language" => return Err(format!("unsupported language {v:?}: use ru, en or auto")),
            "--term" if v.trim().is_empty() => {}
            "--term" => a.terms.push(v.trim().to_string()),
            _ => return Err(format!("unknown argument {k}")),
        }
    }
    if a.terms.len() > MAX_TERMS {
        eprintln!("only the first {MAX_TERMS} of {} dictionary terms are used", a.terms.len());
        a.terms.truncate(MAX_TERMS);
    }
    Ok(a)
}

/// One JSON line, flushed: the reader shows it at once.
fn emit(v: Value) -> Result<(), String> {
    let mut o = std::io::stdout().lock();
    writeln!(o, "{v}").and_then(|_| o.flush()).map_err(|e| format!("cannot write a result: {e}"))
}

/// Seconds with millisecond precision, shifted by the silence dropped before
/// the session started.
fn word_json(w: &Word, offset: f64) -> Value {
    let t = |x: f32| ((x as f64 + offset) * 1000.0).round() / 1000.0;
    json!({ "text": w.text, "start": t(w.start), "end": t(w.end), "join": w.join })
}

fn emit_events(events: Vec<Event>, offset: f64) -> Result<(), String> {
    for e in events {
        match e {
            Event::Commit(words) => {
                for w in &words {
                    let mut v = word_json(w, offset);
                    v["type"] = "word".into();
                    emit(v)?;
                }
            }
            Event::Partial { open, tail } => {
                let words: Vec<Value> = open.iter().chain(&tail).map(|w| word_json(w, offset)).collect();
                emit(json!({ "type": "draft", "words": words }))?;
            }
            // Replace needs the paragraph model, which is not loaded.
            Event::Replace(_) | Event::Eou { .. } => {}
        }
    }
    Ok(())
}

/// Reads stdin on its own thread, so a slow decode never blocks the host.
fn read_pcm() -> mpsc::Receiver<Vec<f32>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = vec![0u8; 64 * 1024];
        let mut have = 0;
        loop {
            match stdin.read(&mut buf[have..]) {
                Ok(0) => return,
                Ok(n) => have += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            }
            let usable = have - have % 4;
            let pcm = buf[..usable].chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
            buf.copy_within(usable..have, 0);
            have -= usable;
            if tx.send(pcm).is_err() {
                return;
            }
        }
    });
    rx
}

fn session<'m>(models: &'m Models, language: &str, terms: &[String]) -> Result<Session<'m>, String> {
    let t0 = Instant::now();
    let opt = Options { clock: Some(Box::new(move || t0.elapsed().as_secs_f64())), ..Options::default() };
    let mut s = Session::new(models, language, opt)?;
    let terms: Vec<&str> = terms.iter().map(String::as_str).collect();
    s.set_context_phrases(&terms, TERM_SCORE);
    Ok(s)
}

/// The recognition of the stream in one language.
struct Recogniser<'m> {
    models: &'m Models,
    language: &'static str,
    terms: Vec<String>,
    session: Session<'m>,
    /// Seconds of the stream before the session's first sample.
    offset: f64,
    /// Samples of the stream before the session, and in it.
    before: usize,
    fed: usize,
    /// `fed` when the session last reported something.
    changed: usize,
    /// The session shows words that are not final yet.
    open: bool,
    /// The newest audio, up to OVERLAP.
    recent: Vec<f32>,
}

impl<'m> Recogniser<'m> {
    fn new(models: &'m Models, language: &'static str, terms: Vec<String>, before: usize) -> Result<Self, String> {
        let session = session(models, language, &terms)?;
        emit(json!({ "type": "language", "language": language }))?;
        let offset = before as f64 / SR as f64;
        Ok(Self { models, language, terms, session, offset, before, fed: 0, changed: 0, open: false, recent: Vec::new() })
    }

    fn push(&mut self, pcm: &[f32]) -> Result<(), String> {
        let events = self.session.push(pcm);
        self.fed += pcm.len();
        self.recent.extend_from_slice(pcm);
        let extra = self.recent.len().saturating_sub(OVERLAP);
        self.recent.drain(..extra);
        for e in &events {
            self.changed = self.fed;
            if let Event::Partial { open, tail } = e {
                self.open = !open.is_empty() || !tail.is_empty();
            }
        }
        emit_events(events, self.offset)?;
        if !self.open && self.fed - self.changed >= QUIET {
            self.restart()?;
        }
        Ok(())
    }

    /// A session keeps all audio since its last word, about 230 MB for each
    /// hour of silence. With nothing said and nothing open, a new one can take
    /// over. It hears the newest audio again, so a word that has just begun is
    /// not cut; the old one has reported nothing of it.
    fn restart(&mut self) -> Result<(), String> {
        self.before += self.fed - self.recent.len();
        self.offset = self.before as f64 / SR as f64;
        self.session = session(self.models, self.language, &self.terms)?;
        self.fed = 0;
        self.changed = 0;
        let recent = std::mem::take(&mut self.recent);
        self.push(&recent)
    }

    fn finish(mut self) -> Result<(), String> {
        emit_events(self.session.finish(), self.offset)
    }
}

fn run() -> Result<(), String> {
    let args = parse_args(std::env::args().skip(1))?;
    let vad = gunzip(VAD)?;
    let mut models = Models::load(Files { asr: &gunzip(ASR)?, vad: &vad })?;
    models.set_threads(THREADS);
    let (mut live, mut picker) = if let Some(language) = language::known(&args.language) {
        (Some(Recogniser::new(&models, language, args.terms.clone(), 0)?), None)
    } else {
        let mut m = lid::Model::from_bytes(&gunzip(LID)?)?;
        m.set_vad(&vad)?;
        (None, Some(Picker::new(m)))
    };
    let chosen = |found: language::Found| {
        let mut r = Recogniser::new(&models, found.language, args.terms.clone(), found.dropped)?;
        r.push(&found.audio)?;
        Ok::<_, String>(r)
    };
    emit(json!({ "type": "ready" }))?;

    for pcm in read_pcm() {
        if let Some(r) = live.as_mut() {
            r.push(&pcm)?;
        } else if let Some(found) = picker.as_mut().and_then(|p| p.push(&pcm)) {
            live = Some(chosen(found)?);
            picker = None;
        }
    }
    if let Some(found) = picker.and_then(Picker::finish) {
        live = Some(chosen(found)?);
    }
    if let Some(r) = live {
        r.finish()?;
    }
    emit(json!({ "type": "done" }))
}

fn main() {
    if let Err(message) = run() {
        let _ = emit(json!({ "type": "error", "message": message }));
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Result<Args, String> {
        parse_args(a.iter().map(|s| s.to_string()))
    }

    #[test]
    fn arguments() {
        let a = args(&["--language", "ru", "--term", " VoxKite ", "--term", " "]).unwrap();
        assert_eq!((a.language.as_str(), a.terms), ("ru", vec!["VoxKite".to_string()]));
        assert!(args(&["--language", "de"]).is_err());
        assert!(args(&["--language"]).is_err());
        assert!(args(&["--nope", "x"]).is_err());
    }

    #[test]
    fn terms_over_the_limit_are_dropped() {
        let many: Vec<String> = (0..70).flat_map(|i| ["--term".to_string(), format!("t{i}")]).collect();
        assert_eq!(parse_args(many.into_iter()).unwrap().terms.len(), MAX_TERMS);
    }

    #[test]
    fn times_include_the_dropped_silence() {
        let w = Word { text: "да".into(), start: 0.5, end: 1.0, join: false };
        assert_eq!(word_json(&w, 2.0), json!({ "text": "да", "start": 2.5, "end": 3.0, "join": false }));
    }
}
