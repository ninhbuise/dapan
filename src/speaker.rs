//! Speaks text out loud on the machine Dapan runs on (the laptop's own speakers),
//! with the same voice as in Discord. Audio goes to ALSA through FFmpeg.

use std::process::Stdio;
use std::sync::{LazyLock, Mutex as StdMutex};

use anyhow::{Context as _, Result, bail};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use crate::config::Config;
use crate::tts::local::{self, Gender};
use crate::tts::{split, synthesize_with};

/// One announcement at a time, so two reminders never talk over each other.
static TURN: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
/// Voice of the previous announcement, so the random pick doesn't repeat it.
static LAST_VOICE: StdMutex<Option<String>> = StdMutex::new(None);

/// Plays a short chime, then reads `text` aloud on the local speakers, in a voice of
/// `gender` when the voice server says which voices those are. Returns the voice used.
pub async fn announce(
    cfg: &Config,
    http: &reqwest::Client,
    text: &str,
    gender: Option<Gender>,
) -> Result<String> {
    announce_pitched(cfg, http, text, gender, None, 0.0, false).await
}

/// Like [`announce`], with the voice shifted `semitones` higher (negative = lower), on top of
/// TTS_PITCH. Camera alarms use a high female voice so they stand out from reminders.
/// `beeps`: three sharp high beeps instead of the soft chime (camera alerts).
pub async fn announce_pitched(
    cfg: &Config,
    http: &reqwest::Client,
    text: &str,
    gender: Option<Gender>,
    named: Option<&str>,
    semitones: f32,
    beeps: bool,
) -> Result<String> {
    let semitones = semitones.clamp(-6.0, 6.0);
    let chunks = split::split(text);
    if chunks.is_empty() {
        return Ok(String::new());
    }
    // One voice for the whole announcement: the one asked for by name, else a random pick.
    let voice = match named.filter(|v| !v.trim().is_empty()) {
        Some(v) => Some(v.trim().to_string()),
        None => pick_voice(cfg, http, gender).await,
    };
    let voice = voice.as_deref();
    // Synthesise the first chunk before taking the turn, so the chime is followed by speech
    // right away instead of a pause.
    let (first, _) = synthesize_with(cfg, http, &chunks[0], voice).await?;
    let _turn = TURN.lock().await;
    ensure_mixer(cfg).await;
    let intro = if beeps {
        beep(cfg).await
    } else {
        chime(cfg).await
    };
    if let Err(e) = intro {
        tracing::warn!("speaker chime failed: {e:#}");
    }
    play(cfg, first, semitones).await?;
    for chunk in &chunks[1..] {
        let (audio, _) = synthesize_with(cfg, http, chunk, voice).await?;
        play(cfg, audio, semitones).await?;
    }
    Ok(voice.unwrap_or("mặc định").to_string())
}

/// A random local voice from `SPEAKER_VOICES` ("random" = every voice the server has),
/// of `gender` when the server lists any in that pool, never the same as last time when
/// there is a choice. `None` = the default voice.
async fn pick_voice(
    cfg: &Config,
    http: &reqwest::Client,
    gender: Option<Gender>,
) -> Option<String> {
    let url = cfg.tts_local_url.as_deref()?;
    let mut pool: Vec<String> = match &cfg.speaker_voices {
        Some(list) => list.clone(),
        None => match local::voices(http, url).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("could not list local voices: {e:#}");
                return None;
            }
        },
    };
    if let Some(gender) = gender {
        match local::voices_of(http, url, gender).await {
            Ok(of_gender) => {
                let matching: Vec<String> = pool
                    .iter()
                    .filter(|v| of_gender.contains(v))
                    .cloned()
                    .collect();
                if matching.is_empty() {
                    tracing::warn!("no {gender:?} voice among the speaker voices, using any");
                } else {
                    pool = matching;
                }
            }
            Err(e) => tracing::warn!("could not list {gender:?} voices: {e:#}"),
        }
    }
    let mut last = LAST_VOICE.lock().unwrap();
    let choices: Vec<&String> = pool
        .iter()
        .filter(|v| pool.len() < 2 || Some(*v) != last.as_ref())
        .collect();
    if choices.is_empty() {
        return None;
    }
    let i = crate::tts::random_below(choices.len());
    let v = choices[i].clone();
    *last = Some(v.clone());
    Some(v)
}

/// Sets the mixer control to `SPEAKER_MIXER_LEVEL` and unmutes it before every announcement,
/// so reminders are always loud (the card also comes up muted at 0% after a reboot).
/// Needs `amixer` (alsa-utils).
async fn ensure_mixer(cfg: &Config) {
    let Some(control) = cfg.speaker_mixer.as_deref() else {
        return;
    };
    match tokio::process::Command::new("amixer")
        .args(["-q", "sset", control, &cfg.speaker_mixer_level, "unmute"])
        .output()
        .await
    {
        Ok(o) if o.status.success() => {}
        Ok(o) => tracing::warn!(
            "amixer sset {control}: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => tracing::warn!(
            "amixer not found, can't set the speaker volume (apt install alsa-utils): {e}"
        ),
    }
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

/// Bip bip bip: three short 3.6 kHz beeps at full scale, then a short pause before the speech.
async fn beep(cfg: &Config) -> Result<()> {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=sin(2*PI*3600*t)*lt(mod(t\\,0.22)\\,0.13)*lt(t\\,0.62):s=48000:d=0.8",
            "-af",
            &format!("volume={:.2}", cfg.speaker_volume.min(1.0)),
        ],
        cfg,
        None,
    )
    .await
}

/// Plays audio bytes (any format FFmpeg reads) and waits until playback ends.
/// `semitones` != 0 shifts the pitch and keeps the speed (asetrate raises both, atempo undoes
/// the speed change).
async fn play(cfg: &Config, audio: Vec<u8>, semitones: f32) -> Result<()> {
    let mut filter = String::new();
    if semitones.abs() > 0.01 {
        let f = 2f32.powf(semitones / 12.0);
        filter = format!(
            "aresample=48000,asetrate={},aresample=48000,atempo={:.4},",
            (48_000.0 * f).round() as u32,
            1.0 / f
        );
    }
    filter.push_str(&format!("volume={:.2}", cfg.speaker_volume));
    run_ffmpeg(&["-i", "pipe:0", "-af", &filter], cfg, Some(audio)).await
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
