//! Repeating reminders ("nhắc uống nước mỗi 30 phút"), posted in Discord and, for the
//! owner, read aloud on the laptop's speakers.

use crate::tts::local::Gender;
use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use chrono::{DateTime, Duration, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use poise::CreateReply;
use poise::serenity_prelude::{ChannelId, CreateEmbed, CreateMessage, Http, MessageId};
use sqlx::SqlitePool;

use crate::calendar::time_parse::{parse_relative, parse_time};
use crate::config::Config;
use crate::notify::PINK;
use crate::{Context, Data, Error};

const MAX_PER_USER: i64 = 20;
const MIN_EVERY_SECS: i64 = 60;

pub fn commands() -> Vec<poise::Command<Data, Error>> {
    vec![routine()]
}

/// Active hours as minutes after midnight: `[start, end)`, may wrap past midnight.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    pub start: u32,
    pub end: u32,
}

impl Window {
    fn contains(self, minute: u32) -> bool {
        if self.start == self.end {
            true
        } else if self.start < self.end {
            (self.start..self.end).contains(&minute)
        } else {
            minute >= self.start || minute < self.end
        }
    }

    /// "07:00-23:00" (also "7h-23h"). Empty, "all" or "24/7" means all day (`None`).
    pub fn parse(s: &str) -> Result<Option<Window>> {
        let s = s.trim().to_lowercase();
        if s.is_empty() || matches!(s.as_str(), "all" | "24/7" | "cả ngày" | "ca ngay") {
            return Ok(None);
        }
        let (a, b) = s
            .split_once('-')
            .with_context(|| format!("khung giờ phải giống 07:00-23:00, không phải \"{s}\""))?;
        let w = Window {
            start: minute_of(a)?,
            end: minute_of(b)?,
        };
        Ok((w.start != w.end).then_some(w))
    }

    fn label(self) -> String {
        format!("{}–{}", hhmm(self.start), hhmm(self.end))
    }
}

fn minute_of(s: &str) -> Result<u32> {
    let s = s.trim();
    // "7h" / "23g" have no minutes; parse_time wants a separator.
    let t = parse_time(s)
        .or_else(|| parse_time(&format!("{s}:00")))
        .with_context(|| format!("không hiểu giờ \"{s}\" (thử 07:00 hoặc 7h30)"))?;
    Ok(t.hour() * 60 + t.minute())
}

fn hhmm(m: u32) -> String {
    format!("{:02}:{:02}", m / 60, m % 60)
}

/// "30 phút", "1 giờ 30 phút", "2 ngày".
pub fn fmt_every(secs: i64) -> String {
    let m = secs / 60;
    let (d, h, m) = (m / 1440, (m % 1440) / 60, m % 60);
    let mut parts = Vec::new();
    if d > 0 {
        parts.push(format!("{d} ngày"));
    }
    if h > 0 {
        parts.push(format!("{h} giờ"));
    }
    if m > 0 || parts.is_empty() {
        parts.push(format!("{m} phút"));
    }
    parts.join(" ")
}

fn norm(w: &str) -> String {
    w.trim_matches(|c: char| ",.!?;:".contains(c))
        .to_lowercase()
}

