//! Local STT: one engine, one model.
//!
//! Whisper Large v3 Turbo Q8_0 (GGUF) on ggml/Metal via `transcribe-cpp`.
//!
//! This replaced six paths — Parakeet and Moonshine on ONNX Runtime/CPU plus
//! four Whisper sizes shelled out to the `mlx_whisper` Python CLI. The menu was
//! hiding the fact that no entry in it was the right answer; the measurements
//! live in `decision.diana.stt-single-engine-whisper-turbo`.
//!
//! Two properties of this model decide the choice, both on the axes that matter
//! for dictating technical Russian:
//!   - it keeps English terms in Latin ("pull request", not "пул реквест"),
//!     which every Parakeet variant gets wrong;
//!   - long-form Russian costs 4.31% WER against the old stack's 15.50%.

use anyhow::{Context, Result};
use log::{info, warn};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use transcribe_cpp::{Backend, Model, ModelOptions, RunOptions, Session, TimestampKind};

/// The one model. Sized to stay resident: 845 MB on disk, ~1.2 GB peak RSS.
pub const MODEL_FILE: &str = "whisper-large-v3-turbo-Q8_0.gguf";
const MODEL_URL: &str = "https://huggingface.co/handy-computer/whisper-large-v3-turbo-gguf/resolve/main/whisper-large-v3-turbo-Q8_0.gguf";
pub const MODEL_NAME: &str = "Whisper Large v3 Turbo";
pub const MODEL_SIZE_MB: u32 = 845;

/// Local STT engine. Loads lazily, then stays resident — model load is ~1 s and
/// must never land in the per-utterance path.
pub struct NativeSttEngine {
    /// `Session` is `Send` but not `Sync`; the Mutex is what makes the whole
    /// engine shareable across the runtime's tasks.
    session: Mutex<Option<Session>>,
    configured_model_path: Option<PathBuf>,
}

impl Default for NativeSttEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeSttEngine {
    pub fn new() -> Self {
        Self {
            session: Mutex::new(None),
            configured_model_path: None,
        }
    }

    /// Use the given GGUF file for this instance.
    pub fn with_model_path(path: impl Into<PathBuf>) -> Self {
        Self {
            configured_model_path: Some(path.into()),
            ..Self::new()
        }
    }

    /// Use the standard model filename in a caller-provided directory.
    pub fn with_models_dir(dir: impl AsRef<Path>) -> Self {
        Self::with_model_path(dir.as_ref().join(MODEL_FILE))
    }

    pub fn resolved_model_path(&self) -> Result<PathBuf> {
        match &self.configured_model_path {
            Some(path) => Ok(path.clone()),
            None => model_path(),
        }
    }

    /// Report whether this instance's configured model exists on disk.
    pub fn model_available(&self) -> bool {
        self.resolved_model_path().is_ok_and(|path| path.is_file())
    }

    /// Report whether this instance already holds a loaded session.
    pub fn is_loaded(&self) -> bool {
        self.session.lock().is_ok_and(|session| session.is_some())
    }

    pub fn model_status(&self) -> ModelStatus {
        status_for_availability(self.model_available())
    }

    /// Download the supported model to this instance's configured path.
    pub fn download_model_at_configured_path(&self) -> Result<()> {
        download_model_at(&self.resolved_model_path()?)
    }

    /// Transcribe mono 16 kHz f32 PCM.
    ///
    /// Use a BCP-47 language code or `"auto"`, `""`, or `"ru-en"` for detection.
    pub fn transcribe(&self, samples: Vec<f32>, language: &str) -> Result<String> {
        let mut guard = self
            .session
            .lock()
            .map_err(|e| anyhow::anyhow!("STT session lock poisoned: {e}"))?;

        if guard.is_none() {
            *guard = Some(load_session(&self.resolved_model_path()?)?);
        }
        let session = guard.as_mut().expect("session loaded above");

        let options = RunOptions {
            timestamps: TimestampKind::None,
            language: language_arg(language).map(str::to_string),
            ..Default::default()
        };

        let result = session
            .run(&samples, &options)
            .context("whisper transcription failed")?;
        Ok(result.text.trim().to_string())
    }

