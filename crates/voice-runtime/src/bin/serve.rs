//! Headless voice-runtime server: parses --port, wires SharedState + engines,
//! and serves MCP over HTTP+SSE on 127.0.0.1 until killed. VoxKite.app
//! (packaging/) is this program.

// @s5d:component comp.headset-dictation

use std::sync::Arc;

use log::info;

use voice_runtime::config::{data_dir, DEFAULT_PORT};
use voice_runtime::dictation::mac::{alert, MacHost};
use voice_runtime::dictation::Dictation;
use voice_runtime::mcp::server::McpServer;
use voice_runtime::state::SharedState;
use voice_runtime::voice::stt::SttManager;
use voice_runtime::voice::tts::TtsManager;

fn parse_port() -> u16 {
    let args: Vec<String> = std::env::args().collect();
    for i in 0..args.len() {
        if args[i] == "--port" {
            if let Some(v) = args.get(i + 1) {
                match v.parse() {
                    Ok(p) => return p,
                    Err(e) => eprintln!("--port {v} is not a valid u16 ({e}), using default"),
                }
            }
        }
    }
    DEFAULT_PORT
}

fn in_app() -> bool {
    std::env::current_exe().is_ok_and(|p| p.to_string_lossy().contains(".app/Contents/MacOS/"))
}

/// VoxKite.app records calls only when told to: Diana.app already does, and
/// two watchers would record each call twice.
fn auto_meetings() -> bool {
    !in_app() || std::env::var("VOXKITE_AUTO_MEETINGS").as_deref() == Ok("1")
}

#[tokio::main]
async fn main() {
    env_logger::init();

    let port = parse_port();
    let shared = SharedState::new();

    // STT: warm up the Whisper model in the background so the first
    // voice_listen call doesn't pay the ~1s load cost.
    let stt = Arc::new(SttManager::new(shared.ui_event_tx.clone()));
    stt.warm_up();
    *shared.stt.write().await = Some(stt.clone());

    // TTS: lazy — Qwen3-TTS loads on the first voice_speak call.
    let tts = Arc::new(TtsManager::new(shared.ui_event_tx.clone()));
    let dictation = Dictation::new(Arc::new(MacHost::new(stt, tts.clone())));
    *shared.tts.write().await = Some(tts);

    if auto_meetings() {
        voice_runtime::mcp::meetings::spawn_auto_watcher();
    }

    info!("voice-runtime starting on port {}", port);
    let server = McpServer::new(shared, port).with_dictation(dictation, data_dir());
    if let Err(e) = server.start().await {
        // The app has no window where this could be seen.
        if in_app() {
            alert(&format!("VoxKite did not start: {e:#}"));
        }
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}
