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

`voice-runtime` also serves `meeting_start`, `meeting_stop`, `meeting_cancel`,
`list_meetings`, `get_transcript` and `live_tail`; `voxkite-meeting` is the
same from a terminal. `meeting_start` and `get_transcript` open the meeting
panel in hosts that support MCP Apps, and the server serves the skill
`voxkite-meetings` (Skills over MCP).
`voxkite-meeting mcp` serves the same
tools, panel and skill over stdio, e.g. for Claude Desktop:

```json
{ "mcpServers": { "voxkite": { "command": "/path/to/voxkite-meeting", "args": ["mcp"] } } }
```

Recording then runs inside the host process, so the host app needs the
Microphone and System Audio Recording permissions.
Build the ASR sidecar first:

```sh
cargo build --release --locked --manifest-path sidecars/meeting-asr/Cargo.toml --target-dir target/meeting-asr
```

The sidecar recognizes Russian and English with
[TinyASR](https://github.com/dkaraush/tinyasr); its models are part of the
program, so nothing is downloaded at run time. TinyASR and its weights are
GPL-3.0-or-later, and so is `sidecars/meeting-asr` ([LICENSE](sidecars/meeting-asr/LICENSE)).
The rest of VoxKite stays Apache-2.0: it starts the sidecar as a separate
program and never links it. Who ships the sidecar binary must also provide its
source under that license.

`live_tail` returns the final words, which are stored, and for a running meeting
a `draft` with the newest words, which may still change and are never stored.
An embedding app gets the same from `MeetingService::live`, passes names and
terms (up to 64) with `MeetingService::set_dictionary`, and shows dictation
while the user speaks with `live::Dictation`.

Auto meetings: `voice-runtime serve` (and `voxkite-meeting watch`) records a
call by itself. When Zoom, Teams, Webex, Slack, Telegram, Discord, WhatsApp or
FaceTime takes the microphone, a meeting starts, titled with its attendees from
the calendar event that overlaps now (every account in Calendar.app; the
process needs Calendar access). A browser counts only while such an event
exists. The meeting stops 20 s after that app releases the microphone.
Any meeting, also one started by hand, stops after 15 minutes without speech.
`meeting_cancel` (or `cancel` + Enter in the CLI) deletes the running meeting
with its transcript.

Environment:

- `VOXKITE_AUTO_MEETINGS=0` turns auto meetings off in `voice-runtime`;
  `VOXKITE_AUTO_LANGUAGE` (ru, en, auto; default ru) is their language.

- `VOXKITE_DRIVE_ACCOUNT` — the `gws` account that receives exports in the
  Drive folder `VoxKite`. Without it, the `gws` default account is used.
- `VOXKITE_MEETINGS_DB`, `VOXKITE_MEETINGS_EXPORT_DIR`, `VOXKITE_MEETING_ASR`
  override the database, the Markdown export folder and the sidecar path.

## Dictation

`packaging/package-app.sh` builds `packaging/build/VoxKite.app`: the server
without a window, signed, so that macOS keeps its permissions. Move it to
Applications and open it. It needs the Microphone and Accessibility permissions
and asks for them at the first dictations. The Whisper model must be at
`~/Library/Application Support/DianaVoice/models/whisper-large-v3-turbo-Q8_0.gguf`.

One call starts a dictation, and the next one ends it. It also ends after 2.5 s
of silence that follows speech, after 10 s without speech (then nothing is
pasted) and after 2 minutes. Speak after the start sound. Whisper makes the text
on this Mac, and it is pasted into the active window without Enter. Audio and
text are not stored.

A headset button, a hotkey app or a script makes the call:

- At each start the server writes `port` and `token` to
  `~/Library/Application Support/DianaVoice/server.json`. Read the file before
  each call.
- `POST http://127.0.0.1:<port>/dictation/toggle` with the header
  `Authorization: Bearer <token>` and no body.
- 202: started or ended. 401: old token, so read the file again. 503: it cannot
  start, and the body says why. Do not repeat a call that timed out: it may have
  started the dictation.

`packaging/press-button.py` makes this call.

VoxKite.app does not record meetings by itself unless `VOXKITE_AUTO_MEETINGS=1`
is set, because Diana.app already does.

Diana.app provides microphone capture, the avatar and the desktop controls
when it embeds VoxKite. The models and any reference recording are supplied
by the operator.
