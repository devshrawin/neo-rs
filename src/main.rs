use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{Local, NaiveDateTime};
use clap::{Parser, Subcommand, ValueEnum};

use neo::brain::{self, Llm};
use neo::config::Config;
use neo::transcribe::{self, Transcriber};
use neo::{db, mcp, models, record};

/// Neo: local conversation memory. Records your meetings and conversations,
/// transcribes them on this machine, and answers questions about them.
#[derive(Parser)]
#[command(name = "neo", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum)]
enum Mode {
    /// Mic as "me" plus system audio as "others" (calls)
    Meeting,
    /// Mic only (in-person conversations)
    Room,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Mode::Meeting => "meeting",
            Mode::Room => "room",
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Record and transcribe in one process (the everyday command)
    Run {
        #[arg(long, value_enum, default_value_t = Mode::Meeting)]
        mode: Mode,
        /// Whisper model name (tiny, base, small, medium) or path to a .bin file
        #[arg(long)]
        model: Option<String>,
        /// Keep WAV files after transcribing (debugging; ~250 MB per day)
        #[arg(long)]
        keep_audio: bool,
    },
    /// Only capture audio into 60 s chunks
    Record {
        #[arg(long, value_enum, default_value_t = Mode::Meeting)]
        mode: Mode,
    },
    /// Transcribe and summarise everything pending
    Process {
        #[arg(long)]
        model: Option<String>,
        /// Keep running, checking every 60 s
        #[arg(long)]
        watch: bool,
        #[arg(long)]
        keep_audio: bool,
    },
    /// Ask a question about what was said
    Ask {
        #[arg(required = true)]
        question: Vec<String>,
    },
    /// End-of-day brief (default: today)
    Digest {
        /// Day as YYYY-MM-DD
        day: Option<String>,
    },
    /// What is stored and what is pending
    Status,
    /// Run the MCP server on stdio for Claude Desktop / Claude Code
    Mcp,
    /// List audio devices
    Devices,
    /// Test whether this machine lets Neo record the mic and system audio
    Probe {
        #[arg(long, default_value_t = 8)]
        seconds: u64,
    },
    /// Queue an existing WAV file for transcription
    Import {
        file: PathBuf,
        /// mic ("me"), system ("others") or room
        #[arg(long, default_value = "room")]
        source: String,
        /// When the recording started, YYYY-MM-DDTHH:MM:SS (default: now)
        #[arg(long)]
        at: Option<String>,
    },
}

fn stop_flag() -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    let _ = ctrlc::set_handler(move || {
        if s.swap(true, Ordering::SeqCst) {
            std::process::exit(130); // second Ctrl+C: quit now
        }
    });
    stop
}

fn load_transcriber(cfg: &Config, model: Option<&str>) -> Result<Transcriber> {
    let name = model.unwrap_or(&cfg.whisper_model);
    let model = models::whisper_model(&cfg.models_dir(), name)?;
    let vad = models::vad_model(&cfg.models_dir())?;
    Transcriber::load(&model, &vad, cfg.whisper_language.clone())
}

fn process_once(cfg: &Config, t: &Transcriber, llm: &Llm, keep_audio: bool) -> Result<()> {
    let conn = db::connect(&cfg.db_path())?;
    let n = transcribe::transcribe_pending(&conn, t, keep_audio)?;
    transcribe::group_conversations(&conn)?;
    let m = brain::summarize_pending(&conn, llm, cfg.idle_minutes)?;
    if n > 0 || m > 0 {
        println!("Transcribed {n} chunks, summarised {m} conversations.");
    }
    Ok(())
}

