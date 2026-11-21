use std::io::Cursor;

use voice_engine::tts::{wav_bytes, QwenTtsEngine};

#[test]
fn pcm_wav_preserves_rate_and_clips_samples() {
    let wav = wav_bytes(&[-2.0, -0.5, 0.0, 0.5, 2.0], 24_000).unwrap();
    let mut reader = hound::WavReader::new(Cursor::new(wav)).unwrap();
    let spec = reader.spec();
    assert_eq!(spec.sample_rate, 24_000);
    assert_eq!(spec.channels, 1);
    assert_eq!(spec.bits_per_sample, 16);
    assert_eq!(spec.sample_format, hound::SampleFormat::Int);
    let samples = reader
        .samples::<i16>()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(samples, [-32767, -16383, 0, 16383, 32767]);
}

#[test]
#[ignore = "requires Qwen3-TTS weights and a fixture WAV with its transcript"]
fn qwen_synthesizes_wav_and_streams_audio_chunks() {
    assert!(std::env::var_os("DIANA_VOICE_REF_AUDIO").is_some());
    assert!(std::env::var_os("DIANA_VOICE_REF_TEXT").is_some());
    let engine = QwenTtsEngine::load().expect("load Qwen3-TTS with the fixture");
    let wav = engine.synthesize_wav("Hello.").expect("synthesize WAV");
    let mut reader = hound::WavReader::new(Cursor::new(wav)).expect("decode synthesized WAV");
    assert_eq!(reader.spec().sample_rate, 24_000);
    assert_eq!(reader.spec().channels, 1);
    assert!(reader.samples::<i16>().any(|sample| sample.unwrap() != 0));

    let mut session = engine
        .synthesize_streaming("Hello, this is the streaming audio check.")
        .expect("start streaming synthesis");
    let mut frames = 0;
    let mut audible = false;
    while let Some(chunk) = session.next_chunk().expect("decode streaming audio chunk") {
        assert_eq!(chunk.sample_rate, 24_000);
        assert!(!chunk.samples.is_empty());
        assert!(chunk.samples.iter().all(|sample| sample.is_finite()));
        audible |= chunk.samples.iter().any(|sample| sample.abs() > 0.001);
        frames += chunk.samples.len();
    }
    assert!(frames >= 1_200);
    assert!(audible);
    assert!(session
        .next_chunk()
        .expect("stream remains complete")
        .is_none());
}
