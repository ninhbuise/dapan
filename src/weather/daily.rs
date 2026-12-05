//! Daily forecast per server: `/weather-daily set` picks a channel, a city and a time; the
//! scheduler posts that city's forecast there every day at that time, in the city's own
//! time zone.

use anyhow::{Context as _, Result};
use chrono::{DateTime, NaiveTime, Timelike, Utc};
use chrono_tz::Tz;
use poise::CreateReply;
use poise::serenity_prelude::{self as serenity, ChannelId, CreateEmbed, CreateMessage, Http};
use sqlx::SqlitePool;

use super::{Place, forecast, forecast_embed, geocode};
use crate::calendar::time_parse::parse_time;
use crate::notify::PINK;
use crate::{Context, Error};

/// A late post (bot down at the time) still goes out within this many minutes.
const GRACE_MINUTES: i64 = 60;

#[derive(sqlx::FromRow)]
struct Subscription {
    guild_id: i64,
    channel_id: i64,
    city: String,
    lat: f64,
    lon: f64,
    tz: String,
    minute: i64,
    last_sent: Option<String>,
}

impl Subscription {
    fn tz(&self) -> Tz {
        self.tz.parse().unwrap_or(chrono_tz::Asia::Ho_Chi_Minh)
    }

    fn time(&self) -> String {
        format!("{:02}:{:02}", self.minute / 60, self.minute % 60)
    }

    /// The local date to post for at `now`, if a post is due: past today's time (by less
    /// than `GRACE_MINUTES`) and not posted yet today.
    fn due(&self, now: DateTime<Utc>) -> Option<String> {
        let local = now.with_timezone(&self.tz());
        let minute = i64::from(local.hour() * 60 + local.minute());
        let late = minute - self.minute;
        let today = local.format("%Y-%m-%d").to_string();
        ((0..GRACE_MINUTES).contains(&late) && self.last_sent.as_deref() != Some(&today))
            .then_some(today)
    }
}