    /// Load the model now so the first utterance does not pay for it.
    pub fn warm_up(&self) -> Result<()> {
        let mut guard = self
            .session
            .lock()
            .map_err(|e| anyhow::anyhow!("STT session lock poisoned: {e}"))?;
        if guard.is_none() {
            *guard = Some(load_session(&self.resolved_model_path()?)?);
        }
        Ok(())
    }

    /// Drop the model and free its memory.
    pub fn unload(&self) {
        if let Ok(mut guard) = self.session.lock() {
            if guard.take().is_some() {
                info!("STT: model unloaded");
            }
        }
    }

    /// Is the model file on disk?
    pub fn is_available() -> bool {
        model_path().map(|p| p.is_file()).unwrap_or(false)
    }
}

/// Status of the single local model, for the settings UI.
pub struct ModelStatus {
    pub id: &'static str,
    pub name: &'static str,
    pub size_mb: u32,
    pub available: bool,
    pub description: &'static str,
}

pub fn model_status() -> ModelStatus {
    NativeSttEngine::default().model_status()
}

/// Report whether the supported model is installed at a caller-provided path.
pub fn model_status_at(path: &Path) -> ModelStatus {
    status_for_availability(path.is_file())
}

fn status_for_availability(available: bool) -> ModelStatus {
    ModelStatus {
        id: "whisper-turbo",
        name: MODEL_NAME,
        size_mb: MODEL_SIZE_MB,
        available,
        description: "GGUF on Metal — Russian and English, autodetect",
    }
}

// ── model file ───────────────────────────────────────────────────────────────

pub fn models_dir() -> Result<PathBuf> {
    Ok(dirs::data_dir()
        .context("data directory not available")?
        .join("DianaVoice/models"))
}

pub fn model_path() -> Result<PathBuf> {
    Ok(models_dir()?.join(MODEL_FILE))
}

/// Encoder-window tuning for the patched `transcribe-cpp-sys` (see
/// `vendor/transcribe-cpp-sys-patched`). Whisper pads every short utterance to
/// a 30 s window; sizing it to the audio is 3.0x faster with no measured
/// quality cost. 20 s is the floor — below it accuracy falls off a cliff
/// (mixed ru-en 24.31% -> 40.31% at 16 s).
fn enable_adaptive_window() {
    // SAFETY: called from load_session() under the engine mutex, before any
    // model load and before the C++ side reads these. Single-threaded w.r.t.
    // the environment at this point.
    unsafe {
        std::env::set_var("TRANSCRIBE_ADAPTIVE_WINDOW", "1");
        std::env::set_var("TRANSCRIBE_WINDOW_MIN_SECS", "20");
        std::env::set_var("TRANSCRIBE_WINDOW_MARGIN_SECS", "2");
    }
}

fn load_session(path: &Path) -> Result<Session> {
    if !path.is_file() {
        anyhow::bail!(
            "STT model missing at {} — download it first",
            path.display()
        );
    }

    enable_adaptive_window();

    // Ask for Metal explicitly rather than Backend::Auto: if the GPU path is
    // gone we want a loud warning here, not a silent 3x slowdown on CPU that
    // only ever surfaces as Diana feeling sluggish.
    let model = match Model::load_with(
        path,
        &ModelOptions {
            backend: Backend::Metal,
            device: None,
        },
    ) {
        Ok(model) => model,
        Err(e) => {
            warn!("STT: Metal backend unavailable ({e}); falling back to CPU");
            Model::load_with(
                path,
                &ModelOptions {
                    backend: Backend::Auto,
                    device: None,
                },
            )
            .context("failed to load STT model")?
        }
    };

    info!(
        "STT: loaded {} (arch={} backend={})",
        MODEL_FILE,
        model.arch(),
        model.backend()
    );
    model.session().context("failed to open STT session")
}

