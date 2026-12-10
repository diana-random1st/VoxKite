//! Markdown export of a finished meeting: `<date> <title>.md` with YAML front
//! matter, then the transcript as speaker turns (one turn per run of words
//! from the same channel, ordered on the shared audio timeline). A summary,
//! when the meeting has one (B8), goes above the transcript.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::store::{assemble, Channel, Meeting, Word};

fn label(ch: Channel) -> &'static str {
    match ch {
        Channel::Me => "Me",
        Channel::Others => "Others",
    }
}

fn clock(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Words that attach to the previous one without a space.
fn is_punct(w: &str) -> bool {
    w.chars().all(|c| matches!(c, '.' | ',' | '!' | '?' | ':' | ';' | '…' | ')' | '»'))
}

/// The transcript as speaker turns, one per line: `**Me** [00:01:02]: text`.
pub fn turns(pieces: &[Word]) -> String {
    let mut words = assemble(pieces);
    words.sort_by(|a, b| a.audio_start.total_cmp(&b.audio_start).then(a.seq.cmp(&b.seq)));
    let mut out = String::new();
    let mut current: Option<Channel> = None;
    for w in &words {
        if current != Some(w.channel) {
            current = Some(w.channel);
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("**{}** [{}]:", label(w.channel), clock(w.audio_start)));
        }
        if !is_punct(&w.text) {
            out.push(' ');
        }
        out.push_str(&w.text);
    }
    out
}

pub fn render(m: &Meeting, pieces: &[Word]) -> String {
    // JSON strings are valid YAML scalars, so serde_json does the quoting.
    let q = |s: &str| serde_json::to_string(s).unwrap_or_default();
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("title: {}\n", q(&m.title)));
    out.push_str(&format!("start: {}\n", q(&m.started_at)));
    out.push_str(&format!("end: {}\n", q(m.ended_at.as_deref().unwrap_or(""))));
    out.push_str(&format!("language: {}\n", q(&m.language)));
    out.push_str(&format!("meeting_id: {}\n", q(&m.id)));
    if let Some(app) = &m.auto_app {
        out.push_str(&format!("app: {}\n", q(app)));
    }
    if !m.attendees.is_empty() {
        out.push_str("attendees:\n");
        for a in &m.attendees {
            match &a.email {
                Some(e) => out.push_str(&format!("  - name: {}\n    email: {}\n", q(&a.name), q(e))),
                None => out.push_str(&format!("  - name: {}\n", q(&a.name))),
            }
        }
    }
    out.push_str("---\n\n");
    out.push_str(&format!("# {}\n", m.title));
    if let Some(summary) = m.summary.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!("\n## Summary\n\n{summary}\n\n## Transcript\n"));
    }
    let t = turns(pieces);
    if !t.is_empty() {
        out.push('\n');
        out.push_str(&t);
    }
    out.push('\n');
    out
}

fn file_name(m: &Meeting) -> String {
    let date = m.started_at.get(..10).unwrap_or("0000-00-00");
    let title: String = m
        .title
        .chars()
        .map(|c| if c.is_control() || "/\\:*?\"<>|".contains(c) { '-' } else { c })
        .collect();
    let title = title.trim();
    format!("{date} {}", if title.is_empty() { "Meeting" } else { title })
}

/// Re-render an export this crate wrote earlier, in place (B8 adds the summary).
pub fn rewrite(path: &Path, m: &Meeting, pieces: &[Word]) -> Result<()> {
    std::fs::write(path, render(m, pieces)).with_context(|| format!("cannot rewrite {}", path.display()))
}

/// Write the export into `dir`, never overwriting another file.
pub fn write(dir: &Path, m: &Meeting, pieces: &[Word]) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create export directory {}", dir.display()))?;
    let base = file_name(m);
    let mut path = dir.join(format!("{base}.md"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{base} ({n}).md"));
        n += 1;
    }
    std::fs::write(&path, render(m, pieces)).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(path)
}