/// Dự báo thời tiết mỗi ngày cho server: đặt giờ và thành phố, tắt, xem, gửi thử
#[poise::command(
    slash_command,
    guild_only,
    rename = "weather-daily",
    default_member_permissions = "MANAGE_GUILD",
    required_permissions = "MANAGE_GUILD",
    subcommands("set", "off", "show", "test"),
    subcommand_required
)]
pub async fn weather_daily(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// Gửi dự báo mỗi ngày vào một kênh, theo giờ và thành phố bạn chọn
#[poise::command(slash_command, guild_only, required_permissions = "MANAGE_GUILD")]
async fn set(
    ctx: Context<'_>,
    #[description = "Giờ gửi mỗi ngày, theo giờ của thành phố: 06:30, 7h, 7h30"] gio: String,
    #[description = "Thành phố (mặc định: nhà)"] thanh_pho: Option<String>,
    #[description = "Kênh nhận dự báo (mặc định: kênh này)"]
    #[channel_types("Text", "News")]
    kenh: Option<serenity::GuildChannel>,
) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    let data = ctx.data();
    let guild = ctx.guild_id().context("guild only")?;
    let time = parse_time(gio.trim())
        .with_context(|| format!("Giờ \"{gio}\" chưa đúng, ghi kiểu 06:30, 7h hoặc 7h30 nha"))?;
    let place = match thanh_pho.as_deref().map(str::trim) {
        Some(city) if !city.is_empty() => geocode(&data.http, city).await?,
        _ => Place {
            name: data.cfg.home_city.clone(),
            lat: data.cfg.home_lat,
            lon: data.cfg.home_lon,
            tz: None,
        },
    };
    let tz = place
        .tz
        .as_deref()
        .and_then(|tz| tz.parse::<Tz>().ok())
        .unwrap_or(data.cfg.tz);
    let channel = kenh.map_or(ctx.channel_id(), |c| c.id);
    let when = format!("{:02}:{:02}", time.hour(), time.minute());

    // Prove the bot can post there before saving.
    let hello = CreateEmbed::new()
        .title("🌤️ Đã bật dự báo thời tiết mỗi ngày")
        .description(format!(
            "Mỗi ngày lúc **{when}** ({}), Dapan sẽ gửi dự báo cho **{}** vào đây nha ✨\n\
             Dùng `/weather-daily test` để xem thử, `/weather-daily off` để tắt.",
            tz.name(),
            place.name
        ))
        .color(PINK);
    channel
        .send_message(ctx.http(), CreateMessage::new().embed(hello))
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "Dapan không gửi được vào <#{channel}> ({e}). Cho Dapan quyền View Channel, Send Messages và Embed Links ở kênh đó nha"
            )
        })?;

    // A new setting starts fresh: if its time has just passed today, it posts right away.
    sqlx::query(
        "INSERT OR REPLACE INTO weather_daily
             (guild_id, channel_id, city, lat, lon, tz, minute, last_sent)
         VALUES (?, ?, ?, ?, ?, ?, ?, NULL)",
    )
    .bind(guild.get() as i64)
    .bind(channel.get() as i64)
    .bind(&place.name)
    .bind(place.lat)
    .bind(place.lon)
    .bind(tz.name())
    .bind(minutes(time))
    .execute(&data.db)
    .await?;

    ctx.send(
        CreateReply::default()
            .content(format!(
                "Xong! Dự báo cho **{}** sẽ vào <#{channel}> lúc **{when}** mỗi ngày ☀️",
                place.name
            ))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Tắt dự báo mỗi ngày ở server này
#[poise::command(slash_command, guild_only, required_permissions = "MANAGE_GUILD")]
async fn off(ctx: Context<'_>) -> Result<(), Error> {
    let guild = ctx.guild_id().context("guild only")?;
    let done = sqlx::query("DELETE FROM weather_daily WHERE guild_id = ?")
        .bind(guild.get() as i64)
        .execute(&ctx.data().db)
        .await?
        .rows_affected();
    let msg = if done > 0 {
        "Đã tắt dự báo thời tiết mỗi ngày ở server này 🔕"
    } else {
        "Server này vốn chưa bật dự báo mỗi ngày mà 🤔"
    };
    ctx.send(CreateReply::default().content(msg).ephemeral(true))
        .await?;
    Ok(())
}

/// Xem cài đặt dự báo mỗi ngày của server này
#[poise::command(slash_command, guild_only, required_permissions = "MANAGE_GUILD")]
async fn show(ctx: Context<'_>) -> Result<(), Error> {
    let msg = match load(&ctx.data().db, ctx.guild_id().context("guild only")?).await? {
        Some(s) => format!(
            "🌤️ Dự báo cho **{}** vào <#{}> lúc **{}** ({}) mỗi ngày.",
            s.city,
            s.channel_id,
            s.time(),
            s.tz
        ),
        None => "Server này chưa bật dự báo mỗi ngày. Dùng `/weather-daily set` nha.".to_owned(),
    };
    ctx.send(CreateReply::default().content(msg).ephemeral(true))
        .await?;
    Ok(())
}

/// Gửi ngay một bản dự báo vào kênh đã chọn
#[poise::command(slash_command, guild_only, required_permissions = "MANAGE_GUILD")]
async fn test(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    let data = ctx.data();
    let s = load(&data.db, ctx.guild_id().context("guild only")?)
        .await?
        .context("Server này chưa bật dự báo mỗi ngày, dùng `/weather-daily set` trước nha")?;
    post(ctx.http(), &data.http, &s).await?;
    ctx.send(
        CreateReply::default()
            .content(format!("Đã gửi thử vào <#{}> ✨", s.channel_id))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

async fn load(db: &SqlitePool, guild: serenity::GuildId) -> Result<Option<Subscription>> {
    Ok(
        sqlx::query_as("SELECT * FROM weather_daily WHERE guild_id = ?")
            .bind(guild.get() as i64)
            .fetch_optional(db)
            .await?,
    )
}

fn minutes(time: NaiveTime) -> i64 {
    i64::from(time.hour() * 60 + time.minute())
}

async fn post(http: &Http, client: &reqwest::Client, s: &Subscription) -> Result<()> {
    let f = forecast(client, s.lat, s.lon, &s.tz).await?;
    let embed = forecast_embed(&s.city, &f, "🌅 Dự báo hôm nay");
    ChannelId::new(s.channel_id as u64)
        .send_message(http, CreateMessage::new().embed(embed))
        .await?;
    Ok(())
}

/// Posts every daily forecast that is due. Called by the scheduler's clock every 30 s.
pub async fn fire_due(
    http: &Http,
    client: &reqwest::Client,
    db: &SqlitePool,
    now: DateTime<Utc>,
) -> Result<()> {
    let subscriptions: Vec<Subscription> = sqlx::query_as("SELECT * FROM weather_daily")
        .fetch_all(db)
        .await?;
    for s in subscriptions {
        let Some(today) = s.due(now) else {
            continue;
        };
        // Marked first: a failed post is logged, not retried every 30 s all hour.
        sqlx::query("UPDATE weather_daily SET last_sent = ? WHERE guild_id = ?")
            .bind(&today)
            .bind(s.guild_id)
            .execute(db)
            .await?;
        if let Err(e) = post(http, client, &s).await {
            tracing::warn!("daily weather for guild {} failed: {e:#}", s.guild_id);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn sub(tz: &str, minute: i64, last_sent: Option<&str>) -> Subscription {
        Subscription {
            guild_id: 1,
            channel_id: 2,
            city: "Đà Nẵng".into(),
            lat: 16.0,
            lon: 108.2,
            tz: tz.into(),
            minute,
            last_sent: last_sent.map(Into::into),
        }
    }

    #[test]
    fn due_once_a_day_in_the_city_time_zone() {
        // 00:05 UTC = 07:05 in Vietnam (UTC+7).
        let now = Utc.with_ymd_and_hms(2026, 12, 5, 0, 5, 0).unwrap();
        let at_seven = sub("Asia/Ho_Chi_Minh", 7 * 60, None);
        assert_eq!(at_seven.due(now).as_deref(), Some("2026-12-05"));
        // Already sent today.
        assert_eq!(
            sub("Asia/Ho_Chi_Minh", 7 * 60, Some("2026-12-05")).due(now),
            None
        );
        // Not yet 07:30, and 06:00 is over an hour ago.
        assert_eq!(sub("Asia/Ho_Chi_Minh", 7 * 60 + 30, None).due(now), None);
        assert_eq!(sub("Asia/Ho_Chi_Minh", 6 * 60, None).due(now), None);
        // Same instant is 09:05 in Tokyo: a 09:00 Tokyo setting is due, a 07:00 one is not.
        assert!(sub("Asia/Tokyo", 9 * 60, None).due(now).is_some());
        assert!(sub("Asia/Tokyo", 7 * 60, None).due(now).is_none());
    }

    #[test]
    fn formats_the_time() {
        assert_eq!(sub("Asia/Ho_Chi_Minh", 6 * 60 + 5, None).time(), "06:05");
        assert_eq!(minutes(NaiveTime::from_hms_opt(7, 30, 0).unwrap()), 450);
    }
}

#[cfg(test)]
mod live {
    #[tokio::test]
    #[ignore]
    async fn geocode_gives_the_city_time_zone() {
        let http = reqwest::Client::new();
        let p = super::geocode(&http, "Tokyo").await.unwrap();
        assert_eq!(p.tz.as_deref(), Some("Asia/Tokyo"));
        let f = super::forecast(&http, p.lat, p.lon, p.tz.as_deref().unwrap())
            .await
            .unwrap();
        assert!(!f.daily.time.is_empty());
    }
}