/// Splits "nhắc nhở uống nước mỗi 30min" into ("uống nước", 30 minutes).
/// The interval may be missing (`None`) when the text has no "mỗi/every ...".
pub fn parse_phrase(input: &str) -> (String, Option<Duration>) {
    let mut words: Vec<&str> = input.split_whitespace().collect();
    let mut every = None;

    if let Some(k) = words
        .iter()
        .position(|w| matches!(norm(w).as_str(), "mỗi" | "moi" | "every" | "each"))
    {
        // Longest run of words after the keyword that reads as a duration ("1h", "1 tiếng 30 phút").
        let mut best: Option<(usize, Duration)> = None;
        for end in k + 1..words.len().min(k + 5) {
            let joined: String = words[k + 1..=end].iter().map(|w| norm(w)).collect();
            if let Some(d) = parse_relative(&joined) {
                best = Some((end, d));
            }
        }
        // "mỗi tiếng" / "every hour": a unit alone means one of it.
        if best.is_none()
            && let Some(w) = words.get(k + 1)
        {
            let unit = match norm(w).as_str() {
                "hour" => "h".to_string(),
                "minute" => "m".to_string(),
                "day" => "d".to_string(),
                u => u.to_string(),
            };
            if let Some(d) = parse_relative(&format!("1{unit}")) {
                best = Some((k + 1, d));
            }
        }
        if let Some((end, d)) = best {
            every = Some(d);
            let mut start = k;
            // "sau mỗi", "cứ mỗi"
            if start > 0 && matches!(norm(words[start - 1]).as_str(), "sau" | "cứ" | "cu") {
                start -= 1;
            }
            words.drain(start..=end);
        }
    }

    // Leading "nhắc nhở (tôi)", "remind me to", "hãy", "nhớ".
    let mut i = 0;
    let at = |i: usize, opts: &[&str]| {
        words
            .get(i)
            .is_some_and(|w| opts.contains(&norm(w).as_str()))
    };
    if at(i, &["nhắc", "nhac", "remind"]) {
        i += 1;
        if at(i, &["nhở", "nho"]) {
            i += 1;
        }
        if at(i, &["tôi", "toi", "mình", "minh", "em", "tui", "me"]) {
            i += 1;
        }
        if at(i, &["to"]) {
            i += 1;
        }
    }
    while at(i, &["hãy", "hay", "nhớ", "phải", "là", "la"]) {
        i += 1;
    }
    let text = words[i..]
        .join(" ")
        .trim_matches(|c: char| c.is_whitespace() || ",.;:".contains(c))
        .to_string();
    (text, every)
}

/// First fire time after `base` (a past or planned fire time), stepping by `every` past `now`,
/// then pushed to the start of the next active window if it falls outside it.
pub fn next_fire(base: i64, every: i64, now: i64, tz: Tz, window: Option<Window>) -> i64 {
    let mut next = base + every;
    if next <= now {
        next = base + ((now - base) / every + 1) * every;
    }
    let Some(w) = window else { return next };
    let Some(local) = Utc
        .timestamp_opt(next, 0)
        .single()
        .map(|t| t.with_timezone(&tz))
    else {
        return next;
    };
    if w.contains(local.hour() * 60 + local.minute()) {
        return next;
    }
    let start = chrono::NaiveTime::from_hms_opt(w.start / 60, w.start % 60, 0).unwrap();
    let mut day = local.date_naive();
    loop {
        if let Some(t) = tz.from_local_datetime(&day.and_time(start)).earliest()
            && t > local
        {
            return t.timestamp();
        }
        day = day.succ_opt().unwrap_or(day);
    }
}

/// Spoken line: "Đến giờ uống nước rồi nè!"
/// Ways to say a reminder; `{}` is the task ("uống nước"). Cute ones are read by a
/// female voice, plain ones by a male voice.
const PHRASES: &[(&str, Gender)] = &[
    // Cute
    ("Tới giờ {} rồi nè!", Gender::Female),
    ("Ơi ơi, tới giờ {} rồi đó!", Gender::Female),
    ("Đừng quên {} nha!", Gender::Female),
    ("Nhắc nhẹ nè, {} thôi nào!", Gender::Female),
    ("Nghỉ tay chút, {} đi nè!", Gender::Female),
    ("Bạn ơi, {} đi nè, đừng để quên nha!", Gender::Female),
    ("Hihi, tới giờ {} rồi, làm liền nha!", Gender::Female),
    ("Dapan nhắc nè, {} thôi!", Gender::Female),
    ("Tèn ten, tới giờ {} rồi nha!", Gender::Female),
    ("Cố lên nè, {} một chút thôi mà!", Gender::Female),
    ("Nhớ {} nha, Dapan thương bạn nhất!", Gender::Female),
    ("Ê hê, {} chưa đó? Làm liền đi nha!", Gender::Female),
    // Plain
    ("Đến giờ {} rồi.", Gender::Male),
    ("Ê, {} đi bạn ơi!", Gender::Male),
    ("Tới giờ {} rồi, làm luôn đi.", Gender::Male),
    ("Nhắc bạn: {}.", Gender::Male),
    ("Đã đến giờ {}.", Gender::Male),
    ("Dừng tay một chút, {} đi.", Gender::Male),
    ("Này, {} chưa? Làm ngay nhé.", Gender::Male),
    ("Lịch nhắc: {}. Bắt đầu thôi.", Gender::Male),
    ("Đừng trì hoãn nữa, {} đi.", Gender::Male),
    ("Ông bạn ơi, {} đi chứ!", Gender::Male),
];

