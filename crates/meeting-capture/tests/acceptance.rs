//! Acceptance tests for feat.voxkite.meeting-capture. Test names carry
//! `s5d_ac_<use_case>_<acceptance>` so the S5D acceptance gate can map them.
//!
//! All tests run the real ASR sidecar (sidecars/meeting-asr) and the real echo
//! canceller. Only `realtime_words` uses the real devices: it plays a Russian
//! recording through the speakers and captures it with the system tap, so it
//! needs the microphone and system-audio-recording permissions and is audible.
//! The others feed recorded audio through a fake capture backend.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use meeting_capture::capture::{CaptureBackend, CaptureGuard, Opened, SourceStream};
use meeting_capture::store::{assemble, Channel, Store};
use meeting_capture::sync::Uploader;
use meeting_capture::{tools, MeetingService};
use serde_json::json;

const SR: usize = 16_000;

/// The real-device latency test measures wall-clock latency, so it runs
/// alone; every other test (each starts ASR sidecars) shares the lock.
static DEVICES: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn shared() -> std::sync::RwLockReadGuard<'static, ()> {
    DEVICES.read().unwrap_or_else(|e| e.into_inner())
}

fn wav(name: &str) -> Vec<f32> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name);
    hound::WavReader::open(p).unwrap().samples::<i16>().map(|s| s.unwrap() as f32 / 32768.0).collect()
}

fn norm(t: &str) -> Vec<String> {
    t.to_lowercase()
        .replace('ё', "е")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 4)
        .map(str::to_string)
        .collect()
}

/// Share of `reference` words (length >= 4) found in `hyp`.
fn recall(reference: &[String], hyp: &str) -> f64 {
    let h: std::collections::HashSet<String> = norm(hyp).into_iter().collect();
    reference.iter().filter(|w| h.contains(*w)).count() as f64 / reference.len().max(1) as f64
}

const OTHERS_TEXT: &str = "Сегодня мы обсуждаем квартальный бюджет компании. Расходы на маркетинг выросли на двадцать процентов, а выручка осталась прежней. Предлагаю сократить рекламу в социальных сетях и перенести часть денег на разработку нового продукта. Финансовый отдел подготовит подробный отчёт к следующей пятнице.";
const ME_TEXT: &str = "Согласен, но сначала нужно проверить статистику посещений сайта. Мои коллеги из аналитики говорят, что трафик падает третью неделю подряд. Давайте договоримся встретиться в четверг утром и вместе посмотреть графики.";

/// Words that occur in `text` and not in `other`.
fn only_in(text: &str, other: &str) -> Vec<String> {
    let o: std::collections::HashSet<String> = norm(other).into_iter().collect();
    norm(text).into_iter().filter(|w| !o.contains(w)).collect()
}

fn channel_text(store: &Store, id: &str, ch: Channel) -> String {
    let words = assemble(&store.words(id, 0, 1 << 30).unwrap());
    words.iter().filter(|w| w.channel == ch).map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ")
}

/// Streams fixed audio as if it came from devices, `pace` times real time,
/// then keeps delivering silence until the guard is dropped.
struct FakeBackend {
    mic: Vec<f32>,
    sys: Vec<f32>,
    pace: f64,
    fed: Arc<AtomicBool>,
}

impl FakeBackend {
    fn new(mic: Vec<f32>, sys: Vec<f32>, pace: f64) -> Self {
        Self { mic, sys, pace, fed: Arc::new(AtomicBool::new(false)) }
    }
}

