//! Transcribes pending audio chunks and groups segments into conversations.

use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::{Duration, NaiveDateTime};
use rusqlite::Connection;
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperVadParams,
};

use crate::db;

/// A silence gap longer than this starts a new conversation.
pub const GAP_MINUTES: i64 = 5;

pub fn speaker_for(source: &str) -> &str {
    match source {
        "mic" => "me",
        "system" => "others",
        "room" => "room",
        other => other,
    }
}

pub struct Transcriber {
    ctx: WhisperContext,
    vad_model: String,
    language: Option<String>,
    threads: i32,
}

pub struct Segment {
    /// Seconds from the start of the audio.
    pub start: f32,
    pub text: String,
}

impl Transcriber {
    pub fn load(model: &Path, vad_model: &Path, language: Option<String>) -> Result<Self> {
        eprintln!(
            "Loading Whisper model {} ({})...",
            model.display(),
            if cfg!(target_os = "macos") {
                "GPU"
            } else {
                "CPU"
            }
        );
        whisper_rs::install_logging_hooks();
        let mut params = WhisperContextParameters::default();
        // Metal on macOS; CPU elsewhere (no GPU build on Windows/Linux).
        params.use_gpu(cfg!(target_os = "macos"));
        let ctx = WhisperContext::new_with_params(model, params)
            .with_context(|| format!("loading {}", model.display()))?;
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(8);
        Ok(Transcriber {
            ctx,
            vad_model: vad_model.to_string_lossy().into_owned(),
            language,
            threads: threads as i32,
        })
    }

    /// Transcribe 16 kHz mono samples in [-1, 1].
    pub fn transcribe(&self, samples: &[f32]) -> Result<Vec<Segment>> {
        let mut state = self.ctx.create_state()?;
        // beam_size=1 in faster-whisper is greedy decoding.
        let mut p = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        p.set_n_threads(self.threads);
        p.set_language(Some(self.language.as_deref().unwrap_or("auto")));
        p.set_print_special(false);
        p.set_print_progress(false);
        p.set_print_realtime(false);
        p.set_print_timestamps(false);
        p.set_suppress_blank(true);
        // Skip silence before decoding, like faster-whisper's vad_filter.
        p.set_vad_model_path(Some(&self.vad_model));
        let mut vad = WhisperVadParams::new();
        vad.set_min_silence_duration(700);
        p.set_vad_params(vad);
        p.enable_vad(true);

        state.full(p, samples)?;
        let mut out = Vec::new();
        for seg in state.as_iter() {
            let text = seg.to_str_lossy()?.trim().to_string();
            out.push(Segment {
                start: seg.start_timestamp() as f32 / 100.0,
                text,
            });
        }
        Ok(out)
    }
}

/// Read a WAV file as 16 kHz mono f32. Neo writes 16-bit PCM; anything else is rejected.
pub fn read_wav_16k_mono(path: &Path) -> Result<Vec<f32>> {
    let reader =
        hound::WavReader::open(path).with_context(|| format!("opening {}", path.display()))?;
    let spec = reader.spec();
    if spec.sample_rate != 16000 || spec.channels != 1 {
        bail!(
            "expected 16 kHz mono, got {} Hz / {} ch",
            spec.sample_rate,
            spec.channels
        );
    }
    match spec.sample_format {
        hound::SampleFormat::Int => reader
            .into_samples::<i16>()
            .map(|s| Ok(s? as f32 / 32768.0))
            .collect(),
        hound::SampleFormat::Float => reader.into_samples::<f32>().map(|s| Ok(s?)).collect(),
    }
}

struct PendingChunk {
    id: i64,
    path: String,
    source: String,
    started_at: String,
}

