// Hide the console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chrono::Local;
use serde::Serialize;
use serde_json::{Value, json};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Manager, RunEvent, State, WindowEvent};

use neo::brain::{self, Llm};
use neo::config::{Config, Settings};
use neo::record::{self, RecordEvent};
use neo::transcribe::{self, Transcriber};
use neo::{api, db, models};

// ------------------------------------------------------------------ state

#[derive(Default, Clone, Serialize)]
struct Live {
    recording: bool,
    /// True between pressing Stop and the last chunk being saved.
    stopping: bool,
    mode: String,
    started_at: Option<String>,
    sources: Vec<(String, String)>,
    levels: HashMap<String, f32>,
    warning: Option<String>,
    error: Option<String>,
}

#[derive(Clone, Serialize)]
struct Worker {
    /// idle | downloading | loading | transcribing | summarizing
    state: String,
    detail: String,
    progress: Option<f32>,
    llm_error: Option<String>,
    error: Option<String>,
}

impl Default for Worker {
    fn default() -> Self {
        Worker {
            state: "idle".into(),
            detail: String::new(),
            progress: None,
            llm_error: None,
            error: None,
        }
    }
}

struct Recorder {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
    since: Instant,
}

struct Shared {
    cfg: Mutex<Config>,
    live: Mutex<Live>,
    worker: Mutex<Worker>,
    recorder: Mutex<Option<Recorder>>,
    kick: Mutex<Sender<()>>,
}

impl Shared {
    fn cfg(&self) -> Config {
        self.cfg.lock().unwrap().clone()
    }
    fn kick(&self) {
        let _ = self.kick.lock().unwrap().send(());
    }
    fn set_worker(&self, state: &str, detail: impl Into<String>, progress: Option<f32>) {
        let mut w = self.worker.lock().unwrap();
        w.state = state.into();
        w.detail = detail.into();
        w.progress = progress;
    }
}

type St<'a> = State<'a, Arc<Shared>>;

struct TrayHandles {
    tray: TrayIcon,
    start_meeting: MenuItem<tauri::Wry>,
    start_room: MenuItem<tauri::Wry>,
    stop: MenuItem<tauri::Wry>,
}

const TRAY_IDLE: &[u8] = include_bytes!("../icons/tray.png");
const TRAY_REC: &[u8] = include_bytes!("../icons/tray-rec.png");

// --------------------------------------------------------------- recording

fn start_recording_inner(app: &AppHandle, shared: &Arc<Shared>, mode: &str) -> Result<(), String> {
    let mut slot = shared.recorder.lock().unwrap();
    if slot.is_some() {
        return Err("Already recording".into());
    }
    let mode = if mode == "room" { "room" } else { "meeting" }.to_string();
    let cfg = shared.cfg();
    let stop = Arc::new(AtomicBool::new(false));
    {
        let mut live = shared.live.lock().unwrap();
        *live = Live {
            recording: true,
            mode: mode.clone(),
            started_at: Some(db::fmt_ts(Local::now().naive_local())),
            ..Live::default()
        };
    }

    let (s, st, a) = (shared.clone(), stop.clone(), app.clone());
    let thread = std::thread::spawn(move || {
        let result = record::record_with(&cfg.db_path(), &cfg.audio_dir(), &mode, &st, &|ev| {
            let mut live = s.live.lock().unwrap();
            match ev {
                RecordEvent::Started(srcs) => live.sources = srcs.to_vec(),
                RecordEvent::Level(label, v) => {
                    live.levels.insert(label.to_string(), v);
                }
                RecordEvent::ChunkSaved(..) => s.kick(),
                RecordEvent::Warning(w) => live.warning = Some(w),
            }
        });
        {
            let mut live = s.live.lock().unwrap();
            live.recording = false;
            live.stopping = false;
            live.levels.clear();
            if let Err(e) = result {
                live.error = Some(format!("{e:#}"));
            }
        }
        s.recorder.lock().unwrap().take();
        s.kick();
        refresh_tray(&a, &s);
    });
    *slot = Some(Recorder {
        stop,
        thread,
        since: Instant::now(),
    });
    drop(slot);
    refresh_tray(app, shared);
    Ok(())
}

