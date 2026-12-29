//! MCP tool logic, transport-free: JSON arguments in, JSON result out.
//! voice-runtime's `mcp/meetings.rs` wraps these in its `Tool` trait.

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::store::{assemble, Store, Word};
use crate::MeetingService;

const DEFAULT_LIMIT: usize = 500;
const MAX_LIMIT: usize = 5000;

fn arg_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key).and_then(Value::as_str).with_context(|| format!("missing string argument {key:?}"))
}

fn arg_usize(args: &Value, key: &str, default: usize) -> usize {
    args.get(key).and_then(Value::as_u64).map(|v| v as usize).unwrap_or(default)
}

fn word_json(w: &Word) -> Value {
    json!({
        "seq": w.seq,
        "channel": w.channel,
        "text": w.text,
        "start": (w.audio_start * 1000.0).round() / 1000.0,
        "end": (w.audio_end * 1000.0).round() / 1000.0,
        "emitted_at": (w.emitted_at * 1000.0).round() / 1000.0,
        "joins_prev": w.joins_prev,
    })
}

pub fn list_meetings(store: &Store, args: &Value) -> Result<Value> {
    let limit = arg_usize(args, "limit", 20).min(200);
    Ok(json!({ "meetings": store.list(limit)? }))
}

/// Whole words of a meeting (running or finished), paged by word, in the order
/// they were spoken: a channel stores a long sentence only when it ends, after
/// a short answer given during it.
pub fn get_transcript(store: &Store, args: &Value) -> Result<Value> {
    let id = arg_str(args, "meeting_id")?;
    let meeting = store.get(id)?.with_context(|| format!("unknown meeting {id}"))?;
    let offset = arg_usize(args, "offset", 0);
    let limit = arg_usize(args, "limit", DEFAULT_LIMIT).min(MAX_LIMIT);
    let mut words = assemble(&store.words(id, 0, usize::MAX >> 1)?);
    words.sort_by(|a, b| a.audio_start.total_cmp(&b.audio_start).then(a.seq.cmp(&b.seq)));
    let page: Vec<Value> = words.iter().skip(offset).take(limit).map(word_json).collect();
    let next = offset + page.len();
    Ok(json!({
        "meeting": meeting,
        "words": page,
        "total_words": words.len(),
        "next_offset": if next < words.len() { Some(next) } else { None },
        "last_seq": words.iter().map(|w| w.seq).max().unwrap_or(0),
    }))
}

/// Words newer than `after_seq`. A word with `joins_prev: true` continues the
/// last word the caller already has on that channel.
pub fn live_tail(store: &Store, args: &Value) -> Result<Value> {
    let id = arg_str(args, "meeting_id")?;
    let meeting = store.get(id)?.with_context(|| format!("unknown meeting {id}"))?;
    let after = args.get("after_seq").and_then(Value::as_i64).unwrap_or(0);
    let limit = arg_usize(args, "limit", DEFAULT_LIMIT).min(MAX_LIMIT);
    let pieces = store.tail(id, after, limit)?;
    let last_seq = pieces.last().map(|w| w.seq).unwrap_or(after);
    let words: Vec<Value> = assemble(&pieces).iter().map(word_json).collect();
    Ok(json!({ "status": meeting.status, "words": words, "last_seq": last_seq }))
}

/// `live_tail` plus, for the running meeting, the words that may still change
/// (B17) and why recognition stopped, if it did.
pub fn live_tail_with_draft(svc: &MeetingService, args: &Value) -> Result<Value> {
    // The draft first: a word stored in between is then seen twice for one
    // poll, instead of being missing from it.
    let live = svc.live();
    let mut out = live_tail(svc.store(), args)?;
    // Not active_meeting(): that waits while another meeting starts.
    if live.meeting.is_some() && live.meeting.as_deref() == args.get("meeting_id").and_then(Value::as_str) {
        out["draft"] = json!({ "me": live.me, "others": live.others });
        out["error"] = json!(live.error);
    }
    Ok(out)
}

pub fn meeting_start(svc: &MeetingService, args: &Value) -> Result<Value> {
    let title = args.get("title").and_then(Value::as_str).unwrap_or("Meeting");
    let language = args.get("language").and_then(Value::as_str).unwrap_or("ru");
    Ok(json!({ "meeting": svc.start(title, language)? }))
}

