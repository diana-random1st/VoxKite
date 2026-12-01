//! MCP Tasks (protocol 2025-11-25, experimental) for long tool calls.
//!
//! A `tools/call` with a `task` parameter on a tool whose `task_support` is
//! set returns a task at once, and the tool runs on its own thread. The client
//! polls `tasks/get` and fetches the tool result with `tasks/result`. Only
//! `summarize_meeting` takes minutes (the local LLM), so only it opts in.
//!
//! Tasks live in this process's memory: a restart loses them, and the summary
//! itself is kept in the store anyway. Task ids are random UUIDs. There is no
//! caller identity on stdio or the loopback HTTP server, so `tasks/list` is
//! not offered: it would show every task to every client.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::surface::INVALID_PARAMS;

pub const DEFAULT_TTL_MS: u64 = 3_600_000;
pub const MAX_TTL_MS: u64 = 86_400_000;
const POLL_INTERVAL_MS: u64 = 5_000;

/// `capabilities.tasks` a server declares.
pub fn capability() -> Value {
    json!({ "cancel": {}, "requests": { "tools": { "call": {} } } })
}

#[derive(Clone)]
struct Entry {
    status: &'static str,
    message: String,
    created_at: String,
    updated_at: String,
    created: Instant,
    ttl_ms: u64,
    result: Option<Value>,
}

impl Entry {
    fn terminal(&self) -> bool {
        matches!(self.status, "completed" | "failed" | "cancelled")
    }

    fn json(&self, id: &str) -> Value {
        json!({
            "taskId": id,
            "status": self.status,
            "statusMessage": self.message,
            "createdAt": self.created_at,
            "lastUpdatedAt": self.updated_at,
            "ttl": self.ttl_ms,
            "pollInterval": POLL_INTERVAL_MS,
        })
    }
}