fn stop_recording_inner(app: &AppHandle, shared: &Arc<Shared>) {
    let stop = shared
        .recorder
        .lock()
        .unwrap()
        .as_ref()
        .map(|r| r.stop.clone());
    if let Some(stop) = stop {
        stop.store(true, Ordering::SeqCst);
        shared.live.lock().unwrap().stopping = true;
    }
    refresh_tray(app, shared);
}

/// Elapsed recording time as mm:ss, or `None` when not recording. Takes the
/// recorder lock only briefly: tray calls below hop to the main thread, and
/// holding a lock across them can deadlock with UI commands.
fn recording_title(shared: &Shared) -> Option<String> {
    let rec = shared.recorder.lock().unwrap();
    rec.as_ref().map(|r| {
        let s = r.since.elapsed().as_secs();
        format!("{:02}:{:02}", s / 60, s % 60)
    })
}

fn refresh_tray(app: &AppHandle, shared: &Arc<Shared>) {
    let Some(h) = app.try_state::<TrayHandles>() else {
        return;
    };
    let title = recording_title(shared);
    let recording = title.is_some();
    let _ = h.start_meeting.set_enabled(!recording);
    let _ = h.start_room.set_enabled(!recording);
    let _ = h.stop.set_enabled(recording);
    let icon = if recording { TRAY_REC } else { TRAY_IDLE };
    if let Ok(img) = Image::from_bytes(icon) {
        // The idle icon is a template, so macOS tints it for light/dark menu bars.
        let _ = if recording {
            h.tray.set_icon(Some(img))
        } else {
            h.tray.set_icon_templated(Some(img))
        };
    }
    let _ = h.tray.set_title(title.as_deref());
    let _ = h
        .tray
        .set_tooltip(Some(if recording { "Neo: recording" } else { "Neo" }));
}

/// Just the menu-bar timer, once a second while recording.
fn tick_tray(app: &AppHandle, shared: &Shared) {
    if let (Some(h), Some(title)) = (app.try_state::<TrayHandles>(), recording_title(shared)) {
        let _ = h.tray.set_title(Some(title));
    }
}

// ------------------------------------------------------------------ worker

/// Transcribes and summarises in the background whenever there is work.
fn worker_loop(shared: Arc<Shared>, kick: Receiver<()>) {
    let mut transcriber: Option<(String, Transcriber)> = None;
    loop {
        let _ = kick.recv_timeout(Duration::from_secs(30));
        while kick.try_recv().is_ok() {}
        if let Err(e) = worker_pass(&shared, &mut transcriber) {
            shared.worker.lock().unwrap().error = Some(format!("{e:#}"));
        }
        shared.set_worker("idle", "", None);
    }
}

fn worker_pass(
    shared: &Arc<Shared>,
    transcriber: &mut Option<(String, Transcriber)>,
) -> anyhow::Result<()> {
    let cfg = shared.cfg();
    let conn = db::connect(&cfg.db_path())?;
    let pending = db::count(&conn, "SELECT COUNT(*) FROM chunks WHERE status='pending'")?;

    if pending > 0 {
        let name = cfg.whisper_model.clone();
        if transcriber.as_ref().is_none_or(|(n, _)| *n != name) {
            *transcriber = None;
            let models_dir = cfg.models_dir();
            let progress = |file: &str, done: u64, total: Option<u64>| {
                let p = total.map(|t| done as f32 / t.max(1) as f32);
                shared.set_worker("downloading", format!("Downloading {file}"), p);
            };
            let model = models::whisper_model_with(&models_dir, &name, &progress)?;
            let vad = models::vad_model_with(&models_dir, &progress)?;
            shared.set_worker("loading", format!("Loading the {name} speech model"), None);
            let t = Transcriber::load(&model, &vad, cfg.whisper_language.clone())?;
            *transcriber = Some((name, t));
        }
        let (_, t) = transcriber.as_ref().unwrap();
        let noun = if pending == 1 { "minute" } else { "minutes" };
        shared.set_worker(
            "transcribing",
            format!("Transcribing {pending} {noun} of audio"),
            None,
        );
        transcribe::transcribe_pending(&conn, t, false)?;
        transcribe::group_conversations(&conn)?;
        shared.worker.lock().unwrap().error = None;
    }

    let waiting = db::count(
        &conn,
        "SELECT COUNT(*) FROM conversations WHERE status='pending'",
    )?;
    if waiting > 0 {
        shared.set_worker("summarizing", "Writing summaries", None);
        let (_, err) = brain::summarize_pending_report(&conn, &Llm::new(&cfg), cfg.idle_minutes)?;
        shared.worker.lock().unwrap().llm_error = err;
    }
    Ok(())
}

