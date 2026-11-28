//! Captures the microphone and (on Windows) system audio into 60 s WAV chunks.
//!
//! Modes:
//!   meeting -> mic recorded as `mic` ("me") and system loopback as `system` ("others")
//!   room    -> mic only, recorded as `room` (in-person conversations)
//!
//! Some machines' audio stack (virtualised audio, some corporate endpoint security
//! tools) allows only one capture stream at a time. Meeting mode opens the mic
//! first and falls back to mic-only if the loopback stream will not open.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{Local, NaiveDateTime};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, SampleFormat, SizedSample, Stream};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};

use crate::db;

pub const TARGET_SR: u32 = 16000;
pub const CHUNK_SECONDS: u64 = 60;

/// One open capture stream. Samples arrive on cpal's audio thread already
/// downmixed to mono, at the device's native rate.
pub struct Capture {
    pub label: String,
    pub device_name: String,
    pub rate: u32,
    pub channels: u16,
    buf: Arc<Mutex<Vec<f32>>>,
    error: Arc<Mutex<Option<String>>>,
    _stream: Stream,
}

impl Capture {
    /// Take everything captured so far.
    pub fn take(&self) -> Vec<f32> {
        std::mem::take(&mut *self.buf.lock().unwrap())
    }

    /// RMS of the most recent `n` samples, without consuming them.
    pub fn recent_level(&self, n: usize) -> f32 {
        let b = self.buf.lock().unwrap();
        level(&b[b.len().saturating_sub(n)..]).0
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
}

fn device_name(d: &Device) -> String {
    d.description()
        .map(|x| x.name().to_string())
        .unwrap_or_else(|_| "unknown device".into())
}

/// Open a capture stream. With `loopback`, `device` is an output device and
/// what it plays is recorded (WASAPI loopback on Windows).
pub fn open_capture(device: &Device, loopback: bool, label: &str) -> Result<Capture> {
    let config = if loopback {
        device.default_output_config()
    } else {
        device.default_input_config()
    }
    .with_context(|| format!("reading default config of {}", device_name(device)))?;

    let rate = config.sample_rate();
    let channels = config.channels();
    let buf = Arc::new(Mutex::new(Vec::<f32>::with_capacity(rate as usize * 65)));
    let error = Arc::new(Mutex::new(None));

    let stream = match config.sample_format() {
        SampleFormat::F32 => build::<f32>(device, &config.into(), channels, &buf, &error),
        SampleFormat::I16 => build::<i16>(device, &config.into(), channels, &buf, &error),
        SampleFormat::I32 => build::<i32>(device, &config.into(), channels, &buf, &error),
        SampleFormat::U16 => build::<u16>(device, &config.into(), channels, &buf, &error),
        SampleFormat::U8 => build::<u8>(device, &config.into(), channels, &buf, &error),
        SampleFormat::F64 => build::<f64>(device, &config.into(), channels, &buf, &error),
        other => bail!("unsupported sample format {other}"),
    }
    .with_context(|| format!("opening {}", device_name(device)))?;
    stream
        .play()
        .with_context(|| format!("starting {}", device_name(device)))?;

    Ok(Capture {
        label: label.to_string(),
        device_name: device_name(device),
        rate,
        channels,
        buf,
        error,
        _stream: stream,
    })
}

fn build<T>(
    device: &Device,
    config: &cpal::StreamConfig,
    channels: u16,
    buf: &Arc<Mutex<Vec<f32>>>,
    error: &Arc<Mutex<Option<String>>>,
) -> Result<Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let ch = channels.max(1) as usize;
    let buf = buf.clone();
    let err = error.clone();
    let stream = device.build_input_stream::<T, _, _>(
        *config,
        move |data: &[T], _| {
            let mut b = buf.lock().unwrap();
            for frame in data.chunks_exact(ch) {
                let sum: f32 = frame.iter().map(|s| s.to_sample::<f32>()).sum();
                b.push(sum / ch as f32);
            }
        },
        move |e| {
            *err.lock().unwrap() = Some(e.to_string());
        },
        None,
    )?;
    Ok(stream)
}

