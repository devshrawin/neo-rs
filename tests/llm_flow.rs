//! Summarise, digest and ask against a fake OpenAI-compatible server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use neo::brain::{self, Llm};
use neo::config::Config;
use neo::{db, transcribe};
use serde_json::{Value, json};

/// Starts a tiny HTTP server that answers `/chat/completions`. Returns its base
/// URL and a log of every request body it received.
fn mock_llm() -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            let req: Value = serde_json::from_slice(&body).unwrap();
            let system = req["messages"][0]["content"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let user = req["messages"][1]["content"]
                .as_str()
                .unwrap_or("")
                .to_string();
            log2.lock().unwrap().push(req);

            let content = if system.contains("Return ONLY a JSON object") {
                "<think>planning</think>```json\n{\"title\": \"Quotation follow-up\", \
                 \"summary\": \"Ravi agreed to send the quotation.\", \
                 \"actions\": [\"Ravi sends quotation by Friday\"], \
                 \"notable\": [\"Price 4 lakh\"]}\n```"
                    .to_string()
            } else if system.contains("end-of-day brief") {
                "What happened: quotation discussed.".to_string()
            } else {
                format!("ANSWER from {} chars of context", user.chars().count())
            };
            let resp = json!({"choices": [{"message": {"role": "assistant", "content": content}}]})
                .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp.len(),
                resp
            )
            .unwrap();
        }
    });
    (base, log)
}

fn cfg(base: &str) -> Config {
    let mut c = Config::from_env();
    c.llm_base = base.to_string();
    c.llm_model = "test-model".into();
    c.llm_key = "test-key".into();
    c.idle_minutes = 5;
    c
}

fn seed(conn: &rusqlite::Connection) {
    let lines = [
        (
            "2026-11-20T10:00:00",
            "mic",
            "me",
            "Ravi, can you send the quotation for the dashboard project?",
        ),
        (
            "2026-11-20T10:00:20",
            "system",
            "others",
            "Yes, I will send the quotation by Friday, the price is four lakh.",
        ),
        (
            "2026-11-20T10:01:00",
            "mic",
            "me",
            "Great, and please include the maintenance cost separately.",
        ),
        (
            "2026-11-20T10:30:00",
            "room",
            "room",
            "Lunch order: two dosas.",
        ),
    ];
    for (at, src, spk, text) in lines {
        conn.execute(
            "INSERT INTO segments(chunk_id, source, speaker, started_at, text) VALUES (1,?1,?2,?3,?4)",
            (src, spk, at, text),
        )
        .unwrap();
    }
}

#[test]
fn summarize_digest_and_ask() {
    let (base, log) = mock_llm();
    let cfg = cfg(&base);
    let llm = Llm::new(&cfg);
    let conn = db::connect_memory().unwrap();
    seed(&conn);

    // Two conversations: 10:00-10:01 and 10:30 (gap > 5 min).
    assert_eq!(transcribe::group_conversations(&conn).unwrap(), 2);

    // The long one is summarised; the short lunch one is skipped as ambient.
    assert_eq!(
        brain::summarize_pending(&conn, &llm, cfg.idle_minutes).unwrap(),
        2
    );
    let rows: Vec<(String, String, Option<String>)> = conn
        .prepare("SELECT status, title, actions FROM conversations ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows[0].0, "done");
    assert_eq!(rows[0].1, "Quotation follow-up");
    let actions: Vec<String> = serde_json::from_str(rows[0].2.as_ref().unwrap()).unwrap();
    assert_eq!(
        actions,
        vec!["Ravi sends quotation by Friday", "(note) Price 4 lakh"]
    );
    assert_eq!(
        (rows[1].0.as_str(), rows[1].1.as_str()),
        ("skipped", "Ambient")
    );

    // The request carried the model, key-auth body and the transcript.
    {
        let log = log.lock().unwrap();
        assert_eq!(log[0]["model"], "test-model");
        let user = log[0]["messages"][1]["content"].as_str().unwrap();
        assert!(user.contains("[10:00] me: Ravi, can you send the quotation"));
        assert!(user.contains("[10:00] others: Yes, I will send"));
    }

    // Digest for that day includes the rolled-up brief and the raw summaries.
    let d = brain::digest(&conn, &llm, Some("2026-11-20")).unwrap();
    assert!(d.starts_with("=== 2026-11-20 ==="));
    assert!(d.contains("What happened: quotation discussed."));
    assert!(d.contains("10:00–10:01  Quotation follow-up"));
    assert!(d.contains("- Ravi sends quotation by Friday"));
    assert_eq!(
        brain::digest(&conn, &llm, Some("2026-01-01")).unwrap(),
        "Nothing recorded on 2026-01-01."
    );

    // Ask: full-text search finds the quotation conversation and sends it as context.
    let a = brain::ask(&conn, &llm, "who promised to send the quotation?").unwrap();
    assert!(a.starts_with("ANSWER from"), "{a}");
    let log = log.lock().unwrap();
    let ctx = log.last().unwrap()["messages"][1]["content"]
        .as_str()
        .unwrap();
    assert!(ctx.contains("--- 2026-11-20T10:00 | Quotation follow-up ---"));
    assert!(ctx.contains("Question: who promised to send the quotation?"));
    assert!(
        !ctx.contains("dosas"),
        "unrelated conversation should not be sent"
    );
}

#[test]
fn ask_with_empty_memory() {
    let (base, _) = mock_llm();
    let conn = db::connect_memory().unwrap();
    let a = brain::ask(&conn, &Llm::new(&cfg(&base)), "anything?").unwrap();
    assert_eq!(a, "Nothing in memory yet.");
}

#[test]
fn llm_down_is_reported_not_fatal_for_digest() {
    let conn = db::connect_memory().unwrap();
    seed(&conn);
    transcribe::group_conversations(&conn).unwrap();
    conn.execute(
        "UPDATE conversations SET status='done', title='T', summary='S'",
        [],
    )
    .unwrap();
    // Nothing listens on port 9.
    let llm = Llm::new(&cfg("http://127.0.0.1:9/v1"));
    let d = brain::digest(&conn, &llm, Some("2026-11-20")).unwrap();
    assert!(d.contains("(LLM unavailable"), "{d}");
    assert!(d.contains("T\nS"));
}
