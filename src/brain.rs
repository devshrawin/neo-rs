//! Summarisation, daily digests and question answering over stored memory.

use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::Local;
use regex::Regex;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

use crate::config::Config;
use crate::db;

const STOPWORDS: &[&str] = &[
    "what", "did", "does", "say", "said", "about", "the", "a", "an", "is", "was", "were", "on",
    "in", "at", "to", "of", "for", "and", "or", "who", "when", "where", "how", "why", "me", "my",
    "i", "we", "they", "he", "she", "it", "tell", "show", "find", "any", "all", "with", "that",
    "this", "from",
];

static THINK_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<think>.*?</think>").unwrap());
static FENCE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^```(?:json)?|```$").unwrap());
static JSON_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)\{.*\}").unwrap());
static WORD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\w']+").unwrap());

/// Truncate to at most `max` characters without splitting a UTF-8 character
/// (transcripts are often Hindi, so byte slicing would panic).
pub fn truncate_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

// ------------------------------------------------------------------------- LLM

pub struct Llm {
    base: String,
    model: String,
    key: String,
    http: reqwest::blocking::Client,
}

impl Llm {
    pub fn new(cfg: &Config) -> Self {
        Llm {
            base: cfg.llm_base.trim_end_matches('/').to_string(),
            model: cfg.llm_model.clone(),
            key: cfg.llm_key.clone(),
            http: reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(600))
                .build()
                .expect("building HTTP client"),
        }
    }

    pub fn chat(&self, messages: Value) -> Result<String> {
        let resp = self
            .http
            .post(format!("{}/chat/completions", self.base))
            .bearer_auth(&self.key)
            .json(&json!({
                "model": self.model,
                "messages": messages,
                "temperature": 0.2,
                "max_tokens": 1200,
            }))
            .send()
            .with_context(|| format!("calling LLM at {}", self.base))?;
        let status = resp.status();
        let body: Value = resp.json().context("LLM returned non-JSON")?;
        if !status.is_success() {
            bail!("LLM returned {status}: {body}");
        }
        body["choices"][0]["message"]["content"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow!("unexpected LLM response: {body}"))
    }

    pub fn chat_json(&self, messages: Value) -> Result<Value> {
        parse_json_reply(&self.chat(messages)?)
    }
}

/// Pull a JSON object out of a model reply that may include reasoning tags or
/// Markdown fences.
pub fn parse_json_reply(raw: &str) -> Result<Value> {
    let raw = THINK_RE.replace_all(raw, "");
    let raw = FENCE_RE.replace_all(raw.trim(), "");
    let m = JSON_RE
        .find(raw.trim())
        .ok_or_else(|| anyhow!("No JSON in model output: {}", truncate_chars(&raw, 200)))?;
    Ok(serde_json::from_str(m.as_str())?)
}

// ----------------------------------------------------------------- transcripts

