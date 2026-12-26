//! Automatic meeting capture (B10-B12, decision.meeting-auto-detect).
//!
//! Once per second the watcher asks CoreAudio which processes run audio
//! input. A known call app holding the microphone starts a meeting, titled
//! from the calendar event that overlaps now; a browser counts only while
//! such an event exists. A browser without an event is not recorded by
//! itself: the watcher opens an offer (`OfferSlot`), and the host asks the
//! user; an accepted offer starts the meeting (B15). The meeting stops when
//! that app has released the microphone for `STOP_AFTER`. VoxKite's own
//! process never counts (inv.auto-needs-call-app).
//!
//! The decision logic (`Watcher::tick`) is free of OS calls: microphone
//! users, the calendar and the recorder come in through traits, so tests
//! drive it with fakes. The macOS sources are in `mac`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::store::{Attendee, Origin};
use crate::MeetingService;

/// How often the watcher polls (B10: a meeting starts within 5 s).
pub const POLL: Duration = Duration::from_secs(1);
/// How long the triggering app must release the microphone before the
/// meeting stops (B12). Covers mute toggles that briefly close the device.
pub const STOP_AFTER: Duration = Duration::from_secs(20);
/// How long a running meeting may go without a new word before it stops,
/// however it was started (B16).
pub const QUIET_STOP: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppKind {
    /// A dedicated call app: its microphone use is a call.
    Call,
    /// A browser: a call only while a calendar event overlaps now.
    Browser,
}

/// Bundle id (or prefix of helper bundle ids) -> display name, kind.
/// Helpers carry the app id plus a suffix ("com.brave.Browser.helper").
const APPS: &[(&str, &str, AppKind)] = &[
    ("us.zoom.xos", "Zoom", AppKind::Call),
    ("com.microsoft.teams2", "Teams", AppKind::Call),
    ("com.microsoft.teams", "Teams", AppKind::Call),
    ("Cisco-Systems.Spark", "Webex", AppKind::Call),
    ("com.webex.meetingmanager", "Webex", AppKind::Call),
    ("com.tinyspeck.slackmacgap", "Slack", AppKind::Call),
    ("com.tdesktop.Telegram", "Telegram", AppKind::Call),
    ("ru.keepcoder.Telegram", "Telegram", AppKind::Call),
    ("com.hnc.Discord", "Discord", AppKind::Call),
    ("net.whatsapp.WhatsApp", "WhatsApp", AppKind::Call),
    ("desktop.WhatsApp", "WhatsApp", AppKind::Call),
    ("com.apple.FaceTime", "FaceTime", AppKind::Call),
    // FaceTime and iPhone calls run their audio in this daemon.
    ("com.apple.avconferenced", "FaceTime", AppKind::Call),
    ("com.google.Chrome", "Chrome", AppKind::Browser),
    ("com.brave.Browser", "Brave", AppKind::Browser),
    ("com.apple.Safari", "Safari", AppKind::Browser),
    // Safari's capture runs in WebKit's GPU process.
    ("com.apple.WebKit", "Safari", AppKind::Browser),
    ("org.mozilla.firefox", "Firefox", AppKind::Browser),
    ("company.thebrowser.Browser", "Arc", AppKind::Browser),
    ("company.thebrowser.dia", "Dia", AppKind::Browser),
    ("com.microsoft.edgemac", "Edge", AppKind::Browser),
];

/// The call app a bundle id belongs to, if it is a known one.
pub fn classify(bundle_id: &str) -> Option<(&'static str, AppKind)> {
    APPS.iter().find_map(|(id, name, kind)| {
        let hit = bundle_id == *id || bundle_id.strip_prefix(id).is_some_and(|rest| rest.starts_with('.'));
        hit.then_some((*name, *kind))
    })
}

/// A process that runs audio input right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicUser {
    pub pid: i32,
    /// Empty for processes without a bundle (command-line tools).
    pub bundle_id: String,
}