/// Sleep up to `secs`, waking early if `stop` is set.
fn nap(stop: &AtomicBool, secs: u64) {
    for _ in 0..secs * 4 {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn status(cfg: &Config) -> Result<()> {
    let conn = db::connect(&cfg.db_path())?;
    let q = |sql: &str| db::count(&conn, sql);
    println!("Data folder          : {}", cfg.data_dir.display());
    println!(
        "Audio chunks pending : {}",
        q("SELECT COUNT(*) FROM chunks WHERE status='pending'")?
    );
    println!(
        "Audio chunks done    : {}",
        q("SELECT COUNT(*) FROM chunks WHERE status='done'")?
    );
    println!(
        "Audio chunks failed  : {}",
        q("SELECT COUNT(*) FROM chunks WHERE status='error'")?
    );
    println!(
        "Transcript segments  : {}",
        q("SELECT COUNT(*) FROM segments")?
    );
    println!(
        "Conversations        : {}",
        q("SELECT COUNT(*) FROM conversations")?
    );
    println!(
        "  awaiting summary   : {}",
        q("SELECT COUNT(*) FROM conversations WHERE status='pending'")?
    );
    let mut st = conn.prepare(
        "SELECT started_at, title FROM conversations WHERE status='done' \
         ORDER BY started_at DESC LIMIT 10",
    )?;
    let rows: Vec<(String, String)> = st
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if !rows.is_empty() {
        println!("\nRecent conversations:");
        for (at, title) in rows {
            println!("  {}  {title}", at.get(..16).unwrap_or(&at));
        }
    }
    Ok(())
}

fn import(cfg: &Config, file: &PathBuf, source: &str, at: Option<&str>) -> Result<()> {
    if !["mic", "system", "room"].contains(&source) {
        bail!("--source must be mic, system or room");
    }
    let started: NaiveDateTime = match at {
        Some(s) => db::parse_ts(s)?,
        None => Local::now().naive_local(),
    };
    let reader =
        hound::WavReader::open(file).with_context(|| format!("opening {}", file.display()))?;
    let spec = reader.spec();
    let ch = spec.channels.max(1) as usize;
    let interleaved: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader.into_samples::<f32>().collect::<Result<_, _>>()?,
        hound::SampleFormat::Int => {
            let scale = (1i64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .into_samples::<i32>()
                .map(|s| s.map(|v| v as f32 / scale))
                .collect::<Result<_, _>>()?
        }
    };
    let mono: Vec<f32> = interleaved
        .chunks(ch)
        .map(|f| f.iter().sum::<f32>() / ch as f32)
        .collect();
    let mode = if source == "room" { "room" } else { "meeting" };
    record::save_chunk(
        &cfg.db_path(),
        &cfg.audio_dir(),
        &mono,
        spec.sample_rate,
        source,
        mode,
        started,
    )?;
    println!("Queued. Run `neo process` to transcribe it.");
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::from_env();

    match cli.cmd {
        Cmd::Run {
            mode,
            model,
            keep_audio,
        } => {
            let transcriber = load_transcriber(&cfg, model.as_deref())?;
            let llm = Llm::new(&cfg);
            let stop = stop_flag();

            let rec = {
                let (stop, db_path, audio) = (stop.clone(), cfg.db_path(), cfg.audio_dir());
                std::thread::spawn(move || {
                    let r = record::record(&db_path, &audio, mode.as_str(), &stop);
                    stop.store(true, Ordering::SeqCst); // recorder died -> stop the loop too
                    r
                })
            };
            while !stop.load(Ordering::SeqCst) {
                nap(&stop, 60);
                if let Err(e) = process_once(&cfg, &transcriber, &llm, keep_audio) {
                    eprintln!("! processing: {e:#}");
                }
            }
            let rec_result = rec.join().unwrap_or_else(|_| bail_panic());
            println!("Transcribing what is left (Ctrl+C again to skip)...");
            let conn = db::connect(&cfg.db_path())?;
            transcribe::transcribe_pending(&conn, &transcriber, keep_audio)?;
            transcribe::group_conversations(&conn)?;
            rec_result?;
        }
        Cmd::Record { mode } => {
            let stop = stop_flag();
            record::record(&cfg.db_path(), &cfg.audio_dir(), mode.as_str(), &stop)?;
        }
        Cmd::Process {
            model,
            watch,
            keep_audio,
        } => {
            let transcriber = load_transcriber(&cfg, model.as_deref())?;
            let llm = Llm::new(&cfg);
            let stop = stop_flag();
            loop {
                process_once(&cfg, &transcriber, &llm, keep_audio)?;
                if !watch || stop.load(Ordering::SeqCst) {
                    break;
                }
                nap(&stop, 60);
                if stop.load(Ordering::SeqCst) {
                    break;
                }
            }
        }
        Cmd::Ask { question } => {
            let conn = db::connect(&cfg.db_path())?;
            println!(
                "{}",
                brain::ask(&conn, &Llm::new(&cfg), &question.join(" "))?
            );
        }
        Cmd::Digest { day } => {
            let conn = db::connect(&cfg.db_path())?;
            println!("{}", brain::digest(&conn, &Llm::new(&cfg), day.as_deref())?);
        }
        Cmd::Status => status(&cfg)?,
        Cmd::Mcp => mcp::serve(cfg)?,
        Cmd::Devices => record::list_devices()?,
        Cmd::Probe { seconds } => record::probe(&cfg.data_dir.join("probe"), seconds)?,
        Cmd::Import { file, source, at } => import(&cfg, &file, &source, at.as_deref())?,
    }
    Ok(())
}

fn bail_panic() -> Result<()> {
    bail!("recorder thread panicked")
}
