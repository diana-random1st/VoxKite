//! `voxkite-meeting mcp`: the meeting tools, panel and skill over MCP stdio
//! (newline-delimited JSON-RPC), for hosts that start local servers as child
//! processes, such as Claude Desktop. stdout carries only protocol messages;
//! logs go to stderr.
//!
//! Each `tools/call` runs on its own thread: `meeting_start` waits for the ASR
//! models, and the panel keeps polling `live_tail` meanwhile.

use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Result;
use serde_json::{json, Value};

use crate::{surface, tools, MeetingService};

const PROTOCOL_VERSION: &str = "2025-06-18";

type Factory = Box<dyn Fn() -> Result<MeetingService> + Send + Sync>;

struct Server {
    out: Mutex<Box<dyn Write + Send>>,
    factory: Factory,
    svc: OnceLock<Result<Arc<MeetingService>, String>>,
}

impl Server {
    fn send(&self, msg: Value) {
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(out, "{msg}");
        let _ = out.flush();
    }

    /// Opened on first use, so listing tools needs no devices or permissions.
    fn service(&self) -> Result<Arc<MeetingService>, String> {
        self.svc.get_or_init(|| (self.factory)().map(Arc::new).map_err(|e| format!("{e:#}"))).clone()
    }

    fn call_tool(&self, params: &Value) -> Value {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params.get("arguments").cloned().unwrap_or(json!({}));
        let text_err = |msg: String| json!({ "content": [{ "type": "text", "text": msg }], "isError": true });
        let Some(def) = tools::definitions().into_iter().find(|d| d.name == name) else {
            return text_err(format!("Unknown tool: {name}"));
        };
        let svc = match self.service() {
            Ok(s) => s,
            Err(e) => return text_err(format!("meeting service unavailable: {e}")),
        };
        match (def.run)(&svc, &args) {
            Ok(v) => json!({ "content": [{ "type": "text", "text": v.to_string() }] }),
            Err(e) => text_err(format!("{e:#}")),
        }
    }

    fn handle(self: &Arc<Self>, msg: Value) {
        let Some(method) = msg.get("method").and_then(Value::as_str).map(str::to_string) else { return };
        let Some(id) = msg.get("id").cloned() else { return }; // notifications need no answer
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let ok = |result: Value| json!({ "jsonrpc": "2.0", "id": id, "result": result });
        let err = |code: i64, message: String| json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } });
        let reply = match method.as_str() {
            "initialize" => {
                let mut capabilities = surface::capabilities();
                capabilities["tools"] = json!({ "listChanged": false });
                let version = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL_VERSION);
                ok(json!({
                    "protocolVersion": version,
                    "capabilities": capabilities,
                    "serverInfo": { "name": "voxkite-meetings", "version": env!("CARGO_PKG_VERSION") },
                }))
            }
            "ping" => ok(json!({})),
            "tools/list" => {
                ok(json!({ "tools": tools::definitions().iter().map(tools::ToolDef::listing).collect::<Vec<_>>() }))
            }
            "tools/call" => {
                let me = self.clone();
                std::thread::spawn(move || {
                    let result = me.call_tool(&params);
                    me.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
                });
                return;
            }
            m => match surface::handle(m, &params) {
                Some(Ok(result)) => ok(result),
                Some(Err((code, message))) => err(code, message),
                None => err(-32601, format!("Method not found: {m}")),
            },
        };
        self.send(reply);
    }
}

/// Serve until `input` ends. `factory` opens the meeting service on first use.
pub fn serve(
    input: impl BufRead,
    output: Box<dyn Write + Send>,
    factory: impl Fn() -> Result<MeetingService> + Send + Sync + 'static,
) -> Result<()> {
    let server = Arc::new(Server { out: Mutex::new(output), factory: Box::new(factory), svc: OnceLock::new() });
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(msg) => server.handle(msg),
            Err(e) => server.send(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": format!("parse error: {e}") } })),
        }
    }
    // stdin closed: stop a running meeting so its words are finalized.
    if let Some(Ok(svc)) = server.svc.get() {
        if svc.active_meeting().is_some() {
            if let Err(e) = svc.stop() {
                log::error!("could not stop the meeting at shutdown: {e:#}");
            }
            svc.wait_finalized();
        }
    }
    Ok(())
}
