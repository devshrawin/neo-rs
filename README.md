# Neo

Local conversation memory in a single executable. Neo records your meetings and
in-person conversations, transcribes them on your own machine, and answers
questions like *"what did the client say about delivery?"* with a date and time.

No Python, no venv, no audio leaving your machine.

This is a rewrite of the Python version ([MinorityReport](https://github.com/devshrawin/MinorityReport)).
It uses the same database layout, so an existing `neo.db` keeps working.

## Desktop app

The app has a menu-bar (tray) icon to start and stop recording, a timeline of
your conversations by day with summaries, action items and transcripts, an
**Ask** box (⌘K / Ctrl+K), a daily brief, and settings for the AI model and
speech recognition. Closing the window keeps Neo running in the menu bar.

Download it from the build artifacts or a release (`.dmg` for Mac, installer
`.exe` for Windows), or build it:

```bash
cargo install tauri-cli --version "^2" --locked
cd app && cargo tauri build      # -> target/release/bundle/
```

To work on the interface in a normal browser with sample data:

```bash
cd app/ui && python3 -m http.server 5174    # open http://127.0.0.1:5174
```

## Command line


Download `neo.exe` from the build artifacts or a release, or build it:

```powershell
cargo build --release      # -> target\release\neo.exe
```

Building needs Rust, CMake and LLVM (for libclang). Running needs nothing.

## First thing to run on a new machine

```powershell
neo probe
```

Talk and play a video while it runs. It records the microphone alone, the system
audio alone, then both at once, and tells you which of them this machine allows.
On locked-down work laptops this is how you find out whether security software
blocks the mic, before setting anything else up. The test recordings are saved
so you can listen to them.

## Use

```powershell
neo run                     # record + transcribe + summarise, one process. Ctrl+C to stop
neo run --mode room         # in-person conversations, mic only

neo ask who promised to send the quotation?
neo digest                  # end-of-day brief for today
neo digest 2026-11-28
neo status
```

`run` is the everyday command. The separate pieces are still there if you want
them: `neo record` only captures, `neo process [--watch]` only transcribes and
summarises.

The first run downloads the Whisper model (`small`, about 490 MB) and the voice
activity model (under 1 MB) into the data folder.

## Settings

All optional, set as environment variables.

| Variable | Default | Meaning |
|---|---|---|
| `NEO_DATA_DIR` | `%LOCALAPPDATA%\Neo` (Windows), `~/.neo` (others) | Database, audio chunks, models |
| `NEO_WHISPER_MODEL` | `small` | `tiny`, `base`, `small`, `medium`, or a path to a `.bin` file. Use `base` if transcription is slower than real time |
| `NEO_WHISPER_LANGUAGE` | auto-detect | Force a language, e.g. `en` or `hi` |
| `NEO_LLM_BASE` | `http://localhost:11434/v1` (Ollama) | Any OpenAI-compatible endpoint |
| `NEO_LLM_MODEL` | `qwen2.5:3b-instruct` | |
| `NEO_LLM_KEY` | `ollama` | |
| `NEO_IDLE_MINUTES` | `5` | Summarise a conversation once it has been quiet this long |

For faster summaries use Groq's free tier:

```powershell
set NEO_LLM_BASE=https://api.groq.com/openai/v1
set NEO_LLM_MODEL=llama-3.3-70b-versatile
set NEO_LLM_KEY=gsk_your_key_here
```

With a hosted LLM the transcript text leaves your machine. Audio never does.

### Keep using your Python data

Point `NEO_DATA_DIR` at the old `data` folder:

```powershell
set NEO_DATA_DIR=C:\path\to\MinorityReport\data
neo status
```

## Use it from Claude

```powershell
claude mcp add neo -- C:\full\path\to\neo.exe mcp
```

For Claude Desktop, add to `%APPDATA%\Claude\claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "neo": { "command": "C:\\full\\path\\to\\neo.exe", "args": ["mcp"] }
  }
}
```

Tools: `search_memory`, `list_conversations`, `get_transcript`, `daily_digest`.

## How it works

```
mic ──────────┐
              ├─> 60 s chunks (16 kHz mono WAV) ─> Whisper (whisper.cpp, CPU, VAD)
system audio ─┘                                          │
 (WASAPI loopback, Windows)                              v
                                          SQLite: segments + FTS5 index
                                                         │
                                          5-minute-gap conversation grouping
                                                         │
                                          LLM: title, summary, action items
```

- The mic is labelled `me`, system audio `others`, and room mode `room`.
- If the machine only allows one capture stream at a time, meeting mode keeps the
  mic and drops system audio, with a warning.
- WAV chunks are deleted after transcription (`--keep-audio` keeps them).

## Other commands

```powershell
neo devices                                   # list audio devices
neo import call.wav --source system --at 2026-11-28T10:00:00   # transcribe an existing recording
```

## Recording other people

Recording conversations has legal consequences that vary by country and state.
Decide on your disclosure policy before setting Neo to start automatically.

## Develop

```bash
cargo test            # unit tests + an end-to-end test against a fake LLM server
cargo clippy --all-targets
```

| File | Role |
|---|---|
| `app/` | Desktop app (Tauri): `src/main.rs` backend, `ui/` interface |
| `src/main.rs` | CLI |
| `src/api.rs` | Queries for the app |
| `src/record.rs` | Audio capture, resampling, `probe` and `devices` |
| `src/transcribe.rs` | Whisper transcription and conversation grouping |
| `src/brain.rs` | LLM calls, summaries, digest, search and ask |
| `src/db.rs` | SQLite schema (same as the Python version) |
| `src/mcp.rs` | MCP server |
| `src/models.rs` | Model download on first run |
| `src/config.rs` | Settings |