impl CaptureBackend for FakeBackend {
    fn open(&self) -> Result<Opened> {
        let (mtx, mrx) = mpsc::channel();
        let (stx, srx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (mic, sys, pace, fed) = (self.mic.clone(), self.sys.clone(), self.pace, self.fed.clone());
        let t = std::thread::spawn(move || {
            let chunk = SR / 50;
            let n = mic.len().max(sys.len());
            let t0 = Instant::now();
            let mut pos = 0;
            while pos < n {
                if stop_rx.try_recv() != Err(TryRecvError::Empty) {
                    return;
                }
                let end = (pos + chunk).min(n);
                let due = Duration::from_secs_f64(end as f64 / SR as f64 / pace);
                if let Some(d) = due.checked_sub(t0.elapsed()) {
                    std::thread::sleep(d);
                }
                let slice = |v: &Vec<f32>| (pos..end).map(|i| v.get(i).copied().unwrap_or(0.0)).collect::<Vec<_>>();
                let _ = mtx.send(slice(&mic));
                let _ = stx.send(slice(&sys));
                pos = end;
            }
            fed.store(true, Ordering::Release);
            loop {
                match stop_rx.recv_timeout(Duration::from_millis(20)) {
                    Err(RecvTimeoutError::Timeout) => {
                        let _ = mtx.send(vec![0.0; chunk]);
                        let _ = stx.send(vec![0.0; chunk]);
                    }
                    _ => return,
                }
            }
        });
        Ok(Opened {
            mic: SourceStream { sample_rate: SR as u32, rx: mrx },
            system: SourceStream { sample_rate: SR as u32, rx: srx },
            guard: CaptureGuard::new(stop_tx, t),
        })
    }
}

struct NoPermission;
impl CaptureBackend for NoPermission {
    fn open(&self) -> Result<Opened> {
        bail!("Microphone permission is missing: allow the app that runs VoxKite in System Settings")
    }
}

/// Uploader that fails while `online` is false and counts what it uploaded.
struct FlakyDrive {
    online: AtomicBool,
    uploaded: AtomicUsize,
    gate: Mutex<Option<mpsc::Receiver<()>>>,
}

impl Uploader for FlakyDrive {
    fn upload(&self, path: &Path) -> Result<()> {
        meeting_capture::sync::ensure_exportable(path)?;
        if !self.online.load(Ordering::Acquire) {
            bail!("network is unreachable");
        }
        if let Some(rx) = self.gate.lock().unwrap().take() {
            let _ = rx.recv();
        }
        self.uploaded.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

fn service(dir: &Path, backend: Box<dyn CaptureBackend>, up: Option<Arc<dyn Uploader>>) -> MeetingService {
    let store = Arc::new(Store::open(&dir.join("meetings.db")).unwrap());
    MeetingService::new(store, backend, dir.join("export"), up)
}

fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < timeout {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn wait_fed(fed: &AtomicBool) {
    assert!(wait_until(Duration::from_secs(120), || fed.load(Ordering::Acquire)), "fake capture never finished");
}

// ── uc.record-meeting ──────────────────────────────────────────────────────

#[test]
#[cfg(target_os = "macos")]
fn s5d_ac_uc_record_meeting_realtime_words() {
    let _alone = DEVICES.write().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path(), Box::new(meeting_capture::capture::MacCapture), None);
    let m = svc.start("Realtime test", "ru").expect("start with real devices");
    std::thread::sleep(Duration::from_secs(1));
    let clip = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/others_ru.wav");
    let status = std::process::Command::new("afplay").arg(&clip).status().expect("afplay");
    assert!(status.success());
    std::thread::sleep(Duration::from_secs(2));

    // Before stop: words are already stored with channel "others".
    let pieces = svc.store().words(&m.id, 0, 1 << 30).unwrap();
    let others: Vec<_> = pieces.iter().filter(|w| w.channel == Channel::Others).collect();
    let text = channel_text(svc.store(), &m.id, Channel::Others);
    let r = recall(&norm(OTHERS_TEXT), &text);
    assert!(r >= 0.6, "system capture recognized only {:.0}% of the played words: {text}", r * 100.0);

    let mut lat: Vec<f64> = others.iter().map(|w| w.emitted_at - w.audio_end).collect();
    lat.sort_by(f64::total_cmp);
    let p95 = lat[((lat.len() - 1) as f64 * 0.95).round() as usize];
    let p50 = lat[lat.len() / 2];
    eprintln!("realtime: {} pieces, latency p50 {p50:.2}s p95 {p95:.2}s", lat.len());
    assert!(p95 <= 1.0, "p95 latency {p95:.2}s exceeds 1.0s");
    svc.stop().unwrap();
}

#[test]
fn s5d_ac_uc_record_meeting_two_channels() {
    let _shared = shared();
    // Others speak from 0 s; I start at 12 s (6 s of double talk). The mic
    // also hears the speakers: a 20 ms delayed copy at 40 % level.
    let others = wav("others_ru.wav");
    let me = wav("me_ru.wav");
    let start_me = 12 * SR;
    let n = others.len().max(start_me + me.len());
    let sys: Vec<f32> = (0..n).map(|i| others.get(i).copied().unwrap_or(0.0)).collect();
    let delay = SR / 50;
    let mic: Vec<f32> = (0..n)
        .map(|i| {
            let mine = if i >= start_me { me.get(i - start_me).copied().unwrap_or(0.0) } else { 0.0 };
            let echo = if i >= delay { 0.4 * sys[i - delay] } else { 0.0 };
            mine + echo
        })
        .collect();
    let backend = FakeBackend::new(mic, sys, 2.0);
    let fed = backend.fed.clone();
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path(), Box::new(backend), None);
    let m = svc.start("Two channels", "ru").unwrap();
    wait_fed(&fed);
    std::thread::sleep(Duration::from_secs(2));
    svc.stop().unwrap();

    let me_text = channel_text(svc.store(), &m.id, Channel::Me);
    let others_text = channel_text(svc.store(), &m.id, Channel::Others);
    eprintln!("me: {me_text}\nothers: {others_text}");
    let me_only = only_in(ME_TEXT, OTHERS_TEXT);
    let others_only = only_in(OTHERS_TEXT, ME_TEXT);
    assert!(recall(&me_only, &me_text) >= 0.6, "my speech missing from \"me\"");
    assert!(recall(&others_only, &others_text) >= 0.6, "system speech missing from \"others\"");
    let leaked = recall(&others_only, &me_text);
    assert!(leaked <= 0.1, "{:.0}% of system words duplicated as \"me\"", leaked * 100.0);
}

#[test]
fn s5d_ac_uc_record_meeting_stop_finalizes() {
    let _shared = shared();
    // Trim trailing silence so the clip ends mid-speech-tail.
    let mut sys = wav("others_ru.wav");
    while sys.last().is_some_and(|s| s.abs() < 0.01) {
        sys.pop();
    }
    let backend = FakeBackend::new(vec![0.0; sys.len()], sys, 1.0);
    let fed = backend.fed.clone();
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path(), Box::new(backend), None);
    let m = svc.start("Stop", "ru").unwrap();
    wait_fed(&fed);
    let done = svc.stop().unwrap();
    assert_eq!(done.status, "finished");
    let text = channel_text(svc.store(), &m.id, Channel::Others);
    assert!(norm(&text).iter().any(|w| w == "пятнице"), "last word missing after stop: {text}");
    assert_eq!(svc.store().get(&m.id).unwrap().unwrap().status, "finished");
}

#[test]
fn s5d_ac_uc_record_meeting_no_permission() {
    let _shared = shared();
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path(), Box::new(NoPermission), None);
    let err = svc.start("Denied", "ru").unwrap_err().to_string();
    assert!(err.contains("Microphone permission"), "error does not name the permission: {err}");
    assert!(svc.store().list(10).unwrap().is_empty(), "a meeting row was left behind");
    assert!(svc.active_meeting().is_none());
}

