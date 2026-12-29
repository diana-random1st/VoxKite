//! Live text that is not stored: the current draft of each channel of the
//! running meeting (B17), and one dictated utterance (B19).

use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Result;
use serde::Serialize;

use crate::asr::{AsrEvent, AsrStream, DraftWord};
use crate::store::{Channel, NewWord};

/// The live state of the running meeting, for hosts that show it.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Live {
    /// The running meeting; None while it is still starting.
    pub meeting: Option<String>,
    pub me: Vec<DraftWord>,
    pub others: Vec<DraftWord>,
    /// Why recognition stopped, while the meeting is still open.
    pub error: Option<String>,
}

/// Holds `Live` in memory only (inv.draft-not-stored).
#[derive(Debug, Default)]
pub struct LiveState(Mutex<Live>);

impl LiveState {
    pub fn get(&self) -> Live {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn with(&self, channel: Channel, f: impl FnOnce(&mut Vec<DraftWord>)) {
        let mut l = self.0.lock().unwrap_or_else(|e| e.into_inner());
        f(match channel {
            Channel::Me => &mut l.me,
            Channel::Others => &mut l.others,
        });
    }

    pub fn set_draft(&self, channel: Channel, words: Vec<DraftWord>) {
        self.with(channel, |d| *d = words);
    }

    /// A stored word leaves the draft at once, so a reader never sees it twice
    /// while the next draft is on its way.
    pub fn stored(&self, w: &NewWord) {
        self.with(w.channel, |d| d.retain(|x| x.start >= w.audio_end - 0.01));
    }

    /// The first error stays: later ones only follow from it.
    pub fn fail(&self, message: String) {
        let mut l = self.0.lock().unwrap_or_else(|e| e.into_inner());
        l.error.get_or_insert(message);
    }

    /// The meeting now runs; its drafts so far stay.
    pub fn begin(&self, meeting: String) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).meeting = Some(meeting);
    }

    pub fn reset(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Live::default();
    }
}

fn append(text: &mut String, word: &str, join: bool) {
    if !join && !text.is_empty() {
        text.push(' ');
    }
    text.push_str(word);
}

/// One utterance outside a meeting. Nothing of it is stored.
pub struct Dictation {
    stream: AsrStream,
    text: Arc<Mutex<String>>,
}

impl Dictation {
    /// `on_text` gets the whole current text every time it changes.
    pub fn start(language: &str, terms: &[String], on_text: impl Fn(&str) + Send + 'static) -> Result<Self> {
        let text = Arc::new(Mutex::new(String::new()));
        let done = text.clone();
        let stream = AsrStream::start(language, terms, Channel::Me, Arc::new(OnceLock::new()), move |e| {
            let mut done = done.lock().unwrap_or_else(|e| e.into_inner());
            match e {
                AsrEvent::Word(w) => append(&mut done, &w.text, w.joins_prev),
                AsrEvent::Draft(words) => {
                    let mut now = done.clone();
                    for w in &words {
                        append(&mut now, &w.text, w.join);
                    }
                    on_text(&now);
                }
                AsrEvent::Failed(e) => log::error!("live dictation stopped: {e}"),
            }
        })?;
        Ok(Self { stream, text })
    }

    /// Feed 16 kHz mono samples.
    pub fn push(&mut self, samples: &[f32]) -> Result<()> {
        self.stream.push(samples)
    }

    /// End of the utterance: the final text.
    pub fn finish(self) -> Result<String> {
        self.stream.finish()?;
        let text = self.text.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str, start: f64, end: f64) -> DraftWord {
        DraftWord { text: text.into(), start, end, join: false }
    }

    fn word(text: &str, start: f64, end: f64) -> NewWord {
        NewWord { channel: Channel::Me, text: text.into(), audio_start: start, audio_end: end, emitted_at: end, joins_prev: false }
    }

    #[test]
    fn a_draft_replaces_the_previous_one_of_its_channel() {
        let s = LiveState::default();
        s.set_draft(Channel::Me, vec![d("the", 0.0, 0.2), d("faults", 0.2, 0.6)]);
        s.set_draft(Channel::Others, vec![d("да", 0.0, 0.2)]);
        s.set_draft(Channel::Me, vec![d("defaults", 0.0, 0.6)]);
        assert_eq!(s.get().me, vec![d("defaults", 0.0, 0.6)]);
        assert_eq!(s.get().others, vec![d("да", 0.0, 0.2)]);
    }

    #[test]
    fn a_stored_word_leaves_the_draft() {
        let s = LiveState::default();
        s.set_draft(Channel::Me, vec![d("one", 0.0, 0.4), d("two", 0.4, 0.8)]);
        s.stored(&word("one", 0.0, 0.4));
        assert_eq!(s.get().me, vec![d("two", 0.4, 0.8)]);
    }

    #[test]
    fn the_first_error_stays_until_reset() {
        let s = LiveState::default();
        s.fail("first".into());
        s.fail("second".into());
        assert_eq!(s.get().error.as_deref(), Some("first"));
        s.reset();
        assert_eq!(s.get(), Live::default());
    }
}
