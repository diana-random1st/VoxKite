// @s5d:component comp.headset-dictation
//! The dictation that a button starts (feat.voxkite.headset-dictation), over
//! the real server and with a microphone, recogniser and clipboard made here.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use meeting_capture::capture::{CaptureGuard, Mic, SourceStream};
use voice_runtime::dictation::speech::Detector;
use voice_runtime::dictation::{access, Dictation, Host, Signal};
use voice_runtime::mcp::server::McpServer;
use voice_runtime::voice::stt::MicClaim;
use voice_runtime::SharedState;

const SPEECH: f32 = 0.5;
const NOISE: f32 = 0.05;
const NOTHING: f32 = 0.0;

#[derive(Default)]
struct Fake {
    busy: Arc<AtomicBool>,
    no_permission: AtomicBool,
    opened: AtomicUsize,
    /// Sends sound into the open microphone.
    mic: Mutex<Option<Sender<Vec<f32>>>>,
    /// Length of each transcribed clip, in samples.
    clips: Mutex<Vec<usize>>,
    pasted: Mutex<Vec<String>>,
    signals: Mutex<Vec<Signal>>,
}

impl Host for Fake {
    fn check_ready(&self) -> Result<()> {
        if self.no_permission.load(Ordering::SeqCst) {
            bail!("Accessibility permission is missing");
        }
        Ok(())
    }
    fn claim_mic(&self) -> Option<MicClaim> {
        MicClaim::take(&self.busy)
    }
    fn open_mic(&self) -> Result<Mic> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = channel();
        *self.mic.lock().unwrap() = Some(tx);
        Ok(Mic { name: "Headset".into(), stream: SourceStream { sample_rate: 16_000, rx }, guard: CaptureGuard::none() })
    }
    fn detector(&self) -> Result<Detector> {
        Ok(Box::new(|frame| Ok(frame[0] > 0.1)))
    }
    fn transcribe(&self, samples: Vec<f32>) -> Result<String> {
        self.clips.lock().unwrap().push(samples.len());
        Ok(" hello ".into())
    }
    fn paste(&self, text: &str) -> Result<()> {
        self.pasted.lock().unwrap().push(text.into());
        Ok(())
    }
    fn signal(&self, signal: Signal) {
        self.signals.lock().unwrap().push(signal);
    }
}

impl Fake {
    /// `seconds` of one level, in pieces of 0.1 s.
    fn hear(&self, level: f32, seconds: f64) {
        let mic = self.mic.lock().unwrap();
        for _ in 0..(seconds * 10.0).round() as usize {
            // The recording may have ended: then nobody listens.
            let _ = mic.as_ref().expect("the microphone is open").send(vec![level; 1600]);
        }
    }
    fn is_recording(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }
    fn pasted(&self) -> Vec<String> {
        self.pasted.lock().unwrap().clone()
    }
    fn failures(&self) -> Vec<String> {
        let signals = self.signals.lock().unwrap();
        signals.iter().filter_map(|s| if let Signal::Failed(why) = s { Some(why.clone()) } else { None }).collect()
    }
}