pub trait MicMonitor {
    fn users(&self) -> Result<Vec<MicUser>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarEvent {
    pub title: String,
    pub attendees: Vec<Attendee>,
}

pub trait Calendar {
    /// The event that overlaps now, if any. Err means no calendar access.
    fn current(&self) -> Result<Option<CalendarEvent>>;
}

/// What the watcher needs from the meeting service.
pub trait Recorder {
    /// The meeting this process records.
    fn active(&self) -> Option<String>;
    /// Whether any live process records a meeting.
    fn busy(&self) -> bool;
    fn start(&self, title: &str, origin: &Origin) -> Result<String>;
    fn stop(&self) -> Result<()>;
    /// Sequence number of the last stored word of a meeting, 0 before the
    /// first one. None when it is not known: then there is no quiet stop.
    fn last_word(&self, _id: &str) -> Option<i64> {
        None
    }
}

/// What one tick did; for logs and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Started { id: String, title: String, app: &'static str },
    /// A browser holds the microphone with no calendar event: the user is
    /// asked whether to record (B15).
    Offered { app: &'static str },
    Stopped { id: String, app: &'static str },
    /// The meeting ended outside the watcher (stopped or cancelled by hand).
    Released { id: String },
    /// No word was stored for QUIET_STOP (B16).
    StoppedQuiet { id: String },
}

/// The running meeting's last word, and when the watcher first saw it.
struct Quiet {
    id: String,
    word: i64,
    since: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Idle,
    Recording { id: String, app: &'static str, last_seen: Instant },
    /// Do not start for this app until it releases the microphone: the
    /// meeting was stopped or cancelled by hand, or one ran when it began.
    Suppressed { app: &'static str },
    /// An offer is open for this app; it closes when the app releases the
    /// microphone.
    Offered { app: &'static str },
}

/// An open offer to record a call (B15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// Different for every offer of this process.
    pub id: u64,
    pub app: &'static str,
}

#[derive(Default)]
struct Slot {
    open: Option<Offer>,
    accepted: bool,
    last_id: u64,
}

/// The watcher's open offer, shared with the host that shows it to the user
/// and reports the answer. At most one offer is open.
#[derive(Default)]
pub struct OfferSlot(Mutex<Slot>);

impl OfferSlot {
    fn slot(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The open offer, if any.
    pub fn current(&self) -> Option<Offer> {
        self.slot().open.clone()
    }

    /// The user wants offer `id` recorded; the watcher starts the meeting on
    /// its next poll. False when that offer is no longer the open one: an
    /// answer to an old offer never starts a later one.
    pub fn accept(&self, id: u64) -> bool {
        let mut s = self.slot();
        let open = s.open.as_ref().is_some_and(|o| o.id == id);
        if open {
            s.accepted = true;
        }
        open
    }

    fn open(&self, app: &'static str) {
        let mut s = self.slot();
        s.last_id += 1;
        s.open = Some(Offer { id: s.last_id, app });
        s.accepted = false;
    }

    fn close(&self) {
        let mut s = self.slot();
        s.open = None;
        s.accepted = false;
    }

    fn accepted(&self) -> bool {
        self.slot().accepted
    }
}

// @s5d:decision decision.meeting-auto-detect
pub struct Watcher<M: MicMonitor, C: Calendar> {
    mic: M,
    calendar: C,
    own_pid: i32,
    state: State,
    calendar_warned: bool,
    offers: Arc<OfferSlot>,
    quiet: Option<Quiet>,
}

impl<M: MicMonitor, C: Calendar> Watcher<M, C> {
    pub fn new(mic: M, calendar: C, own_pid: i32) -> Self {
        Self::with_offers(mic, calendar, own_pid, Arc::default())
    }

    /// `new`, with an offer slot the host already holds.
    pub fn with_offers(mic: M, calendar: C, own_pid: i32, offers: Arc<OfferSlot>) -> Self {
        Self { mic, calendar, own_pid, state: State::Idle, calendar_warned: false, offers, quiet: None }
    }

    pub fn offers(&self) -> Arc<OfferSlot> {
        self.offers.clone()
    }

    /// Start a meeting for `app` and move to Recording, or to Suppressed
    /// when the start fails.
    fn begin(&mut self, rec: &dyn Recorder, now: Instant, clock: &str, app: &'static str, event: Option<CalendarEvent>) -> Option<Action> {
        let (title, attendees) = match event {
            Some(e) if !e.title.trim().is_empty() => (e.title, e.attendees),
            Some(e) => (format!("{app} call {clock}"), e.attendees),
            None => (format!("{app} call {clock}"), Vec::new()),
        };
        let origin = Origin { auto_app: Some(app.to_string()), attendees };
        match rec.start(&title, &origin) {
            Ok(id) => {
                self.state = State::Recording { id: id.clone(), app, last_seen: now };
                Some(Action::Started { id, title, app })
            }
            Err(e) => {
                log::error!("cannot start an auto meeting for {app}: {e:#}");
                self.state = State::Suppressed { app };
                None
            }
        }
    }

    /// Known call apps holding the microphone, in the order CoreAudio lists
    /// them, without this process.
    fn present(&self) -> Result<Vec<(&'static str, AppKind)>> {
        let mut out: Vec<(&'static str, AppKind)> = Vec::new();
        for u in self.mic.users()? {
            if u.pid == self.own_pid {
                continue;
            }
            if let Some(app) = classify(&u.bundle_id) {
                if !out.iter().any(|(n, _)| *n == app.0) {
                    out.push(app);
                }
            }
        }
        Ok(out)
    }

    fn event(&mut self) -> Option<CalendarEvent> {
        match self.calendar.current() {
            Ok(e) => e,
            Err(e) => {
                if !self.calendar_warned {
                    log::warn!("auto meetings use fallback titles: {e:#}");
                    self.calendar_warned = true;
                }
                None
            }
        }
    }

    /// The running meeting, once it has gone QUIET_STOP without a new word.
    fn gone_quiet(&mut self, rec: &dyn Recorder, now: Instant) -> Option<String> {
        let last = rec.active().and_then(|id| rec.last_word(&id).map(|word| (id, word)));
        let Some((id, word)) = last else {
            self.quiet = None;
            return None;
        };
        match &self.quiet {
            Some(q) if q.id == id && q.word == word => {
                (now.duration_since(q.since) >= QUIET_STOP).then_some(id)
            }
            Some(q) if q.id == id => {
                self.quiet = Some(Quiet { id, word, since: now });
                None
            }
            // `active` waits while a meeting loads its models, so `now` can be
            // minutes old here: the silence counts from the next poll.
            _ => {
                self.quiet = Some(Quiet { id, word: -1, since: now });
                None
            }
        }
    }

    /// One poll. `clock` is the local time of day for fallback titles.
    pub fn tick(&mut self, rec: &dyn Recorder, now: Instant, clock: &str) -> Option<Action> {
        // Before the microphone is read: a failure there must not keep a
        // forgotten meeting running.
        if let Some(id) = self.gone_quiet(rec, now) {
            if let Err(e) = rec.stop() {
                log::error!("cannot stop the quiet meeting {id}: {e:#}");
            }
            self.quiet = None;
            self.offers.close();
            // A call that still holds the microphone must not start again.
            let holder = match &self.state {
                State::Recording { app, .. } | State::Suppressed { app } | State::Offered { app } => Some(*app),
                State::Idle => self.present().ok().and_then(|p| p.first().map(|(app, _)| *app)),
            };
            self.state = holder.map_or(State::Idle, |app| State::Suppressed { app });
            return Some(Action::StoppedQuiet { id });
        }
        let present = match self.present() {
            Ok(p) => p,
            Err(e) => {
                log::warn!("cannot list processes using the microphone: {e:#}");
                return None;
            }
        };
        let has = |app: &str| present.iter().any(|(n, _)| *n == app);
        match self.state.clone() {
            State::Recording { id, app, last_seen } => {
                if rec.active().as_deref() != Some(id.as_str()) {
                    self.state = if has(app) { State::Suppressed { app } } else { State::Idle };
                    return Some(Action::Released { id });
                }
                if has(app) {
                    self.state = State::Recording { id, app, last_seen: now };
                    return None;
                }
                if now.duration_since(last_seen) < STOP_AFTER {
                    return None;
                }
                if let Err(e) = rec.stop() {
                    log::error!("cannot stop the auto meeting {id}: {e:#}");
                }
                self.state = State::Idle;
                Some(Action::Stopped { id, app })
            }
            State::Suppressed { app } => {
                if !has(app) {
                    self.state = State::Idle;
                }
                None
            }
            State::Offered { app } => {
                if !has(app) {
                    self.offers.close();
                    self.state = State::Idle;
                    return None;
                }
                if rec.busy() {
                    // Someone started a meeting by hand meanwhile.
                    self.offers.close();
                    self.state = State::Suppressed { app };
                    return None;
                }
                if present.iter().any(|(_, k)| *k == AppKind::Call) {
                    // A call app took the microphone: the next poll starts it.
                    self.offers.close();
                    self.state = State::Idle;
                    return None;
                }
                // An event that begins during the call starts it without the
                // user's answer, as for a browser with an event from the start.
                let event = self.event();
                if event.is_none() && !self.offers.accepted() {
                    return None;
                }
                self.offers.close();
                self.begin(rec, now, clock, app, event)
            }
            State::Idle => {
                let (app, kind) = present
                    .iter()
                    .find(|(_, k)| *k == AppKind::Call)
                    .or_else(|| present.first())
                    .copied()?;
                if rec.busy() {
                    self.state = State::Suppressed { app };
                    return None;
                }
                let event = self.event();
                if kind == AppKind::Browser && event.is_none() {
                    self.offers.open(app);
                    self.state = State::Offered { app };
                    return Some(Action::Offered { app });
                }
                self.begin(rec, now, clock, app, event)
            }
        }
    }
}

/// The language auto meetings are transcribed in: VOXKITE_AUTO_LANGUAGE
/// (ru, en or auto), default ru.
pub fn auto_language() -> String {
    std::env::var("VOXKITE_AUTO_LANGUAGE")
        .ok()
        .filter(|l| crate::LANGUAGES.contains(&l.as_str()))
        .unwrap_or_else(|| "ru".into())
}

impl Recorder for MeetingService {
    fn active(&self) -> Option<String> {
        self.active_meeting()
    }

    fn busy(&self) -> bool {
        self.active_meeting().is_some() || self.store().has_running().unwrap_or(true)
    }

    fn start(&self, title: &str, origin: &Origin) -> Result<String> {
        Ok(self.start_with(title, &auto_language(), origin)?.id)
    }

    fn stop(&self) -> Result<()> {
        MeetingService::stop(self).map(|_| ())
    }

    fn last_word(&self, id: &str) -> Option<i64> {
        self.store()
            .last_seq(id)
            .inspect_err(|e| log::warn!("cannot read the last word of meeting {id}: {e:#}"))
            .ok()
    }
}

/// Run the watcher on its own thread for the life of the process (B14).
/// Returns the slot where the watcher opens its offers (B15).
#[cfg(target_os = "macos")]
pub fn spawn(svc: Arc<MeetingService>) -> Result<Arc<OfferSlot>> {
    use anyhow::Context;
    let offers: Arc<OfferSlot> = Arc::default();
    let slot = offers.clone();
    std::thread::Builder::new()
        .name("meeting-auto".into())
        .spawn(move || {
            // EventKit objects are not Send, so they are made on this thread.
            let mut w = Watcher::with_offers(mac::CoreAudioMic, mac::EventKitCalendar::new(), std::process::id() as i32, slot);
            log::info!("auto meeting watcher running");
            loop {
                let clock = chrono::Local::now().format("%H:%M").to_string();
                if let Some(a) = w.tick(svc.as_ref(), Instant::now(), &clock) {
                    log::info!("auto meeting: {a:?}");
                }
                std::thread::sleep(POLL);
            }
        })
        .context("cannot start the auto meeting watcher")?;
    Ok(offers)
}

#[cfg(target_os = "macos")]
pub mod mac {
    use std::sync::mpsc;
    use std::time::Duration;

    use anyhow::{bail, Result};
    use block2::RcBlock;
    use cidre::core_audio as ca;
    use objc2::rc::Retained;
    use objc2::runtime::Bool;
    use objc2_event_kit::{EKAuthorizationStatus, EKEntityType, EKEventStore};
    use objc2_foundation::{NSDate, NSError};

    use super::{CalendarEvent, MicMonitor, MicUser};
    use crate::store::Attendee;

    /// CoreAudio process objects (macOS 14+): which processes run input.
    // @s5d:decision decision.meeting-auto-detect
    pub struct CoreAudioMic;

    impl MicMonitor for CoreAudioMic {
        fn users(&self) -> Result<Vec<MicUser>> {
            let procs = ca::System::processes().map_err(|e| anyhow::anyhow!("CoreAudio process list: {e:?}"))?;
            Ok(procs
                .into_iter()
                .filter(|p| p.is_running_input().unwrap_or(false))
                .filter_map(|p| {
                    let pid = p.pid().ok()?;
                    let bundle_id = p.bundle_id().map(|s| s.to_string()).unwrap_or_default();
                    Some(MicUser { pid, bundle_id })
                })
                .collect())
        }
    }

    /// Every calendar account added to Calendar.app, through EventKit.
    pub struct EventKitCalendar {
        store: Retained<EKEventStore>,
        asked: std::cell::Cell<bool>,
    }

    impl EventKitCalendar {
        pub fn new() -> Self {
            Self { store: unsafe { EKEventStore::new() }, asked: std::cell::Cell::new(false) }
        }

        /// Ask for access once per process; later calls only read the status.
        fn ensure_access(&self) -> Result<()> {
            let status = unsafe { EKEventStore::authorizationStatusForEntityType(EKEntityType::Event) };
            if status == EKAuthorizationStatus::FullAccess {
                return Ok(());
            }
            if status == EKAuthorizationStatus::NotDetermined && !self.asked.replace(true) {
                let (tx, rx) = mpsc::channel();
                let block = RcBlock::new(move |granted: Bool, _err: *mut NSError| {
                    let _ = tx.send(granted.as_bool());
                });
                unsafe { self.store.requestFullAccessToEventsWithCompletion(&*block as *const _ as *mut _) };
                if rx.recv_timeout(Duration::from_secs(60)).unwrap_or(false) {
                    return Ok(());
                }
            }
            bail!("Calendar access is not granted (System Settings > Privacy & Security > Calendars)")
        }
    }

    impl Default for EventKitCalendar {
        fn default() -> Self {
            Self::new()
        }
    }

    impl super::Calendar for EventKitCalendar {
        fn current(&self) -> Result<Option<CalendarEvent>> {
            self.ensure_access()?;
            // Events that began up to 12 h ago or begin within 10 min.
            let start = NSDate::dateWithTimeIntervalSinceNow(-12.0 * 3600.0);
            let soon = NSDate::dateWithTimeIntervalSinceNow(10.0 * 60.0);
            let now = NSDate::now();
            let events = unsafe {
                let pred = self.store.predicateForEventsWithStartDate_endDate_calendars(&start, &soon, None);
                self.store.eventsMatchingPredicate(&pred)
            };
            let mut best: Option<(f64, CalendarEvent)> = None;
            for ev in events.iter() {
                unsafe {
                    if ev.isAllDay() {
                        continue;
                    }
                    let (s, e) = (ev.startDate(), ev.endDate());
                    if s.timeIntervalSinceDate(&soon) > 0.0 || e.timeIntervalSinceDate(&now) < 0.0 {
                        continue;
                    }
                    let distance = s.timeIntervalSinceDate(&now).abs();
                    if best.as_ref().is_some_and(|(d, _)| *d <= distance) {
                        continue;
                    }
                    let mut attendees = Vec::new();
                    if let Some(list) = ev.attendees() {
                        for p in list.iter() {
                            if p.isCurrentUser() {
                                continue;
                            }
                            let url = p.URL().absoluteString().map(|s| s.to_string()).unwrap_or_default();
                            let email = url.strip_prefix("mailto:").map(str::to_string);
                            let name = p.name().map(|n| n.to_string()).or_else(|| email.clone()).unwrap_or_default();
                            if !name.is_empty() {
                                attendees.push(Attendee { name, email });
                            }
                        }
                    }
                    best = Some((distance, CalendarEvent { title: ev.title().to_string(), attendees }));
                }
            }
            Ok(best.map(|(_, e)| e))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    struct FakeMic(RefCell<Vec<MicUser>>);
    impl MicMonitor for &FakeMic {
        fn users(&self) -> Result<Vec<MicUser>> {
            Ok(self.0.borrow().clone())
        }
    }

    struct FakeCal(RefCell<Result<Option<CalendarEvent>, String>>);
    impl Calendar for &FakeCal {
        fn current(&self) -> Result<Option<CalendarEvent>> {
            self.0.borrow().clone().map_err(anyhow::Error::msg)
        }
    }

    #[derive(Default)]
    struct FakeRec {
        active: RefCell<Option<String>>,
        other_process: RefCell<bool>,
        started: RefCell<Vec<(String, Origin)>>,
        stops: RefCell<usize>,
        word: RefCell<Option<i64>>,
    }
    impl Recorder for FakeRec {
        fn last_word(&self, _id: &str) -> Option<i64> {
            *self.word.borrow()
        }
        fn active(&self) -> Option<String> {
            self.active.borrow().clone()
        }
        fn busy(&self) -> bool {
            self.active.borrow().is_some() || *self.other_process.borrow()
        }
        fn start(&self, title: &str, origin: &Origin) -> Result<String> {
            let id = format!("m{}", self.started.borrow().len() + 1);
            self.started.borrow_mut().push((title.to_string(), origin.clone()));
            *self.active.borrow_mut() = Some(id.clone());
            Ok(id)
        }
        fn stop(&self) -> Result<()> {
            *self.stops.borrow_mut() += 1;
            *self.active.borrow_mut() = None;
            Ok(())
        }
    }

    const OWN: i32 = 4242;

    fn user(pid: i32, bundle: &str) -> MicUser {
        MicUser { pid, bundle_id: bundle.into() }
    }

    fn sync_event() -> CalendarEvent {
        CalendarEvent {
            title: "Weekly sync".into(),
            attendees: vec![
                Attendee { name: "Anna".into(), email: Some("anna@example.com".into()) },
                Attendee { name: "Boris".into(), email: Some("boris@example.com".into()) },
            ],
        }
    }

    struct Rig {
        mic: FakeMic,
        cal: FakeCal,
        rec: FakeRec,
    }

    impl Rig {
        fn new(event: Result<Option<CalendarEvent>, String>) -> Self {
            Self { mic: FakeMic(RefCell::new(vec![])), cal: FakeCal(RefCell::new(event)), rec: FakeRec::default() }
        }
        fn watcher(&self) -> Watcher<&FakeMic, &FakeCal> {
            Watcher::new(&self.mic, &self.cal, OWN)
        }
        fn set_mic(&self, users: Vec<MicUser>) {
            *self.mic.0.borrow_mut() = users;
        }
    }

    #[test]
    fn classify_matches_apps_and_their_helpers_only() {
        assert_eq!(classify("us.zoom.xos"), Some(("Zoom", AppKind::Call)));
        assert_eq!(classify("com.brave.Browser.helper"), Some(("Brave", AppKind::Browser)));
        assert_eq!(classify("com.tinyspeck.slackmacgap.helper"), Some(("Slack", AppKind::Call)));
        assert_eq!(classify("com.brave.BrowserX"), None);
        assert_eq!(classify(""), None);
        assert_eq!(classify("com.diana.voice"), None);
    }

    #[test]
    fn s5d_ac_uc_auto_record_call_app_starts() {
        let r = Rig::new(Ok(Some(sync_event())));
        let mut w = r.watcher();
        let t0 = Instant::now();
        assert_eq!(w.tick(&r.rec, t0, "10:00"), None, "nothing holds the microphone");
        r.set_mic(vec![user(100, "us.zoom.xos")]);
        // The first poll after the app takes the microphone starts it: POLL (1 s) <= 5 s.
        let a = w.tick(&r.rec, t0 + POLL, "10:00");
        assert_eq!(a, Some(Action::Started { id: "m1".into(), title: "Weekly sync".into(), app: "Zoom" }));
        assert!(POLL <= Duration::from_secs(5));
        let started = r.rec.started.borrow();
        assert_eq!(started[0].1.auto_app.as_deref(), Some("Zoom"));
        assert_eq!(started[0].1.attendees.len(), 2);
    }

    #[test]
    fn s5d_ac_uc_auto_record_no_event_fallback() {
        let r = Rig::new(Ok(None));
        let mut w = r.watcher();
        r.set_mic(vec![user(100, "com.tdesktop.Telegram")]);
        let a = w.tick(&r.rec, Instant::now(), "14:05");
        assert_eq!(a, Some(Action::Started { id: "m1".into(), title: "Telegram call 14:05".into(), app: "Telegram" }));
        assert!(r.rec.started.borrow()[0].1.attendees.is_empty());
    }

    #[test]
    fn s5d_ac_uc_auto_record_browser_needs_event() {
        let r = Rig::new(Ok(None));
        let mut w = r.watcher();
        r.set_mic(vec![user(100, "com.google.Chrome.helper"), user(101, ""), user(102, "com.example.recorder")]);
        assert_eq!(w.tick(&r.rec, Instant::now(), "10:00"), Some(Action::Offered { app: "Chrome" }));
        assert_eq!(w.tick(&r.rec, Instant::now(), "10:00"), None);
        assert!(r.rec.started.borrow().is_empty(), "a browser alone or an unknown app starts nothing");
        *r.cal.0.borrow_mut() = Ok(Some(sync_event()));
        let a = w.tick(&r.rec, Instant::now(), "10:00");
        assert_eq!(a, Some(Action::Started { id: "m1".into(), title: "Weekly sync".into(), app: "Chrome" }));
        assert_eq!(w.offers().current(), None, "the offer closes when the meeting starts");
    }

    #[test]
    fn s5d_ac_uc_auto_record_offer_accepted() {
        let r = Rig::new(Ok(None));
        let mut w = r.watcher();
        let offers = w.offers();
        let t0 = Instant::now();
        assert!(!offers.accept(1), "nothing is on offer yet");
        r.set_mic(vec![user(100, "com.brave.Browser.helper")]);
        assert_eq!(w.tick(&r.rec, t0, "15:12"), Some(Action::Offered { app: "Brave" }));
        let offer = offers.current().expect("an open offer");
        assert_eq!(offer.app, "Brave");
        for s in 1..=30 {
            assert_eq!(w.tick(&r.rec, t0 + POLL * s, "15:12"), None, "one offer per microphone hold, no start without an answer");
        }
        assert_eq!(offers.current(), Some(offer.clone()));
        assert!(offers.accept(offer.id));
        let a = w.tick(&r.rec, t0 + POLL * 31, "15:13");
        assert_eq!(a, Some(Action::Started { id: "m1".into(), title: "Brave call 15:13".into(), app: "Brave" }));
        assert_eq!(r.rec.started.borrow()[0].1.auto_app.as_deref(), Some("Brave"));
        assert_eq!(offers.current(), None);
        // It stops like any auto meeting.
        r.set_mic(vec![]);
        assert_eq!(w.tick(&r.rec, t0 + POLL * 32, "15:14"), None);
        let a = w.tick(&r.rec, t0 + POLL * 32 + STOP_AFTER, "15:14");
        assert_eq!(a, Some(Action::Stopped { id: "m1".into(), app: "Brave" }));
    }

    #[test]
    fn s5d_ac_uc_auto_record_offer_ignored() {
        let r = Rig::new(Ok(None));
        let mut w = r.watcher();
        let offers = w.offers();
        let t0 = Instant::now();
        r.set_mic(vec![user(100, "com.apple.Safari")]);
        assert_eq!(w.tick(&r.rec, t0, "10:00"), Some(Action::Offered { app: "Safari" }));
        let first = offers.current().unwrap();
        // The browser releases the microphone: the offer closes unanswered.
        r.set_mic(vec![]);
        assert_eq!(w.tick(&r.rec, t0 + POLL, "10:00"), None);
        assert_eq!(offers.current(), None);
        assert!(!offers.accept(first.id), "a closed offer cannot be accepted");
        assert!(r.rec.started.borrow().is_empty());
        // The next microphone hold is a new offer.
        r.set_mic(vec![user(100, "com.apple.Safari")]);
        assert_eq!(w.tick(&r.rec, t0 + POLL * 2, "10:01"), Some(Action::Offered { app: "Safari" }));
        assert_ne!(offers.current().unwrap().id, first.id);
        assert!(!offers.accept(first.id), "an answer to the first offer does not accept the second");
        assert_eq!(w.tick(&r.rec, t0 + POLL * 3, "10:01"), None, "one offer per microphone hold");
        assert!(r.rec.started.borrow().is_empty());
    }

    #[test]
    fn an_offer_gives_way_to_a_call_app_and_to_a_meeting_started_by_hand() {
        let r = Rig::new(Ok(None));
        let mut w = r.watcher();
        let offers = w.offers();
        let t0 = Instant::now();
        r.set_mic(vec![user(100, "com.brave.Browser.helper")]);
        assert_eq!(w.tick(&r.rec, t0, "10:00"), Some(Action::Offered { app: "Brave" }));
        r.set_mic(vec![user(100, "com.brave.Browser.helper"), user(200, "us.zoom.xos")]);
        assert_eq!(w.tick(&r.rec, t0 + POLL, "10:00"), None);
        assert_eq!(offers.current(), None);
        let a = w.tick(&r.rec, t0 + POLL * 2, "10:00");
        assert_eq!(a, Some(Action::Started { id: "m1".into(), title: "Zoom call 10:00".into(), app: "Zoom" }));

        let r = Rig::new(Ok(None));
        let mut w = r.watcher();
        let offers = w.offers();
        r.set_mic(vec![user(100, "com.brave.Browser.helper")]);
        assert_eq!(w.tick(&r.rec, t0, "10:00"), Some(Action::Offered { app: "Brave" }));
        *r.rec.active.borrow_mut() = Some("by-hand".into());
        assert_eq!(w.tick(&r.rec, t0 + POLL, "10:00"), None);
        assert_eq!(offers.current(), None);
        *r.rec.active.borrow_mut() = None;
        assert_eq!(w.tick(&r.rec, t0 + POLL * 2, "10:00"), None, "no new offer during the same microphone hold");
        assert_eq!(offers.current(), None);
    }

    #[test]
    fn s5d_ac_uc_auto_record_own_input_ignored() {
        let r = Rig::new(Ok(Some(sync_event())));
        let mut w = r.watcher();
        // VoxKite records a meeting started by hand; only its own pid holds input.
        *r.rec.active.borrow_mut() = Some("manual".into());
        r.set_mic(vec![user(OWN, "com.apple.WebKit.GPU"), user(OWN, "us.zoom.xos")]);
        assert_eq!(w.tick(&r.rec, Instant::now(), "10:00"), None);
        assert!(r.rec.started.borrow().is_empty());
        assert_eq!(*r.rec.stops.borrow(), 0);
        assert_eq!(r.rec.active.borrow().as_deref(), Some("manual"));
        // Even with nothing else running, VoxKite's own input never starts one.
        *r.rec.active.borrow_mut() = None;
        assert_eq!(w.tick(&r.rec, Instant::now(), "10:00"), None);
        assert!(r.rec.started.borrow().is_empty());
    }

    #[test]
    fn s5d_ac_uc_auto_record_release_stops() {
        let r = Rig::new(Ok(None));
        let mut w = r.watcher();
        let t0 = Instant::now();
        r.set_mic(vec![user(100, "us.zoom.xos")]);
        w.tick(&r.rec, t0, "10:00");
        // A gap shorter than 20 s (mute) does not stop it.
        r.set_mic(vec![user(OWN, "")]);
        assert_eq!(w.tick(&r.rec, t0 + Duration::from_secs(10), "10:00"), None);
        r.set_mic(vec![user(100, "us.zoom.xos")]);
        assert_eq!(w.tick(&r.rec, t0 + Duration::from_secs(15), "10:00"), None);
        r.set_mic(vec![user(OWN, "")]);
        assert_eq!(w.tick(&r.rec, t0 + Duration::from_secs(34), "10:00"), None, "19 s after last seen");
        let a = w.tick(&r.rec, t0 + Duration::from_secs(35), "10:00");
        assert_eq!(a, Some(Action::Stopped { id: "m1".into(), app: "Zoom" }));
        assert_eq!(*r.rec.stops.borrow(), 1);
    }

    #[test]
    fn s5d_ac_uc_auto_record_manual_not_stopped() {
        let r = Rig::new(Ok(None));
        let mut w = r.watcher();
        let t0 = Instant::now();
        *r.rec.active.borrow_mut() = Some("manual".into());
        r.set_mic(vec![user(100, "us.zoom.xos")]);
        assert_eq!(w.tick(&r.rec, t0, "10:00"), None);
        r.set_mic(vec![]);
        for s in [21, 40, 90] {
            assert_eq!(w.tick(&r.rec, t0 + Duration::from_secs(s), "10:00"), None);
        }
        assert_eq!(*r.rec.stops.borrow(), 0);
        assert_eq!(r.rec.active.borrow().as_deref(), Some("manual"));
    }

    #[test]
    fn s5d_ac_uc_auto_record_quiet_stops() {
        // Started by hand, no call app: the meeting that ran for three days.
        let r = Rig::new(Ok(None));
        let mut w = r.watcher();
        let t0 = Instant::now();
        *r.rec.active.borrow_mut() = Some("manual".into());
        *r.rec.word.borrow_mut() = Some(7);
        // The first poll waited ten minutes for the models: not silence.
        assert_eq!(w.tick(&r.rec, t0 - Duration::from_secs(600), "09:50"), None);
        assert_eq!(w.tick(&r.rec, t0, "10:00"), None);
        assert_eq!(w.tick(&r.rec, t0 + QUIET_STOP - POLL, "10:14"), None);
        let a = w.tick(&r.rec, t0 + QUIET_STOP, "10:15");
        assert_eq!(a, Some(Action::StoppedQuiet { id: "manual".into() }));
        assert_eq!(w.tick(&r.rec, t0 + QUIET_STOP + POLL, "10:15"), None);
        assert_eq!(*r.rec.stops.borrow(), 1);

        // Started by the watcher, no word at all, and Zoom keeps the microphone.
        let r = Rig::new(Ok(None));
        let mut w = r.watcher();
        *r.rec.word.borrow_mut() = Some(0);
        r.set_mic(vec![user(100, "us.zoom.xos")]);
        assert!(matches!(w.tick(&r.rec, t0, "10:00"), Some(Action::Started { .. })));
        assert_eq!(w.tick(&r.rec, t0 + POLL, "10:00"), None);
        assert_eq!(w.tick(&r.rec, t0 + POLL * 2, "10:00"), None);
        let a = w.tick(&r.rec, t0 + POLL * 2 + QUIET_STOP, "10:15");
        assert_eq!(a, Some(Action::StoppedQuiet { id: "m1".into() }));
        for s in 3..60 {
            assert_eq!(w.tick(&r.rec, t0 + QUIET_STOP + POLL * s, "10:16"), None, "no restart during the same call");
        }
        assert_eq!(*r.rec.stops.borrow(), 1);
        assert_eq!(r.rec.started.borrow().len(), 1);
        // The next call records again.
        r.set_mic(vec![]);
        w.tick(&r.rec, t0 + QUIET_STOP + POLL * 60, "10:17");
        r.set_mic(vec![user(100, "us.zoom.xos")]);
        let a = w.tick(&r.rec, t0 + QUIET_STOP + POLL * 61, "10:17");
        assert!(matches!(a, Some(Action::Started { .. })));
    }

    #[test]
    fn a_call_that_begins_with_the_quiet_stop_does_not_start_a_meeting() {
        let r = Rig::new(Ok(None));
        let mut w = r.watcher();
        let t0 = Instant::now();
        *r.rec.active.borrow_mut() = Some("manual".into());
        *r.rec.word.borrow_mut() = Some(0);
        w.tick(&r.rec, t0, "10:00");
        w.tick(&r.rec, t0 + POLL, "10:00");
        r.set_mic(vec![user(100, "us.zoom.xos")]);
        let a = w.tick(&r.rec, t0 + POLL + QUIET_STOP, "10:15");
        assert_eq!(a, Some(Action::StoppedQuiet { id: "manual".into() }));
        assert_eq!(w.tick(&r.rec, t0 + POLL * 2 + QUIET_STOP, "10:15"), None);
        assert!(r.rec.started.borrow().is_empty());
    }

    #[test]
    fn s5d_ac_uc_auto_record_speech_keeps_running() {
        let r = Rig::new(Ok(None));
        let mut w = r.watcher();
        let t0 = Instant::now();
        let min = |m: u64| Duration::from_secs(m * 60);
        *r.rec.active.borrow_mut() = Some("manual".into());
        *r.rec.word.borrow_mut() = Some(1);
        assert_eq!(w.tick(&r.rec, t0, "10:00"), None);
        *r.rec.word.borrow_mut() = Some(2);
        assert_eq!(w.tick(&r.rec, t0 + min(14), "10:14"), None);
        assert_eq!(w.tick(&r.rec, t0 + min(28), "10:28"), None, "14 minutes after the last word");
        // Unknown is not silence: the count starts again afterwards.
        *r.rec.word.borrow_mut() = None;
        assert_eq!(w.tick(&r.rec, t0 + min(40), "10:40"), None);
        *r.rec.word.borrow_mut() = Some(2);
        assert_eq!(w.tick(&r.rec, t0 + min(41), "10:41"), None);
        assert_eq!(w.tick(&r.rec, t0 + min(55), "10:55"), None);
        // Another meeting does not inherit the silence of the previous one.
        *r.rec.active.borrow_mut() = Some("next".into());
        assert_eq!(w.tick(&r.rec, t0 + min(60), "11:00"), None);
        assert_eq!(*r.rec.stops.borrow(), 0);
    }

    #[test]
    fn a_meeting_stopped_by_hand_is_not_restarted_during_the_same_call() {
        let r = Rig::new(Ok(None));
        let mut w = r.watcher();
        let t0 = Instant::now();
        r.set_mic(vec![user(100, "us.zoom.xos")]);
        w.tick(&r.rec, t0, "10:00");
        *r.rec.active.borrow_mut() = None; // stopped or cancelled by hand
        assert_eq!(w.tick(&r.rec, t0 + POLL, "10:00"), Some(Action::Released { id: "m1".into() }));
        assert_eq!(w.tick(&r.rec, t0 + POLL * 2, "10:00"), None);
        assert_eq!(r.rec.started.borrow().len(), 1, "no restart while Zoom still holds the microphone");
        r.set_mic(vec![]);
        w.tick(&r.rec, t0 + POLL * 3, "10:00");
        r.set_mic(vec![user(100, "us.zoom.xos")]);
        assert!(matches!(w.tick(&r.rec, t0 + POLL * 4, "10:00"), Some(Action::Started { .. })), "the next call records");
    }

    #[test]
    fn nothing_starts_while_another_process_records() {
        let r = Rig::new(Ok(None));
        let mut w = r.watcher();
        *r.rec.other_process.borrow_mut() = true;
        r.set_mic(vec![user(100, "us.zoom.xos")]);
        assert_eq!(w.tick(&r.rec, Instant::now(), "10:00"), None);
        assert!(r.rec.started.borrow().is_empty());
    }

    #[test]
    fn s5d_ac_uc_auto_record_no_calendar_access() {
        let r = Rig::new(Err("Calendar access is not granted".into()));
        let mut w = r.watcher();
        r.set_mic(vec![user(100, "us.zoom.xos")]);
        let a = w.tick(&r.rec, Instant::now(), "09:30");
        assert_eq!(a, Some(Action::Started { id: "m1".into(), title: "Zoom call 09:30".into(), app: "Zoom" }));
        assert!(w.calendar_warned, "the missing access is logged once");
    }
}