// ── uc.agent-reads ─────────────────────────────────────────────────────────

/// A running meeting fed with the Russian clip at 3x; returns once words exist.
fn running_meeting(dir: &Path) -> (MeetingService, String) {
    let sys = wav("others_ru.wav");
    let svc = service(dir, Box::new(FakeBackend::new(vec![0.0; sys.len()], sys, 3.0)), None);
    let id = svc.start("Live", "ru").unwrap().id;
    assert!(wait_until(Duration::from_secs(60), || svc.store().words(&id, 0, 10).unwrap().len() >= 5));
    (svc, id)
}

#[test]
fn s5d_ac_uc_agent_reads_live_read() {
    let _shared = shared();
    let dir = tempfile::tempdir().unwrap();
    let (svc, id) = running_meeting(dir.path());
    let r = tools::get_transcript(svc.store(), &json!({ "meeting_id": id })).unwrap();
    assert_eq!(r["meeting"]["status"], "running");
    let words = r["words"].as_array().unwrap();
    assert!(!words.is_empty());
    let mut prev = (0i64, f64::MIN);
    for w in words {
        assert_eq!(w["channel"], "others");
        assert!(w["end"].as_f64().unwrap() >= w["start"].as_f64().unwrap());
        let seq = w["seq"].as_i64().unwrap();
        assert!(seq > prev.0, "words out of order");
        prev = (seq, w["start"].as_f64().unwrap());
    }
    svc.stop().unwrap();
}

#[test]
fn s5d_ac_uc_agent_reads_live_tail() {
    let _shared = shared();
    let dir = tempfile::tempdir().unwrap();
    let (svc, id) = running_meeting(dir.path());
    let first = tools::live_tail(svc.store(), &json!({ "meeting_id": id, "after_seq": 0 })).unwrap();
    let n = first["last_seq"].as_i64().unwrap();
    assert!(n > 0);
    assert!(wait_until(Duration::from_secs(30), || svc.store().tail(&id, n, 1).unwrap().len() == 1));
    let next = tools::live_tail(svc.store(), &json!({ "meeting_id": id, "after_seq": n })).unwrap();
    let words = next["words"].as_array().unwrap();
    assert!(!words.is_empty());
    assert!(words.iter().all(|w| w["seq"].as_i64().unwrap() > n), "live_tail returned an old word");
    svc.stop().unwrap();
}

