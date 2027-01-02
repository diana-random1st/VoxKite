//! voice-runtime: thin MCP server + voice managers for Diana Voice.
//!
//! Exposes `voice_speak`, `voice_listen` and the meeting tools over the same
//! JSON-RPC/HTTP+SSE transport as the donor Diana daemon, ported down to what
//! a single-purpose voice product needs: no vault, one local TTS engine
//! (Qwen3-TTS/Candle) and one local STT engine (Whisper Turbo/ggml) — both
//! `voice-engine`'s job. This crate is wiring: MCP transport, session/event
//! plumbing, VAD-gated listening flow, and the dictation that a button starts.

pub mod config;
pub mod dictation;
pub mod mcp;
pub mod state;
pub mod voice;

pub use state::SharedState;
