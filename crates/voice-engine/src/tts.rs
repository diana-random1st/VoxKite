//! Qwen3-TTS engine with an explicit reference or standalone defaults.
//!
//! Synthesis is ICL voice cloning: a reference recording is mandatory. The
//! default reference is the user's own voice, recorded at first run into
//! ~/Library/Application Support/DianaVoice/ref.wav (+ ref.txt with its
//! transcript). Env overrides for tests/benches: DIANA_VOICE_REF_AUDIO /
//! DIANA_VOICE_REF_TEXT.

use anyhow::{anyhow, Result};
use log::info;
use std::io::Cursor;
use std::path::{Path, PathBuf};

/// Select model files and control whether synthesis may fetch missing files.
pub enum QwenModelSource<'a> {
    LocalDirectory(&'a Path),
    HubCacheOnly,
    HubWithDownload,
}

/// A complete Qwen model could not be found in the local Hugging Face cache.
#[derive(Debug)]
pub struct QwenCacheMiss;

impl std::fmt::Display for QwenCacheMiss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Qwen3-TTS files are missing from the local cache")
    }
}

impl std::error::Error for QwenCacheMiss {}

/// Loaded Qwen3-TTS model + voice-clone prompt (lazy-initialized on first use).
pub struct QwenTtsEngine {
    model: qwen3_tts::Qwen3TTS,
    voice_prompt: qwen3_tts::VoiceClonePrompt,
}

impl QwenTtsEngine {
    /// Load model from a complete single-directory model (all tokenizers inside).
    pub fn load_with_dir(model_dir: &str) -> Result<Self> {
        let model = Self::load_local_model(model_dir)?;
        let (audio, transcript) = Self::standalone_reference()?;
        Self::with_model(model, &audio, &transcript)
    }

    /// Load a model with a caller-provided voice reference and transcript.
    ///
    /// Supply a complete local model directory or use the Hugging Face cache
    /// and download any missing model files.
    pub fn load_with_reference(
        model_dir: Option<&Path>,
        reference_audio: &Path,
        reference_text: &str,
    ) -> Result<Self> {
        let source = model_dir
            .map(QwenModelSource::LocalDirectory)
            .unwrap_or(QwenModelSource::HubWithDownload);
        Self::load_with_source(source, reference_audio, reference_text)
    }

    /// Load a model and voice clone with explicit reference and network policy.
    pub fn load_with_source(
        source: QwenModelSource<'_>,
        reference_audio: &Path,
        reference_text: &str,
    ) -> Result<Self> {
        let reference_text = reference_text.trim();
        anyhow::ensure!(
            !reference_text.is_empty(),
            "voice reference transcript is empty"
        );
        let audio = Self::load_reference_audio(reference_audio)?;
        let model = match source {
            QwenModelSource::LocalDirectory(dir) => {
                anyhow::ensure!(
                    dir.is_dir(),
                    "model directory is missing: {}",
                    dir.display()
                );
                let dir = dir
                    .to_str()
                    .ok_or_else(|| anyhow!("model directory is not UTF-8: {}", dir.display()))?;
                Self::load_local_model(dir)?
            }
            QwenModelSource::HubCacheOnly => Self::load_hub_model(false)?,
            QwenModelSource::HubWithDownload => Self::load_hub_model(true)?,
        };
        Self::with_model(model, &audio, reference_text)
    }

    fn load_local_model(model_dir: &str) -> Result<qwen3_tts::Qwen3TTS> {
        info!("Qwen TTS: loading model from {}", model_dir);

        let device = qwen3_tts::auto_device().unwrap_or(candle_core::Device::Cpu);
        qwen3_tts::Qwen3TTS::from_pretrained(model_dir, device)
            .map_err(|e| anyhow!("Failed to load Qwen3-TTS model: {e}"))
    }

