use anyhow::{Context as _, Result};
use chrono::NaiveTime;
use chrono_tz::Tz;

/// A backup folder the health monitor checks: the newest file ending in `suffix` must be
/// younger than `max_age`.
#[derive(Debug, Clone)]
pub struct BackupWatch {
    pub dir: std::path::PathBuf,
    pub suffix: String,
    pub max_age: std::time::Duration,
}

/// All runtime settings, read from environment variables (or `.env`).
#[derive(Debug, Clone)]
pub struct Config {
    pub discord_token: String,
    /// When set, slash commands are registered to this guild only (shows up instantly).
    pub guild_id: Option<u64>,

    pub spotify_client_id: Option<String>,
    pub spotify_client_secret: Option<String>,

    /// Secret iCal address of a Google Calendar (optional).
    pub ical_url: Option<String>,
    /// Text channel that receives notifications (weather, calendar).
    pub notify_channel_id: Option<u64>,
    /// User that receives notifications by DM.
    pub owner_user_id: Option<u64>,
    /// Minutes before a calendar event to send a reminder.
    pub remind_before_min: i64,

    pub home_city: String,
    pub home_lat: f64,
    pub home_lon: f64,
    pub morning_time: NaiveTime,
    pub tz: Tz,

    pub tts_voice: String,
    /// Pitch shift in semitones applied with FFmpeg (higher = cuter).
    pub tts_pitch: f32,
    /// Speaking speed multiplier (1.0 = normal).
    pub tts_speed: f32,
    /// URL of the local VieNeu-TTS server. When set, it is used first and Edge is the fallback.
    pub tts_local_url: Option<String>,
    /// Voice for the local server: a preset name ("Mai Anh") or a cloned voice name.
    pub tts_local_voice: Option<String>,

    /// Autoplay related songs when the queue runs out, until /autoplay changes it.
    pub autoplay: bool,

    /// User services whose stop should raise a health alert (HEALTH_SERVICES, comma separated).
    pub health_services: Vec<String>,
    /// Folder of nightly backup archives to watch (HEALTH_BACKUP_DIR); off when unset.
    pub health_backup: Option<BackupWatch>,

    /// Jellyfin server the bot watches for new movies (JELLYFIN_URL).
    pub jellyfin_url: String,
    /// Jellyfin API key; the new-movie announcements are off without it.
    pub jellyfin_api_key: Option<String>,
    /// Address people open Jellyfin at, used for links in the announcements.
    pub jellyfin_public_url: Option<String>,
    /// Channel for new-movie announcements; falls back to NOTIFY_CHANNEL_ID.
    pub movie_channel_id: Option<u64>,

    /// ALSA device the laptop speaker announcements play on (SPEAKER_DEVICE).
    pub speaker_device: String,
    /// Loudness of speaker announcements (1.0 = as synthesised).
    pub speaker_volume: f32,
    /// Local voices announcements pick from at random; `None` = every voice the server has.
    pub speaker_voices: Option<Vec<String>>,
    /// ALSA mixer control turned back on when muted (`None` = leave the mixer alone).
    pub speaker_mixer: Option<String>,
    pub speaker_mixer_level: String,
    /// The home music library (~/projects/music): its address and API key (MUSIC_URL, MUSIC_TOKEN).
    pub music_url: String,
    pub music_token: Option<String>,
    /// Default active hours of /routine reminders; `None` = around the clock.
    pub routine_hours: Option<crate::routines::Window>,

    pub database_path: String,

    /// Local push endpoint for other programs (camera alerts); None = off. See push.rs.
    pub push_listen: Option<std::net::SocketAddr>,
}