/// Index of the phrase used last time, so two reminders in a row sound different.
static LAST_PHRASE: std::sync::Mutex<usize> = std::sync::Mutex::new(usize::MAX);

/// What to read aloud, and the voice gender that fits its tone.
pub(crate) struct Spoken {
    pub text: String,
    pub gender: Gender,
}

/// Spoken line in a random wording: "Tới giờ uống nước rồi nè!", "Đã đến giờ uống nước."…
pub(crate) fn spoken(text: &str) -> Spoken {
    let mut last = LAST_PHRASE.lock().unwrap();
    let mut i = crate::tts::random_below(PHRASES.len() - 1);
    if i >= *last {
        i += 1; // skip last time's phrase
    }
    *last = i;
    spoken_with(text, i)
}

fn spoken_with(text: &str, phrase: usize) -> Spoken {
    // "nhắc uống nước" → "uống nước"
    let (task, _) = parse_phrase(text);
    let task = if task.is_empty() { text.trim() } else { &task };
    let lower = task.to_lowercase();
    if lower.starts_with("đến giờ") || lower.starts_with("tới giờ") {
        return Spoken {
            text: format!("{task} rồi nè!"),
            gender: Gender::Female,
        };
    }
    let mut chars = task.chars();
    let task: String = match chars.next() {
        // Mid-sentence, so lower-case the first letter ("Uống nước" → "uống nước").
        Some(c) => c.to_lowercase().chain(chars).collect(),
        None => String::new(),
    };
    let (wording, gender) = PHRASES[phrase % PHRASES.len()];
    Spoken {
        text: wording.replace("{}", &task),
        gender,
    }
}

/// Reading aloud on the laptop is for the bot owner (OWNER_USER_ID) only; with no owner set, nobody.
pub(crate) fn can_speak(cfg: &Config, user: u64) -> bool {
    cfg.owner_user_id == Some(user)
}

/// A reply only the person who ran the command sees (the bot is in friends' servers too).
pub(crate) async fn whisper(ctx: Context<'_>, text: impl Into<String>) -> Result<(), Error> {
    ctx.send(CreateReply::default().content(text).ephemeral(true))
        .await?;
    Ok(())
}

/// Deletes the message a routine posted last time (already gone or no permission: ignored).
async fn delete_last(http: &Http, channel: i64, msg: Option<i64>) {
    if let Some(msg) = msg
        && let Err(e) = ChannelId::new(channel as u64)
            .delete_message(http, MessageId::new(msg as u64))
            .await
    {
        tracing::debug!("routine: old message {msg} not deleted: {e}");
    }
}

/// The last messages of the caller's routines picked by `id` (None = all), for deleting.
async fn last_messages(db: &SqlitePool, user: i64, id: Option<i64>) -> Result<Vec<(i64, Option<i64>)>> {
    Ok(sqlx::query_as(
        "SELECT channel_id, last_msg_id FROM routines
         WHERE user_id = ? AND (? IS NULL OR id = ?) AND last_msg_id IS NOT NULL",
    )
    .bind(user)
    .bind(id)
    .bind(id)
    .fetch_all(db)
    .await?)
}

fn window_of(start: Option<i64>, end: Option<i64>) -> Option<Window> {
    match (start, end) {
        (Some(s), Some(e)) => Some(Window {
            start: s as u32,
            end: e as u32,
        }),
        _ => None,
    }
}

