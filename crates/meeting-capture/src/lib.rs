//! meeting-capture: offline realtime meeting capture for VoxKite
//! (feat.voxkite.meeting-capture).
//!
//! Microphone ("me") and system output ("others") are captured on this Mac,
//! echo-cancelled, and streamed through a local ASR sidecar. Every word is
//! stored in SQLite the moment it is emitted, so agents can read a meeting
//! while it runs. Stop flushes the tail and exports Markdown; in the
//! background a local LLM adds a summary, then the export goes to Drive.

// @s5d:component comp.meeting-capture

pub mod aec;
pub mod asr;
pub mod auto;
pub mod capture;
pub mod export;
pub mod pipeline;
pub mod store;
pub mod mcp_stdio;
pub mod summary;
pub mod surface;
pub mod tasks;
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
use summary::Summarizer;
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
    summarizer: Option<Arc<Summarizer>>,
    /// Why there is no summarizer, e.g. a refused non-loopback URL.
    summarizer_error: Option<String>,
    finalizing: Mutex<Option<JoinHandle<()>>>,
    active: Mutex<Option<Active>>,
}

impl MeetingService {
    pub fn new(
        store: Arc<Store>,
        backend: Box<dyn CaptureBackend>,
        export_dir: PathBuf,
        uploader: Option<Arc<dyn Uploader>>,
    ) -> Self {
        Self { store, backend, uploader, export_dir, summarizer: None, summarizer_error: None, finalizing: Mutex::new(None), active: Mutex::new(None) }
    }

    /// Summarize finished meetings with this local LLM (B8).
    pub fn with_summarizer(mut self, s: Summarizer) -> Self {
        self.summarizer = Some(Arc::new(s));
        self
    }

    /// Wait until the summary and upload of the last stopped meeting are done.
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
        let svc = Self::new(
            store,
            Box::new(capture::MacCapture),
            default_export_dir(),
            Some(Arc::new(sync::GwsDrive::from_env())),
        );
        Ok(match Summarizer::from_env() {
            Ok(s) => svc.with_summarizer(s),
            Err(e) => {
                log::error!("meeting summaries are off: {e:#}");
                Self { summarizer_error: Some(format!("{e:#}")), ..svc }
            }
        })
    }

    /// Export (with a summary when the LLM is up) every interrupted meeting
    /// that has words and no export, then upload pending exports. Off the
    /// caller's thread; `wait_finalized` waits for it.
    pub fn recover_in_background(&self) {
        let (store, summarizer, uploader, dir) =
            (self.store.clone(), self.summarizer.clone(), self.uploader.clone(), self.export_dir.clone());
        let spawned = std::thread::Builder::new().name("meeting-recover".into()).spawn(move || {
            match store.unexported_interrupted() {
                Ok(list) => {
                    for m in list {
                        if let Err(e) = recover_one(&store, summarizer.as_deref(), &dir, &m.id) {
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
        Ok((a.meeting_id, pipeline_result))
    }

    /// B13: stop the running meeting and delete it with all its words. No
    /// export, summary or upload happens. Returns the deleted meeting's id.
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
        // B8: hold the upload until the summary is in the export. The lease is
        // taken before the export exists, so no other sync can upload it first.
        if self.summarizer.is_some() {
            self.store.lease_summary(&meeting_id, SUMMARY_LEASE_SECS)?;
        }
        let meeting = self.export(&meeting_id)?;
        let (store, summarizer, uploader, id) =
            (self.store.clone(), self.summarizer.clone(), self.uploader.clone(), meeting_id);
        let handle = std::thread::Builder::new()
            .name("meeting-finalize".into())
            .spawn(move || {
                if let Some(s) = summarizer {
                    if let Err(e) = summarize_into_export(&store, &s, &id) {
                        log::warn!("meeting {id}: no summary, exporting without it: {e:#}");
                    }
                    if let Err(e) = store.release_summary(&id) {
                        log::error!("meeting {id}: cannot release the summary lease: {e:#}");
                    }
                }
                if let Some(up) = uploader {
                    sync::sync_pending(&store, up.as_ref());
                }
            })
            .context("cannot start the meeting finalize thread")?;
        *self.finalizing.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        pipeline_result.map(|_| meeting)
    }

    /// Make (or remake) the summary of a finished meeting and put it into its
    /// export. An export already on Drive is uploaded again in the background
    /// and replaces the old copy.
    pub fn summarize(&self, id: &str) -> Result<Meeting> {
        let Some(s) = self.summarizer.as_ref() else {
            bail!("{}", self.summarizer_error.as_deref().unwrap_or("no local LLM is configured for summaries"));
        };
        let m = self.store.get(id)?.with_context(|| format!("unknown meeting {id}"))?;
        if m.status == "running" {
            bail!("meeting {id} is still running; stop it first");
        }
        summarize_into_export(&self.store, s, id)?;
        if m.export_path.is_some() {
            if let Some(up) = &self.uploader {
                let (store, up) = (self.store.clone(), up.clone());
                let h = std::thread::spawn(move || {
                    sync::sync_pending(&store, up.as_ref());
                });
                *self.finalizing.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
            }
        }
        self.store.get(id)?.context("meeting vanished during summary")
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

/// How long an export waits for its summary before it is uploaded anyway.
const SUMMARY_LEASE_SECS: i64 = 900;

fn summarize_into_export(store: &Store, s: &Summarizer, id: &str) -> Result<()> {
    let m = store.get(id)?.with_context(|| format!("unknown meeting {id}"))?;
    let words = store.words(id, 0, usize::MAX >> 1)?;
    let text = s.summarize(&m, &words)?;
    store.set_summary(id, &text, s.model())?;
    if let Some(path) = &m.export_path {
        let m = store.get(id)?.context("meeting vanished during summary")?;
        export::rewrite(std::path::Path::new(path), &m, &words)?;
        store.export_changed(id)?;
    }
    Ok(())
}

fn recover_one(store: &Store, summarizer: Option<&Summarizer>, dir: &std::path::Path, id: &str) -> Result<()> {
    if summarizer.is_some() {
        store.lease_summary(id, SUMMARY_LEASE_SECS)?;
    }
    let m = store.get(id)?.with_context(|| format!("unknown meeting {id}"))?;
    let words = store.words(id, 0, usize::MAX >> 1)?;
    let path = export::write(dir, &m, &words)?;
    store.set_export_path(id, &path)?;
    if let Some(s) = summarizer {
        if m.summary.is_none() {
            if let Err(e) = summarize_into_export(store, s, id) {
                log::warn!("meeting {id}: no summary, exporting without it: {e:#}");
            }
        } else {
            // A summary made earlier (summarize_meeting) goes into the new export.
            let m = store.get(id)?.context("meeting vanished")?;
            export::rewrite(&path, &m, &words)?;
        }
        store.release_summary(id)?;
    }
    Ok(())
}