#[derive(Default)]
pub struct Tasks {
    entries: Mutex<HashMap<String, Entry>>,
    done: Condvar,
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

impl Tasks {
    /// The tasks of this process.
    pub fn global() -> &'static Arc<Tasks> {
        static TASKS: OnceLock<Arc<Tasks>> = OnceLock::new();
        TASKS.get_or_init(|| Arc::new(Tasks::default()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start `work` (which returns a `CallToolResult`) as a task and return the
    /// `CreateTaskResult`. `task` is the request's `task` parameter.
    pub fn spawn(self: &Arc<Self>, task: &Value, message: &str, work: impl FnOnce() -> Value + Send + 'static) -> Value {
        let ttl_ms = task.get("ttl").and_then(Value::as_u64).unwrap_or(DEFAULT_TTL_MS).min(MAX_TTL_MS);
        let id = uuid::Uuid::new_v4().to_string();
        let t = now();
        let entry = Entry {
            status: "working",
            message: message.to_string(),
            created_at: t.clone(),
            updated_at: t,
            created: Instant::now(),
            ttl_ms,
            result: None,
        };
        let created = entry.json(&id);
        {
            let mut map = self.lock();
            map.retain(|_, e| e.created.elapsed() < Duration::from_millis(e.ttl_ms));
            map.insert(id.clone(), entry);
        }
        let me = self.clone();
        std::thread::spawn(move || {
            let result = work();
            let failed = result.get("isError").and_then(Value::as_bool).unwrap_or(false);
            let mut map = me.lock();
            if let Some(e) = map.get_mut(&id) {
                // A cancelled task stays cancelled, whatever the work returned.
                if !e.terminal() {
                    e.status = if failed { "failed" } else { "completed" };
                    e.message = if failed { "The tool returned an error.".into() } else { "Done.".into() };
                    e.updated_at = now();
                    e.result = Some(result);
                }
            }
            me.done.notify_all();
        });
        json!({
            "task": created,
            "_meta": { "io.modelcontextprotocol/model-immediate-response":
                format!("{message} This takes a few minutes; the result arrives when the task completes.") },
        })
    }

    fn find(&self, params: &Value) -> Result<(String, Entry), (i64, String)> {
        let id = params.get("taskId").and_then(Value::as_str).unwrap_or("");
        let map = self.lock();
        match map.get(id) {
            Some(e) if e.created.elapsed() < Duration::from_millis(e.ttl_ms) => Ok((id.to_string(), e.clone())),
            Some(_) => Err((INVALID_PARAMS, "Failed to retrieve task: Task has expired".into())),
            None => Err((INVALID_PARAMS, "Failed to retrieve task: Task not found".into())),
        }
    }

    /// `tasks/get`, `tasks/result` and `tasks/cancel`; None for other methods.
    /// `tasks/result` blocks until the task ends: call it off any event loop.
    pub fn handle(&self, method: &str, params: &Value) -> Option<Result<Value, (i64, String)>> {
        Some(match method {
            "tasks/get" => self.find(params).map(|(id, e)| e.json(&id)),
            "tasks/result" => self.result(params),
            "tasks/cancel" => self.cancel(params),
            _ => return None,
        })
    }

    fn result(&self, params: &Value) -> Result<Value, (i64, String)> {
        let (id, _) = self.find(params)?;
        let mut map = self.lock();
        loop {
            let Some(e) = map.get(&id) else {
                return Err((INVALID_PARAMS, "Failed to retrieve task: Task not found".into()));
            };
            if e.terminal() {
                let mut result = e.result.clone().unwrap_or_else(|| {
                    json!({ "content": [{ "type": "text", "text": "The task was cancelled." }], "isError": true })
                });
                result["_meta"]["io.modelcontextprotocol/related-task"] = json!({ "taskId": id });
                return Ok(result);
            }
            map = self.done.wait(map).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn cancel(&self, params: &Value) -> Result<Value, (i64, String)> {
        let (id, _) = self.find(params)?;
        let mut map = self.lock();
        let e = map.get_mut(&id).ok_or((INVALID_PARAMS, "Failed to retrieve task: Task not found".to_string()))?;
        if e.terminal() {
            return Err((INVALID_PARAMS, format!("Cannot cancel task: already in terminal status '{}'", e.status)));
        }
        // The LLM call cannot be interrupted; its result is discarded.
        e.status = "cancelled";
        e.message = "The task was cancelled by request.".into();
        e.updated_at = now();
        let out = e.json(&id);
        drop(map);
        self.done.notify_all();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(v: &Value) -> &str {
        v["content"][0]["text"].as_str().unwrap_or("")
    }

    #[test]
    fn a_task_runs_in_the_background_and_returns_the_tool_result() {
        let tasks = Arc::new(Tasks::default());
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let created = tasks.spawn(&json!({ "ttl": 1000 }), "Summarizing.", move || {
            rx.recv().ok();
            json!({ "content": [{ "type": "text", "text": "summary" }] })
        });
        let id = created["task"]["taskId"].as_str().unwrap().to_string();
        assert_eq!(created["task"]["status"], "working");
        assert_eq!(created["task"]["ttl"], 1000);
        let p = json!({ "taskId": id });
        assert_eq!(tasks.handle("tasks/get", &p).unwrap().unwrap()["status"], "working");
        tx.send(()).unwrap();
        let result = tasks.handle("tasks/result", &p).unwrap().unwrap();
        assert_eq!(text(&result), "summary");
        assert_eq!(result["_meta"]["io.modelcontextprotocol/related-task"]["taskId"], id.as_str());
        assert_eq!(tasks.handle("tasks/get", &p).unwrap().unwrap()["status"], "completed");
        assert!(tasks.handle("tasks/cancel", &p).unwrap().is_err(), "a finished task cannot be cancelled");
    }

    #[test]
    fn a_tool_error_fails_the_task_and_cancel_wins_over_a_late_result() {
        let tasks = Arc::new(Tasks::default());
        let failed = tasks.spawn(&json!({}), "x", || json!({ "content": [{ "type": "text", "text": "LLM down" }], "isError": true }));
        let p = json!({ "taskId": failed["task"]["taskId"] });
        assert_eq!(text(&tasks.handle("tasks/result", &p).unwrap().unwrap()), "LLM down");
        assert_eq!(tasks.handle("tasks/get", &p).unwrap().unwrap()["status"], "failed");

        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let slow = tasks.spawn(&json!({}), "x", move || {
            rx.recv().ok();
            json!({ "content": [{ "type": "text", "text": "late" }] })
        });
        let p = json!({ "taskId": slow["task"]["taskId"] });
        assert_eq!(tasks.handle("tasks/cancel", &p).unwrap().unwrap()["status"], "cancelled");
        tx.send(()).unwrap();
        assert!(tasks.handle("tasks/result", &p).unwrap().unwrap()["isError"].as_bool().unwrap());
        assert_eq!(tasks.handle("tasks/get", &p).unwrap().unwrap()["status"], "cancelled");
        let unknown = tasks.handle("tasks/get", &json!({ "taskId": "nope" })).unwrap();
        assert_eq!(unknown.unwrap_err().0, INVALID_PARAMS);
    }
}
