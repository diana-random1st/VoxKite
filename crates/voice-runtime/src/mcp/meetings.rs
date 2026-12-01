//! Meeting MCP tools (feat.voxkite.meeting-capture): meeting_start,
//! meeting_stop, list_meetings, get_transcript, live_tail, summarize_meeting.
//! The logic lives in
//! `meeting_capture::tools`; this module only adapts it to the `Tool` trait.
//! Capture runs inside this process, so the OS permissions (microphone,
//! system audio recording) are those of whatever launched voice-runtime.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use meeting_capture::{tools, MeetingService};
use serde_json::{json, Value};

use super::tools::{Tool, ToolContext};

fn service() -> Result<Arc<MeetingService>, String> {
    static SVC: OnceLock<Result<Arc<MeetingService>, String>> = OnceLock::new();
    SVC.get_or_init(|| MeetingService::open_default().map(Arc::new).map_err(|e| format!("{e:#}"))).clone()
}

fn ok(v: Value) -> Value {
    json!({ "content": [{ "type": "text", "text": v.to_string() }] })
}

fn err(msg: String) -> Value {
    json!({ "content": [{ "type": "text", "text": msg }], "isError": true })
}

/// Run a (possibly blocking) tool function off the async runtime.
async fn run(f: fn(&MeetingService, &Value) -> anyhow::Result<Value>, args: &Value) -> Value {
    let svc = match service() {
        Ok(s) => s,
        Err(e) => return err(format!("meeting service unavailable: {e}")),
    };
    let args = args.clone();
    match tokio::task::spawn_blocking(move || f(&svc, &args)).await {
        Ok(Ok(v)) => ok(v),
        Ok(Err(e)) => err(format!("{e:#}")),
        Err(e) => err(format!("meeting tool panicked: {e}")),
    }
}

macro_rules! meeting_tool {
    ($ty:ident, $name:literal, $desc:literal, $schema:expr, $f:expr) => {
        pub struct $ty;
        #[async_trait]
        impl Tool for $ty {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn input_schema(&self) -> Value {
                $schema
            }
            async fn execute(&self, args: &Value, _ctx: &ToolContext) -> Value {
                run($f, args).await
            }
        }
    };
}

meeting_tool!(
    MeetingStartTool,
    "meeting_start",
    "Start recording a meeting on this Mac: microphone (channel \"me\") and system audio (channel \"others\"), transcribed offline in realtime. Returns the meeting with its id.",
    json!({"type": "object", "properties": {
        "title": {"type": "string", "description": "Meeting title, used for the export file name"},
        "language": {"type": "string", "enum": ["ru", "en", "auto"], "description": "Spoken language; explicit ru or en is more accurate than auto", "default": "ru"}
    }}),
    tools::meeting_start
);

meeting_tool!(
    MeetingStopTool,
    "meeting_stop",
    "Stop the running meeting and finalize its transcript. In the background a local LLM writes a summary into the Markdown export, then the export is uploaded to Google Drive.",
    json!({"type": "object", "properties": {}}),
    tools::meeting_stop
);

meeting_tool!(
    ListMeetingsTool,
    "list_meetings",
    "List recorded meetings, newest first, with status (running, finished, interrupted) and word counts.",
    json!({"type": "object", "properties": {
        "limit": {"type": "integer", "default": 20, "maximum": 200}
    }}),
    |svc, args| tools::list_meetings(svc.store(), args)
);

meeting_tool!(
    GetTranscriptTool,
    "get_transcript",
    "Transcript of a meeting, including one that is still running: words in order with channel (me/others), audio start/end seconds and seq. Page with offset/limit. meeting.summary holds the local LLM summary once it exists.",
    json!({"type": "object", "required": ["meeting_id"], "properties": {
        "meeting_id": {"type": "string"},
        "offset": {"type": "integer", "default": 0},
        "limit": {"type": "integer", "default": 500, "maximum": 5000}
    }}),
    |svc, args| tools::get_transcript(svc.store(), args)
);

meeting_tool!(
    LiveTailTool,
    "live_tail",
    "Words of a meeting newer than after_seq. Poll with the returned last_seq to follow a running meeting. A word with joins_prev=true continues the previous word on its channel.",
    json!({"type": "object", "required": ["meeting_id"], "properties": {
        "meeting_id": {"type": "string"},
        "after_seq": {"type": "integer", "default": 0},
        "limit": {"type": "integer", "default": 500, "maximum": 5000}
    }}),
    |svc, args| tools::live_tail(svc.store(), args)
);

meeting_tool!(
    SummarizeMeetingTool,
    "summarize_meeting",
    "Make or remake the summary of a finished meeting with the local LLM (overview, decisions, action items, open questions, in the meeting language). Updates the local Markdown export; a copy already on Google Drive is not replaced.",
    json!({"type": "object", "required": ["meeting_id"], "properties": {
        "meeting_id": {"type": "string"}
    }}),
    tools::summarize_meeting
);

/// The meeting tools, for the registry in `mcp::tools`.
pub fn all() -> Vec<Box<dyn Tool>> {
    vec![
        Box::new(MeetingStartTool),
        Box::new(MeetingStopTool),
        Box::new(ListMeetingsTool),
        Box::new(GetTranscriptTool),
        Box::new(LiveTailTool),
        Box::new(SummarizeMeetingTool),
    ]
}
