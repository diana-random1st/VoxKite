//! Markdown export of a finished meeting: `<date> <title>.md` with YAML front
//! matter, then the transcript as speaker turns (one turn per run of words
//! from the same channel, ordered on the shared audio timeline).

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

pub fn render(m: &Meeting, pieces: &[Word]) -> String {
    let mut words = assemble(pieces);
    words.sort_by(|a, b| a.audio_start.total_cmp(&b.audio_start).then(a.seq.cmp(&b.seq)));

    // JSON strings are valid YAML scalars, so serde_json does the quoting.
    let q = |s: &str| serde_json::to_string(s).unwrap_or_default();
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("title: {}\n", q(&m.title)));
    out.push_str(&format!("start: {}\n", q(&m.started_at)));
    out.push_str(&format!("end: {}\n", q(m.ended_at.as_deref().unwrap_or(""))));
    out.push_str(&format!("language: {}\n", q(&m.language)));
    out.push_str(&format!("meeting_id: {}\n", q(&m.id)));
    out.push_str("---\n\n");
    out.push_str(&format!("# {}\n", m.title));

    let mut current: Option<Channel> = None;
    for w in &words {
        if current != Some(w.channel) {
            current = Some(w.channel);
            out.push_str(&format!("\n**{}** [{}]:", label(w.channel), clock(w.audio_start)));
        }
        if !is_punct(&w.text) {
            out.push(' ');
        }
        out.push_str(&w.text);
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