#[test]
fn s5d_ac_uc_agent_reads_unknown_meeting() {
    let _shared = shared();
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("m.db")).unwrap();
    let err = tools::get_transcript(&store, &json!({ "meeting_id": "no-such-id" })).unwrap_err();
    assert!(err.to_string().contains("no-such-id"), "error does not name the id: {err}");
}

// ── uc.export-sync ─────────────────────────────────────────────────────────

#[test]
fn s5d_ac_uc_export_sync_markdown_export() {
    let _shared = shared();
    let sys = wav("others_ru.wav");
    let me = wav("me_ru.wav");
    let n = sys.len() + me.len();
    let mic: Vec<f32> = (0..n).map(|i| if i >= sys.len() { me[i - sys.len()] } else { 0.0 }).collect();
    let backend = FakeBackend::new(mic, sys, 3.0);
    let fed = backend.fed.clone();
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path(), Box::new(backend), None);
    svc.start("Бюджет: Q4/планы", "ru").unwrap();
    wait_fed(&fed);
    std::thread::sleep(Duration::from_secs(1));
    let m = svc.stop().unwrap();

    let path = std::path::PathBuf::from(m.export_path.clone().expect("export path recorded"));
    let name = path.file_name().unwrap().to_string_lossy().to_string();
    assert_eq!(name, format!("{} Бюджет- Q4-планы.md", &m.started_at[..10]));
    let md = std::fs::read_to_string(&path).unwrap();
    assert!(md.starts_with("---\n"));
    for key in ["title: \"Бюджет: Q4/планы\"", "start: ", "end: ", "language: \"ru\""] {
        assert!(md.contains(key), "front matter lacks {key}: {md}");
    }
    let others_turn = md.find("**Others**").expect("others turn");
    let me_turn = md.find("**Me**").expect("me turn");
    assert!(others_turn < me_turn, "turns not in timeline order");
}

// ── uc.auto-record (cancel; the watcher's criteria are unit tests in auto.rs) ──

#[test]
fn s5d_ac_uc_auto_record_cancel_deletes() {
    use meeting_capture::{Attendee, Origin};
    let _shared = shared();
    let dir = tempfile::tempdir().unwrap();
    let drive = Arc::new(FlakyDrive { online: AtomicBool::new(true), uploaded: AtomicUsize::new(0), gate: Mutex::new(None) });
    let sys = wav("others_ru.wav");
    let backend = FakeBackend::new(vec![0.0; sys.len()], sys, 4.0);
    let fed = backend.fed.clone();
    let svc = service(dir.path(), Box::new(backend), Some(drive.clone()));

    // A finished meeting whose words must stay protected.
    let kept = svc.store().create_meeting("Kept", "ru").unwrap();
    svc.store()
        .append_words(&kept.id, &[meeting_capture::store::NewWord {
            channel: Channel::Me,
            text: "слово".into(),
            audio_start: 0.0,
            audio_end: 0.5,
            emitted_at: 0.6,
            joins_prev: false,
        }])
        .unwrap();

    let origin = Origin {
        auto_app: Some("Zoom".into()),
        attendees: vec![Attendee { name: "Anna".into(), email: Some("anna@example.com".into()) }],
    };
    let m = svc.start_with("Weekly sync", "ru", &origin).unwrap();
    let stored = svc.store().get(&m.id).unwrap().unwrap();
    assert_eq!(stored.auto_app.as_deref(), Some("Zoom"));
    assert_eq!(stored.attendees, origin.attendees);
    wait_fed(&fed);
    assert!(wait_until(Duration::from_secs(10), || svc.store().get(&m.id).unwrap().unwrap().word_count > 0));

    let res = tools::meeting_cancel(&svc, &json!({})).unwrap();
    assert_eq!(res["deleted_meeting_id"], m.id.as_str());
    svc.wait_finalized();
    assert!(svc.store().get(&m.id).unwrap().is_none(), "the meeting row is gone");
    assert!(svc.store().words(&m.id, 0, 1 << 30).unwrap().is_empty(), "its words are gone");
    assert_eq!(svc.active_meeting(), None);
    let exports = std::fs::read_dir(dir.path().join("export")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(exports, 0, "nothing was exported");
    assert_eq!(drive.uploaded.load(Ordering::Acquire), 0, "nothing was uploaded");

    // Words of other meetings still refuse UPDATE and DELETE.
    let conn = rusqlite::Connection::open(dir.path().join("meetings.db")).unwrap();
    assert!(conn.execute("DELETE FROM words WHERE meeting_id = ?1", [&kept.id]).is_err());
    assert!(conn.execute("UPDATE words SET text = 'x' WHERE meeting_id = ?1", [&kept.id]).is_err());
    assert_eq!(svc.store().words(&kept.id, 0, 10).unwrap().len(), 1);
}

#[test]
fn auto_meeting_export_carries_app_and_attendees() {
    use meeting_capture::{Attendee, Origin};
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("meetings.db")).unwrap();
    let origin = Origin {
        auto_app: Some("Zoom".into()),
        attendees: vec![
            Attendee { name: "Anna \"A\"".into(), email: Some("anna@example.com".into()) },
            Attendee { name: "Boris".into(), email: None },
        ],
    };
    let m = store.create_meeting_with("Weekly sync", "ru", &origin).unwrap();
    let md = meeting_capture::export::render(&m, &[]);
    assert!(md.contains("app: \"Zoom\"\n"), "{md}");
    assert!(md.contains("  - name: \"Anna \\\"A\\\"\"\n    email: \"anna@example.com\"\n"), "{md}");
    assert!(md.contains("  - name: \"Boris\"\n"), "{md}");
    // A meeting started by hand keeps the old front matter.
    let manual = store.create_meeting("Manual", "ru").unwrap();
    let md = meeting_capture::export::render(&manual, &[]);
    assert!(!md.contains("app:") && !md.contains("attendees:"), "{md}");
}