/// Transcribe every pending chunk. Returns the number of chunks looked at.
pub fn transcribe_pending(conn: &Connection, t: &Transcriber, keep_audio: bool) -> Result<usize> {
    let rows: Vec<PendingChunk> = conn
        .prepare("SELECT id, path, source, started_at FROM chunks WHERE status='pending' ORDER BY started_at")?
        .query_map([], |r| {
            Ok(PendingChunk {
                id: r.get(0)?,
                path: r.get(1)?,
                source: r.get(2)?,
                started_at: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;

    for row in &rows {
        let path = Path::new(&row.path);
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let result = transcribe_chunk(conn, t, row, path);
        match result {
            Ok(n) => {
                println!("  {name}: {n} segments");
                if !keep_audio {
                    let _ = std::fs::remove_file(path);
                }
            }
            Err(e) => {
                eprintln!("  ! {name}: {e:#}");
                conn.execute("UPDATE chunks SET status='error' WHERE id=?1", [row.id])?;
            }
        }
    }
    Ok(rows.len())
}

fn transcribe_chunk(
    conn: &Connection,
    t: &Transcriber,
    row: &PendingChunk,
    path: &Path,
) -> Result<usize> {
    if !path.exists() {
        bail!("audio file is missing");
    }
    let base = db::parse_ts(&row.started_at)?;
    let samples = read_wav_16k_mono(path)?;
    if samples.len() < 8000 {
        // Under half a second: nothing to transcribe.
        conn.execute("UPDATE chunks SET status='done' WHERE id=?1", [row.id])?;
        return Ok(0);
    }
    let segments = t.transcribe(&samples)?;
    let speaker = speaker_for(&row.source);

    let tx = conn.unchecked_transaction()?;
    let mut n = 0;
    for seg in segments {
        if seg.text.chars().count() < 2 {
            continue;
        }
        let at = base + Duration::milliseconds((seg.start * 1000.0) as i64);
        tx.execute(
            "INSERT INTO segments(chunk_id, source, speaker, started_at, text) VALUES (?1,?2,?3,?4,?5)",
            (row.id, &row.source, speaker, db::fmt_ts(at), &seg.text),
        )?;
        n += 1;
    }
    tx.execute("UPDATE chunks SET status='done' WHERE id=?1", [row.id])?;
    tx.commit()?;
    Ok(n)
}

/// Assign ungrouped segments to conversations using a silence-gap rule.
/// Returns the number of new conversations.
pub fn group_conversations(conn: &Connection) -> Result<usize> {
    let rows: Vec<(i64, String)> = conn
        .prepare(
            "SELECT id, started_at FROM segments WHERE conversation_id IS NULL ORDER BY started_at",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() {
        return Ok(0);
    }
    let gap = Duration::minutes(GAP_MINUTES);

    let tx = conn.unchecked_transaction()?;
    // Extend the most recent conversation if the first new segment is close to it.
    let last: Option<(i64, String)> = tx
        .query_row(
            "SELECT id, ended_at FROM conversations ORDER BY ended_at DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();

    let mut conv: Option<(i64, NaiveDateTime)> = None;
    let first_t = db::parse_ts(&rows[0].1)?;
    if let Some((id, ended)) = last {
        let ended = db::parse_ts(&ended)?;
        if first_t - ended < gap {
            conv = Some((id, ended));
        }
    }

    let mut created = 0;
    for (seg_id, started) in &rows {
        let t = db::parse_ts(started)?;
        let ts = db::fmt_ts(t);
        let conv_id = match conv {
            Some((id, prev)) if t - prev <= gap => id,
            _ => {
                tx.execute(
                    "INSERT INTO conversations(day, started_at, ended_at) VALUES (?1,?2,?3)",
                    (t.date().to_string(), &ts, &ts),
                )?;
                created += 1;
                tx.last_insert_rowid()
            }
        };
        tx.execute(
            "UPDATE segments SET conversation_id=?1 WHERE id=?2",
            (conv_id, seg_id),
        )?;
        tx.execute(
            "UPDATE conversations SET ended_at=?1, status='pending' WHERE id=?2",
            (&ts, conv_id),
        )?;
        conv = Some((conv_id, t));
    }
    tx.commit()?;
    Ok(created)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(conn: &Connection, at: &str, text: &str) {
        conn.execute(
            "INSERT INTO segments(chunk_id, source, speaker, started_at, text) VALUES (1,'mic','me',?1,?2)",
            (at, text),
        )
        .unwrap();
    }

    #[test]
    fn groups_by_five_minute_gap() {
        let conn = db::connect_memory().unwrap();
        seg(&conn, "2026-11-28T10:00:00", "a");
        seg(&conn, "2026-11-28T10:04:00", "b");
        seg(&conn, "2026-11-28T10:20:00", "c"); // 16 min gap -> new conversation
        assert_eq!(group_conversations(&conn).unwrap(), 2);

        let convs: Vec<(String, String)> = conn
            .prepare("SELECT started_at, ended_at FROM conversations ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            convs[0],
            ("2026-11-28T10:00:00".into(), "2026-11-28T10:04:00".into())
        );
        assert_eq!(convs[1].0, "2026-11-28T10:20:00");
    }

    #[test]
    fn extends_last_conversation_across_runs() {
        let conn = db::connect_memory().unwrap();
        seg(&conn, "2026-11-28T10:00:00", "a");
        group_conversations(&conn).unwrap();
        conn.execute("UPDATE conversations SET status='done'", [])
            .unwrap();

        seg(&conn, "2026-11-28T10:03:00", "b");
        assert_eq!(group_conversations(&conn).unwrap(), 0);
        let (n, status): (i64, String) = conn
            .query_row("SELECT COUNT(*), MAX(status) FROM conversations", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(status, "pending"); // re-summarised with the new text
    }

    #[test]
    fn speaker_labels() {
        assert_eq!(speaker_for("mic"), "me");
        assert_eq!(speaker_for("system"), "others");
        assert_eq!(speaker_for("room"), "room");
    }
}
