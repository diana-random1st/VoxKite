// @s5d:component comp.headset-dictation
//! Tells a dictation whether somebody speaks. Loudness alone cannot: a knock
//! is loud and a fan never stops.

use anyhow::Result;

use crate::voice::vad::VAD_FRAME_SIZE;

/// Less speech in a row than this is a knock or the start sound.
const RUN: usize = 3;

/// Is there speech in one frame of `VAD_FRAME_SIZE` samples?
pub type Detector = Box<dyn FnMut(&[f32]) -> Result<bool> + Send>;

/// Pieces of any size in, a verdict for each.
pub struct SpeechMeter {
    detector: Detector,
    rest: Vec<f32>,
    run: usize,
}

impl SpeechMeter {
    pub fn new(detector: Detector) -> Self {
        Self { detector, rest: Vec::new(), run: 0 }
    }

    pub fn hear(&mut self, samples: &[f32]) -> Result<bool> {
        self.rest.extend_from_slice(samples);
        let whole = self.rest.len() / VAD_FRAME_SIZE * VAD_FRAME_SIZE;
        // A piece that completes no frame continues what was going on.
        let mut speech = whole == 0 && self.run >= RUN;
        for frame in self.rest[..whole].chunks_exact(VAD_FRAME_SIZE) {
            self.run = if (self.detector)(frame)? { self.run + 1 } else { 0 };
            speech |= self.run >= RUN;
        }
        self.rest.drain(..whole);
        Ok(speech)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter() -> SpeechMeter {
        SpeechMeter::new(Box::new(|frame| Ok(frame[0] > 0.1)))
    }

    #[test]
    fn a_knock_is_not_speech() {
        let mut m = meter();
        assert!(!m.hear(&[0.5; VAD_FRAME_SIZE * 2]).unwrap());
        assert!(!m.hear(&[0.0; VAD_FRAME_SIZE * 4]).unwrap());
    }

    #[test]
    fn speech_is_found_across_pieces_of_any_size() {
        let mut m = meter();
        let heard: Vec<bool> = (0..10).map(|_| m.hear(&[0.5; 400]).unwrap()).collect();
        assert_eq!(heard[..3], [false; 3], "three whole frames are needed");
        assert!(heard[3..].iter().all(|h| *h), "{heard:?}");
    }
}
