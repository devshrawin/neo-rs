//! Neo: local conversation memory.
//!
//! Records meetings and in-person conversations, transcribes them on this
//! machine with Whisper, stores them in SQLite with full-text search, and
//! answers questions about them with an LLM.

pub mod api;
pub mod brain;
pub mod config;
pub mod db;
pub mod mcp;
pub mod models;
pub mod record;
pub mod transcribe;