/// Resample mono audio to 16 kHz.
pub fn to_16k(samples: &[f32], rate: u32) -> Result<Vec<f32>> {
    if rate == TARGET_SR || samples.is_empty() {
        return Ok(samples.to_vec());
    }
    let mut rs = Fft::<f32>::new(rate as usize, TARGET_SR as usize, 1024, 1, FixedSync::Input)
        .map_err(|e| anyhow!("resampler: {e}"))?;
    let input = InterleavedSlice::new(samples, 1, samples.len()).map_err(|e| anyhow!("{e}"))?;
    let out = rs
        .process_all(&input, samples.len(), None)
        .map_err(|e| anyhow!("resample: {e}"))?;
    Ok(out.take_data())
}

pub fn write_wav_16k(path: &Path, samples: &[f32]) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: TARGET_SR,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec)?;
    for &s in samples {
        w.write_sample((s.clamp(-1.0, 1.0) * 32767.0) as i16)?;
    }
    w.finalize()?;
    Ok(())
}

/// Resample, write a chunk to `audio_dir` and queue it for transcription.
pub fn save_chunk(
    db_path: &Path,
    audio_dir: &Path,
    raw: &[f32],
    rate: u32,
    source: &str,
    mode: &str,
    started: NaiveDateTime,
) -> Result<PathBuf> {
    std::fs::create_dir_all(audio_dir)?;
    let samples = to_16k(raw, rate)?;
    let path = audio_dir.join(format!("{}_{source}.wav", started.format("%Y%m%d-%H%M%S")));
    write_wav_16k(&path, &samples)?;
    let conn = db::connect(db_path)?;
    db::insert_chunk(&conn, &path, source, mode, started)?;
    println!(
        "  [{source}] saved {} ({:.0}s)",
        path.file_name().unwrap_or_default().to_string_lossy(),
        samples.len() as f32 / TARGET_SR as f32
    );
    Ok(path)
}

/// Open the streams for `mode`: mic first, then loopback if possible.
pub fn open_for_mode(mode: &str) -> Result<Vec<Capture>> {
    let host = cpal::default_host();
    let mic = host
        .default_input_device()
        .ok_or_else(|| anyhow!("no microphone found"))?;
    let mic_label = if mode == "meeting" { "mic" } else { "room" };
    let mic = open_capture(&mic, false, mic_label)?;
    println!(
        "[{}] {}  {} Hz / {}ch",
        mic.label, mic.device_name, mic.rate, mic.channels
    );
    let mut caps = vec![mic];

    if mode == "meeting" && !cfg!(windows) {
        println!(
            "! System audio can only be recorded on Windows. Recording the mic only \
             (on a laptop without headphones it also picks up the other side of the call)."
        );
    } else if mode == "meeting" {
        match host.default_output_device() {
            None => println!("! No output device for system-audio loopback — recording mic only."),
            Some(out) => match open_capture(&out, true, "system") {
                Ok(c) => {
                    println!(
                        "[{}] {}  {} Hz / {}ch",
                        c.label, c.device_name, c.rate, c.channels
                    );
                    caps.push(c);
                }
                Err(e) => {
                    println!("! Could not open system-audio loopback alongside the mic ({e:#}).");
                    println!(
                        "! This machine may allow only one capture stream at a time, or the \
                         platform has no loopback (only Windows does) — continuing with mic only."
                    );
                }
            },
        }
    }
    Ok(caps)
}

