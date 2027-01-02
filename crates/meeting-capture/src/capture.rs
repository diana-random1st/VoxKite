//! Audio capture: microphone ("me") and system output ("others").
//!
//! A backend opens both sources and hands back two sample streams at their
//! native rates; the pipeline resamples, cancels echo and feeds ASR. Device
//! objects (cpal streams, CoreAudio taps) are not `Send`, so the macOS
//! backend builds and owns them on one dedicated thread and the returned
//! guard only carries a stop signal.
//!
//! The system tap follows fastrepl/anarlog @3c067c0
//! crates/audio-actual/src/speaker/macos.rs (MIT), see PROVENANCE.md.

use std::sync::mpsc::{Receiver, Sender};
use std::thread::JoinHandle;

use anyhow::Result;

pub struct SourceStream {
    pub sample_rate: u32,
    pub rx: Receiver<Vec<f32>>,
}

/// Keeps the devices running; dropping it stops capture.
pub struct CaptureGuard {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl CaptureGuard {
    pub fn new(stop: Sender<()>, thread: JoinHandle<()>) -> Self {
        Self { stop: Some(stop), thread: Some(thread) }
    }

    /// A guard for sources that need no teardown (tests, files).
    pub fn none() -> Self {
        Self { stop: None, thread: None }
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub struct Opened {
    pub mic: SourceStream,
    pub system: SourceStream,
    pub guard: CaptureGuard,
}

/// The microphone alone, for a dictation. Dropping it releases the device.
pub struct Mic {
    pub name: String,
    pub stream: SourceStream,
    pub guard: CaptureGuard,
}

pub trait CaptureBackend: Send + Sync {
    /// Open both sources. A missing OS permission is an error whose message
    /// names that permission.
    fn open(&self) -> Result<Opened>;
}

#[cfg(target_os = "macos")]
pub use macos::{open_default_mic, request_mic_permission, MacCapture};

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::sync::mpsc;

    use anyhow::{anyhow, bail, Context};
    use cidre::{arc, av, cat, cf, core_audio as ca, ns, os};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    pub struct MacCapture;

    const MIC_PERMISSION: &str = "Microphone permission is missing: allow the app that runs VoxKite \
         (terminal or VoxKite) in System Settings > Privacy & Security > Microphone";
    const SYSTEM_PERMISSION: &str = "System audio recording permission is missing: allow the app that runs \
         VoxKite in System Settings > Privacy & Security > Screen & System Audio Recording";

    fn check_mic_permission() -> Result<()> {
        let media = av::MediaType::audio();
        match av::CaptureDevice::authorization_status_for_media_type(media) {
            Ok(av::AuthorizationStatus::Denied) | Ok(av::AuthorizationStatus::Restricted) => {
                bail!(MIC_PERMISSION)
            }
            // NotDetermined: opening the device shows the system prompt.
            _ => Ok(()),
        }
    }

    /// Like `check_mic_permission`, but when macOS never asked, it asks now and
    /// this is an error: until the answer the microphone gives only zeros.
    pub fn request_mic_permission() -> Result<()> {
        check_mic_permission()?;
        let media = av::MediaType::audio();
        if let Ok(av::AuthorizationStatus::NotDetermined) = av::CaptureDevice::authorization_status_for_media_type(media) {
            let mut answered = cidre::blocks::SendBlock::new1(|granted: bool| log::info!("microphone allowed: {granted}"));
            av::CaptureDevice::request_access_for_media_type_ch(media, &mut answered)
                .map_err(|e| anyhow!("cannot ask for the microphone: {e:?}"))?;
            bail!("macOS asks for the Microphone permission: allow it and try again");
        }
        Ok(())
    }

    /// Open the default microphone without the system audio.
    pub fn open_default_mic() -> Result<Mic> {
        let (tx, rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel();
        // The stream is not Send: this thread makes it, holds it and drops it.
        let thread = std::thread::Builder::new().name("dictation-mic".into()).spawn(move || match open_mic(tx) {
            Ok((_stream, rate, name)) => {
                let _ = ready_tx.send(Ok((rate, name)));
                let _ = stop_rx.recv();
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        })?;
        let guard = CaptureGuard::new(stop_tx, thread);
        let (sample_rate, name) = ready_rx.recv().map_err(|_| anyhow!("microphone thread died"))??;
        Ok(Mic { name, stream: SourceStream { sample_rate, rx }, guard })
    }

    struct TapCtx {
        tx: Sender<Vec<f32>>,
        format: av::audio::CommonFormat,
    }

    extern "C" fn tap_proc(
        _device: ca::Device,
        _now: &cat::AudioTimeStamp,
        input: &cat::AudioBufList<1>,
        _input_time: &cat::AudioTimeStamp,
        _output: &mut cat::AudioBufList<1>,
        _output_time: &cat::AudioTimeStamp,
        ctx: Option<&mut TapCtx>,
    ) -> os::Status {
        let Some(ctx) = ctx else { return os::Status::NO_ERR };
        let buf = &input.buffers[0];
        if buf.data_bytes_size == 0 || buf.data.is_null() {
            return os::Status::NO_ERR;
        }
        let bytes = buf.data_bytes_size as usize;
        // s5d:debt(ceiling="allocates a Vec per IO cycle on the realtime thread", trigger="audible dropouts or xruns in system capture")
        let samples: Vec<f32> = match ctx.format {
            av::audio::CommonFormat::PcmF32 => unsafe {
                std::slice::from_raw_parts(buf.data as *const f32, bytes / 4).to_vec()
            },
            av::audio::CommonFormat::PcmI16 => unsafe {
                std::slice::from_raw_parts(buf.data as *const i16, bytes / 2)
                    .iter()
                    .map(|s| *s as f32 / 32768.0)
                    .collect()
            },
            _ => return os::Status::NO_ERR,
        };
        let _ = ctx.tx.send(samples);
        os::Status::NO_ERR
    }

    /// The microphone stream, stopped when dropped.
    ///
    /// Dropping a cpal 0.15.3 stream on macOS does not stop it: the stream's
    /// disconnect listener holds a clone of the stream, so the audio unit is
    /// never released and the process keeps the microphone open (the orange
    /// indicator stays on) until it exits. `pause` stops the unit.
    struct MicStream(cpal::Stream);

    impl Drop for MicStream {
        fn drop(&mut self) {
            if let Err(e) = self.0.pause() {
                log::warn!("cannot stop the microphone stream: {e}");
            }
        }
    }

    struct Devices {
        _mic: MicStream,
        _sys: ca::hardware::StartedDevice<ca::AggregateDevice>,
        _tap: ca::TapGuard,
        _ctx: Box<TapCtx>,
    }

    /// The input device macOS currently uses as default. cpal's own
    /// `default_input_device` can return a disconnected headset instead (Diana
    /// moved its dictation off cpal for this reason), so the device is found by
    /// the CoreAudio default's name.
    fn system_default_mic(host: &cpal::Host) -> Option<cpal::Device> {
        use cpal::traits::{DeviceTrait, HostTrait};
        let name = ca::System::default_input_device().ok()?.name().ok()?.to_string();
        host.input_devices().ok()?.find(|d| d.name().is_ok_and(|n| n == name))
    }

    fn open_mic(tx: Sender<Vec<f32>>) -> Result<(MicStream, u32, String)> {
        let host = cpal::default_host();
        let dev = system_default_mic(&host)
            .or_else(|| host.default_input_device())
            .context("no default microphone")?;
        let name = dev.name().unwrap_or_default();
        log::info!("microphone: {name}");
        let cfg = dev.default_input_config().context(MIC_PERMISSION)?;
        let channels = cfg.channels() as usize;
        let rate = cfg.sample_rate().0;
        let err_fn = |e| log::warn!("microphone stream error: {e}");
        let stream = match cfg.sample_format() {
            cpal::SampleFormat::F32 => dev.build_input_stream(
                &cfg.into(),
                move |data: &[f32], _| {
                    let _ = tx.send(data.chunks(channels).map(|f| f.iter().sum::<f32>() / channels as f32).collect());
                },
                err_fn,
                None,
            ),
            cpal::SampleFormat::I16 => dev.build_input_stream(
                &cfg.into(),
                move |data: &[i16], _| {
                    let _ = tx.send(
                        data.chunks(channels)
                            .map(|f| f.iter().map(|s| *s as f32 / 32768.0).sum::<f32>() / channels as f32)
                            .collect(),
                    );
                },
                err_fn,
                None,
            ),
            other => bail!("unsupported microphone sample format {other:?}"),
        }
        .context(MIC_PERMISSION)?;
        // Wrapped before `play`, so a stream that fails later is stopped too.
        let stream = MicStream(stream);
        stream.0.play().context(MIC_PERMISSION)?;
        Ok((stream, rate, name))
    }

    fn open_system(tx: Sender<Vec<f32>>) -> Result<(ca::hardware::StartedDevice<ca::AggregateDevice>, ca::TapGuard, Box<TapCtx>, u32)> {
        let desc = ca::TapDesc::with_mono_global_tap_excluding_processes(&ns::Array::new());
        let tap = desc.create_process_tap().map_err(|e| anyhow!("{SYSTEM_PERMISSION} (tap: {e:?})"))?;
        let uid = tap.uid().map_err(|e| anyhow!("tap uid: {e:?}"))?;
        let asbd = tap.asbd().map_err(|e| anyhow!("tap format: {e:?}"))?;
        let format = av::AudioFormat::with_asbd(&asbd).context("unsupported system audio format")?;
        let sub_tap = cf::DictionaryOf::with_keys_values(&[ca::sub_device_keys::uid()], &[uid.as_type_ref()]);
        let agg_desc: arc::R<cf::DictionaryOf<cf::String, cf::Type>> = cf::DictionaryOf::with_keys_values(
            &[
                ca::aggregate_device_keys::is_private(),
                ca::aggregate_device_keys::tap_auto_start(),
                ca::aggregate_device_keys::name(),
                ca::aggregate_device_keys::uid(),
                ca::aggregate_device_keys::tap_list(),
            ],
            &[
                cf::Boolean::value_true().as_type_ref(),
                cf::Boolean::value_false(),
                cf::String::from_str("VoxKite meeting tap").as_ref(),
                &cf::Uuid::new().to_cf_string(),
                &cf::ArrayOf::from_slice(&[sub_tap.as_ref()]),
            ],
        );
        let mut ctx = Box::new(TapCtx { tx, format: format.common_format() });
        let agg = ca::AggregateDevice::with_desc(&agg_desc).map_err(|e| anyhow!("aggregate device: {e:?}"))?;
        let proc_id = agg.create_io_proc_id(tap_proc, Some(&mut ctx)).map_err(|e| anyhow!("io proc: {e:?}"))?;
        let started = ca::device_start(agg, Some(proc_id)).map_err(|e| anyhow!("{SYSTEM_PERMISSION} (start: {e:?})"))?;
        Ok((started, tap, ctx, asbd.sample_rate as u32))
    }

    impl CaptureBackend for MacCapture {
        fn open(&self) -> Result<Opened> {
            check_mic_permission()?;
            let (mic_tx, mic_rx) = mpsc::channel();
            let (sys_tx, sys_rx) = mpsc::channel();
            let (stop_tx, stop_rx) = mpsc::channel::<()>();
            let (ready_tx, ready_rx) = mpsc::channel::<Result<(u32, u32)>>();
            let thread = std::thread::Builder::new().name("meeting-capture".into()).spawn(move || {
                let opened = (|| -> Result<(Devices, u32, u32)> {
                    let (mic, mic_rate, _) = open_mic(mic_tx)?;
                    let (sys, tap, ctx, sys_rate) = open_system(sys_tx)?;
                    Ok((Devices { _mic: mic, _sys: sys, _tap: tap, _ctx: ctx }, mic_rate, sys_rate))
                })();
                match opened {
                    Ok((devices, mr, sr)) => {
                        let _ = ready_tx.send(Ok((mr, sr)));
                        // Block until the guard is dropped.
                        let _ = stop_rx.recv();
                        drop(devices);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
            })?;
            let (mic_rate, sys_rate) = ready_rx.recv().map_err(|_| anyhow!("capture thread died"))??;
            Ok(Opened {
                mic: SourceStream { sample_rate: mic_rate, rx: mic_rx },
                system: SourceStream { sample_rate: sys_rate, rx: sys_rx },
                guard: CaptureGuard::new(stop_tx, thread),
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::auto::MicMonitor;
        use std::time::{Duration, Instant};

        fn holds_mic() -> bool {
            let me = std::process::id() as i32;
            crate::auto::mac::CoreAudioMic.users().unwrap().iter().any(|u| u.pid == me)
        }

        fn wait_for(want: bool) -> bool {
            let end = Instant::now() + Duration::from_secs(5);
            while Instant::now() < end {
                if holds_mic() == want {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            false
        }

        /// Needs a microphone and the Microphone permission, so it does not
        /// run by default: `cargo test -p meeting-capture -- --ignored mic_is_released`.
        #[test]
        #[ignore = "opens the real microphone"]
        fn mic_is_released_when_the_stream_is_dropped() {
            let (tx, _rx) = mpsc::channel();
            let (stream, _rate, _name) = open_mic(tx).unwrap();
            assert!(wait_for(true), "CoreAudio reports this process as a microphone user");
            drop(stream);
            assert!(wait_for(false), "the process released the microphone");
        }
    }
}
