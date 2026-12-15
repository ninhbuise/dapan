//! Background jobs: reminders, repeating routines, calendar notifications, morning brief, weather alerts,
//! daily forecasts per server (/weather-daily),
//! iCal refresh, new-movie announcements, idle voice disconnect and the local push endpoint
//! (camera alerts, see push.rs).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, Timelike, Utc};
use poise::serenity_prelude::{Cache, ChannelId, CreateEmbed, CreateMessage, GuildId, Http};
use songbird::Songbird;
use sqlx::SqlitePool;
use tokio::sync::RwLock;

use crate::Data;
use crate::calendar::{self, ical::Occurrence};
use crate::config::Config;
use crate::notify::{PINK, broadcast};
use crate::weather;

#[derive(Clone)]
struct Shared {
    http: Arc<Http>,
    cache: Arc<Cache>,
    cfg: Arc<Config>,
    client: reqwest::Client,
    db: SqlitePool,
    calendar: Arc<RwLock<Vec<Occurrence>>>,
    songbird: Arc<Songbird>,
    last_activity: Arc<StdMutex<HashMap<GuildId, Instant>>>,
    music: crate::music::auto::MusicState,
}

pub fn spawn_all(http: Arc<Http>, cache: Arc<Cache>, data: &Data) {
    let s = Shared {
        http,
        cache,
        cfg: data.cfg.clone(),
        client: data.http.clone(),
        db: data.db.clone(),
        calendar: data.calendar.clone(),
        songbird: data.songbird.clone(),
        last_activity: data.last_activity.clone(),
        music: data.music.clone(),
    };
    tokio::spawn(crate::health::monitor::run(
        s.http.clone(),
        s.db.clone(),
        data.cfg.health_services.clone(),
        data.cfg.health_backup.clone(),
    ));
    tokio::spawn(crate::movies::run(
        s.http.clone(),
        s.cfg.clone(),
        s.client.clone(),
        s.db.clone(),
    ));
    tokio::spawn(crate::push::run(
        s.http.clone(),
        s.cfg.clone(),
        s.client.clone(),
    ));
    tokio::spawn(ical_refresher(s.clone()));
    tokio::spawn(clock(s.clone()));
    tokio::spawn(idle_disconnect(s));
}

async fn ical_refresher(s: Shared) {
    let Some(url) = s.cfg.ical_url.clone() else {
        return;
    };
    let mut tick = tokio::time::interval(Duration::from_secs(300));
    loop {
        tick.tick().await;
        match calendar::ical::fetch(&s.client, &url, s.cfg.tz).await {
            Ok(events) => {
                tracing::info!("iCal: {} upcoming occurrences", events.len());
                *s.calendar.write().await = events;
            }
            Err(e) => tracing::warn!("iCal fetch failed: {e:#}"),
        }
    }
}