#[test]
fn s5d_ac_uc_export_sync_drive_retry() {
    let _shared = shared();
    let dir = tempfile::tempdir().unwrap();
    let (gate_tx, gate_rx) = mpsc::channel();
    let drive = Arc::new(FlakyDrive {
        online: AtomicBool::new(false),
        uploaded: AtomicUsize::new(0),
        gate: Mutex::new(Some(gate_rx)),
    });
    let sys = wav("others_ru.wav");
    let store = Arc::new(Store::open(&dir.path().join("meetings.db")).unwrap());

    // Meeting 1 stops while offline: its export stays pending.
    let backend = FakeBackend::new(vec![0.0; sys.len()], sys.clone(), 4.0);
    let fed = backend.fed.clone();
    let svc = MeetingService::new(store.clone(), Box::new(backend), dir.path().join("export"), Some(drive.clone()));
    let first = svc.start("Offline", "ru").unwrap().id;
    wait_fed(&fed);
    svc.stop().unwrap();
    assert!(wait_until(Duration::from_secs(5), || store.pending_sync().unwrap().len() == 1));
    assert_eq!(drive.uploaded.load(Ordering::Acquire), 0);

    // Meeting 2 starts online. The upload is held open by the gate, and the
    // meeting must keep capturing and storing words meanwhile.
    drive.online.store(true, Ordering::Release);
    let backend = FakeBackend::new(vec![0.0; sys.len()], sys, 3.0);
    let svc = MeetingService::new(store.clone(), Box::new(backend), dir.path().join("export"), Some(drive.clone()));
    let second = svc.start("Online", "ru").unwrap().id;
    assert!(
        wait_until(Duration::from_secs(60), || store.words(&second, 0, 10).unwrap().len() >= 5),
        "capture was blocked while the upload was in progress"
    );
    assert_eq!(drive.uploaded.load(Ordering::Acquire), 0, "upload finished before the gate opened");
    gate_tx.send(()).unwrap();
    assert!(wait_until(Duration::from_secs(10), || store.get(&first).unwrap().unwrap().synced_at.is_some()));
    assert_eq!(drive.uploaded.load(Ordering::Acquire), 1);
    svc.stop().unwrap();
}

// ── uc.summarize-meeting ───────────────────────────────────────────────────

use meeting_capture::summary::Summarizer;

/// A loopback OpenAI-compatible chat server that answers every request with
/// a fixed summary and keeps the request bodies.
struct FakeLlm {
    url: String,
    bodies: Arc<Mutex<Vec<serde_json::Value>>>,
}

const FAKE_SUMMARY: &str = "### Кратко\nТест сводки.";

impl FakeLlm {
    fn start() -> Self {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let b = bodies.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                b.lock().unwrap().push(serde_json::from_slice(&body).unwrap_or_default());
                let content = format!("<think>reasoning</think>\n{FAKE_SUMMARY}");
                let resp = json!({ "choices": [{ "message": { "role": "assistant", "content": content } }] }).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                    resp.len()
                );
            }
        });
        Self { url, bodies }
    }
}

/// Uploader that keeps the content of every file at the moment it is uploaded.
#[derive(Default)]
struct RecordingDrive {
    uploads: Mutex<Vec<String>>,
}

impl Uploader for RecordingDrive {
    fn upload(&self, path: &Path) -> Result<()> {
        meeting_capture::sync::ensure_exportable(path)?;
        self.uploads.lock().unwrap().push(std::fs::read_to_string(path)?);
        Ok(())
    }
}

