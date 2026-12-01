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

/// Whole words of a meeting (running or finished), paged by word.
pub fn get_transcript(store: &Store, args: &Value) -> Result<Value> {
    let id = arg_str(args, "meeting_id")?;
    let meeting = store.get(id)?.with_context(|| format!("unknown meeting {id}"))?;
    let offset = arg_usize(args, "offset", 0);
    let limit = arg_usize(args, "limit", DEFAULT_LIMIT).min(MAX_LIMIT);
    let words = assemble(&store.words(id, 0, usize::MAX >> 1)?);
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

pub fn meeting_start(svc: &MeetingService, args: &Value) -> Result<Value> {
    let title = args.get("title").and_then(Value::as_str).unwrap_or("Meeting");
    let language = args.get("language").and_then(Value::as_str).unwrap_or("ru");
    Ok(json!({ "meeting": svc.start(title, language)? }))
}

pub fn meeting_stop(svc: &MeetingService, _args: &Value) -> Result<Value> {
    Ok(json!({ "meeting": svc.stop()? }))
}

/// B8: make or remake the summary of a finished meeting with the local LLM.
pub fn summarize_meeting(svc: &MeetingService, args: &Value) -> Result<Value> {
    let id = arg_str(args, "meeting_id")?;
    let m = svc.summarize(id)?;
    Ok(json!({ "meeting_id": m.id, "summary": m.summary }))
}
