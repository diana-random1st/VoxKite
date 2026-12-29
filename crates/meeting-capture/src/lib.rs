//! meeting-capture: offline realtime meeting capture for VoxKite
//! (feat.voxkite.meeting-capture).
//!
//! Microphone ("me") and system output ("others") are captured on this Mac,
//! echo-cancelled, and streamed through a local ASR sidecar. Every word is
//! stored in SQLite the moment it is emitted, so agents can read a meeting
//! while it runs. Stop flushes the tail and exports Markdown; in the
//! background the export goes to Drive.

// @s5d:component comp.meeting-capture

pub mod aec;
pub mod asr;
pub mod auto;
pub mod capture;
pub mod export;
pub mod live;
pub mod pipeline;
pub mod store;
pub mod mcp_stdio;
pub mod surface;
pub mod sync;
pub mod tools;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::{bail, Context, Result};

use capture::CaptureBackend;
pub use store::{Attendee, Channel, Meeting, Origin, Store, Word};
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
    finalizing: Mutex<Option<JoinHandle<()>>>,
    active: Mutex<Option<Active>>,
    live: Arc<live::LiveState>,
    dictionary: Mutex<Vec<String>>,
}

impl MeetingService {
    pub fn new(
        store: Arc<Store>,
        backend: Box<dyn CaptureBackend>,
        export_dir: PathBuf,
        uploader: Option<Arc<dyn Uploader>>,
    ) -> Self {
        Self {
            store,
            backend,
            uploader,
            export_dir,
            finalizing: Mutex::new(None),
            active: Mutex::new(None),
            live: Arc::default(),
            dictionary: Mutex::default(),
        }
    }

    /// B17: the current drafts of the running meeting; empty without one.
    pub fn live(&self) -> live::Live {
        self.live.get()
    }

    /// B18: names and terms the recogniser prefers, for meetings that start
    /// after this call.
    pub fn set_dictionary(&self, terms: Vec<String>) {
        *self.dictionary.lock().unwrap_or_else(|e| e.into_inner()) = terms;
    }

    /// Wait until the upload of the last stopped meeting is done.
    pub fn wait_finalized(&self) {
        let h = self.finalizing.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = h {
            let _ = h.join();
        }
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

    /// Export every interrupted meeting that has words and no export, then
    /// upload pending exports. Off the caller's thread; `wait_finalized`
    /// waits for it.
    pub fn recover_in_background(&self) {
        let (store, uploader, dir) = (self.store.clone(), self.uploader.clone(), self.export_dir.clone());
        let spawned = std::thread::Builder::new().name("meeting-recover".into()).spawn(move || {
            match store.unexported_interrupted() {
                Ok(list) => {
                    for m in list {
                        if let Err(e) = recover_one(&store, &dir, &m.id) {
                            log::error!("meeting {}: cannot export the interrupted meeting: {e:#}", m.id);
                        }
                    }
                }
                Err(e) => log::warn!("cannot look for interrupted meetings: {e:#}"),
            }
            if let Some(up) = uploader {
                sync::sync_pending(&store, up.as_ref());
            }
        });
        match spawned {
            Ok(h) => *self.finalizing.lock().unwrap_or_else(|e| e.into_inner()) = Some(h),
            Err(e) => log::error!("cannot start the recovery thread: {e}"),
        }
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
        self.start_with(title, language, &Origin::default())
    }

    /// `start`, recording who started it: the watcher's call app and the
    /// calendar attendees (B10, B11).
    pub fn start_with(&self, title: &str, language: &str, origin: &Origin) -> Result<Meeting> {
        if !LANGUAGES.contains(&language) {
            bail!("unsupported language {language:?}: use one of {}", LANGUAGES.join(", "));
        }
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(a) = active.as_ref() {
            bail!("meeting {} is already running; stop it first", a.meeting_id);
        }
        // B7: retry uploads that failed earlier, off the capture path, after
        // exporting meetings whose process died before stop.
        self.recover_in_background();

        let meeting = self.store.create_meeting_with(title, language, origin)?;
        let id = meeting.id.clone();
        let started = (|| -> Result<_> {
            // ASR first, devices second: audio captured while the models load
            // would reach ASR as a backlog and delay the first real words.
            let clock: Arc<OnceLock<Instant>> = Arc::new(OnceLock::new());
            self.live.reset();
            let terms = self.dictionary.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let mk = |channel| {
                let store = self.store.clone();
                let live = self.live.clone();
                let id = id.clone();
                asr::AsrStream::start(language, &terms, channel, clock.clone(), move |e| match e {
                    asr::AsrEvent::Word(w) => {
                        live.stored(&w);
                        if let Err(e) = store.append_words(&id, &[w]) {
                            log::error!("cannot store word for meeting {id}: {e:#}");
                            live.fail(format!("cannot store the transcript: {e:#}"));
                        }
                    }
                    asr::AsrEvent::Draft(words) => live.set_draft(channel, words),
                    asr::AsrEvent::Failed(e) => live.fail(e),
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
                self.live.reset();
                if let Err(d) = self.store.discard_empty(&id) {
                    log::error!("cannot discard failed meeting {id}: {d:#}");
                }
                return Err(e);
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let live = self.live.clone();
        let thread = std::thread::Builder::new()
            .name("meeting-pipeline".into())
            .spawn(move || {
                let r = pipeline::run(opened, me, others, s);
                if let Err(e) = &r {
                    live.fail(format!("{e:#}"));
                }
                r
            })
            .context("cannot start the meeting pipeline thread")?;
        self.live.begin(id.clone());
        *active = Some(Active { meeting_id: id, stop, thread });
        Ok(meeting)
    }

    /// Take the running meeting and stop its capture; the last words are
    /// stored when this returns.
    fn halt(&self) -> Result<(String, Result<()>)> {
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
        self.live.reset();
        Ok((a.meeting_id, pipeline_result))
    }

    /// B13: stop the running meeting and delete it with all its words. No
    /// export or upload happens. Returns the deleted meeting's id.
    pub fn cancel(&self) -> Result<String> {
        let (id, _) = self.halt()?;
        self.store.delete_cancelled(&id)?;
        Ok(id)
    }

    /// Stop the running meeting: flush the last words, mark it finished,
    /// export Markdown and start the Drive upload in the background.
    pub fn stop(&self) -> Result<Meeting> {
        let (meeting_id, pipeline_result) = self.halt()?;
        self.store.finish(&meeting_id, "finished")?;
        let meeting = self.export(&meeting_id)?;
        if let Some(up) = self.uploader.clone() {
            let store = self.store.clone();
            let handle = std::thread::Builder::new()
                .name("meeting-finalize".into())
                .spawn(move || {
                    sync::sync_pending(&store, up.as_ref());
                })
                .context("cannot start the meeting finalize thread")?;
            *self.finalizing.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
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

fn recover_one(store: &Store, dir: &std::path::Path, id: &str) -> Result<()> {
    let m = store.get(id)?.with_context(|| format!("unknown meeting {id}"))?;
    let words = store.words(id, 0, usize::MAX >> 1)?;
    let path = export::write(dir, &m, &words)?;
    store.set_export_path(id, &path)?;
    Ok(())
}