pub fn meeting_stop(svc: &MeetingService, _args: &Value) -> Result<Value> {
    Ok(json!({ "meeting": svc.stop()? }))
}

/// B13: stop the running meeting and delete it with all its words.
pub fn meeting_cancel(svc: &MeetingService, _args: &Value) -> Result<Value> {
    Ok(json!({ "deleted_meeting_id": svc.cancel()? }))
}

/// The panel every meeting tool result can be shown in (B9, MCP Apps).
pub const PANEL_URI: &str = "ui://voxkite/meeting-panel";

/// One MCP tool: what `tools/list` shows and what `tools/call` runs.
pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub schema: Value,
    /// Tool `_meta`; links the MCP App panel where it applies.
    pub meta: Option<Value>,
    pub run: fn(&MeetingService, &Value) -> Result<Value>,
}

impl ToolDef {
    /// The `tools/list` entry.
    pub fn listing(&self) -> Value {
        let mut v = json!({ "name": self.name, "description": self.description, "inputSchema": self.schema });
        if let Some(meta) = &self.meta {
            v["_meta"] = meta.clone();
        }
        v
    }
}

/// A tool function's outcome as a `CallToolResult`.
pub fn call_result(res: Result<Value>) -> Value {
    match res {
        Ok(v) => json!({ "content": [{ "type": "text", "text": v.to_string() }] }),
        Err(e) => error_result(format!("{e:#}")),
    }
}

pub fn error_result(msg: String) -> Value {
    json!({ "content": [{ "type": "text", "text": msg }], "isError": true })
}

fn panel() -> Option<Value> {
    Some(json!({ "ui": { "resourceUri": PANEL_URI } }))
}

/// The meeting tools, shared by voice-runtime's HTTP server and `voxkite-meeting mcp`.
pub fn definitions() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "meeting_start",
            description: "Start recording a meeting on this Mac: microphone (channel \"me\") and system audio (channel \"others\"), transcribed offline in realtime. Returns the meeting with its id.",
            schema: json!({"type": "object", "properties": {
                "title": {"type": "string", "description": "Meeting title, used for the export file name"},
                "language": {"type": "string", "enum": ["ru", "en", "auto"], "description": "Spoken language; explicit ru or en is more accurate than auto", "default": "ru"}
            }}),
            meta: panel(),
            run: meeting_start,
        },
        ToolDef {
            name: "meeting_stop",
            description: "Stop the running meeting and finalize its transcript. The Markdown export is written, then uploaded to Google Drive in the background.",
            schema: json!({"type": "object", "properties": {}}),
            meta: None,
            run: meeting_stop,
        },
        ToolDef {
            name: "meeting_cancel",
            description: "Cancel the running meeting: stop recording and delete the meeting with its whole transcript. Nothing is exported or uploaded. Use it when a call was recorded automatically by mistake.",
            schema: json!({"type": "object", "properties": {}}),
            meta: None,
            run: meeting_cancel,
        },
        ToolDef {
            name: "list_meetings",
            description: "List recorded meetings, newest first, with status (running, finished, interrupted) and word counts.",
            schema: json!({"type": "object", "properties": {
                "limit": {"type": "integer", "default": 20, "maximum": 200}
            }}),
            meta: None,
            run: |svc, args| list_meetings(svc.store(), args),
        },
        ToolDef {
            name: "get_transcript",
            description: "Transcript of a meeting, including one that is still running: words in order with channel (me/others), audio start/end seconds and seq. Page with offset/limit.",
            schema: json!({"type": "object", "required": ["meeting_id"], "properties": {
                "meeting_id": {"type": "string"},
                "offset": {"type": "integer", "default": 0},
                "limit": {"type": "integer", "default": 500, "maximum": 5000}
            }}),
            meta: panel(),
            run: |svc, args| get_transcript(svc.store(), args),
        },
        ToolDef {
            name: "live_tail",
            description: "Words of a meeting newer than after_seq. Poll with the returned last_seq to follow a running meeting. A word with joins_prev=true continues the previous word on its channel. For the running meeting, draft holds the newest words of each channel, which may still change, and error says why recognition stopped.",
            schema: json!({"type": "object", "required": ["meeting_id"], "properties": {
                "meeting_id": {"type": "string"},
                "after_seq": {"type": "integer", "default": 0},
                "limit": {"type": "integer", "default": 500, "maximum": 5000}
            }}),
            meta: None,
            run: live_tail_with_draft,
        },
    ]
}