pub fn transcript_for(conn: &Connection, conversation_id: i64, limit: i64) -> Result<String> {
    let mut stmt = conn.prepare(
        "SELECT speaker, started_at, text FROM segments \
         WHERE conversation_id=?1 ORDER BY started_at LIMIT ?2",
    )?;
    let lines = stmt
        .query_map((conversation_id, limit), |r| {
            let speaker: String = r.get(0)?;
            let started: String = r.get(1)?;
            let text: String = r.get(2)?;
            Ok(format!(
                "[{}] {}: {}",
                slice(&started, 11, 16),
                speaker,
                text
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(lines.join("\n"))
}

/// Byte-range slice that never panics (timestamps are ASCII, but be safe).
fn slice(s: &str, start: usize, end: usize) -> &str {
    s.get(start..end.min(s.len())).unwrap_or(s)
}

// --------------------------------------------------------------- summarisation

const SUMMARY_PROMPT: &str = r#"You are summarising a real conversation transcript produced by automatic speech recognition. It may contain errors, code-mixed language (e.g. Hindi-English), and crosstalk. Speaker labels: "me" is the device owner, "others" is everyone on the far end of a call, "room" means the speaker is unknown.

Return ONLY a JSON object, no other text:
{
  "title": "short descriptive title, max 8 words",
  "summary": "2-4 sentences covering what was discussed and decided",
  "actions": ["concrete action item", "..."],
  "notable": ["numbers, dates, names, commitments worth remembering", "..."]
}

If the transcript is too short or is just noise, use the title "Ambient" and empty lists.

Answer in the dominant language of the transcript, but keep the JSON keys in English."#;

fn str_list(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|x| {
                    x.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| x.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Summarise every conversation that has been idle for `idle_minutes`.
/// Returns how many conversations were looked at.
pub fn summarize_pending(conn: &Connection, llm: &Llm, idle_minutes: i64) -> Result<usize> {
    Ok(summarize_pending_report(conn, llm, idle_minutes)?.0)
}

/// Like [`summarize_pending`], also returning the last LLM error, if any.
pub fn summarize_pending_report(
    conn: &Connection,
    llm: &Llm,
    idle_minutes: i64,
) -> Result<(usize, Option<String>)> {
    let mut last_error = None;
    let cutoff = db::fmt_ts(Local::now().naive_local() - chrono::Duration::minutes(idle_minutes));
    let ids: Vec<i64> = conn
        .prepare(
            "SELECT id FROM conversations WHERE status='pending' AND ended_at < ?1 \
             ORDER BY started_at",
        )?
        .query_map([&cutoff], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;

    for &id in &ids {
        let text = transcript_for(conn, id, 400)?;
        if text.chars().count() < 120 {
            conn.execute(
                "UPDATE conversations SET status='skipped', title='Ambient' WHERE id=?1",
                [id],
            )?;
            continue;
        }
        let reply = llm.chat_json(json!([
            {"role": "system", "content": SUMMARY_PROMPT},
            {"role": "user", "content": truncate_chars(&text, 24000)},
        ]));
        match reply {
            Ok(out) => {
                let mut actions = str_list(&out["actions"]);
                actions.extend(
                    str_list(&out["notable"])
                        .into_iter()
                        .map(|n| format!("(note) {n}")),
                );
                let title = out["title"].as_str().unwrap_or("Untitled");
                conn.execute(
                    "UPDATE conversations SET title=?1, summary=?2, actions=?3, status='done' \
                     WHERE id=?4",
                    (
                        title,
                        out["summary"].as_str().unwrap_or(""),
                        serde_json::to_string(&actions)?,
                        id,
                    ),
                )?;
                println!("  #{id} {title}");
            }
            Err(e) => {
                eprintln!("  ! conversation {id}: {e:#}");
                last_error = Some(format!("{e:#}"));
            }
        }
    }
    Ok((ids.len(), last_error))
}

// ---------------------------------------------------------------- daily digest

pub struct ConversationRow {
    pub id: i64,
    pub started_at: String,
    pub ended_at: String,
    pub title: String,
    pub summary: String,
    pub actions: Vec<String>,
}

fn conversation_from_row(r: &rusqlite::Row) -> rusqlite::Result<ConversationRow> {
    let actions: Option<String> = r.get("actions")?;
    Ok(ConversationRow {
        id: r.get("id")?,
        started_at: r
            .get::<_, Option<String>>("started_at")?
            .unwrap_or_default(),
        ended_at: r.get::<_, Option<String>>("ended_at")?.unwrap_or_default(),
        title: r
            .get::<_, Option<String>>("title")?
            .unwrap_or_else(|| "Untitled".into()),
        summary: r.get::<_, Option<String>>("summary")?.unwrap_or_default(),
        actions: actions
            .and_then(|a| serde_json::from_str(&a).ok())
            .unwrap_or_default(),
    })
}

/// Finished conversations for one day (`YYYY-MM-DD`), or the 30 most recent when `day` is `None`.
pub fn list_conversations(conn: &Connection, day: Option<&str>) -> Result<Vec<ConversationRow>> {
    let rows = match day {
        Some(d) => conn
            .prepare(
                "SELECT * FROM conversations WHERE day=?1 AND status='done' ORDER BY started_at",
            )?
            .query_map([d], conversation_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        None => conn
            .prepare(
                "SELECT * FROM conversations WHERE status='done' \
                 ORDER BY started_at DESC LIMIT 30",
            )?
            .query_map([], conversation_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    };
    Ok(rows)
}

pub fn digest(conn: &Connection, llm: &Llm, day: Option<&str>) -> Result<String> {
    let today = Local::now().date_naive().to_string();
    let day = day.unwrap_or(&today);
    let convs = list_conversations(conn, Some(day))?;
    if convs.is_empty() {
        return Ok(format!("Nothing recorded on {day}."));
    }

    let body = convs
        .iter()
        .map(|c| {
            let mut block = format!(
                "{}–{}  {}\n{}\n",
                slice(&c.started_at, 11, 16),
                slice(&c.ended_at, 11, 16),
                c.title,
                c.summary
            );
            block.push_str(
                &c.actions
                    .iter()
                    .map(|a| format!("- {a}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
            block
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    let rolled = llm.chat(json!([
        {"role": "system", "content":
            "Write a short end-of-day brief from these conversation summaries. \
             Structure it as: 'What happened' (3-5 bullets), then \
             'Open action items' (deduplicated, most urgent first), then \
             'Worth remembering' (names, numbers, commitments). Be terse."},
        {"role": "user", "content": truncate_chars(&body, 24000)},
    ]));
    Ok(match rolled {
        Ok(r) => format!(
            "=== {day} ===\n\n{}\n\n--- raw ---\n\n{body}",
            THINK_RE.replace_all(&r, "").trim()
        ),
        Err(e) => format!("=== {day} === (LLM unavailable: {e:#})\n\n{body}"),
    })
}

// ----------------------------------------------------------------------- query

pub fn fts_query(question: &str) -> String {
    let lower = question.to_lowercase();
    WORD_RE
        .find_iter(&lower)
        .map(|m| m.as_str())
        .filter(|w| !STOPWORDS.contains(w) && w.chars().count() > 2)
        .take(12)
        .map(|w| format!("\"{}\"", w.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

pub struct Hit {
    pub conversation_id: Option<i64>,
}

/// Full-text search over transcript segments, best match first. Falls back to
/// the most recent segments when nothing matches.
pub fn search(conn: &Connection, question: &str, limit: i64) -> Result<Vec<Hit>> {
    let query = fts_query(question);
    let mut hits = Vec::new();
    if !query.is_empty() {
        let found = conn
            .prepare(
                "SELECT s.conversation_id FROM segments_fts \
                 JOIN segments s ON s.id = segments_fts.rowid \
                 WHERE segments_fts MATCH ?1 ORDER BY bm25(segments_fts) LIMIT ?2",
            )
            .and_then(|mut st| {
                st.query_map((&query, limit), |r| {
                    Ok(Hit {
                        conversation_id: r.get(0)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
            });
        match found {
            Ok(h) => hits = h,
            Err(e) => eprintln!("  ! full-text search failed ({e}); using recent context"),
        }
    }
    if hits.is_empty() {
        hits = conn
            .prepare("SELECT conversation_id FROM segments ORDER BY started_at DESC LIMIT ?1")?
            .query_map([limit], |r| {
                Ok(Hit {
                    conversation_id: r.get(0)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
    }
    Ok(hits)
}

/// A conversation used as context for an answer.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Source {
    pub id: i64,
    pub started_at: String,
    pub title: String,
}

pub fn ask(conn: &Connection, llm: &Llm, question: &str) -> Result<String> {
    Ok(ask_with_sources(conn, llm, question)?.0)
}

/// Answer a question and return the conversations the answer was drawn from.
pub fn ask_with_sources(
    conn: &Connection,
    llm: &Llm,
    question: &str,
) -> Result<(String, Vec<Source>)> {
    let hits = search(conn, question, 40)?;
    if hits.is_empty() {
        return Ok(("Nothing in memory yet.".into(), vec![]));
    }

    // Up to 6 conversations, in order of best match.
    let mut seen = HashSet::new();
    let conv_ids: Vec<i64> = hits
        .iter()
        .filter_map(|h| h.conversation_id)
        .filter(|id| seen.insert(*id))
        .take(6)
        .collect();

    let mut parts = Vec::new();
    let mut sources = Vec::new();
    for cid in conv_ids {
        let head: Option<(Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT started_at, title FROM conversations WHERE id=?1",
                [cid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (started, title) = head.unwrap_or((None, None));
        let started = started.unwrap_or_default();
        let title = title.unwrap_or_else(|| "Untitled".into());
        parts.push(format!(
            "--- {} | {title} ---\n{}",
            if started.is_empty() {
                "?"
            } else {
                slice(&started, 0, 16)
            },
            transcript_for(conn, cid, 120)?
        ));
        sources.push(Source {
            id: cid,
            started_at: started,
            title,
        });
    }
    if parts.is_empty() {
        return Ok((
            "Nothing in memory yet (transcripts are not grouped into conversations yet; run `neo process`).".into(),
            vec![],
        ));
    }
    let context = parts.join("\n\n");
    let context = truncate_chars(&context, 28000);

    let answer = llm.chat(json!([
        {"role": "system", "content":
            "You answer questions using only the transcript excerpts provided. \
             Transcripts come from speech recognition and may contain errors; \
             read through obvious mistranscriptions. 'me' is the user, 'others' is \
             whoever they were speaking with. Always cite the date and time of the \
             conversation you drew each fact from. If the excerpts do not contain \
             the answer, say so plainly rather than guessing."},
        {"role": "user", "content": format!("Transcripts:\n\n{context}\n\nQuestion: {question}")},
    ]))?;
    Ok((
        THINK_RE.replace_all(&answer, "").trim().to_string(),
        sources,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_query_drops_stopwords_and_short_words() {
        assert_eq!(
            fts_query("What did the client say about pricing?"),
            "\"client\" OR \"pricing\""
        );
        assert_eq!(fts_query("who is it"), "");
    }

    #[test]
    fn fts_query_keeps_hindi_words() {
        // Same rule as the Python version: words longer than 2 characters
        // (combining vowel signs count as characters).
        assert_eq!(fts_query("चाबियां कहाँ हैं"), "\"चाबियां\" OR \"कहाँ\" OR \"हैं\"");
    }

    #[test]
    fn parse_json_reply_handles_fences_and_think_tags() {
        let raw = "<think>hmm {not json}</think>\n```json\n{\"title\": \"Pricing call\", \"actions\": []}\n```";
        let v = parse_json_reply(raw).unwrap();
        assert_eq!(v["title"], "Pricing call");
    }

    #[test]
    fn truncate_chars_is_utf8_safe() {
        assert_eq!(truncate_chars("नमस्ते", 2), "नम");
        assert_eq!(truncate_chars("abc", 10), "abc");
    }
}
