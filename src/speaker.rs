//! Speaks text out loud on the machine Dapan runs on (the laptop's own speakers),
//! with the same voice as in Discord. Audio goes to ALSA through FFmpeg.

use std::process::Stdio;
use std::sync::LazyLock;

use anyhow::{Context as _, Result, bail};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use crate::config::Config;
use crate::tts::{split, synthesize};

/// One announcement at a time, so two reminders never talk over each other.
static TURN: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Plays a short chime, then reads `text` aloud on the local speakers.
pub async fn announce(cfg: &Config, http: &reqwest::Client, text: &str) -> Result<()> {
    let chunks = split::split(text);
    if chunks.is_empty() {
        return Ok(());
    }
    // Synthesise the first chunk before taking the turn, so the chime is followed by speech
    // right away instead of a pause.
    let (first, _) = synthesize(cfg, http, &chunks[0]).await?;
    let _turn = TURN.lock().await;
    if let Err(e) = chime(cfg).await {
        tracing::warn!("speaker chime failed: {e:#}");
    }
    play(cfg, first).await?;
    for chunk in &chunks[1..] {
        let (audio, _) = synthesize(cfg, http, chunk).await?;
        play(cfg, audio).await?;
    }
    Ok(())
}

/// Two soft rising notes.
async fn chime(cfg: &Config) -> Result<()> {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:duration=0.16",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=1320:duration=0.28",
            "-filter_complex",
            &format!(
                "[0][1]concat=n=2:v=0:a=1,afade=t=out:st=0.3:d=0.14,volume={:.2}",
                0.35 * cfg.speaker_volume
            ),
        ],
        cfg,
        None,
    )
    .await
}

/// Plays audio bytes (any format FFmpeg reads) and waits until playback ends.
async fn play(cfg: &Config, audio: Vec<u8>) -> Result<()> {
    run_ffmpeg(
        &[
            "-i",
            "pipe:0",
            "-af",
            &format!("volume={:.2}", cfg.speaker_volume),
        ],
        cfg,
        Some(audio),
    )
    .await
}

async fn run_ffmpeg(input_args: &[&str], cfg: &Config, stdin: Option<Vec<u8>>) -> Result<()> {
    let mut child = tokio::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        .args(input_args)
        // Resample to a rate every sound card takes, then output to ALSA.
        .args([
            "-ar",
            "48000",
            "-ac",
            "2",
            "-f",
            "alsa",
            &cfg.speaker_device,
        ])
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("không chạy được ffmpeg")?;
    let writer = match (stdin, child.stdin.take()) {
        (Some(bytes), Some(mut pipe)) => Some(tokio::spawn(async move {
            let _ = pipe.write_all(&bytes).await;
        })),
        _ => None,
    };
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(180),
        child.wait_with_output(),
    )
    .await
    .context("loa phát quá lâu, đã dừng")??;
    if let Some(w) = writer {
        let _ = w.await;
    }
    if !out.status.success() {
        bail!(
            "không phát được ra loa ({}): {}",
            cfg.speaker_device,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}
