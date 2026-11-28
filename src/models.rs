//! Downloads the Whisper and VAD model files on first use.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

const WHISPER_BASE_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main";
const VAD_URL: &str =
    "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v5.1.2.bin";
const VAD_FILE: &str = "ggml-silero-v5.1.2.bin";

/// Resolve a Whisper model. `name` is either a path to a `.bin` file or a
/// whisper.cpp model name such as `tiny`, `base`, `small`, `small-q8_0`, `medium`.
pub fn whisper_model(models_dir: &Path, name: &str) -> Result<PathBuf> {
    let as_path = Path::new(name);
    if as_path.extension().is_some_and(|e| e == "bin") {
        if as_path.exists() {
            return Ok(as_path.to_path_buf());
        }
        bail!("model file {} not found", as_path.display());
    }
    let file = format!("ggml-{name}.bin");
    let dest = models_dir.join(&file);
    ensure(&dest, &format!("{WHISPER_BASE_URL}/{file}"))?;
    Ok(dest)
}

pub fn vad_model(models_dir: &Path) -> Result<PathBuf> {
    let dest = models_dir.join(VAD_FILE);
    ensure(&dest, VAD_URL)?;
    Ok(dest)
}

fn ensure(dest: &Path, url: &str) -> Result<()> {
    if dest.exists() {
        return Ok(());
    }
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    eprintln!("Downloading {name} (first run only)...");

    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(None)
        .build()?;
    let mut resp = client
        .get(url)
        .send()
        .with_context(|| format!("downloading {url}"))?;
    if !resp.status().is_success() {
        bail!("downloading {url}: HTTP {}", resp.status());
    }
    let total = resp.content_length();
    let part = dest.with_extension("bin.part");
    let mut out = File::create(&part)?;
    let mut buf = vec![0u8; 1 << 16];
    let (mut done, mut last_pct) = (0u64, u64::MAX);
    loop {
        let n = resp.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        done += n as u64;
        if let Some(t) = total.filter(|t| *t > 20_000_000) {
            let pct = done * 100 / t;
            if pct / 10 != last_pct / 10 {
                eprintln!("  {pct}% of {} MB", t / 1_000_000);
                last_pct = pct;
            }
        }
    }
    out.flush()?;
    drop(out);
    if let Some(t) = total
        && done != t
    {
        bail!("download of {name} incomplete ({done} of {t} bytes)");
    }
    std::fs::rename(&part, dest)?;
    Ok(())
}
