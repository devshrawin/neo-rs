//! MCP server: exposes conversation memory to Claude Desktop / Claude Code over stdio.

use anyhow::Result;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::brain::{self, Llm};
use crate::config::Config;
use crate::db;

#[derive(Clone)]
pub struct NeoServer {
    cfg: Config,
    #[allow(dead_code)]
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, JsonSchema)]
pub struct QuestionArgs {
    /// The question, in plain language.
    pub question: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct DayArgs {
    /// Day as YYYY-MM-DD. Leave empty for the default.
    #[serde(default)]
    pub day: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct TranscriptArgs {
    /// Conversation id, from list_conversations.
    pub conversation_id: i64,
}

fn non_empty(day: Option<String>) -> Option<String> {
    day.filter(|d| !d.trim().is_empty())
}

impl NeoServer {
    pub fn new(cfg: Config) -> Self {
        NeoServer {
            cfg,
            tool_router: Self::tool_router(),
        }
    }

    /// Run blocking database/LLM work off the async runtime; errors become text for the model.
    async fn blocking<F>(&self, f: F) -> String
    where
        F: FnOnce(Config) -> Result<String> + Send + 'static,
    {
        let cfg = self.cfg.clone();
        match tokio::task::spawn_blocking(move || f(cfg)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => format!("Error: {e:#}"),
            Err(e) => format!("Error: {e}"),
        }
    }
}

#[tool_router]
impl NeoServer {
    #[tool(
        description = "Answer a question using the user's recorded conversation history. \
        Use this whenever the user refers to something that was said in a meeting, call or \
        in-person conversation, e.g. 'what did the client say about pricing', 'who promised \
        to send the quote', 'what came up in yesterday's standup'."
    )]
    async fn search_memory(&self, Parameters(a): Parameters<QuestionArgs>) -> String {
        self.blocking(move |cfg| {
            let conn = db::connect(&cfg.db_path())?;
            brain::ask(&conn, &Llm::new(&cfg), &a.question)
        })
        .await
    }

    #[tool(description = "List recorded conversations, optionally for one day (YYYY-MM-DD).")]
    async fn list_conversations(&self, Parameters(a): Parameters<DayArgs>) -> String {
        self.blocking(move |cfg| {
            let conn = db::connect(&cfg.db_path())?;
            let day = non_empty(a.day);
            let rows = brain::list_conversations(&conn, day.as_deref())?;
            let out: Vec<_> = rows
                .iter()
                .map(|r| {
                    json!({"id": r.id, "start": r.started_at, "title": r.title,
                                "summary": r.summary, "actions": r.actions})
                })
                .collect();
            Ok(serde_json::to_string_pretty(&out)?)
        })
        .await
    }

    #[tool(description = "Return the full transcript of one conversation by id.")]
    async fn get_transcript(&self, Parameters(a): Parameters<TranscriptArgs>) -> String {
        self.blocking(move |cfg| {
            let conn = db::connect(&cfg.db_path())?;
            let text = brain::transcript_for(&conn, a.conversation_id, 400)?;
            Ok(if text.is_empty() {
                "No transcript found.".into()
            } else {
                text
            })
        })
        .await
    }

    #[tool(
        description = "End-of-day brief: what happened, open action items, things worth remembering."
    )]
    async fn daily_digest(&self, Parameters(a): Parameters<DayArgs>) -> String {
        self.blocking(move |cfg| {
            let conn = db::connect(&cfg.db_path())?;
            brain::digest(&conn, &Llm::new(&cfg), non_empty(a.day).as_deref())
        })
        .await
    }
}

#[tool_handler(
    router = self.tool_router,
    name = "neo-memory",
    instructions = "The user's recorded meetings and conversations, transcribed locally. \
        Use search_memory for questions about what was said; list_conversations and \
        get_transcript to browse; daily_digest for an end-of-day brief."
)]
impl ServerHandler for NeoServer {}

pub fn serve(cfg: Config) -> Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let service = NeoServer::new(cfg).serve(rmcp::transport::stdio()).await?;
        service.waiting().await?;
        Ok(())
    })
}
