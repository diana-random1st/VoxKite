// SPDX-License-Identifier: GPL-3.0-or-later
//! `--language auto`: hold the audio until there is enough speech to tell ru
//! from en, then keep that language for the whole stream.

use tinyasr::lid;

const SR: usize = 16_000;
/// Speech needed before the language is chosen.
const ENOUGH: usize = 3 * SR;
/// How much new audio arrives between two looks.
const STEP: usize = SR;
/// Audio kept in front when the buffer holds no speech.
const KEEP: usize = SR / 2;
const LANGUAGES: [&str; 2] = ["ru", "en"];

pub struct Found {
    pub language: &'static str,
    /// The held audio, to recognise first.
    pub audio: Vec<f32>,
    /// Seconds of silence dropped before `audio`.
    pub offset: f64,
}

pub struct Picker {
    model: lid::Model,
    audio: Vec<f32>,
    dropped: usize,
    looked: usize,
}

impl Picker {
    pub fn new(model: lid::Model) -> Self {
        Self { model, audio: Vec::new(), dropped: 0, looked: 0 }
    }

    pub fn push(&mut self, pcm: &[f32]) -> Option<Found> {
        self.audio.extend_from_slice(pcm);
        if self.audio.len() < self.looked + STEP {
            return None;
        }
        self.looked = self.audio.len();
        let speech: usize = self.model.speech_ranges(&self.audio)?.iter().map(|(s, e)| e - s).sum();
        if speech >= ENOUGH {
            return self.choose();
        }
        if speech == 0 && self.audio.len() > KEEP {
            let n = self.audio.len() - KEEP;
            self.audio.drain(..n);
            self.dropped += n;
            self.looked = self.audio.len();
        }
        None
    }

    /// The stream ended: choose from what there is. None without speech.
    pub fn finish(mut self) -> Option<Found> {
        self.choose()
    }

    fn choose(&mut self) -> Option<Found> {
        let (code, p) = self.model.detect(&self.audio, &LANGUAGES)?;
        eprintln!("language {code} (p {p:.2})");
        let language = LANGUAGES.into_iter().find(|l| *l == code)?;
        Some(Found { language, audio: std::mem::take(&mut self.audio), offset: self.dropped as f64 / SR as f64 })
    }
}