/// Download the model (~845 MB). Resumes a partial file.
pub fn download_model() -> Result<()> {
    download_model_at(&model_path()?)
}

/// Download the supported model to a caller-provided destination.
pub fn download_model_at(dest: &Path) -> Result<()> {
    if dest.is_file() {
        return Ok(());
    }
    let file_name = dest.file_name().context("model path must name a file")?;
    let parent = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let mut partial_name = file_name.to_os_string();
    partial_name.push(".part");
    let partial = parent.join(partial_name);
    let resume_from = partial.metadata().map(|m| m.len()).unwrap_or(0);

    info!(
        "STT: downloading {} ({} MB) from {}",
        MODEL_FILE, MODEL_SIZE_MB, MODEL_URL
    );

    let client = reqwest::blocking::Client::builder()
        .timeout(None)
        .build()
        .context("failed to build HTTP client")?;
    let mut request = client.get(MODEL_URL);
    if resume_from > 0 {
        info!("STT: resuming download at {resume_from} bytes");
        request = request.header("Range", format!("bytes={resume_from}-"));
    }

    let mut response = request.send().context("model download failed")?;
    if !response.status().is_success() {
        anyhow::bail!("model download failed: HTTP {}", response.status());
    }

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(resume_from > 0)
        .write(true)
        .truncate(resume_from == 0)
        .open(&partial)
        .context("failed to open partial download")?;
    std::io::copy(&mut response, &mut file).context("failed to write model file")?;
    drop(file);

    std::fs::rename(&partial, dest).context("failed to finalise model file")?;
    info!("STT: model ready at {}", dest.display());
    Ok(())
}

// ── helpers ──────────────────────────────────────────────────────────────────

/// Map Diana's language setting to a Whisper language hint.
///
/// "ru-en" is Roman's normal mode — mixed within a single utterance — so it
/// must stay `None`. Pinning a language there makes Whisper force one script
/// and mangle the other half of the sentence.
fn language_arg(language: &str) -> Option<&str> {
    match language.trim() {
        "" | "auto" | "ru-en" => None,
        lang => Some(lang),
    }
}

/// Write f32 PCM samples to a 16-bit WAV file.
pub fn write_wav_file(path: &std::path::Path, samples: &[f32], sample_rate: u32) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)?;
    for &sample in samples {
        let s16 = (sample * 32767.0).clamp(-32768.0, 32767.0) as i16;
        writer.write_sample(s16)?;
    }
    writer.finalize()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_dir_is_under_app_support() {
        let dir = models_dir().unwrap();
        assert!(dir.to_string_lossy().contains("DianaVoice/models"));
    }

    #[test]
    fn model_path_points_at_the_single_model() {
        assert!(model_path().unwrap().ends_with(MODEL_FILE));
    }

    #[test]
    fn configured_models_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let installed = NativeSttEngine::with_models_dir(dir.path());
        let missing_path = dir.path().join("other.gguf");
        let missing = NativeSttEngine::with_model_path(&missing_path);
        std::fs::write(dir.path().join(MODEL_FILE), b"placeholder").unwrap();

        assert!(installed.model_status().available);
        assert!(!installed.is_loaded());
        assert!(!missing.model_status().available);
        assert!(!model_status_at(&missing_path).available);
        assert!(missing
            .warm_up()
            .unwrap_err()
            .to_string()
            .contains(&missing_path.display().to_string()));
        assert!(!missing.is_loaded());
        installed.download_model_at_configured_path().unwrap();
    }

    #[test]
    fn mixed_mode_does_not_pin_a_language() {
        assert_eq!(language_arg("ru-en"), None);
        assert_eq!(language_arg("auto"), None);
        assert_eq!(language_arg(""), None);
        assert_eq!(language_arg("ru"), Some("ru"));
        assert_eq!(language_arg("en"), Some("en"));
    }
}