/// Nhắc lặp lại: uống nước mỗi 30 phút, đứng dậy vận động mỗi 1 giờ…
#[poise::command(
    slash_command,
    subcommands("add", "list", "delete", "pause", "resume", "test"),
    subcommand_required
)]
async fn routine(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// Thêm nhắc lặp lại, vd: "uống nước mỗi 30min", "đứng dậy vận động sau mỗi 1h"
#[poise::command(slash_command)]
async fn add(
    ctx: Context<'_>,
    #[description = "vd: uống nước mỗi 30min · đứng dậy vận động sau mỗi 1h"] noi_dung: String,
    #[description = "Bao lâu một lần (nếu chưa ghi trong nội dung): 30m, 1h, 1h30m"] moi: Option<
        String,
    >,
    #[description = "Chỉ nhắc trong khung giờ, vd 08:00-22:00 (all = cả ngày)"] khung_gio: Option<
        String,
    >,
    #[description = "Đọc to ra loa laptop (chỉ chủ bot, mặc định: có)"] doc_to: Option<bool>,
) -> Result<(), Error> {
    let data = ctx.data();
    let cfg = &data.cfg;
    let user = ctx.author().id.get();
    if doc_to == Some(true) && !can_speak(cfg, user) {
        bail!("🔇 Chỉ chủ bot mới dùng được `doc_to` (đọc ra loa laptop). Bỏ ô đó đi là Dapan nhắc bằng tin nhắn nha");
    }

    let (text, from_text) = parse_phrase(&noi_dung);
    let every = match moi {
        Some(m) => parse_relative(&m.to_lowercase())
            .with_context(|| format!("không hiểu \"{m}\" (thử 30m, 1h, 1h30m)"))?,
        None => from_text.context(
            "Bạn muốn nhắc bao lâu một lần? Ghi kiểu \"uống nước mỗi 30min\" hoặc điền ô `moi` nha",
        )?,
    };
    let every = every.num_seconds();
    if every < MIN_EVERY_SECS {
        bail!("Nhắc ít nhất cách nhau 1 phút thôi nha");
    }
    if text.is_empty() {
        bail!("Nhắc việc gì nè? vd: \"uống nước mỗi 30min\"");
    }
    let window = match khung_gio {
        Some(k) => Window::parse(&k)?,
        None => cfg.routine_hours,
    };
    let speak = doc_to.unwrap_or(true) && can_speak(cfg, user);

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM routines WHERE user_id = ?")
        .bind(user as i64)
        .fetch_one(&data.db)
        .await?;
    if count >= MAX_PER_USER {
        bail!("Bạn có {MAX_PER_USER} nhắc lặp rồi, xoá bớt bằng `/routine delete` nha");
    }

    let now = Utc::now().timestamp();
    let next = next_fire(now, every, now, cfg.tz, window);
    let id = sqlx::query(
        "INSERT INTO routines (user_id, channel_id, text, every_secs, win_start, win_end, speak, next_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(user as i64)
    .bind(ctx.channel_id().get() as i64)
    .bind(&text)
    .bind(every)
    .bind(window.map(|w| w.start as i64))
    .bind(window.map(|w| w.end as i64))
    .bind(speak)
    .bind(next)
    .execute(&data.db)
    .await?
    .last_insert_rowid();

    let mut reply = format!(
        "Okiee! Dapan sẽ nhắc **{text}** mỗi **{}**{} · lần đầu <t:{next}:t> (<t:{next}:R>) · mã `#{id}`",
        fmt_every(every),
        window
            .map(|w| format!(" (từ {})", w.label()))
            .unwrap_or_default(),
    );
    if speak {
        reply.push_str("\n🔊 Dapan sẽ đọc to ra loa laptop nữa nha");
    }
    whisper(ctx, reply).await
}

/// Danh sách nhắc lặp của bạn
#[poise::command(slash_command)]
async fn list(ctx: Context<'_>) -> Result<(), Error> {
    type Row = (i64, String, i64, Option<i64>, Option<i64>, bool, bool, i64);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, text, every_secs, win_start, win_end, speak, paused, next_at
         FROM routines WHERE user_id = ? ORDER BY id",
    )
    .bind(ctx.author().id.get() as i64)
    .fetch_all(&ctx.data().db)
    .await?;
    let desc = if rows.is_empty() {
        "Chưa có nhắc lặp nào. Thử `/routine add noi_dung: uống nước mỗi 30min` nha ✨".to_string()
    } else {
        rows.iter()
            .map(|(id, text, every, ws, we, speak, paused, next)| {
                let win = window_of(*ws, *we)
                    .map(|w| format!(" · {}", w.label()))
                    .unwrap_or_default();
                let state = if *paused {
                    "⏸️ tạm dừng".to_string()
                } else {
                    format!("tiếp theo <t:{next}:t> (<t:{next}:R>)")
                };
                let icon = if *speak { "🔊" } else { "💬" };
                format!(
                    "`#{id}` {icon} **{text}** · mỗi {}{win}\n  └ {state}",
                    fmt_every(*every)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let e = CreateEmbed::new()
        .title("🔁 Nhắc lặp lại")
        .description(desc.chars().take(4000).collect::<String>())
        .color(PINK);
    ctx.send(CreateReply::default().embed(e).ephemeral(true))
        .await?;
    Ok(())
}

/// Xoá một nhắc lặp
#[poise::command(slash_command)]
async fn delete(ctx: Context<'_>, #[description = "Mã nhắc (#)"] id: i64) -> Result<(), Error> {
    let user = ctx.author().id.get() as i64;
    let old = last_messages(&ctx.data().db, user, Some(id)).await?;
    let n = sqlx::query("DELETE FROM routines WHERE id = ? AND user_id = ?")
        .bind(id)
        .bind(user)
        .execute(&ctx.data().db)
        .await?
        .rows_affected();
    if n == 0 {
        return whisper(ctx, format!("Không thấy nhắc lặp `#{id}` của bạn")).await;
    }
    for (channel, msg) in old {
        delete_last(ctx.http(), channel, msg).await;
    }
    whisper(ctx, format!("Đã xoá nhắc lặp `#{id}` 🗑️")).await
}

/// Tạm dừng một nhắc lặp (hoặc tất cả nếu bỏ trống)
#[poise::command(slash_command)]
async fn pause(
    ctx: Context<'_>,
    #[description = "Mã nhắc (#), bỏ trống = tất cả"] id: Option<i64>,
) -> Result<(), Error> {
    let user = ctx.author().id.get() as i64;
    for (channel, msg) in last_messages(&ctx.data().db, user, id).await? {
        delete_last(ctx.http(), channel, msg).await;
    }
    let n = sqlx::query(
        "UPDATE routines SET paused = 1, last_msg_id = NULL
         WHERE user_id = ? AND (? IS NULL OR id = ?)",
    )
            .bind(user)
            .bind(id)
            .bind(id)
            .execute(&ctx.data().db)
            .await?
            .rows_affected();
    whisper(
        ctx,
        match (n, id) {
            (0, _) => "Không có nhắc lặp nào để tạm dừng 🤔".to_string(),
            (_, Some(id)) => format!("⏸️ Đã tạm dừng `#{id}`, bật lại bằng `/routine resume`"),
            (n, None) => format!("⏸️ Đã tạm dừng {n} nhắc lặp, bật lại bằng `/routine resume`"),
        },
    )
    .await
}

/// Bật lại nhắc lặp đã tạm dừng (hoặc tất cả nếu bỏ trống)
#[poise::command(slash_command)]
async fn resume(
    ctx: Context<'_>,
    #[description = "Mã nhắc (#), bỏ trống = tất cả"] id: Option<i64>,
) -> Result<(), Error> {
    let data = ctx.data();
    let user = ctx.author().id.get() as i64;
    let rows: Vec<(i64, i64, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT id, every_secs, win_start, win_end FROM routines
         WHERE user_id = ? AND paused = 1 AND (? IS NULL OR id = ?)",
    )
    .bind(user)
    .bind(id)
    .bind(id)
    .fetch_all(&data.db)
    .await?;
    let now = Utc::now().timestamp();
    for (rid, every, ws, we) in &rows {
        // Restart the count from now, so it doesn't fire the moment it's turned back on.
        let next = next_fire(now, *every, now, data.cfg.tz, window_of(*ws, *we));
        sqlx::query("UPDATE routines SET paused = 0, next_at = ? WHERE id = ?")
            .bind(next)
            .bind(rid)
            .execute(&data.db)
            .await?;
    }
    whisper(
        ctx,
        if rows.is_empty() {
            "Không có nhắc lặp nào đang tạm dừng 🤔".to_string()
        } else {
            format!("▶️ Đã bật lại {} nhắc lặp", rows.len())
        },
    )
    .await
}

/// Đọc thử một câu ra loa laptop (chủ bot)
#[poise::command(slash_command, owners_only)]
async fn test(
    ctx: Context<'_>,
    #[description = "Việc cần nhắc để nghe thử, vd: uống nước (mặc định: uống nước)"] cau: Option<
        String,
    >,
) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    let Spoken { text, gender } = spoken(cau.as_deref().unwrap_or("uống nước"));
    let data = ctx.data();
    let voice = crate::speaker::announce(&data.cfg, &data.http, &text, Some(gender)).await?;
    ctx.send(
        CreateReply::default()
            .content(format!(
                "🔊 Đã đọc ra loa laptop (giọng **{voice}**): {text}\n\
                 Không nghe thấy? Xem log: `journalctl --user -u dapan -n 30`"
            ))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Fires every routine that is due. Called by the scheduler clock.
pub async fn fire_due(
    http: &Arc<Http>,
    cfg: &Arc<Config>,
    client: &reqwest::Client,
    db: &SqlitePool,
    now: DateTime<Utc>,
) -> Result<()> {
    type Row = (
        i64,
        i64,
        i64,
        String,
        i64,
        Option<i64>,
        Option<i64>,
        bool,
        i64,
        Option<i64>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, user_id, channel_id, text, every_secs, win_start, win_end, speak, next_at, last_msg_id
         FROM routines WHERE paused = 0 AND next_at <= ?",
    )
    .bind(now.timestamp())
    .fetch_all(db)
    .await?;

    for (id, user, channel, text, every, ws, we, speak, due, last) in rows {
        let next = next_fire(due, every, now.timestamp(), cfg.tz, window_of(ws, we));
        sqlx::query("UPDATE routines SET next_at = ? WHERE id = ?")
            .bind(next)
            .bind(id)
            .execute(db)
            .await?;
        // Missed by more than one interval (bot was offline): skip, don't nag about the past.
        if now.timestamp() - due > every.max(300) {
            continue;
        }

        let msg = CreateMessage::new().content(format!(
            "🔁 <@{user}> ơi, đến giờ **{text}** rồi nè! (｡•̀ᴗ-)✧ · lần tới <t:{next}:t> · `#{id}`"
        ));
        // Only the newest nudge stays in the channel: the previous one goes.
        delete_last(http, channel, last).await;
        match ChannelId::new(channel as u64).send_message(http, msg).await {
            Ok(m) => {
                sqlx::query("UPDATE routines SET last_msg_id = ? WHERE id = ?")
                    .bind(m.id.get() as i64)
                    .bind(id)
                    .execute(db)
                    .await?;
            }
            Err(e) => tracing::warn!("routine #{id} delivery failed: {e}"),
        }
        if speak && can_speak(cfg, user as u64) {
            let (cfg, client, line) = (cfg.clone(), client.clone(), spoken(&text));
            tokio::spawn(async move {
                if let Err(e) =
                    crate::speaker::announce(&cfg, &client, &line.text, Some(line.gender)).await
                {
                    tracing::warn!("routine #{id} speaker failed: {e:#}");
                }
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::Asia::Ho_Chi_Minh as VN;

    #[test]
    fn phrases() {
        let (t, d) = parse_phrase("nhắc nhở uống nước mỗi 30min");
        assert_eq!(t, "uống nước");
        assert_eq!(d, Some(Duration::minutes(30)));

        let (t, d) = parse_phrase("đứng dậy vận dộng sau mỗi 1h");
        assert_eq!(t, "đứng dậy vận dộng");
        assert_eq!(d, Some(Duration::hours(1)));

        let (t, d) = parse_phrase("Nhắc tôi mỗi 1 tiếng 30 phút đi lại cho đỡ mỏi");
        assert_eq!(t, "đi lại cho đỡ mỏi");
        assert_eq!(d, Some(Duration::minutes(90)));

        let (t, d) = parse_phrase("remind me to stretch every hour");
        assert_eq!(t, "stretch");
        assert_eq!(d, Some(Duration::hours(1)));

        let (t, d) = parse_phrase("nghỉ mắt, mỗi 20p");
        assert_eq!(t, "nghỉ mắt");
        assert_eq!(d, Some(Duration::minutes(20)));

        let (t, d) = parse_phrase("uống nước");
        assert_eq!(t, "uống nước");
        assert_eq!(d, None);
    }

    #[test]
    fn windows() {
        assert_eq!(
            Window::parse("08:00-22:00").unwrap(),
            Some(Window {
                start: 480,
                end: 1320
            })
        );
        assert_eq!(
            Window::parse("7h-23h30").unwrap(),
            Some(Window {
                start: 420,
                end: 1410
            })
        );
        assert_eq!(Window::parse("all").unwrap(), None);
        assert!(Window::parse("sáng").is_err());
        let night = Window {
            start: 1320,
            end: 360,
        };
        assert!(night.contains(1400) && night.contains(100) && !night.contains(600));
    }

    fn ts(h: u32, m: u32) -> i64 {
        VN.with_ymd_and_hms(2026, 11, 29, h, m, 0)
            .unwrap()
            .timestamp()
    }

    #[test]
    fn next_times() {
        let day = Some(Window {
            start: 7 * 60,
            end: 23 * 60,
        });
        // Plain step.
        assert_eq!(next_fire(ts(10, 0), 1800, ts(10, 0), VN, day), ts(10, 30));
        // Several intervals missed: stays on the same grid.
        assert_eq!(next_fire(ts(10, 0), 1800, ts(11, 40), VN, day), ts(12, 0));
        // Past the window: next morning at the start.
        assert_eq!(
            next_fire(ts(22, 45), 1800, ts(22, 45), VN, day),
            VN.with_ymd_and_hms(2026, 11, 30, 7, 0, 0)
                .unwrap()
                .timestamp()
        );
        // Before the window on the same day.
        assert_eq!(next_fire(ts(5, 0), 3600, ts(5, 0), VN, day), ts(7, 0));
        // No window: around the clock.
        assert_eq!(
            next_fire(ts(23, 30), 3600, ts(23, 30), VN, None),
            ts(23, 30) + 3600
        );
    }

    #[test]
    fn every_labels() {
        assert_eq!(fmt_every(1800), "30 phút");
        assert_eq!(fmt_every(5400), "1 giờ 30 phút");
        assert_eq!(fmt_every(86_400), "1 ngày");
    }

    fn wording(text: &str, phrase: usize) -> String {
        spoken_with(text, phrase).text
    }

    #[test]
    fn spoken_line() {
        assert_eq!(wording("uống nước", 0), "Tới giờ uống nước rồi nè!");
        assert_eq!(wording("nhắc uống nước", 2), "Đừng quên uống nước nha!");
        assert_eq!(
            wording("Đứng dậy vận động", 4),
            "Nghỉ tay chút, đứng dậy vận động đi nè!"
        );
        assert_eq!(wording("Đến giờ ngủ", 13), "Đến giờ ngủ rồi nè!");
        // Never the same wording twice in a row.
        let mut prev = spoken("uống nước").text;
        for _ in 0..20 {
            let next = spoken("uống nước").text;
            assert_ne!(prev, next);
            assert!(next.contains("uống nước"));
            prev = next;
        }
    }

    #[test]
    fn cute_wordings_get_a_female_voice_and_plain_ones_a_male_voice() {
        assert_eq!(spoken_with("uống nước", 0).gender, Gender::Female);
        let plain = PHRASES
            .iter()
            .position(|(w, _)| *w == "Đã đến giờ {}.")
            .unwrap();
        assert_eq!(spoken_with("uống nước", plain).gender, Gender::Male);
        assert!(PHRASES.iter().any(|(_, g)| *g == Gender::Male));
        assert!(PHRASES.iter().all(|(w, _)| w.matches("{}").count() == 1));
    }
}