fn opt(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn opt_parse<T: std::str::FromStr>(key: &str) -> Result<Option<T>>
where
    T::Err: std::fmt::Display,
{
    match opt(key) {
        None => Ok(None),
        Some(v) => v
            .parse::<T>()
            .map(Some)
            .map_err(|e| anyhow::anyhow!("invalid value for {key}: {e}")),
    }
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let morning = opt("MORNING_TIME").unwrap_or_else(|| "06:30".into());
        let tz_name = opt("TIMEZONE").unwrap_or_else(|| "Asia/Ho_Chi_Minh".into());

        Ok(Self {
            discord_token: opt("DISCORD_TOKEN")
                .context("DISCORD_TOKEN is missing (see .env.example)")?,
            guild_id: opt_parse("GUILD_ID")?,
            spotify_client_id: opt("SPOTIFY_CLIENT_ID"),
            spotify_client_secret: opt("SPOTIFY_CLIENT_SECRET"),
            ical_url: opt("ICAL_URL"),
            notify_channel_id: opt_parse("NOTIFY_CHANNEL_ID")?,
            owner_user_id: opt_parse("OWNER_USER_ID")?,
            remind_before_min: opt_parse("REMIND_BEFORE_MIN")?.unwrap_or(15),
            home_city: opt("HOME_CITY").unwrap_or_else(|| "Hà Nội".into()),
            home_lat: opt_parse("HOME_LAT")?.unwrap_or(21.0285),
            home_lon: opt_parse("HOME_LON")?.unwrap_or(105.8542),
            morning_time: NaiveTime::parse_from_str(&morning, "%H:%M")
                .with_context(|| format!("MORNING_TIME must look like 06:30, got {morning}"))?,
            tz: tz_name
                .parse::<Tz>()
                .map_err(|e| anyhow::anyhow!("invalid TIMEZONE {tz_name}: {e}"))?,
            tts_voice: opt("TTS_VOICE").unwrap_or_else(|| {
                "Microsoft Server Speech Text to Speech Voice (vi-VN, HoaiMyNeural)".into()
            }),
            tts_pitch: opt_parse("TTS_PITCH")?.unwrap_or(2.5),
            tts_speed: opt_parse("TTS_SPEED")?.unwrap_or(1.05),
            tts_local_url: opt("TTS_LOCAL_URL"),
            tts_local_voice: opt("TTS_LOCAL_VOICE"),
            autoplay: opt_parse("AUTOPLAY")?.unwrap_or(true),
            health_services: opt("HEALTH_SERVICES")
                .map(|v| {
                    v.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            health_backup: match opt("HEALTH_BACKUP_DIR") {
                None => None,
                Some(dir) => Some(BackupWatch {
                    dir: dir.into(),
                    suffix: opt("HEALTH_BACKUP_SUFFIX").unwrap_or_else(|| ".tar.zst".into()),
                    max_age: std::time::Duration::from_secs(
                        opt_parse::<u64>("HEALTH_BACKUP_MAX_AGE_HOURS")?.unwrap_or(26) * 3600,
                    ),
                }),
            },
            jellyfin_url: opt("JELLYFIN_URL")
                .unwrap_or_else(|| "http://127.0.0.1:8096".into())
                .trim_end_matches('/')
                .to_string(),
            jellyfin_api_key: opt("JELLYFIN_API_KEY"),
            jellyfin_public_url: opt("JELLYFIN_PUBLIC_URL")
                .map(|u| u.trim_end_matches('/').to_string()),
            movie_channel_id: opt_parse("MOVIE_CHANNEL_ID")?,
            speaker_device: opt("SPEAKER_DEVICE").unwrap_or_else(|| "default".into()),
            speaker_volume: opt_parse("SPEAKER_VOLUME")?.unwrap_or(1.0),
            speaker_voices: match opt("SPEAKER_VOICES").as_deref() {
                None | Some("random") => None,
                Some(v) => Some(
                    v.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                ),
            },
            speaker_mixer: match opt("SPEAKER_MIXER").as_deref() {
                Some("off" | "none") => None,
                Some(c) => Some(c.to_string()),
                None => Some("Master".into()),
            },
            speaker_mixer_level: opt("SPEAKER_MIXER_LEVEL").unwrap_or_else(|| "100%".into()),
            music_url: opt("MUSIC_URL").unwrap_or_else(|| "http://127.0.0.1:8310".into()),
            music_token: opt("MUSIC_TOKEN"),
            routine_hours: crate::routines::Window::parse(
                &opt("ROUTINE_HOURS").unwrap_or_else(|| "07:00-23:00".into()),
            )
            .context("ROUTINE_HOURS")?,
            database_path: opt("DATABASE_PATH").unwrap_or_else(|| "data/dapan.db".into()),
            push_listen: match opt("PUSH_LISTEN").as_deref() {
                Some("off") => None,
                Some(v) => Some(
                    v.parse()
                        .map_err(|e| anyhow::anyhow!("invalid PUSH_LISTEN {v}: {e}"))?,
                ),
                None => Some(([127, 0, 0, 1], 7690).into()),
            },
        })
    }
}
