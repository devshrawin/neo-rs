//! Settings. Every value can be overridden with an environment variable.
//!
//! Default LLM backend is Ollama running locally (private, slow on CPU).
//! For faster summaries, point it at Groq's free tier instead:
//!
//! ```text
//! set NEO_LLM_BASE=https://api.groq.com/openai/v1
//! set NEO_LLM_MODEL=llama-3.3-70b-versatile
//! set NEO_LLM_KEY=gsk_your_key_here
//! ```
//!
//! With a hosted backend your transcript text leaves the machine. Audio never does.

use std::env;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    pub llm_base: String,
    pub llm_model: String,
    pub llm_key: String,
    pub whisper_model: String,
    /// `None` means auto-detect.
    pub whisper_language: Option<String>,
    /// A conversation is summarised once it has been idle this long.
    pub idle_minutes: i64,
    pub data_dir: PathBuf,
}

fn var(name: &str, default: &str) -> String {
    env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// Where Neo keeps its database, audio chunks and models.
///
/// `NEO_DATA_DIR` wins. Otherwise `%LOCALAPPDATA%\Neo` on Windows and `~/.neo` elsewhere.
/// Point `NEO_DATA_DIR` at the old Python `data` folder to keep using an existing `neo.db`.
pub fn default_data_dir() -> PathBuf {
    if let Some(dir) = env::var_os("NEO_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if cfg!(windows)
        && let Some(local) = env::var_os("LOCALAPPDATA")
    {
        return PathBuf::from(local).join("Neo");
    }
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".neo")
}

impl Config {
    pub fn from_env() -> Self {
        Config {
            llm_base: var("NEO_LLM_BASE", "http://localhost:11434/v1"),
            llm_model: var("NEO_LLM_MODEL", "qwen2.5:3b-instruct"),
            llm_key: var("NEO_LLM_KEY", "ollama"),
            whisper_model: var("NEO_WHISPER_MODEL", "small"),
            whisper_language: env::var("NEO_WHISPER_LANGUAGE")
                .ok()
                .filter(|v| !v.is_empty()),
            idle_minutes: var("NEO_IDLE_MINUTES", "5").parse().unwrap_or(5),
            data_dir: default_data_dir(),
        }
    }

    pub fn audio_dir(&self) -> PathBuf {
        self.data_dir.join("audio")
    }

    pub fn models_dir(&self) -> PathBuf {
        self.data_dir.join("models")
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("neo.db")
    }
}