fn wait(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < end, "waited in vain: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Long enough for a wrong paste to happen.
fn settle() {
    std::thread::sleep(Duration::from_millis(200));
}

fn started() -> (Arc<Fake>, Dictation) {
    let fake = Arc::new(Fake::default());
    let dictation = Dictation::new(fake.clone());
    dictation.toggle().unwrap();
    (fake, dictation)
}

struct Server {
    fake: Arc<Fake>,
    dir: tempfile::TempDir,
    _runtime: tokio::runtime::Runtime,
}

impl Server {
    fn start() -> Self {
        let fake = Arc::new(Fake::default());
        let dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let server =
            McpServer::new(SharedState::new(), 0).with_dictation(Dictation::new(fake.clone()), dir.path().to_path_buf());
        runtime.spawn(async move { server.start().await.unwrap() });
        let file = dir.path().join(access::FILE);
        wait("the token file", || file.is_file());
        Self { fake, dir, _runtime: runtime }
    }
    fn access(&self) -> (u64, String) {
        let text = std::fs::read_to_string(self.dir.path().join(access::FILE)).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        (json["port"].as_u64().unwrap(), json["token"].as_str().unwrap().to_string())
    }
    fn press(&self, token: Option<&str>) -> (u16, String) {
        let client = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
        let mut request = client.post(format!("http://127.0.0.1:{}/dictation/toggle", self.access().0));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let answer = request.send().unwrap();
        (answer.status().as_u16(), answer.text().unwrap())
    }
}

#[test]
fn s5d_ac_uc_headset_dictation_toggle() {
    let s = Server::start();
    let (_, token) = s.access();
    assert_eq!(s.press(Some(&token)).0, 202);
    s.fake.hear(NOTHING, 0.6);
    s.fake.hear(SPEECH, 2.0);
    wait("the start sound", || *s.fake.signals.lock().unwrap() == [Signal::Listening]);
    assert!(s.fake.is_recording());
    assert_eq!(s.press(Some(&token)).0, 202);
    wait("the text", || !s.fake.pasted().is_empty());
    settle();
    assert_eq!(s.fake.pasted(), ["hello"]);
    assert_eq!(*s.fake.clips.lock().unwrap(), [41_600], "all that was said before the second press");
    assert!(!s.fake.is_recording());
}

#[test]
fn s5d_ac_uc_headset_dictation_silence_ends() {
    let (fake, _dictation) = started();
    fake.hear(SPEECH, 1.0);
    fake.hear(NOISE, 2.3);
    fake.hear(SPEECH, 1.0);
    settle();
    assert!(fake.is_recording(), "a shorter pause does not end it");
    fake.hear(NOISE, 2.7);
    wait("the text", || !fake.pasted().is_empty());
    assert!(!fake.is_recording());
}

#[test]
fn s5d_ac_uc_headset_dictation_no_speech() {
    let (fake, _dictation) = started();
    fake.hear(NOISE, 9.5);
    settle();
    assert!(fake.is_recording());
    fake.hear(NOISE, 0.6);
    wait("the end", || !fake.is_recording());
    settle();
    assert!(fake.pasted().is_empty() && fake.clips.lock().unwrap().is_empty() && fake.failures().is_empty());
    assert!(fake.mic.lock().unwrap().as_ref().unwrap().send(vec![]).is_err(), "the microphone is released");
}

#[test]
fn s5d_ac_uc_headset_dictation_longest() {
    let (fake, _dictation) = started();
    fake.hear(SPEECH, 119.0);
    settle();
    assert!(fake.is_recording());
    fake.hear(SPEECH, 1.1);
    wait("the text", || !fake.pasted().is_empty());
    assert!(!fake.is_recording());
}

#[test]
fn s5d_ac_uc_headset_dictation_no_token() {
    let s = Server::start();
    let (_, token) = s.access();
    let wrong = "0".repeat(token.len());
    for given in [None, Some(""), Some("x"), Some(wrong.as_str()), Some(&token[1..])] {
        assert_eq!(s.press(given).0, 401, "{given:?}");
    }
    assert_eq!(s.fake.opened.load(Ordering::SeqCst), 0);
}

#[test]
fn s5d_ac_uc_headset_dictation_token_file() {
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let (a, b) = (Server::start(), Server::start());
    assert_eq!(mode(&a.dir.path().join(access::FILE)), 0o600);
    assert_ne!(a.access().1, b.access().1, "each start has its own token");
    assert_eq!(a.press(Some(&a.access().1)).0, 202);
    assert_eq!(a.press(Some(&b.access().1)).0, 401);
}

#[test]
fn s5d_ac_uc_headset_dictation_silent_mic() {
    let (fake, dictation) = started();
    fake.hear(NOTHING, 3.0);
    dictation.toggle().unwrap();
    wait("the message", || !fake.failures().is_empty());
    assert!(fake.failures()[0].contains("Headset"), "{:?}", fake.failures());
    assert!(fake.pasted().is_empty() && fake.clips.lock().unwrap().is_empty());
}

#[test]
fn s5d_ac_uc_headset_dictation_no_permission() {
    let s = Server::start();
    s.fake.no_permission.store(true, Ordering::SeqCst);
    let (status, text) = s.press(Some(&s.access().1));
    assert_eq!(status, 503);
    assert!(text.contains("Accessibility"), "{text}");
    assert_eq!(s.fake.opened.load(Ordering::SeqCst), 0);
    assert_eq!(s.fake.failures().len(), 1);
    // Allowed meanwhile: the next press works.
    s.fake.no_permission.store(false, Ordering::SeqCst);
    assert_eq!(s.press(Some(&s.access().1)).0, 202);
}

#[test]
fn s5d_ac_uc_headset_dictation_busy() {
    let s = Server::start();
    s.fake.busy.store(true, Ordering::SeqCst);
    let (status, text) = s.press(Some(&s.access().1));
    assert_eq!(status, 503);
    assert!(text.contains("voice_listen"), "{text}");
    assert!(s.fake.is_recording(), "voice_listen goes on");
    assert_eq!(s.fake.opened.load(Ordering::SeqCst), 0);
}

#[test]
fn the_silence_after_the_speech_is_not_transcribed() {
    let (fake, _dictation) = started();
    fake.hear(SPEECH, 2.0);
    fake.hear(NOISE, 2.6);
    wait("the text", || !fake.pasted().is_empty());
    let clip = fake.clips.lock().unwrap()[0];
    assert!((32_000..=32_000 + 8_000 + 1_600).contains(&clip), "{clip}");
}

#[test]
fn a_press_after_noise_only_pastes_nothing() {
    let (fake, dictation) = started();
    fake.hear(NOISE, 2.0);
    dictation.toggle().unwrap();
    wait("the end", || !fake.is_recording());
    settle();
    assert!(fake.pasted().is_empty() && fake.failures().is_empty());
}

#[test]
fn a_headset_that_went_away_ends_the_dictation() {
    let (fake, _dictation) = started();
    fake.hear(SPEECH, 1.0);
    // The channel stays open, as with the real microphone.
    wait("the text", || !fake.pasted().is_empty());
    assert!(!fake.is_recording());
}

#[test]
fn a_second_server_does_not_take_the_button() {
    let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = first.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let read = || std::fs::read_to_string(dir.path().join(access::FILE)).unwrap();
    access::publish(dir.path(), port, "first").unwrap();
    assert!(access::publish(dir.path(), 1, "second").is_err());
    assert!(read().contains("first"));
    // Restarted on its own port, or gone: the file is replaced.
    access::publish(dir.path(), port, "again").unwrap();
    assert!(read().contains("again"));
    drop(first);
    access::publish(dir.path(), 1, "third").unwrap();
    assert!(read().contains("third"));
}

#[test]
fn an_aborted_voice_listen_frees_the_microphone() {
    let stt = voice_runtime::voice::stt::SttManager::new(SharedState::new().ui_event_tx.clone());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let listen = stt.start_listening(30, "auto");
        assert!(tokio::time::timeout(Duration::from_millis(50), listen).await.is_err(), "it waits for sound");
    });
    assert!(stt.claim_mic().is_some());
}

#[test]
fn voice_listen_waits_for_the_dictation() {
    let stt = voice_runtime::voice::stt::SttManager::new(SharedState::new().ui_event_tx.clone());
    let claim = stt.claim_mic().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let refused = runtime.block_on(stt.start_listening(1, "auto"));
    assert!(refused.unwrap_err().to_string().contains("Already listening"));
    assert!(stt.claim_mic().is_none(), "the refusal does not free the microphone");
    drop(claim);
    assert!(stt.claim_mic().is_some());
}
