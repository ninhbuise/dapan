use std::str::FromStr;

use anyhow::Result;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

pub async fn connect(path: &str) -> Result<SqlitePool> {
    if let Some(parent) = std::path::Path::new(path).parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let opts = SqliteConnectOptions::from_str(&format!("sqlite://{path}"))?.create_if_missing(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(opts)
        .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS reminders (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            user_id    INTEGER NOT NULL,
            channel_id INTEGER NOT NULL,
            text       TEXT    NOT NULL,
            remind_at  INTEGER NOT NULL,
            sent       INTEGER NOT NULL DEFAULT 0
        )",
    )
    .execute(&pool)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS tts_channels (
            guild_id   INTEGER PRIMARY KEY,
            channel_id INTEGER NOT NULL
        )",
    )
    .execute(&pool)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS health_alerts (
            guild_id   INTEGER PRIMARY KEY,
            channel_id INTEGER NOT NULL,
            threshold  INTEGER NOT NULL DEFAULT 95,
            ping_role  INTEGER,
            ping_user  INTEGER
        )",
    )
    .execute(&pool)
    .await?;

    // Jellyfin items already announced (or present when the feature was first turned on).
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS jellyfin_seen (
            item_id TEXT    PRIMARY KEY,
            seen_at INTEGER NOT NULL
        )",
    )
    .execute(&pool)
    .await?;

    // Channel per guild that gets new-movie posts (/movies setup).
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS movie_channels (
            guild_id   INTEGER PRIMARY KEY,
            channel_id INTEGER NOT NULL
        )",
    )
    .execute(&pool)
    .await?;

    // Repeating reminders (/routine). win_start/win_end: active hours in minutes after
    // midnight, NULL = all day. next_at: unix time of the next fire.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS routines (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            user_id    INTEGER NOT NULL,
            channel_id INTEGER NOT NULL,
            text       TEXT    NOT NULL,
            every_secs INTEGER NOT NULL,
            win_start  INTEGER,
            win_end    INTEGER,
            speak      INTEGER NOT NULL DEFAULT 0,
            paused     INTEGER NOT NULL DEFAULT 0,
            next_at    INTEGER NOT NULL
        )",
    )
    .execute(&pool)
    .await?;

    // Voice each user picked with /voice (a voice name, or "random").
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS user_voices (
            user_id INTEGER PRIMARY KEY,
            voice   TEXT    NOT NULL
        )",
    )
    .execute(&pool)
    .await?;

    // Columns added after the tables above first shipped. SQLite has no ADD COLUMN IF NOT
    // EXISTS, so an existing column ("duplicate column name") is fine.
    // reminders.speak: read aloud on the laptop (owner only). routines.last_msg_id: the
    // message the routine posted last time, deleted when it posts the next one.
    for sql in [
        "ALTER TABLE reminders ADD COLUMN speak INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE routines ADD COLUMN last_msg_id INTEGER",
    ] {
        if let Err(e) = sqlx::query(sql).execute(&pool).await
            && !e.to_string().contains("duplicate column name")
        {
            return Err(e.into());
        }
    }

    // Daily forecast per guild (/weather-daily). minute: minutes after midnight in `tz`.
    // last_sent: local date (YYYY-MM-DD) of the last post, so it goes out once a day.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS weather_daily (
            guild_id   INTEGER PRIMARY KEY,
            channel_id INTEGER NOT NULL,
            city       TEXT    NOT NULL,
            lat        REAL    NOT NULL,
            lon        REAL    NOT NULL,
            tz         TEXT    NOT NULL,
            minute     INTEGER NOT NULL,
            last_sent  TEXT
        )",
    )
    .execute(&pool)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS kv (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        )",
    )
    .execute(&pool)
    .await?;

    Ok(pool)
}