fn record_others(svc: &MeetingService, fed: &AtomicBool) -> String {
    let id = svc.start("Сводка", "ru").unwrap().id;
    wait_fed(fed);
    std::thread::sleep(Duration::from_secs(1));
    svc.stop().unwrap();
    svc.wait_finalized();
    id
}

#[test]
fn s5d_ac_uc_summarize_meeting_auto_summary() {
    let _shared = shared();
    let llm = FakeLlm::start();
    let sys = wav("others_ru.wav");
    let backend = FakeBackend::new(vec![0.0; sys.len()], sys, 3.0);
    let fed = backend.fed.clone();
    let dir = tempfile::tempdir().unwrap();
    let drive = Arc::new(RecordingDrive::default());
    let svc = service(dir.path(), Box::new(backend), Some(drive.clone()))
        .with_summarizer(Summarizer::new(&llm.url, "test-model").unwrap());
    let id = record_others(&svc, &fed);

    let m = svc.store().get(&id).unwrap().unwrap();
    assert_eq!(m.summary.as_deref(), Some(FAKE_SUMMARY), "summary not stored or thinking not stripped");
    let md = std::fs::read_to_string(m.export_path.as_ref().unwrap()).unwrap();
    let (s, t, o) = (md.find("## Summary").unwrap(), md.find("## Transcript").unwrap(), md.find("**Others**").unwrap());
    assert!(s < t && t < o, "summary is not above the transcript: {md}");
    let uploads = drive.uploads.lock().unwrap();
    assert_eq!(uploads.len(), 1);
    assert!(uploads[0].contains(FAKE_SUMMARY), "export was uploaded before the summary was written");

    let bodies = llm.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["model"], "test-model");
    let prompt = bodies[0]["messages"][1]["content"].as_str().unwrap();
    assert!(prompt.contains("**Others**"), "transcript not sent to the LLM: {prompt}");
}

#[test]
fn s5d_ac_uc_summarize_meeting_llm_down() {
    let _shared = shared();
    // Port 1 on loopback: nothing listens, the connection is refused.
    let sys = wav("others_ru.wav");
    let backend = FakeBackend::new(vec![0.0; sys.len()], sys, 3.0);
    let fed = backend.fed.clone();
    let dir = tempfile::tempdir().unwrap();
    let drive = Arc::new(RecordingDrive::default());
    let svc = service(dir.path(), Box::new(backend), Some(drive.clone()))
        .with_summarizer(Summarizer::new("http://127.0.0.1:1/v1", "test-model").unwrap());
    let id = record_others(&svc, &fed);

    let m = svc.store().get(&id).unwrap().unwrap();
    assert_eq!(m.summary, None);
    assert!(m.synced_at.is_some(), "export was not uploaded");
    let uploads = drive.uploads.lock().unwrap();
    assert_eq!(uploads.len(), 1);
    assert!(!uploads[0].contains("## Summary") && uploads[0].contains("**Others**"));
}

#[test]
fn s5d_ac_uc_summarize_meeting_on_demand() {
    let _shared = shared();
    let sys = wav("others_ru.wav");
    let backend = FakeBackend::new(vec![0.0; sys.len()], sys, 3.0);
    let fed = backend.fed.clone();
    let dir = tempfile::tempdir().unwrap();
    let drive = Arc::new(RecordingDrive::default());
    let svc = service(dir.path(), Box::new(backend), Some(drive.clone()));
    let id = record_others(&svc, &fed);
    assert_eq!(svc.store().get(&id).unwrap().unwrap().summary, None);
    assert_eq!(drive.uploads.lock().unwrap().len(), 1);

    let llm = FakeLlm::start();
    let svc = MeetingService::new(svc.store().clone(), Box::new(NoPermission), dir.path().join("export"), Some(drive.clone()))
        .with_summarizer(Summarizer::new(&llm.url, "test-model").unwrap());
    let out = tools::summarize_meeting(&svc, &json!({ "meeting_id": id })).unwrap();
    svc.wait_finalized();
    let uploads = drive.uploads.lock().unwrap();
    assert_eq!(uploads.len(), 2, "the remade export was not uploaded again");
    assert!(uploads[1].contains(FAKE_SUMMARY));
    drop(uploads);
    assert_eq!(out["summary"], FAKE_SUMMARY);
    let t = tools::get_transcript(svc.store(), &json!({ "meeting_id": id })).unwrap();
    assert_eq!(t["meeting"]["summary"], FAKE_SUMMARY);
    let md = std::fs::read_to_string(t["meeting"]["export_path"].as_str().unwrap()).unwrap();
    assert!(md.contains(FAKE_SUMMARY), "local export was not updated");
}

