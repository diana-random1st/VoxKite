# VoxKite

VoxKite provides local speech recognition and synthesis for macOS. Use the
`voice-engine` Rust library in an application, or run `voice-runtime` to serve
`voice_speak` and `voice_listen` via MCP on localhost.

## Embed the engine

Pin the Git revision of `voice-engine` and use the `transcribe-cpp-sys` patch
from the same VoxKite revision. The patch retains the short-form encoder
optimization used by the Whisper engine.

- For STT, pass the local Whisper Large v3 Turbo GGUF to
  `NativeSttEngine::with_model_path`. The engine accepts mono 16 kHz PCM.
- For synthesis with a reference voice, call `QwenTtsEngine::load_with_source`
  with the model source, the reference audio and its transcript. Use
  `QwenModelSource::LocalDirectory` or `QwenModelSource::HubCacheOnly` for
  local model files. Supply audio that you have permission to use.

## Build and run

On Apple Silicon, from this checkout:

```sh
cargo build --locked -p voice-runtime --bin serve
```

The headless server uses `127.0.0.1:4525` by default and keeps its model files
under `~/Library/Application Support/DianaVoice`. For a development check,
see the fixture setup in [scripts/mcp-curl-gate.sh](scripts/mcp-curl-gate.sh).
The check requests transcription of a WAV file and plays a synthesis sample.

## Meeting capture

`voice-runtime` also serves `meeting_start`, `meeting_stop`, `list_meetings`,
`get_transcript`, `live_tail` and `summarize_meeting`; `voxkite-meeting` is the
same from a terminal. `meeting_start` and `get_transcript` open the meeting
panel in hosts that support MCP Apps, and the server serves the skill
`voxkite-meetings` (Skills over MCP). Clients that support MCP Tasks can run
`summarize_meeting`, which takes minutes, as a task and poll for the result.
`voxkite-meeting mcp` serves the same
tools, panel and skill over stdio, e.g. for Claude Desktop:

```json
{ "mcpServers": { "voxkite": { "command": "/path/to/voxkite-meeting", "args": ["mcp"] } } }
```

Recording then runs inside the host process, so the host app needs the
Microphone and System Audio Recording permissions.
Build the ASR sidecar first:

```sh
swift build -c release --package-path sidecars/meeting-asr --scratch-path target/meeting-asr
```

Auto meetings: `voice-runtime serve` (and `voxkite-meeting watch`) records a
call by itself. When Zoom, Teams, Webex, Slack, Telegram, Discord, WhatsApp or
FaceTime takes the microphone, a meeting starts, titled with its attendees from
the calendar event that overlaps now (every account in Calendar.app; the
process needs Calendar access). A browser counts only while such an event
exists. The meeting stops 20 s after that app releases the microphone.
`meeting_cancel` (or `cancel` + Enter in the CLI) deletes the running meeting
with its transcript.

Environment:

- `VOXKITE_AUTO_MEETINGS=0` turns auto meetings off in `voice-runtime`;
  `VOXKITE_AUTO_LANGUAGE` (ru, en, auto; default ru) is their language.

- `VOXKITE_DRIVE_ACCOUNT` — the `gws` account that receives exports in the
  Drive folder `VoxKite`. Without it, the `gws` default account is used.
- `VOXKITE_LLM_URL`, `VOXKITE_LLM_MODEL` — the local OpenAI-compatible
  server that summarizes a meeting after stop (default Feynt,
  `http://127.0.0.1:19234/v1`, `mlx-community/Qwen3.8-27B-4bit`). Only
  loopback URLs are accepted. If the server is not running, the export is
  uploaded without a summary; `summarize_meeting` or
  `voxkite-meeting summarize <id>` makes it later and replaces the Drive copy.
- `VOXKITE_MEETINGS_DB`, `VOXKITE_MEETINGS_EXPORT_DIR`, `VOXKITE_MEETING_ASR`
  override the database, the Markdown export folder and the sidecar path.

Diana.app provides microphone capture, the avatar and the desktop controls
when it embeds VoxKite. The models and any reference recording are supplied
by the operator.