// ---------------------------------------------------------------- commands

type Res<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn conn(shared: &Shared) -> Res<db::Connection> {
    db::connect(&shared.cfg().db_path()).map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn overview(shared: St<'_>) -> Res<Value> {
    let cfg = shared.cfg();
    let c = conn(&shared)?;
    let counts = api::counts(&c).map_err(err)?;
    let live = shared.live.lock().unwrap().clone();
    let worker = shared.worker.lock().unwrap().clone();
    let elapsed = shared
        .recorder
        .lock()
        .unwrap()
        .as_ref()
        .map(|r| r.since.elapsed().as_secs());
    let model_ready = models::whisper_model_file(&cfg.models_dir(), &cfg.whisper_model).exists();
    Ok(json!({
        "live": live,
        "elapsed": elapsed,
        "worker": worker,
        "counts": counts,
        "data_dir": cfg.data_dir,
        "llm": {"base": cfg.llm_base, "model": cfg.llm_model},
        "whisper_model": cfg.whisper_model,
        "model_ready": model_ready,
        "idle": cfg.idle_minutes,
        "today": Local::now().date_naive().to_string(),
        "platform": std::env::consts::OS,
    }))
}

#[tauri::command]
async fn start_recording(app: AppHandle, shared: St<'_>, mode: String) -> Res<()> {
    start_recording_inner(&app, &shared, &mode)
}

#[tauri::command]
async fn stop_recording(app: AppHandle, shared: St<'_>) -> Res<()> {
    stop_recording_inner(&app, &shared);
    Ok(())
}

#[tauri::command]
async fn days(shared: St<'_>) -> Res<Vec<api::Day>> {
    api::days(&conn(&shared)?).map_err(err)
}

#[tauri::command]
async fn day(shared: St<'_>, day: String) -> Res<Vec<api::Card>> {
    api::day(&conn(&shared)?, &day).map_err(err)
}

#[tauri::command]
async fn transcript(shared: St<'_>, id: i64) -> Res<Vec<api::Line>> {
    api::transcript(&conn(&shared)?, id).map_err(err)
}

#[tauri::command]
async fn ask(shared: St<'_>, question: String) -> Res<Value> {
    let cfg = shared.cfg();
    tauri::async_runtime::spawn_blocking(move || {
        let c = db::connect(&cfg.db_path()).map_err(|e| format!("{e:#}"))?;
        let (answer, sources) = brain::ask_with_sources(&c, &Llm::new(&cfg), &question)
            .map_err(|e| format!("{e:#}"))?;
        Ok(json!({"answer": answer, "sources": sources}))
    })
    .await
    .map_err(err)?
}

#[tauri::command]
async fn digest(shared: St<'_>, day: String) -> Res<String> {
    let cfg = shared.cfg();
    tauri::async_runtime::spawn_blocking(move || {
        let c = db::connect(&cfg.db_path()).map_err(|e| format!("{e:#}"))?;
        brain::digest(&c, &Llm::new(&cfg), Some(&day)).map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(err)?
}

#[tauri::command]
async fn get_settings(shared: St<'_>) -> Res<Value> {
    let cfg = shared.cfg();
    Ok(json!({
        "saved": Settings::load(&cfg.data_dir),
        "effective": {
            "llm_base": cfg.llm_base,
            "llm_model": cfg.llm_model,
            "has_key": cfg.llm_key != "ollama" && !cfg.llm_key.is_empty(),
            "whisper_model": cfg.whisper_model,
            "whisper_language": cfg.whisper_language,
            "idle_minutes": cfg.idle_minutes,
        },
        "data_dir": cfg.data_dir,
    }))
}

#[tauri::command]
async fn save_settings(shared: St<'_>, settings: Settings) -> Res<()> {
    let dir = shared.cfg().data_dir;
    // An empty key field means "keep the saved key".
    let mut s = settings;
    if s.llm_key.as_deref().is_none_or(str::is_empty) {
        s.llm_key = Settings::load(&dir).llm_key;
    }
    s.save(&dir).map_err(err)?;
    *shared.cfg.lock().unwrap() = Config::from_env();
    shared.worker.lock().unwrap().llm_error = None;
    shared.kick();
    Ok(())
}

#[tauri::command]
async fn process_now(shared: St<'_>) -> Res<()> {
    shared.worker.lock().unwrap().error = None;
    shared.kick();
    Ok(())
}

#[tauri::command]
async fn open_data_folder(shared: St<'_>) -> Res<()> {
    let dir = shared.cfg().data_dir;
    std::fs::create_dir_all(&dir).map_err(err)?;
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    std::process::Command::new(opener)
        .arg(&dir)
        .spawn()
        .map_err(err)?;
    Ok(())
}

// ------------------------------------------------------------------- app

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn quit(app: &AppHandle) {
    let shared = app.state::<Arc<Shared>>().inner().clone();
    let rec = shared.recorder.lock().unwrap().take();
    let app = app.clone();
    // Wait for the recorder off the main thread: it may need the main thread
    // (tray updates) while it saves the last partial chunk.
    std::thread::spawn(move || {
        if let Some(r) = rec {
            r.stop.store(true, Ordering::SeqCst);
            let _ = r.thread.join();
        }
        app.exit(0);
    });
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let start_meeting =
        MenuItem::with_id(app, "start_meeting", "Record a call", true, None::<&str>)?;
    let start_room = MenuItem::with_id(app, "start_room", "Record in person", true, None::<&str>)?;
    let stop = MenuItem::with_id(app, "stop", "Stop recording", false, None::<&str>)?;
    let open = MenuItem::with_id(app, "open", "Open Neo", true, None::<&str>)?;
    let quit_i = MenuItem::with_id(app, "quit", "Quit Neo", true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(
        app,
        &[
            &start_meeting,
            &start_room,
            &stop,
            &sep1,
            &open,
            &sep2,
            &quit_i,
        ],
    )?;

    let tray = TrayIconBuilder::with_id("neo")
        .icon_templated(Image::from_bytes(TRAY_IDLE)?)
        .tooltip("Neo")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| {
            let shared = app.state::<Arc<Shared>>().inner().clone();
            match event.id().as_ref() {
                "start_meeting" => {
                    if let Err(e) = start_recording_inner(app, &shared, "meeting") {
                        shared.live.lock().unwrap().error = Some(e);
                    }
                }
                "start_room" => {
                    if let Err(e) = start_recording_inner(app, &shared, "room") {
                        shared.live.lock().unwrap().error = Some(e);
                    }
                }
                "stop" => stop_recording_inner(app, &shared),
                "open" => show_main(app),
                "quit" => quit(app),
                _ => {}
            }
        })
        .build(app)?;

    app.manage(TrayHandles {
        tray,
        start_meeting,
        start_room,
        stop,
    });
    Ok(())
}

fn main() {
    let (kick_tx, kick_rx) = mpsc::channel();
    let shared = Arc::new(Shared {
        cfg: Mutex::new(Config::from_env()),
        live: Mutex::new(Live::default()),
        worker: Mutex::new(Worker::default()),
        recorder: Mutex::new(None),
        kick: Mutex::new(kick_tx),
    });

    {
        let s = shared.clone();
        std::thread::spawn(move || worker_loop(s, kick_rx));
    }
    shared.kick(); // pick up anything left from last time

    let app = tauri::Builder::default()
        .manage(shared.clone())
        .invoke_handler(tauri::generate_handler![
            overview,
            start_recording,
            stop_recording,
            days,
            day,
            transcript,
            ask,
            digest,
            get_settings,
            save_settings,
            process_now,
            open_data_folder,
        ])
        .setup(|app| {
            build_tray(app.handle())?;
            // Keep the menu-bar timer ticking while recording.
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    let s = handle.state::<Arc<Shared>>().inner().clone();
                    tick_tray(&handle, &s);
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps Neo running in the menu bar / tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building Neo");

    app.run(|app, event| {
        #[cfg(target_os = "macos")]
        if let RunEvent::Reopen { .. } = event {
            show_main(app);
        }
        let _ = (app, event);
    });
}
