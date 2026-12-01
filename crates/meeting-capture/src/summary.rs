//! inv.transcript-local: the transcript goes only to an LLM endpoint on a loopback address.
//!
//! B8: a finished meeting is summarized by a local OpenAI-compatible chat
//! server. The default is Feynt with Qwen3.8-27B; `VOXKITE_LLM_URL` and
//! `VOXKITE_LLM_MODEL` select another local server (LM Studio, Ollama).
//! `Summarizer::new` refuses any URL whose host is not loopback, so no code
//! path can send a transcript off this Mac.

use std::net::IpAddr;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::export;
use crate::store::{Meeting, Word};

pub const DEFAULT_URL: &str = "http://127.0.0.1:19234/v1";
pub const DEFAULT_MODEL: &str = "mlx-community/Qwen3.8-27B-4bit";

/// A long meeting on a 27B model takes minutes; the upload waits that long.
const TIMEOUT: Duration = Duration::from_secs(600);

pub struct Summarizer {
    url: String,
    model: String,
    http: reqwest::blocking::Client,
}

fn is_loopback(url: &str) -> Result<bool> {
    let u = reqwest::Url::parse(url).with_context(|| format!("invalid LLM URL {url:?}"))?;
    let Some(host) = u.host_str() else { return Ok(false) };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    Ok(host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()))
}

impl Summarizer {
    pub fn new(url: &str, model: &str) -> Result<Self> {
        if !is_loopback(url)? {
            bail!("refusing LLM URL {url}: meeting transcripts go only to a loopback address (localhost, 127.0.0.1, ::1)");
        }
        let http = reqwest::blocking::Client::builder()
            .timeout(TIMEOUT)
            .no_proxy()
            .build()
            .context("cannot build the LLM HTTP client")?;
        Ok(Self { url: url.trim_end_matches('/').to_string(), model: model.to_string(), http })
    }

    pub fn from_env() -> Result<Self> {
        let url = std::env::var("VOXKITE_LLM_URL").unwrap_or_else(|_| DEFAULT_URL.into());
        let model = std::env::var("VOXKITE_LLM_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.into());
        Self::new(&url, &model)
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Markdown summary of a meeting transcript, in the meeting language.
    pub fn summarize(&self, m: &Meeting, pieces: &[Word]) -> Result<String> {
        let transcript = export::turns(pieces);
        if transcript.trim().is_empty() {
            bail!("meeting {} has no words to summarize", m.id);
        }
        let body = json!({
            "model": self.model,
            "temperature": 0.2,
            "messages": [
                { "role": "system", "content": system_prompt(&m.language) },
                { "role": "user", "content": format!("Meeting: {}\n\n{transcript}", m.title) },
            ],
        });
        let endpoint = format!("{}/chat/completions", self.url);
        let resp = self
            .http
            .post(&endpoint)
            .json(&body)
            .send()
            .with_context(|| format!("local LLM at {} is not reachable", self.url))?;
        let status = resp.status();
        let v: Value = resp.json().with_context(|| format!("local LLM at {} returned non-JSON", self.url))?;
        if !status.is_success() {
            bail!("local LLM at {} answered {status}: {}", self.url, v);
        }
        let text = v["choices"][0]["message"]["content"]
            .as_str()
            .with_context(|| format!("local LLM at {} returned no message content", self.url))?;
        let text = strip_thinking(text);
        if text.is_empty() {
            bail!("local LLM at {} returned an empty summary", self.url);
        }
        Ok(text)
    }
}

fn system_prompt(language: &str) -> String {
    let (lang, heads) = match language {
        "ru" => ("Russian", "### Кратко, ### Решения, ### Задачи, ### Открытые вопросы"),
        "en" => ("English", "### Overview, ### Decisions, ### Action items, ### Open questions"),
        _ => (
            "the language most of the transcript is in",
            "### Overview, ### Decisions, ### Action items, ### Open questions (translated into that language)",
        ),
    };
    format!(
        "You summarize meeting transcripts. \"Me\" is the person who recorded the meeting; \"Others\" is everyone \
         else on the call. Write in {lang}, as Markdown with exactly these sections: {heads}. The overview is 3 to 6 \
         sentences. Decisions, action items and open questions are bullet lists; give an action item's owner when \
         the transcript names one. Use only what the transcript says. Write \"—\" under a section with nothing in \
         it. Output only the sections."
    )
}

/// Reasoning models may put their thinking before the answer.
fn strip_thinking(text: &str) -> String {
    let t = match text.rfind("</think>") {
        Some(i) => &text[i + "</think>".len()..],
        None => text,
    };
    t.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_hosts_are_accepted() {
        for ok in ["http://127.0.0.1:19234/v1", "http://localhost:1234/v1", "http://[::1]:8080/v1", "http://127.1.2.3/v1"] {
            assert!(Summarizer::new(ok, "m").is_ok(), "{ok}");
        }
        for bad in ["https://api.openai.com/v1", "http://192.168.1.5:1234/v1", "http://localhost.evil.com/v1", "nonsense"] {
            assert!(Summarizer::new(bad, "m").is_err(), "{bad}");
        }
    }

    #[test]
    fn thinking_is_stripped() {
        assert_eq!(strip_thinking("<think>hmm</think>\n### Кратко\nok"), "### Кратко\nok");
        assert_eq!(strip_thinking("  plain "), "plain");
    }
}
