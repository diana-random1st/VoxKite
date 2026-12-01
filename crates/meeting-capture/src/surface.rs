//! B9: the meeting panel (MCP Apps, SEP-1865) and the voxkite-meetings skill
//! (Skills over MCP, SEP-2640), as transport-free JSON-RPC handlers. Both the
//! HTTP server in voice-runtime and `voxkite-meeting mcp` route
//! `resources/list`, `resources/read`, `skills/list` and `skills/get` here.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::tools::PANEL_URI;

pub const UI_MIME: &str = "text/html;profile=mcp-app";
pub const UI_EXTENSION: &str = "io.modelcontextprotocol/ui";
pub const SKILLS_EXTENSION: &str = "io.modelcontextprotocol/skills";

const PANEL_HTML: &str = include_str!("../assets/meeting-panel.html");

/// Files of each served skill: (uri, MIME type, bytes). SKILL.md first.
const SKILL_FILES: &[(&str, &str, &str)] = &[(
    "skill://voxkite-meetings/SKILL.md",
    "text/markdown",
    include_str!("../assets/skills/voxkite-meetings/SKILL.md"),
)];

/// How long a client may cache skill listings: they change only with a release.
const SKILL_TTL_MS: u64 = 3_600_000;

pub const INVALID_PARAMS: i64 = -32602;

/// `capabilities` entries a server adds for this surface.
pub fn capabilities() -> Value {
    json!({
        "resources": { "listChanged": false },
        "extensions": { SKILLS_EXTENSION: {} },
    })
}

fn digest(bytes: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes.as_bytes()))
}

/// `name` and `description` from the SKILL.md front matter.
fn frontmatter(md: &str) -> Value {
    let mut fm = serde_json::Map::new();
    let mut lines = md.lines();
    if lines.next() == Some("---") {
        for line in lines.take_while(|l| *l != "---") {
            if let Some((k, v)) = line.split_once(':') {
                fm.insert(k.trim().to_string(), Value::String(v.trim().to_string()));
            }
        }
    }
    Value::Object(fm)
}

fn skill_entry(skill_md_uri: &str) -> Option<Value> {
    let root = skill_md_uri.strip_suffix("/SKILL.md")?;
    let (_, _, md) = SKILL_FILES.iter().find(|(u, _, _)| *u == skill_md_uri)?;
    let resources: Vec<Value> = SKILL_FILES
        .iter()
        .filter(|(u, _, _)| u.starts_with(&format!("{root}/")))
        .map(|(u, _, b)| json!({ "uri": u, "digest": digest(b), "size": b.len() }))
        .collect();
    Some(json!({ "uri": skill_md_uri, "frontmatter": frontmatter(md), "resources": resources }))
}

fn uri_param(params: &Value) -> Result<&str, (i64, String)> {
    params.get("uri").and_then(Value::as_str).ok_or((INVALID_PARAMS, "missing string parameter \"uri\"".into()))
}

/// Handle a surface method; None when `method` is not one of them.
pub fn handle(method: &str, params: &Value) -> Option<Result<Value, (i64, String)>> {
    Some(match method {
        "resources/list" => {
            let mut resources = vec![json!({
                "uri": PANEL_URI,
                "name": "meeting-panel",
                "description": "Live transcript, stop button and summary of a VoxKite meeting (MCP App)",
                "mimeType": UI_MIME,
            })];
            resources.extend(SKILL_FILES.iter().map(|(u, mime, _)| json!({ "uri": u, "name": u, "mimeType": mime })));
            Ok(json!({ "resources": resources }))
        }
        "resources/read" => uri_param(params).and_then(|uri| {
            if uri == PANEL_URI {
                return Ok(json!({ "contents": [{
                    "uri": PANEL_URI,
                    "mimeType": UI_MIME,
                    "text": PANEL_HTML,
                    "_meta": { "ui": { "prefersBorder": true } },
                }] }));
            }
            SKILL_FILES
                .iter()
                .find(|(u, _, _)| *u == uri)
                .map(|(u, mime, b)| json!({ "contents": [{ "uri": u, "mimeType": mime, "text": b }] }))
                .ok_or((INVALID_PARAMS, format!("No resource is served at {uri}")))
        }),
        "skills/list" => {
            let skills: Vec<Value> = SKILL_FILES
                .iter()
                .filter(|(u, _, _)| u.ends_with("/SKILL.md"))
                .filter_map(|(u, _, _)| skill_entry(u))
                .collect();
            Ok(json!({ "resultType": "complete", "skills": skills, "ttlMs": SKILL_TTL_MS, "cacheScope": "public" }))
        }
        "skills/get" => uri_param(params).and_then(|uri| {
            skill_entry(uri)
                .map(|skill| json!({ "resultType": "complete", "skill": skill, "ttlMs": SKILL_TTL_MS, "cacheScope": "public" }))
                .ok_or((INVALID_PARAMS, format!("No skill is served at {uri}")))
        }),
        _ => return None,
    })
}
