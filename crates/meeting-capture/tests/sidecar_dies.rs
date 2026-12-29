//! Its own test program: it points VOXKITE_MEETING_ASR at a fake sidecar, and
//! the environment is shared by all tests of a program, so they take turns.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use meeting_capture::capture::{CaptureBackend, CaptureGuard, Opened, SourceStream};
use meeting_capture::live::Dictation;
use meeting_capture::store::Store;
use meeting_capture::tools::live_tail_with_draft;
use meeting_capture::MeetingService;

/// Silence until the guard is dropped.
struct Silence;

impl CaptureBackend for Silence {
    fn open(&self) -> anyhow::Result<Opened> {
        let ((mtx, mrx), (stx, srx)) = (mpsc::channel(), mpsc::channel());
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let t = std::thread::spawn(move || {
            while stop_rx.recv_timeout(Duration::from_millis(20)) == Err(mpsc::RecvTimeoutError::Timeout) {
                let _ = mtx.send(vec![0.0; 320]);
                let _ = stx.send(vec![0.0; 320]);
            }
        });
        Ok(Opened {
            mic: SourceStream { sample_rate: 16_000, rx: mrx },
            system: SourceStream { sample_rate: 16_000, rx: srx },
            guard: CaptureGuard::new(stop_tx, t),
        })
    }
}

/// Use a shell script as the sidecar for as long as the guard lives.
fn sidecar(dir: &Path, script: &str) -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let fake = dir.join("meeting-asr");
    std::fs::write(&fake, format!("#!/bin/sh\n{script}")).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("VOXKITE_MEETING_ASR", &fake);
    turn
}

fn service(dir: &Path, backend: impl CaptureBackend + 'static) -> MeetingService {
    let store = Arc::new(Store::open(&dir.join("meetings.db")).unwrap());
    MeetingService::new(store, Box::new(backend), dir.join("export"), None)
}

struct NoDevices;

impl CaptureBackend for NoDevices {
    fn open(&self) -> anyhow::Result<Opened> {
        anyhow::bail!("no devices")
    }
}

const READY_THEN_READ: &str = "echo '{\"type\":\"ready\"}'\ncat > /dev/null\necho '{\"type\":\"done\"}'\n";

/// The sidecars it ends itself did not fail.
#[test]
fn a_failed_start_leaves_no_recognition_error() {
    let dir = tempfile::tempdir().unwrap();
    let _turn = sidecar(dir.path(), READY_THEN_READ);
    let svc = service(dir.path(), NoDevices);
    assert!(svc.start("Denied", "ru").is_err());
    assert_eq!(svc.live(), Default::default());
}

#[test]
fn a_dropped_dictation_leaves_no_process() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let _turn = sidecar(dir.path(), &format!("echo $$ > '{}'\n{READY_THEN_READ}", pid_file.display()));
    drop(Dictation::start("ru", &[], |_| {}).unwrap());
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    // A zombie is still listed.
    let ps = std::process::Command::new("ps").args(["-p", pid.trim()]).output().unwrap();
    assert!(!ps.status.success(), "{}", String::from_utf8_lossy(&ps.stdout));
}

/// The dictionary is a hint: a bad term cannot keep a meeting from starting.
#[test]
fn bad_terms_are_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let args = dir.path().join("args");
    let _turn = sidecar(dir.path(), &format!("printf '%s\\n' \"$@\" > '{}'\n{READY_THEN_READ}", args.display()));
    let mut terms: Vec<String> = vec!["a\0b".into(), " ".into(), "x".repeat(2_000_000), " VoxKite ".into()];
    terms.extend((0..100).map(|i| format!("t{i}")));
    Dictation::start("ru", &terms, |_| {}).unwrap().finish().unwrap();
    let args = std::fs::read_to_string(args).unwrap();
    let got: Vec<&str> = args.lines().filter(|l| *l != "--term").collect();
    assert_eq!(got[..4], ["--language", "ru", "VoxKite", "t0"]);
    assert_eq!(got.len(), 2 + 64);
}

/// Reading an old meeting does not wait for the models of a new one.
#[test]
fn live_tail_answers_while_a_meeting_starts() {
    let dir = tempfile::tempdir().unwrap();
    let _turn = sidecar(dir.path(), &format!("sleep 2\n{READY_THEN_READ}"));
    let svc = service(dir.path(), Silence);
    let old = svc.store().create_meeting("Old", "ru").unwrap().id;
    svc.store().finish(&old, "finished").unwrap();
    std::thread::scope(|s| {
        s.spawn(|| svc.start("New", "ru").unwrap());
        std::thread::sleep(Duration::from_millis(500));
        let t0 = Instant::now();
        let r = live_tail_with_draft(&svc, &serde_json::json!({ "meeting_id": old })).unwrap();
        assert!(t0.elapsed() < Duration::from_secs(1), "waited {:?}", t0.elapsed());
        assert_eq!(r["status"], "finished");
        assert!(r["draft"].is_null());
    });
    svc.stop().unwrap();
}

#[test]
fn s5d_ac_uc_record_meeting_sidecar_dies() {
    let dir = tempfile::tempdir().unwrap();
    let _turn = sidecar(
        dir.path(),
        "echo '{\"type\":\"ready\"}'\necho '{\"type\":\"word\",\"text\":\"привет\",\"start\":0,\"end\":0.5}'\nsleep 1\nexit 1\n",
    );

    let svc = service(dir.path(), Silence);
    let id = svc.start("Dies", "ru").unwrap().id;
    let t0 = Instant::now();
    while svc.live().error.is_none() {
        // The fake exits after 1 s; the report has 5 s from then.
        assert!(t0.elapsed() < Duration::from_secs(6), "the dead sidecar was not reported");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(svc.store().words(&id, 0, 10).unwrap()[0].text, "привет");
    assert!(svc.stop().is_err(), "stop hides the failure");
    let m = svc.store().get(&id).unwrap().unwrap();
    assert_eq!(m.status, "finished");
    assert!(m.export_path.is_some(), "the stored words were not exported");
}

/// inv.no-gpl-link: TinyASR is GPL and stays in the sidecar's own workspace.
#[test]
fn the_workspace_does_not_depend_on_tinyasr() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    assert!(!std::fs::read_to_string(root.join("Cargo.lock")).unwrap().contains("name = \"tinyasr\""));
    assert!(std::fs::read_to_string(root.join("sidecars/meeting-asr/Cargo.toml")).unwrap().contains("\n[workspace]\n"));
}
