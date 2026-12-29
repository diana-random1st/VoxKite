//! Its own test program: it points VOXKITE_MEETING_ASR at a fake sidecar, and
//! the environment is shared by all tests of a program.

use std::os::unix::fs::PermissionsExt;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use meeting_capture::capture::{CaptureBackend, CaptureGuard, Opened, SourceStream};
use meeting_capture::store::Store;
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

#[test]
fn s5d_ac_uc_record_meeting_sidecar_dies() {
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("meeting-asr");
    std::fs::write(
        &fake,
        "#!/bin/sh\necho '{\"type\":\"ready\"}'\necho '{\"type\":\"word\",\"text\":\"привет\",\"start\":0,\"end\":0.5}'\nsleep 1\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("VOXKITE_MEETING_ASR", &fake);

    let store = Arc::new(Store::open(&dir.path().join("meetings.db")).unwrap());
    let svc = MeetingService::new(store, Box::new(Silence), dir.path().join("export"), None);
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
