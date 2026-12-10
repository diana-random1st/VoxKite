//! Meeting MCP tools (feat.voxkite.meeting-capture): meeting_start,
//! meeting_stop, meeting_cancel, list_meetings, get_transcript, live_tail,
//! plus the meeting panel (MCP Apps) and the voxkite-meetings skill. The logic
//! lives in
//! `meeting_capture::tools`; this module only adapts it to the `Tool` trait.
//! Capture runs inside this process, so the OS permissions (microphone,
//! system audio recording) are those of whatever launched voice-runtime.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use meeting_capture::{tools, MeetingService};
use serde_json::Value;

use super::tools::{Tool, ToolContext};

fn err(msg: String) -> Value {
    tools::error_result(msg)
}

fn service() -> Result<Arc<MeetingService>, String> {
    static SVC: OnceLock<Result<Arc<MeetingService>, String>> = OnceLock::new();
    SVC.get_or_init(|| MeetingService::open_default().map(Arc::new).map_err(|e| format!("{e:#}"))).clone()
}

/// B14: record calls automatically in this process unless
/// VOXKITE_AUTO_MEETINGS=0. Uses the same service as the meeting tools, so
/// meeting_stop and meeting_cancel act on an auto meeting.
pub fn spawn_auto_watcher() {
    if std::env::var("VOXKITE_AUTO_MEETINGS").as_deref() == Ok("0") {
        log::info!("auto meetings are off (VOXKITE_AUTO_MEETINGS=0)");
        return;
    }
    let started = service().map_err(anyhow::Error::msg).and_then(meeting_capture::auto::spawn);
    if let Err(e) = started {
        log::error!("auto meetings are off: {e:#}");
    }
}


/// Run a (possibly blocking) tool function off the async runtime.
async fn run(f: fn(&MeetingService, &Value) -> anyhow::Result<Value>, args: &Value) -> Value {
    let svc = match service() {
        Ok(s) => s,
        Err(e) => return err(format!("meeting service unavailable: {e}")),
    };
    let args = args.clone();
    match tokio::task::spawn_blocking(move || f(&svc, &args)).await {
        Ok(res) => tools::call_result(res),
        Err(e) => err(format!("meeting tool panicked: {e}")),
    }
}

/// A meeting tool from `meeting_capture::tools::definitions`.
struct MeetingTool(tools::ToolDef);

#[async_trait]
impl Tool for MeetingTool {
    fn name(&self) -> &'static str {
        self.0.name
    }
    fn description(&self) -> &'static str {
        self.0.description
    }
    fn input_schema(&self) -> Value {
        self.0.schema.clone()
    }
    fn meta(&self) -> Option<Value> {
        self.0.meta.clone()
    }
    async fn execute(&self, args: &Value, _ctx: &ToolContext) -> Value {
        run(self.0.run, args).await
    }
}

/// The meeting tools, for the registry in `mcp::tools`.
pub fn all() -> Vec<Box<dyn Tool>> {
    tools::definitions().into_iter().map(|d| Box::new(MeetingTool(d)) as Box<dyn Tool>).collect()
}

/// MCP Apps panel and skills (B9): `resources/list`, `resources/read`,
/// `skills/list`, `skills/get`. None for any other method.
pub fn handle_surface(method: &str, params: &Value) -> Option<Result<Value, (i64, String)>> {
    meeting_capture::surface::handle(method, params)
}
