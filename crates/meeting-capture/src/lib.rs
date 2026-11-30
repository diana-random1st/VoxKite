//! meeting-capture: offline realtime meeting capture for VoxKite
//! (feat.voxkite.meeting-capture).
//!
//! Microphone ("me") and system output ("others") are captured on this Mac,
//! echo-cancelled, and streamed through a local ASR sidecar. Every word is
//! stored in SQLite the moment it is emitted, so agents can read a meeting
//! while it runs. Stop flushes the tail, exports Markdown and queues a Drive
//! upload that never blocks capture.

// @s5d:component comp.meeting-capture

pub mod aec;
pub mod asr;
pub mod capture;
pub mod export;
pub mod pipeline;
pub mod store;
pub mod sync;
pub mod tools;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::{bail, Context, Result};

use capture::CaptureBackend;
pub use store::{Channel, Meeting, Store, Word};
use sync::Uploader;

pub const LANGUAGES: &[&str] = &["ru", "en", "auto"];

/// `~/Library/Application Support/VoxKite`.
pub fn data_dir() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("VoxKite")
}

pub fn default_db_path() -> PathBuf {
    std::env::var("VOXKITE_MEETINGS_DB").map(PathBuf::from).unwrap_or_else(|_| data_dir().join("meetings.db"))
}

pub fn default_export_dir() -> PathBuf {
    std::env::var("VOXKITE_MEETINGS_EXPORT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| dirs::document_dir().unwrap_or_else(data_dir).join("VoxKite Meetings"))
}

struct Active {
    meeting_id: String,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<Result<()>>,
}

pub struct MeetingService {
    store: Arc<Store>,
    backend: Box<dyn CaptureBackend>,
    uploader: Option<Arc<dyn Uploader>>,
    export_dir: PathBuf,
    active: Mutex<Option<Active>>,
}

impl MeetingService {
    pub fn new(
        store: Arc<Store>,
        backend: Box<dyn CaptureBackend>,
        export_dir: PathBuf,
        uploader: Option<Arc<dyn Uploader>>,
    ) -> Self {
        Self { store, backend, uploader, export_dir, active: Mutex::new(None) }
    }

    /// This Mac's devices, the default store and export directory, and Drive
    /// sync through gws. Meetings left running by a dead process are closed.
    #[cfg(target_os = "macos")]
    pub fn open_default() -> Result<Self> {
        let store = Arc::new(Store::open(&default_db_path())?);
        let stale = store.close_stale()?;
        if stale > 0 {
            log::warn!("closed {stale} meeting(s) left running by a previous process");
        }
        Ok(Self::new(
            store,
            Box::new(capture::MacCapture),
            default_export_dir(),
            Some(Arc::new(sync::GwsDrive::from_env())),
        ))
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn active_meeting(&self) -> Option<String> {
        self.active.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|a| a.meeting_id.clone())
    }

    /// Start capture and transcription. Returns once both ASR streams are
    /// ready; on any failure no meeting row is left behind.
    pub fn start(&self, title: &str, language: &str) -> Result<Meeting> {
        if !LANGUAGES.contains(&language) {
            bail!("unsupported language {language:?}: use one of {}", LANGUAGES.join(", "));
        }
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(a) = active.as_ref() {
            bail!("meeting {} is already running; stop it first", a.meeting_id);
        }
        // B7: retry uploads that failed earlier, off the capture path.
        if let Some(up) = &self.uploader {
            sync::sync_in_background(self.store.clone(), up.clone());
        }

        let meeting = self.store.create_meeting(title, language)?;
        let id = meeting.id.clone();
        let started = (|| -> Result<_> {
            // ASR first, devices second: audio captured while the models load
            // would reach ASR as a backlog and delay the first real words.
            let clock: Arc<OnceLock<Instant>> = Arc::new(OnceLock::new());
            let mk = |channel| {
                let store = self.store.clone();
                let id = id.clone();
                asr::AsrStream::start(language, channel, clock.clone(), move |w| {
                    if let Err(e) = store.append_words(&id, &[w]) {
                        log::error!("cannot store word for meeting {id}: {e:#}");
                    }
                })
            };
            let me = mk(Channel::Me)?;
            let others = mk(Channel::Others)?;
            let opened = self.backend.open()?;
            let _ = clock.set(Instant::now());
            Ok((opened, me, others))
        })();
        let (opened, me, others) = match started {
            Ok(v) => v,
            Err(e) => {
                if let Err(d) = self.store.discard_empty(&id) {
                    log::error!("cannot discard failed meeting {id}: {d:#}");
                }
                return Err(e);
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name("meeting-pipeline".into())
            .spawn(move || pipeline::run(opened, me, others, s))
            .context("cannot start the meeting pipeline thread")?;
        *active = Some(Active { meeting_id: id, stop, thread });
        Ok(meeting)
    }

    /// Stop the running meeting: flush the last words, mark it finished,
    /// export Markdown and start the Drive upload in the background.
    pub fn stop(&self) -> Result<Meeting> {
        let a = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .context("no meeting is running")?;
        a.stop.store(true, Ordering::Release);
        let pipeline_result = a.thread.join().unwrap_or_else(|_| Err(anyhow::anyhow!("meeting pipeline panicked")));
        if let Err(e) = &pipeline_result {
            log::error!("meeting {} pipeline ended with an error: {e:#}", a.meeting_id);
        }
        self.store.finish(&a.meeting_id, "finished")?;
        let meeting = self.export(&a.meeting_id)?;
        if let Some(up) = &self.uploader {
            sync::sync_in_background(self.store.clone(), up.clone());
        }
        pipeline_result.map(|_| meeting)
    }

    /// Write the Markdown export of a finished meeting and record its path.
    pub fn export(&self, id: &str) -> Result<Meeting> {
        let m = self.store.get(id)?.with_context(|| format!("unknown meeting {id}"))?;
        let words = self.store.words(id, 0, usize::MAX >> 1)?;
        let path = export::write(&self.export_dir, &m, &words)?;
        self.store.set_export_path(id, &path)?;
        self.store.get(id)?.context("meeting vanished during export")
    }
}