/// Runs every 30 s and fires whatever is due.
async fn clock(s: Shared) {
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    let mut sent_events: HashSet<(String, i64, &'static str)> = HashSet::new();
    let mut last_morning: Option<NaiveDate> = None;
    let mut last_alert_hour: Option<(NaiveDate, u32)> = None;
    let mut sent_alerts: HashSet<(NaiveDate, weather::AlertKind)> = HashSet::new();

    loop {
        tick.tick().await;
        let now = Utc::now();
        let local = now.with_timezone(&s.cfg.tz);
        let today = local.date_naive();

        if let Err(e) = due_reminders(&s, now).await {
            tracing::warn!("reminders: {e:#}");
        }
        if let Err(e) = crate::routines::fire_due(&s.http, &s.cfg, &s.client, &s.db, now).await {
            tracing::warn!("routines: {e:#}");
        }
        calendar_events(&s, now, &mut sent_events).await;
        if let Err(e) = weather::daily::fire_due(&s.http, &s.client, &s.db, now).await {
            tracing::warn!("daily weather: {e:#}");
        }

        // Morning brief: once a day, within an hour after MORNING_TIME.
        let t = local.time();
        let late = t.signed_duration_since(s.cfg.morning_time);
        if last_morning != Some(today)
            && late >= chrono::Duration::zero()
            && late < chrono::Duration::hours(1)
        {
            last_morning = Some(today);
            morning_brief(&s, today).await;
        }

        // Severe weather: check once per hour.
        if last_alert_hour != Some((today, local.hour())) {
            last_alert_hour = Some((today, local.hour()));
            sent_alerts.retain(|(d, _)| *d == today);
            weather_alerts(
                &s,
                &local.format("%Y-%m-%dT%H").to_string(),
                today,
                &mut sent_alerts,
            )
            .await;
        }

        sent_events.retain(|(_, ts, _)| *ts > now.timestamp() - 86_400);
    }
}

async fn due_reminders(s: &Shared, now: DateTime<Utc>) -> anyhow::Result<()> {
    let rows: Vec<(i64, i64, i64, String, bool)> = sqlx::query_as(
        "SELECT id, user_id, channel_id, text, speak FROM reminders WHERE sent = 0 AND remind_at <= ?",
    )
    .bind(now.timestamp())
    .fetch_all(&s.db)
    .await?;
    for (id, user, channel, text, speak) in rows {
        // Read aloud on the laptop: the owner's reminders only (checked again here).
        if speak && crate::routines::can_speak(&s.cfg, user as u64) {
            let (cfg, client, line) = (
                s.cfg.clone(),
                s.client.clone(),
                crate::routines::spoken(&text),
            );
            tokio::spawn(async move {
                if let Err(e) =
                    crate::speaker::announce(&cfg, &client, &line.text, Some(line.gender)).await
                {
                    tracing::warn!("reminder #{id} speaker failed: {e:#}");
                }
            });
        }
        let msg = CreateMessage::new().content(format!(
            "⏰ <@{user}> ơi, đến giờ rồi nè: **{text}** (｡•̀ᴗ-)✧"
        ));
        if let Err(e) = ChannelId::new(channel as u64)
            .send_message(&s.http, msg)
            .await
        {
            tracing::warn!("reminder #{id} delivery failed: {e}");
        }
        sqlx::query("UPDATE reminders SET sent = 1 WHERE id = ?")
            .bind(id)
            .execute(&s.db)
            .await?;
    }
    Ok(())
}

async fn calendar_events(
    s: &Shared,
    now: DateTime<Utc>,
    sent: &mut HashSet<(String, i64, &'static str)>,
) {
    let before = chrono::Duration::minutes(s.cfg.remind_before_min);
    let due: Vec<(Occurrence, &'static str)> = {
        let events = s.calendar.read().await;
        events
            .iter()
            .filter(|o| !o.all_day)
            .filter_map(|o| {
                let ts = o.start.timestamp();
                if now >= o.start - before
                    && now < o.start
                    && !sent.contains(&(o.uid.clone(), ts, "pre"))
                {
                    Some((o.clone(), "pre"))
                } else if now >= o.start
                    && now < o.start + chrono::Duration::minutes(5)
                    && !sent.contains(&(o.uid.clone(), ts, "start"))
                {
                    Some((o.clone(), "start"))
                } else {
                    None
                }
            })
            .collect()
    };
    for (o, kind) in due {
        sent.insert((o.uid.clone(), o.start.timestamp(), kind));
        // Don't send both when we only noticed the event after it started.
        if kind == "start" {
            sent.insert((o.uid.clone(), o.start.timestamp(), "pre"));
        }
        let ts = o.start.timestamp();
        let title = if kind == "pre" {
            "📅 Sắp đến lịch rồi nè"
        } else {
            "🔔 Đến giờ rồi!"
        };
        let mut e = CreateEmbed::new()
            .title(title)
            .description(format!("**{}**\n<t:{ts}:t> (<t:{ts}:R>)", o.summary))
            .color(PINK);
        if let Some(l) = &o.location {
            e = e.field("📍 Địa điểm", l, false);
        }
        broadcast(&s.http, &s.cfg, e).await;
    }
}

async fn morning_brief(s: &Shared, today: NaiveDate) {
    match weather::forecast(&s.client, s.cfg.home_lat, s.cfg.home_lon, s.cfg.tz.name()).await {
        Ok(f) => {
            let e = weather::forecast_embed(&s.cfg.home_city, &f, "🌅 Chào buổi sáng");
            broadcast(&s.http, &s.cfg, e).await;
        }
        Err(e) => tracing::warn!("morning forecast failed: {e:#}"),
    }
    let events = s.calendar.read().await.clone();
    // Only the owner's own reminders go into the brief, never other users'.
    match calendar::agenda_from(&events, &s.db, s.cfg.tz, today, s.cfg.owner_user_id).await {
        Ok(text) if !text.is_empty() => {
            let e = CreateEmbed::new()
                .title("📅 Lịch hôm nay")
                .description(text)
                .color(PINK);
            broadcast(&s.http, &s.cfg, e).await;
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("morning agenda failed: {e:#}"),
    }
}

async fn weather_alerts(
    s: &Shared,
    hour_prefix: &str,
    today: NaiveDate,
    sent: &mut HashSet<(NaiveDate, weather::AlertKind)>,
) {
    let f =
        match weather::forecast(&s.client, s.cfg.home_lat, s.cfg.home_lon, s.cfg.tz.name()).await {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!("weather alert check failed: {e:#}");
                return;
            }
        };
    for a in weather::find_alerts(&f.hourly, hour_prefix, 3) {
        if !sent.insert((today, a.kind.clone())) {
            continue;
        }
        let e = CreateEmbed::new()
            .title(format!("⚠️ Cảnh báo thời tiết · {}", s.cfg.home_city))
            .description(format!("Khoảng **{}**: {}", a.at, a.detail))
            .color(0xFF6B6B);
        broadcast(&s.http, &s.cfg, e).await;
    }
}

/// Leaves voice after 5 minutes with an empty queue and no speech, or after 5 minutes
/// with nobody (except bots) left in the voice channel, even if music is still playing.
async fn idle_disconnect(s: Shared) {
    const IDLE: Duration = Duration::from_secs(300);
    const ALONE: Duration = Duration::from_secs(300);
    let mut alone_since: HashMap<GuildId, Instant> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    loop {
        tick.tick().await;
        let calls: Vec<_> = s.songbird.iter().collect();
        let live: HashSet<GuildId> = calls.iter().map(|(g, _)| GuildId::new(g.0.get())).collect();
        alone_since.retain(|g, _| live.contains(g));
        s.last_activity
            .lock()
            .unwrap()
            .retain(|g, _| live.contains(g));

        for (gid, call) in calls {
            let guild = GuildId::new(gid.0.get());
            let (channel, empty) = {
                let c = call.lock().await;
                (c.current_channel(), c.queue().is_empty())
            };
            let Some(channel) = channel else {
                continue;
            };
            let channel = ChannelId::new(channel.0.get());

            // Nobody left listening: count only humans in the bot's channel.
            let alone = !has_listeners(&s.cache, guild, channel);
            let mut leave = None;
            if alone {
                let since = *alone_since.entry(guild).or_insert_with(Instant::now);
                if since.elapsed() >= ALONE {
                    leave = Some("nobody left in voice");
                }
            } else {
                alone_since.remove(&guild);
            }

            if leave.is_none() {
                let mut acts = s.last_activity.lock().unwrap();
                if !empty {
                    acts.insert(guild, Instant::now());
                } else if acts.entry(guild).or_insert_with(Instant::now).elapsed() > IDLE {
                    leave = Some("idle");
                }
            }

            if let Some(why) = leave {
                tracing::info!("leaving voice in guild {guild}: {why}");
                if let Some(g) = s.music.lock().unwrap().get_mut(&guild) {
                    g.stopped = true;
                    g.loop_mode = crate::music::auto::LoopMode::Off;
                }
                call.lock().await.queue().stop();
                let _ = s.songbird.remove(guild).await;
                s.last_activity.lock().unwrap().remove(&guild);
                alone_since.remove(&guild);
            }
        }
    }
}

/// Whether a non-bot user is in `channel`, from the gateway cache. Unknown users count as people.
fn has_listeners(cache: &Cache, guild: GuildId, channel: ChannelId) -> bool {
    let me = cache.current_user().id;
    let Some(g) = cache.guild(guild) else {
        return true; // no cache data: don't leave on a guess
    };
    g.voice_states.values().any(|vs| {
        vs.channel_id == Some(channel)
            && vs.user_id != me
            && !vs
                .member
                .as_ref()
                .map(|m| m.user.bot)
                .or_else(|| g.members.get(&vs.user_id).map(|m| m.user.bot))
                .unwrap_or(false)
    })
}