#[test]
fn s5d_ac_uc_summarize_meeting_remote_refused() {
    let _shared = shared();
    // A listener that would see any request sent despite the refusal.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    for url in ["http://10.0.0.7:1234/v1", "https://api.example.com/v1"] {
        let e = Summarizer::new(url, "m").err().expect("non-loopback URL accepted");
        assert!(format!("{e:#}").contains(url), "error does not name the URL: {e:#}");
    }
    assert!(listener.accept().is_err(), "a request was sent");
}

// ── uc.mcp-surface ─────────────────────────────────────────────────────────

/// Writer whose bytes the test can read after the server returns.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Shared {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Send requests to an in-process MCP stdio server; answers keyed by id.
fn mcp(requests: &[serde_json::Value]) -> std::collections::HashMap<i64, serde_json::Value> {
    let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
    let out = Shared::default();
    meeting_capture::mcp_stdio::serve(std::io::Cursor::new(input), Box::new(out.clone()), || {
        anyhow::bail!("no meeting service in this test")
    })
    .unwrap();
    let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    text.lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .map(|v| (v["id"].as_i64().unwrap(), v))
        .collect()
}

fn rpc(id: i64, method: &str, params: serde_json::Value) -> serde_json::Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

#[test]
fn s5d_ac_uc_mcp_surface_panel_linked() {
    let r = mcp(&[
        rpc(1, "tools/list", json!({})),
        rpc(2, "resources/read", json!({ "uri": "ui://voxkite/meeting-panel" })),
    ]);
    let tools = r[&1]["result"]["tools"].as_array().unwrap();
    for name in ["meeting_start", "get_transcript"] {
        let t = tools.iter().find(|t| t["name"] == name).unwrap();
        assert_eq!(t["_meta"]["ui"]["resourceUri"], "ui://voxkite/meeting-panel", "{name} lacks the panel link");
    }
    let c = &r[&2]["result"]["contents"][0];
    assert_eq!(c["mimeType"], "text/html;profile=mcp-app");
    let html = c["text"].as_str().unwrap();
    assert!(html.starts_with("<!doctype html>") && html.contains("ui/initialize"), "not an MCP App document");
}

#[test]
fn s5d_ac_uc_mcp_surface_skill_served() {
    use sha2::{Digest, Sha256};
    let r = mcp(&[rpc(1, "skills/list", json!({}))]);
    let list = &r[&1]["result"];
    assert_eq!(list["resultType"], "complete");
    let skill = list["skills"].as_array().unwrap().iter().find(|s| s["frontmatter"]["name"] == "voxkite-meetings").unwrap();
    assert_eq!(skill["uri"], "skill://voxkite-meetings/SKILL.md");
    assert!(skill["frontmatter"]["description"].as_str().unwrap().len() > 20);
    let files = skill["resources"].as_array().unwrap();
    assert!(files.iter().any(|f| f["uri"] == skill["uri"]), "SKILL.md missing from its resources");
    let reads: Vec<_> = files.iter().enumerate().map(|(i, f)| rpc(i as i64 + 10, "resources/read", json!({ "uri": f["uri"] }))).collect();
    let got = mcp(&reads);
    for (i, f) in files.iter().enumerate() {
        let text = got[&(i as i64 + 10)]["result"]["contents"][0]["text"].as_str().unwrap();
        assert_eq!(f["size"].as_u64().unwrap() as usize, text.len(), "size of {}", f["uri"]);
        assert_eq!(f["digest"].as_str().unwrap(), format!("sha256:{:x}", Sha256::digest(text.as_bytes())), "digest of {}", f["uri"]);
    }
    let got = mcp(&[rpc(1, "skills/get", json!({ "uri": skill["uri"] }))]);
    assert_eq!(&got[&1]["result"]["skill"], skill);
}

#[test]
fn s5d_ac_uc_mcp_surface_unknown_skill() {
    let r = mcp(&[rpc(1, "skills/get", json!({ "uri": "skill://nope/SKILL.md" }))]);
    assert_eq!(r[&1]["error"]["code"], -32602);
    assert!(r[&1]["error"]["message"].as_str().unwrap().contains("skill://nope/SKILL.md"));
}

