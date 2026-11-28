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
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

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

/// Settings saved from the app in `<data dir>/settings.json`. Every field is
/// optional; environment variables still win over the file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whisper_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whisper_language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_minutes: Option<i64>,
}

impl Settings {
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("settings.json")
    }

    pub fn load(data_dir: &Path) -> Settings {
        std::fs::read_to_string(Self::path(data_dir))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let json = serde_json::to_string_pretty(self).expect("settings serialise");
        std::fs::write(Self::path(data_dir), json)
    }
}

/// Environment variable if set, else saved setting, else default.
fn pick(env_name: &str, saved: &Option<String>, default: &str) -> String {
    env::var(env_name)
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| saved.clone().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| default.to_string())
}

impl Config {
    /// Defaults, overlaid with `settings.json`, overlaid with environment variables.
    pub fn from_env() -> Self {
        let data_dir = default_data_dir();
        let s = Settings::load(&data_dir);
        let language = pick("NEO_WHISPER_LANGUAGE", &s.whisper_language, "");
        Config {
            llm_base: pick("NEO_LLM_BASE", &s.llm_base, "http://localhost:11434/v1"),
            llm_model: pick("NEO_LLM_MODEL", &s.llm_model, "qwen2.5:3b-instruct"),
            llm_key: pick("NEO_LLM_KEY", &s.llm_key, "ollama"),
            whisper_model: pick("NEO_WHISPER_MODEL", &s.whisper_model, "small"),
            whisper_language: Some(language).filter(|l| !l.is_empty() && l != "auto"),
            idle_minutes: env::var("NEO_IDLE_MINUTES")
                .ok()
                .and_then(|v| v.parse().ok())
                .or(s.idle_minutes)
                .unwrap_or(5),
            data_dir,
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