/// What the recorder reports while it runs.
pub enum RecordEvent<'a> {
    /// Streams are open. `(label, device name)` per source.
    Started(&'a [(String, String)]),
    /// Loudness of the last ~quarter second, 0..1 RMS.
    Level(&'a str, f32),
    ChunkSaved(&'a str, &'a Path),
    Warning(String),
}

/// Record until `stop` is set, printing progress. Used by the CLI.
pub fn record(db_path: &Path, audio_dir: &Path, mode: &str, stop: &AtomicBool) -> Result<()> {
    record_with(db_path, audio_dir, mode, stop, &|ev| match ev {
        RecordEvent::Started(_) => println!("Recording. Ctrl+C to stop.\n"),
        RecordEvent::Warning(w) => eprintln!("! {w}"),
        _ => {}
    })?;
    println!("\nStopped.");
    Ok(())
}

/// Record until `stop` is set, writing a chunk per source every 60 seconds and
/// reporting progress through `on_event`.
pub fn record_with(
    db_path: &Path,
    audio_dir: &Path,
    mode: &str,
    stop: &AtomicBool,
    on_event: &dyn Fn(RecordEvent),
) -> Result<()> {
    db::connect(db_path)?;
    let caps = open_for_mode(mode)?;
    let names: Vec<(String, String)> = caps
        .iter()
        .map(|c| (c.label.clone(), c.device_name.clone()))
        .collect();
    on_event(RecordEvent::Started(&names));

    let mut started: Vec<(Instant, NaiveDateTime)> = caps
        .iter()
        .map(|_| (Instant::now(), Local::now().naive_local()))
        .collect();
    let mut reported = vec![false; caps.len()];

    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(250));
        for (i, c) in caps.iter().enumerate() {
            if let Some(e) = c.error()
                && !reported[i]
            {
                on_event(RecordEvent::Warning(format!(
                    "[{}] stream error: {e}",
                    c.label
                )));
                reported[i] = true;
            }
            on_event(RecordEvent::Level(
                &c.label,
                c.recent_level(c.rate as usize / 4),
            ));
            if started[i].0.elapsed() >= Duration::from_secs(CHUNK_SECONDS) {
                let raw = c.take();
                let at = started[i].1;
                started[i] = (Instant::now(), Local::now().naive_local());
                if raw.len() < c.rate as usize {
                    // A stream that delivers (almost) nothing: don't queue empty files.
                    if !reported[i] {
                        on_event(RecordEvent::Warning(format!(
                            "[{}] no audio is arriving from {}",
                            c.label, c.device_name
                        )));
                        reported[i] = true;
                    }
                    continue;
                }
                match save_chunk(db_path, audio_dir, &raw, c.rate, &c.label, mode, at) {
                    Ok(p) => on_event(RecordEvent::ChunkSaved(&c.label, &p)),
                    Err(e) => on_event(RecordEvent::Warning(format!(
                        "[{}] could not save chunk: {e:#}",
                        c.label
                    ))),
                }
            }
        }
    }

    for (i, c) in caps.iter().enumerate() {
        let raw = c.take();
        if raw.len() > c.rate as usize {
            let p = save_chunk(
                db_path,
                audio_dir,
                &raw,
                c.rate,
                &c.label,
                mode,
                started[i].1,
            )?;
            on_event(RecordEvent::ChunkSaved(&c.label, &p));
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ diagnostics

pub fn list_devices() -> Result<()> {
    let host = cpal::default_host();
    println!("Audio host: {}", host.id().name());
    let def_in = host.default_input_device().map(|d| device_name(&d));
    let def_out = host.default_output_device().map(|d| device_name(&d));
    println!("\nInputs (microphones):");
    for d in host.input_devices()? {
        let n = device_name(&d);
        let mark = if Some(&n) == def_in.as_ref() {
            "  <- default"
        } else {
            ""
        };
        println!("  {n}{mark}");
    }
    println!("\nOutputs (loopback sources on Windows):");
    for d in host.output_devices()? {
        let n = device_name(&d);
        let mark = if Some(&n) == def_out.as_ref() {
            "  <- default"
        } else {
            ""
        };
        println!("  {n}{mark}");
    }
    Ok(())
}

fn level(samples: &[f32]) -> (f32, f32) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
    let peak = samples.iter().fold(0f32, |m, s| m.max(s.abs()));
    (rms, peak)
}

fn describe(label: &str, raw: &[f32], rate: u32, secs: u64, path: &Path) -> bool {
    let (rms, peak) = level(raw);
    let got = raw.len() as f32 / rate as f32;
    let verdict = if raw.is_empty() {
        "NO AUDIO ARRIVED (stream opened but delivered nothing — likely blocked)"
    } else if peak < 1e-4 {
        "ALL SILENCE (digital zeros — likely blocked by security software, or muted)"
    } else if rms < 0.002 {
        "very quiet (works, but check the input level)"
    } else {
        "OK"
    };
    println!(
        "  {label:<7} {got:>4.1}s of {secs}s  rms {rms:.4}  peak {peak:.3}  -> {verdict}\n          saved {}",
        path.display()
    );
    !raw.is_empty() && peak >= 1e-4
}

fn probe_run(dir: &Path, name: &str, opens: &[(&str, bool)], secs: u64) -> Result<Vec<bool>> {
    let host = cpal::default_host();
    let mut caps = Vec::new();
    for (label, loopback) in opens {
        let dev = if *loopback {
            host.default_output_device()
        } else {
            host.default_input_device()
        };
        let dev = dev.ok_or_else(|| {
            anyhow!(
                "no default {} device",
                if *loopback { "output" } else { "input" }
            )
        })?;
        caps.push(open_capture(&dev, *loopback, label)?);
    }
    std::thread::sleep(Duration::from_secs(secs));
    let mut ok = Vec::new();
    for c in &caps {
        let raw = c.take();
        let path = dir.join(format!("{name}_{}.wav", c.label));
        write_wav_16k(&path, &to_16k(&raw, c.rate)?)?;
        if let Some(e) = c.error() {
            println!("  {:<7} stream error: {e}", c.label);
        }
        ok.push(describe(&c.label, &raw, c.rate, secs, &path));
    }
    Ok(ok)
}

/// Phase 0 check: can this machine record the mic, the system audio, and both at once?
pub fn probe(dir: &Path, secs: u64) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    println!(
        "Neo audio probe. Talk out loud and play something (a YouTube video) the whole time.\n"
    );
    list_devices()?;

    println!("\n1) Microphone alone, {secs}s...");
    let mic = probe_run(dir, "1", &[("mic", false)], secs);
    if let Err(e) = &mic {
        println!("  mic     FAILED to open: {e:#}");
    }

    println!("\n2) System audio (loopback) alone, {secs}s...");
    let sys = probe_run(dir, "2", &[("system", true)], secs);
    if let Err(e) = &sys {
        println!("  system  FAILED to open: {e:#}");
    }

    println!("\n3) Both at once, {secs}s...");
    let both = probe_run(dir, "3", &[("mic", false), ("system", true)], secs);
    if let Err(e) = &both {
        println!("  both    FAILED to open together: {e:#}");
    }

    let mic_ok = matches!(&mic, Ok(v) if v[0]);
    let sys_ok = matches!(&sys, Ok(v) if v[0]);
    let both_ok = matches!(&both, Ok(v) if v.iter().all(|x| *x));
    println!("\nResult:");
    println!(
        "  Microphone       : {}",
        if mic_ok { "works" } else { "BLOCKED or silent" }
    );
    println!(
        "  System audio     : {}",
        if sys_ok { "works" } else { "not available" }
    );
    println!(
        "  Both together    : {}",
        if both_ok {
            "works"
        } else {
            "no (Neo will fall back to mic only)"
        }
    );
    if !mic_ok {
        println!(
            "\n  The mic is blocked for this exe too. Ask IT for a microphone exception for:\n  {}",
            std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        );
    }
    println!("\nListen to the WAV files in {} to confirm.", dir.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_48k_to_16k() {
        let rate = 48000;
        let tone: Vec<f32> = (0..rate)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / rate as f32).sin() * 0.5)
            .collect();
        let out = to_16k(&tone, rate).unwrap();
        assert!(
            (out.len() as i64 - 16000).abs() < 50,
            "got {} samples",
            out.len()
        );
        let (rms, _) = level(&out[1000..15000]);
        assert!((rms - 0.5 / 2f32.sqrt()).abs() < 0.02, "rms {rms}");
    }

    #[test]
    fn wav_roundtrip() {
        let dir = std::env::temp_dir().join(format!("neo-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.wav");
        write_wav_16k(&p, &[0.0, 0.5, -0.5, 1.5]).unwrap();
        let back = crate::transcribe::read_wav_16k_mono(&p).unwrap();
        assert_eq!(back.len(), 4);
        assert!((back[1] - 0.5).abs() < 0.001);
        assert!((back[3] - 1.0).abs() < 0.001); // clipped
        std::fs::remove_dir_all(dir).ok();
    }
}