#[test]
fn s5d_ac_uc_mcp_surface_stdio_server() {
    use std::io::{BufRead, BufReader, Write};
    let dir = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_voxkite-meeting"))
        .arg("mcp")
        .env("VOXKITE_MEETINGS_DB", dir.path().join("meetings.db"))
        .env("VOXKITE_MEETINGS_EXPORT_DIR", dir.path().join("export"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for r in [
        rpc(1, "initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } })),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        rpc(2, "tools/list", json!({})),
        rpc(3, "tools/call", json!({ "name": "list_meetings", "arguments": {} })),
        rpc(4, "skills/list", json!({})),
    ] {
        writeln!(stdin, "{r}").unwrap();
    }
    let mut got = std::collections::HashMap::new();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    while got.len() < 4 {
        let v: serde_json::Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        got.insert(v["id"].as_i64().unwrap(), v);
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());

    let init = &got[&1]["result"];
    assert!(init["capabilities"]["tools"].is_object() && init["capabilities"]["extensions"]["io.modelcontextprotocol/skills"].is_object());
    let tools = got[&2]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 7);
    assert!(tools.iter().any(|t| t["name"] == "meeting_cancel"));
    assert!(tools.iter().any(|t| t["_meta"]["ui"]["resourceUri"] == "ui://voxkite/meeting-panel"));
    let call = &got[&3]["result"];
    assert!(call["isError"].is_null(), "list_meetings failed: {call}");
    let listed: serde_json::Value = serde_json::from_str(call["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(listed["meetings"], json!([]));
    assert_eq!(got[&4]["result"]["skills"][0]["frontmatter"]["name"], "voxkite-meetings");
}

#[test]
fn s5d_ac_uc_mcp_surface_summary_task() {
    use meeting_capture::store::NewWord;
    use std::io::{BufRead, BufReader, Write};
    let llm = FakeLlm::start();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("meetings.db");
    let id = {
        let store = Store::open(&db).unwrap();
        let id = store.create_meeting("Задача", "ru").unwrap().id;
        let word = |text: &str, t: f64| NewWord {
            channel: Channel::Others,
            text: text.into(),
            audio_start: t,
            audio_end: t + 0.3,
            emitted_at: t + 0.5,
            joins_prev: false,
        };
        store.append_words(&id, &[word("Привет", 0.0), word("всем", 0.4)]).unwrap();
        store.finish(&id, "finished").unwrap();
        id
    };
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_voxkite-meeting"))
        .arg("mcp")
        .env("VOXKITE_MEETINGS_DB", &db)
        .env("VOXKITE_MEETINGS_EXPORT_DIR", dir.path().join("export"))
        .env("VOXKITE_LLM_URL", &llm.url)
        .env("VOXKITE_LLM_MODEL", "test-model")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut call = |r: serde_json::Value| -> serde_json::Value {
        writeln!(stdin, "{r}").unwrap();
        let v: serde_json::Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(v["id"], r["id"]);
        v
    };

    let init = call(rpc(1, "initialize", json!({ "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } })));
    assert!(init["result"]["capabilities"]["tasks"]["requests"]["tools"]["call"].is_object());
    assert!(init["result"]["capabilities"]["tasks"]["list"].is_null(), "tasks/list would expose every task");
    let tools = call(rpc(2, "tools/list", json!({})));
    for t in tools["result"]["tools"].as_array().unwrap() {
        let expected = if t["name"] == "summarize_meeting" { json!("optional") } else { json!(null) };
        assert_eq!(t["execution"]["taskSupport"], expected, "{}", t["name"]);
    }
    let refused = call(rpc(3, "tools/call", json!({ "name": "list_meetings", "arguments": {}, "task": {} })));
    assert_eq!(refused["error"]["code"], -32601);

    let created = call(rpc(4, "tools/call", json!({ "name": "summarize_meeting", "arguments": { "meeting_id": id }, "task": { "ttl": 60000 } })));
    let task = &created["result"]["task"];
    assert_eq!(task["status"], "working");
    assert_eq!(task["ttl"], 60000);
    let task_id = task["taskId"].as_str().unwrap().to_string();
    let result = call(rpc(5, "tasks/result", json!({ "taskId": task_id })));
    let result = &result["result"];
    assert!(result["isError"].is_null(), "summary task failed: {result}");
    assert_eq!(result["_meta"]["io.modelcontextprotocol/related-task"]["taskId"], task_id.as_str());
    let out: serde_json::Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(out["summary"], FAKE_SUMMARY);
    let got = call(rpc(6, "tasks/get", json!({ "taskId": task_id })));
    assert_eq!(got["result"]["status"], "completed");
    let unknown = call(rpc(7, "tasks/get", json!({ "taskId": "nope" })));
    assert_eq!(unknown["error"]["code"], -32602);

    drop(stdin);
    assert!(child.wait().unwrap().success());
    assert_eq!(Store::open(&db).unwrap().get(&id).unwrap().unwrap().summary.as_deref(), Some(FAKE_SUMMARY));
}
