//! Read-side queries shaped for the desktop app. Everything here is serialisable
//! so it can go straight to the UI.

use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;

use crate::db;

#[derive(Debug, Serialize, Default)]
pub struct Counts {
    pub chunks_pending: i64,
    pub chunks_failed: i64,
    pub segments: i64,
    pub conversations: i64,
    pub summaries_pending: i64,
}

pub fn counts(conn: &Connection) -> Result<Counts> {
    let q = |sql: &str| db::count(conn, sql);
    Ok(Counts {
        chunks_pending: q("SELECT COUNT(*) FROM chunks WHERE status='pending'")?,
        chunks_failed: q("SELECT COUNT(*) FROM chunks WHERE status='error'")?,
        segments: q("SELECT COUNT(*) FROM segments")?,
        conversations: q("SELECT COUNT(*) FROM conversations WHERE status!='skipped'")?,
        summaries_pending: q("SELECT COUNT(*) FROM conversations WHERE status='pending'")?,
    })
}

#[derive(Debug, Serialize)]
pub struct Day {
    /// YYYY-MM-DD
    pub day: String,
    pub conversations: i64,
}

/// Days that have at least one real (non-ambient) conversation, newest first.
pub fn days(conn: &Connection) -> Result<Vec<Day>> {
    let mut st = conn.prepare(
        "SELECT day, COUNT(*) FROM conversations WHERE status!='skipped' \
         GROUP BY day ORDER BY day DESC",
    )?;
    let rows = st
        .query_map([], |r| {
            Ok(Day {
                day: r.get(0)?,
                conversations: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

#[derive(Debug, Serialize)]
pub struct Card {
    pub id: i64,
    pub started_at: String,
    pub ended_at: String,
    /// `None` until summarised.
    pub title: Option<String>,
    pub summary: Option<String>,
    pub actions: Vec<String>,
    /// pending | done
    pub status: String,
    pub lines: i64,
    /// Distinct speaker labels in the conversation: me, others, room.
    pub speakers: Vec<String>,
    /// First words of the transcript, shown while there is no summary yet.
    pub preview: String,
}

/// Conversations for one day, oldest first. Ambient (skipped) ones are left out.
pub fn day(conn: &Connection, day: &str) -> Result<Vec<Card>> {
    let mut st = conn.prepare(
        "SELECT c.id, c.started_at, c.ended_at, c.title, c.summary, c.actions, c.status, \
                (SELECT COUNT(*) FROM segments s WHERE s.conversation_id=c.id), \
                (SELECT GROUP_CONCAT(DISTINCT s.speaker) FROM segments s WHERE s.conversation_id=c.id), \
                (SELECT GROUP_CONCAT(text, ' ') FROM (SELECT text FROM segments s \
                    WHERE s.conversation_id=c.id ORDER BY started_at LIMIT 4)) \
         FROM conversations c WHERE c.day=?1 AND c.status!='skipped' ORDER BY c.started_at",
    )?;
    let rows = st
        .query_map([day], |r| {
            let actions: Option<String> = r.get(5)?;
            let speakers: Option<String> = r.get(8)?;
            let preview: Option<String> = r.get(9)?;
            Ok(Card {
                id: r.get(0)?,
                started_at: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                ended_at: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                title: r.get(3)?,
                summary: r.get(4)?,
                actions: actions
                    .and_then(|a| serde_json::from_str(&a).ok())
                    .unwrap_or_default(),
                status: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                lines: r.get(7)?,
                speakers: speakers
                    .map(|s| s.split(',').map(str::to_string).collect())
                    .unwrap_or_default(),
                preview: crate::brain::truncate_chars(&preview.unwrap_or_default(), 220)
                    .to_string(),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

#[derive(Debug, Serialize)]
pub struct Line {
    pub speaker: String,
    pub at: String,
    pub text: String,
}

pub fn transcript(conn: &Connection, conversation_id: i64) -> Result<Vec<Line>> {
    let mut st = conn.prepare(
        "SELECT speaker, started_at, text FROM segments WHERE conversation_id=?1 \
         ORDER BY started_at, id",
    )?;
    let rows = st
        .query_map([conversation_id], |r| {
            Ok(Line {
                speaker: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                at: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                text: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_cards_and_transcript() {
        let conn = db::connect_memory().unwrap();
        for (at, spk, text) in [
            ("2026-11-28T10:00:00", "me", "Send the quotation"),
            ("2026-11-28T10:00:10", "others", "By Friday"),
            ("2026-11-28T15:00:00", "room", "ambient noise"),
        ] {
            conn.execute(
                "INSERT INTO segments(chunk_id, source, speaker, started_at, text) VALUES (1,'x',?1,?2,?3)",
                (spk, at, text),
            )
            .unwrap();
        }
        crate::transcribe::group_conversations(&conn).unwrap();
        conn.execute(
            "UPDATE conversations SET status='skipped', title='Ambient' WHERE started_at LIKE '%15:00%'",
            [],
        )
        .unwrap();

        let days = days(&conn).unwrap();
        assert_eq!(days.len(), 1);
        assert_eq!(days[0].conversations, 1);

        let cards = day(&conn, "2026-11-28").unwrap();
        assert_eq!(cards.len(), 1);
        let c = &cards[0];
        assert_eq!(c.lines, 2);
        assert_eq!(c.status, "pending");
        assert!(c.title.is_none());
        assert_eq!(c.preview, "Send the quotation By Friday");
        let mut sp = c.speakers.clone();
        sp.sort();
        assert_eq!(sp, vec!["me", "others"]);

        let t = transcript(&conn, c.id).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t[1].speaker, "others");

        let n = counts(&conn).unwrap();
        assert_eq!(
            (n.segments, n.conversations, n.summaries_pending),
            (3, 1, 1)
        );
    }
}