    fn standalone_reference() -> Result<(qwen3_tts::AudioBuffer, String)> {
        let ref_audio_path = std::env::var("DIANA_VOICE_REF_AUDIO")
            .ok()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                dirs::data_dir()
                    .unwrap_or_default()
                    .join("DianaVoice/ref.wav")
            });

        // The transcript must match the recording — a wrong one degrades the
        // clone. No hardcoded fallback: env, or ref.txt next to the audio.
        let ref_text = match std::env::var("DIANA_VOICE_REF_TEXT") {
            Ok(text) => text,
            Err(_) => std::fs::read_to_string(ref_audio_path.with_extension("txt"))
                .map(|t| t.trim().to_string())
                .map_err(|_| {
                    anyhow!(
                        "no reference transcript: set DIANA_VOICE_REF_TEXT or create {}",
                        ref_audio_path.with_extension("txt").display()
                    )
                })?,
        };

        Ok((Self::load_reference_audio(&ref_audio_path)?, ref_text))
    }

    fn load_reference_audio(path: &Path) -> Result<qwen3_tts::AudioBuffer> {
        info!("Qwen TTS: loading reference audio from {}", path.display());
        qwen3_tts::AudioBuffer::load(path)
            .map_err(|e| anyhow!("Failed to load reference audio {}: {e}", path.display()))
    }

    fn with_model(
        model: qwen3_tts::Qwen3TTS,
        ref_audio: &qwen3_tts::AudioBuffer,
        ref_text: &str,
    ) -> Result<Self> {
        anyhow::ensure!(
            model.supports_voice_cloning(),
            "Loaded model does not support voice cloning (expected Base variant)"
        );
        let voice_prompt = model
            .create_voice_clone_prompt(ref_audio, Some(ref_text))
            .map_err(|e| anyhow!("Failed to create voice clone prompt: {e}"))?;

        info!("Qwen TTS: model ready with ICL voice cloning");
        Ok(Self {
            model,
            voice_prompt,
        })
    }

    /// Load model from env/defaults. Downloads if absent.
    ///
    /// Goes through `ModelPaths::download()` + `from_paths()`, NOT a snapshot
    /// dir: the talker-only HF snapshot has no tokenizer.json / speech
    /// tokenizer (different repos), and `from_pretrained()` on it is exactly
    /// what broke voice in the donor. Download is idempotent — cached files
    /// are not re-fetched.
    pub fn load() -> Result<Self> {
        let model = Self::load_hub_model(true)?;
        let (audio, transcript) = Self::standalone_reference()?;
        Self::with_model(model, &audio, &transcript)
    }

    fn load_hub_model(allow_download: bool) -> Result<qwen3_tts::Qwen3TTS> {
        let device = qwen3_tts::auto_device().unwrap_or(candle_core::Device::Cpu);
        info!("Qwen TTS: resolving model via HF hub (talker + speech + text tokenizer)");
        let paths = match qwen3_tts::ModelPaths::cached(None) {
            Some(paths) => paths,
            None if allow_download => qwen3_tts::ModelPaths::download(None)
                .map_err(|e| anyhow!("Qwen3-TTS download failed: {e}"))?,
            None => return Err(QwenCacheMiss.into()),
        };
        qwen3_tts::Qwen3TTS::from_paths(&paths, device)
            .map_err(|e| anyhow!("Failed to load Qwen3-TTS from downloaded paths: {e}"))
    }

    /// Resolve (and if absent, download) all three Qwen3-TTS repos without
    /// loading the model — the onboarding "download models" step, so first
    /// `voice_speak` pays only the load, not a multi-GB fetch. Idempotent:
    /// cached files are not re-fetched.
    pub fn ensure_model_downloaded() -> Result<()> {
        qwen3_tts::ModelPaths::download(None)
            .map(|_| ())
            .map_err(|e| anyhow!("Qwen3-TTS download failed: {e}"))
    }

    /// Synthesize text, returning an AudioBuffer (24kHz mono f32).
    pub fn synthesize(&self, text: &str) -> Result<qwen3_tts::AudioBuffer> {
        use qwen3_tts::models::talker::Language;

        // Detect language: Cyrillic → Russian, otherwise English
        let lang = if text.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)) {
            Language::Russian
        } else {
            Language::English
        };

        let options = qwen3_tts::SynthesisOptions {
            seed: Some(42),
            ..Default::default()
        };

        self.model
            .synthesize_voice_clone(text, &self.voice_prompt, lang, Some(options))
            .map_err(|e| anyhow!("Qwen3-TTS synthesis failed: {e}"))
    }

    /// Open a streaming synthesis session yielding ~800 ms audio chunks.
    ///
    /// The whole-utterance call returns nothing until the last frame is ready.
    /// Streaming brings audio to the speaker while the tail of the utterance is
    /// still generating — see voice-runtime's TtsManager for the playback side
    /// (prebuffer + underrun guard) that consumes this iterator.
    pub fn synthesize_streaming(&self, text: &str) -> Result<qwen3_tts::StreamingSession<'_>> {
        use qwen3_tts::models::talker::Language;

        let lang = if text.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)) {
            Language::Russian
        } else {
            Language::English
        };

        let options = qwen3_tts::SynthesisOptions {
            seed: Some(42),
            ..Default::default()
        };

        self.model
            .synthesize_voice_clone_streaming(text, &self.voice_prompt, lang, options)
            .map_err(|e| anyhow!("Qwen3-TTS synthesis failed: {e}"))
    }

    /// Synthesize text and encode the result as in-memory 16-bit PCM mono WAV bytes.
    ///
    /// Convenience wrapper for callers that need raw WAV data (e.g. Swift via FFI).
    pub fn synthesize_wav(&self, text: &str) -> Result<Vec<u8>> {
        let audio = self.synthesize(text)?;
        wav_bytes(&audio.samples, audio.sample_rate)
    }
}

/// Encode mono f32 samples to an in-memory 16-bit PCM WAV.
pub fn wav_bytes(samples: &[f32], sample_rate: u32) -> Result<Vec<u8>> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = Cursor::new(Vec::<u8>::new());
    {
        let mut writer = hound::WavWriter::new(&mut cursor, spec)?;
        for &s in samples {
            writer.write_sample((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)?;
        }
        writer.finalize()?;
    }
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_reference_is_checked_before_model_loading() {
        let fixture = tempfile::tempdir().unwrap();
        let reference = fixture.path().join("missing.wav");

        let empty_transcript = QwenTtsEngine::load_with_reference(None, &reference, " ")
            .err()
            .expect("an empty explicit transcript must fail");
        assert_eq!(
            empty_transcript.to_string(),
            "voice reference transcript is empty"
        );

        let missing_reference = QwenTtsEngine::load_with_reference(None, &reference, "hello")
            .err()
            .expect("a missing explicit reference must fail");
        assert!(missing_reference
            .to_string()
            .contains(&reference.display().to_string()));
    }
}
