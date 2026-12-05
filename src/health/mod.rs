//! Server health (bot owner only — the bot is in friends' servers too): `/health status` shows the machine's state, `/health setup` picks a
//! channel that gets a ping when CPU / RAM / disk / temperature / services go wrong.

pub mod monitor;
pub mod probe;

use std::time::Duration;

use anyhow::Context as _;
use poise::CreateReply;
use poise::serenity_prelude::{self as serenity, CreateEmbed, CreateEmbedFooter};

use self::monitor::{AlertConfig, CPU_TEMP_LIMIT, GPU_TEMP_LIMIT, GREEN, ORANGE, RED};
use self::probe::{Snapshot, Usage};
use crate::{Context, Data, Error};

pub fn commands() -> Vec<poise::Command<Data, Error>> {
    vec![health()]
}

/// Sức khoẻ server: xem tình trạng, bật/tắt cảnh báo
#[poise::command(
    slash_command,
    guild_only,
    owners_only,
    subcommands("status", "setup", "off", "test"),
    subcommand_required
)]
async fn health(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// Xem CPU, RAM, ổ đĩa, nhiệt độ, dịch vụ của server ngay bây giờ
#[poise::command(slash_command, guild_only, owners_only)]
async fn status(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    let data = ctx.data();
    let mut snap = probe::snapshot_now(&data.cfg.health_services, Duration::from_millis(700)).await;
    if let Some(w) = &data.cfg.health_backup {
        snap.backup = Some(probe::backup(w).await);
    }
    let cfg = guild_config(ctx).await?;
    let threshold = cfg.as_ref().map_or(95, |c| c.threshold) as f32;
    let problems = monitor::problems(&snap, threshold, &Default::default());

    let (title, color) = if problems.is_empty() {
        ("💚 Server khoẻ re", GREEN)
    } else {
        ("⚠️ Server đang có vấn đề", RED)
    };
    let mut e = CreateEmbed::new().title(title).color(color);
    if !problems.is_empty() {
        let lines: Vec<String> = problems.iter().map(|p| format!("• {}", p.text)).collect();
        e = e.description(lines.join("\n"));
    }
    e = e.field("CPU", cpu_field(&snap), true);
    if let Some(m) = snap.mem {
        e = e.field(
            "RAM",
            format!("{} {:.0}%\n{}", bar(m.pct()), m.pct(), fmt_usage(m)),
            true,
        );
    }
    if let Some(s) = snap.swap {
        e = e.field(
            "Swap",
            format!("{} {:.0}%\n{}", bar(s.pct()), s.pct(), fmt_usage(s)),
            true,
        );
    }
    if !snap.disks.is_empty() {
        let lines: Vec<String> = snap
            .disks
            .iter()
            .map(|d| {
                format!(
                    "`{}` {} {:.0}% · trống {}",
                    d.mount,
                    bar(d.usage.pct()),
                    d.usage.pct(),
                    fmt_bytes(d.usage.total - d.usage.used)
                )
            })
            .collect();
        e = e.field("Ổ đĩa", lines.join("\n"), false);
    }
    if let Some(g) = snap.gpu {
        e = e.field(
            "GPU",
            format!(
                "{:.0}°C · dùng {:.0}%\nVRAM {} {:.0}% ({})",
                g.temp,
                g.util,
                bar(g.mem.pct()),
                g.mem.pct(),
                fmt_usage(g.mem)
            ),
            true,
        );
    }
    if let Some(b) = snap.battery {
        let src = if b.on_ac {
            "đang cắm sạc 🔌"
        } else {
            "đang chạy PIN 🪫"
        };
        e = e.field("Pin", format!("{:.0}% · {src}", b.pct), true);
    }
    e = e.field(
        "Dịch vụ",
        services_field(&snap, &data.cfg.health_services),
        false,
    );
    if let Some(b) = &snap.backup {
        e = e.field("Sao lưu", backup_field(b), false);
    }

    let alerts = match &cfg {
        Some(c) => format!(
            "🔔 Cảnh báo bật · <#{}> · ngưỡng **{}%**{}",
            c.channel_id,
            c.threshold,
            match monitor::ping_content(c).as_str() {
                "" => String::new(),
                p => format!(" · ping {p}"),
            }
        ),
        None => "🔕 Cảnh báo đang tắt — dùng `/health setup` để bật".into(),
    };
    e = e
        .field("Cảnh báo", alerts, false)
        .footer(CreateEmbedFooter::new(format!(
            "{} · bật được {}",
            hostname(),
            snap.uptime.map(fmt_duration).unwrap_or_else(|| "?".into())
        )));
    ctx.send(CreateReply::default().embed(e).ephemeral(true))
        .await?;
    Ok(())
}

/// Bật cảnh báo: báo vào kênh khi server quá tải (mặc định 95%), quá nóng hoặc dịch vụ lỗi
#[poise::command(slash_command, guild_only, owners_only)]
async fn setup(
    ctx: Context<'_>,
    #[description = "Kênh nhận cảnh báo (mặc định: kênh này)"]
    #[channel_types("Text")]
    channel: Option<serenity::GuildChannel>,
    #[description = "Báo khi CPU/RAM/ổ đĩa vượt bao nhiêu % (mặc định 95)"]
    #[min = 50]
    #[max = 99]
    threshold: Option<u8>,
    #[description = "Role được ping (để điện thoại rung)"] ping_role: Option<serenity::Role>,
    #[description = "Người được ping (mặc định: bạn, nếu không chọn role)"] ping_user: Option<
        serenity::User,
    >,
    #[description = "Không ping ai cả, chỉ đăng tin"] no_ping: Option<bool>,
) -> Result<(), Error> {
    let guild = ctx.guild_id().context("guild only")?;
    let channel_id = channel.map_or(ctx.channel_id(), |c| c.id);
    let no_ping = no_ping.unwrap_or(false);
    let cfg = AlertConfig {
        guild_id: guild.get() as i64,
        channel_id: channel_id.get() as i64,
        threshold: threshold.unwrap_or(95) as i64,
        ping_role: ping_role
            .as_ref()
            .filter(|_| !no_ping)
            .map(|r| r.id.get() as i64),
        // Nobody chosen: ping the person setting it up, so their phone gets the alert.
        ping_user: match (no_ping, ping_user, &ping_role) {
            (true, ..) => None,
            (false, Some(u), _) => Some(u.id.get() as i64),
            (false, None, Some(_)) => None,
            (false, None, None) => Some(ctx.author().id.get() as i64),
        },
    };

    // Prove the bot can post there before saving.
    let hello = CreateEmbed::new()
        .title("🔔 Đã bật cảnh báo sức khoẻ server")
        .description(format!(
            "Dapan sẽ báo vào đây khi:\n\
             • CPU (liên tục 3 phút), RAM, swap, ổ đĩa hoặc VRAM ≥ **{}%**\n\
             • CPU ≥ {CPU_TEMP_LIMIT:.0}°C hoặc GPU ≥ {GPU_TEMP_LIMIT:.0}°C\n\
             • có dịch vụ systemd bị lỗi / ngừng chạy\n\
             • bản sao lưu hằng đêm bị thiếu hoặc quá cũ (nếu đặt HEALTH_BACKUP_DIR)\n\
             • mất điện (nếu máy có pin) và khi server vừa bật lại\n\
             Còn lỗi thì cứ 2 giờ nhắc lại, hết lỗi sẽ báo ✅.",
            cfg.threshold
        ))
        .footer(CreateEmbedFooter::new(format!(
            "{} · /health off để tắt",
            hostname()
        )))
        .color(GREEN);
    channel_id
        .send_message(ctx.http(), serenity::CreateMessage::new().embed(hello))
        .await
        .with_context(|| format!("Dapan không gửi được tin vào <#{channel_id}> — kiểm tra quyền của bot trong kênh đó"))?;

    sqlx::query(
        "INSERT INTO health_alerts (guild_id, channel_id, threshold, ping_role, ping_user)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(guild_id) DO UPDATE SET channel_id = excluded.channel_id,
           threshold = excluded.threshold, ping_role = excluded.ping_role,
           ping_user = excluded.ping_user",
    )
    .bind(cfg.guild_id)
    .bind(cfg.channel_id)
    .bind(cfg.threshold)
    .bind(cfg.ping_role)
    .bind(cfg.ping_user)
    .execute(&ctx.data().db)
    .await?;

    let ping = match monitor::ping_content(&cfg).as_str() {
        "" => "không ping ai".to_string(),
        p => format!("ping {p}"),
    };
    ctx.send(
        CreateReply::default()
            .content(format!(
                "Xong! Cảnh báo sẽ vào <#{channel_id}>, ngưỡng **{}%**, {ping}. Thử `/health test` nha 🩺",
                cfg.threshold
            ))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Tắt cảnh báo sức khoẻ server
#[poise::command(slash_command, guild_only, owners_only)]
async fn off(ctx: Context<'_>) -> Result<(), Error> {
    let guild = ctx.guild_id().context("guild only")?;
    let done = sqlx::query("DELETE FROM health_alerts WHERE guild_id = ?")
        .bind(guild.get() as i64)
        .execute(&ctx.data().db)
        .await?
        .rows_affected();
    let msg = if done > 0 {
        "Đã tắt cảnh báo sức khoẻ server 🔕"
    } else {
        "Cảnh báo vốn đang tắt mà 🤔"
    };
    ctx.send(CreateReply::default().content(msg).ephemeral(true))
        .await?;
    Ok(())
}

/// Gửi thử một cảnh báo để xem có ping được không
#[poise::command(slash_command, guild_only, owners_only)]
async fn test(ctx: Context<'_>) -> Result<(), Error> {
    let Some(cfg) = guild_config(ctx).await? else {
        anyhow::bail!("chưa bật cảnh báo, dùng `/health setup` trước nha");
    };
    let snap =
        probe::snapshot_now(&ctx.data().cfg.health_services, Duration::from_millis(500)).await;
    let e = CreateEmbed::new()
        .title("🧪 Thử cảnh báo")
        .description("Nếu điện thoại bạn vừa rung thì cảnh báo thật cũng sẽ tới như vậy ✨")
        .field("Hiện tại", summary_line(&snap), false)
        .footer(CreateEmbedFooter::new(hostname()))
        .color(ORANGE);
    monitor::send(ctx.http(), &cfg, e, true).await;
    ctx.send(
        CreateReply::default()
            .content(format!("Đã gửi thử vào <#{}> 📨", cfg.channel_id))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

async fn guild_config(ctx: Context<'_>) -> Result<Option<AlertConfig>, Error> {
    let guild = ctx.guild_id().context("guild only")?;
    Ok(sqlx::query_as(
        "SELECT guild_id, channel_id, threshold, ping_role, ping_user FROM health_alerts WHERE guild_id = ?",
    )
    .bind(guild.get() as i64)
    .fetch_optional(&ctx.data().db)
    .await?)
}

fn cpu_field(s: &Snapshot) -> String {
    let mut lines = Vec::new();
    if let Some(p) = s.cpu_pct {
        lines.push(format!("{} {p:.0}%", bar(p)));
    }
    if let Some((a, b, c)) = s.load {
        lines.push(format!("tải {a:.2} {b:.2} {c:.2} ({} lõi)", s.cores));
    }
    if let Some(t) = s.cpu_temp {
        lines.push(format!("{t:.0}°C"));
    }
    if lines.is_empty() {
        "?".into()
    } else {
        lines.join("\n")
    }
}

fn services_field(s: &Snapshot, watched: &[String]) -> String {
    let mut lines: Vec<String> = s
        .failed_units
        .iter()
        .map(|u| format!("💥 `{u}` lỗi"))
        .chain(
            s.down_services
                .iter()
                .map(|(n, st)| format!("⛔ `{n}` {st}")),
        )
        .collect();
    let ok: Vec<&String> = watched
        .iter()
        .filter(|w| !s.down_services.iter().any(|(n, _)| n == *w))
        .collect();
    if !ok.is_empty() {
        lines.push(format!(
            "✅ {}",
            ok.iter()
                .map(|n| format!("`{n}`"))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    if lines.is_empty() {
        "✅ Không có dịch vụ nào lỗi".into()
    } else {
        lines.join("\n").chars().take(1024).collect()
    }
}

fn backup_field(b: &probe::Backup) -> String {
    match &b.newest {
        Ok(Some(f)) if !b.is_stale() => format!(
            "✅ `{}` · {} · {} trước",
            f.name,
            fmt_bytes(f.size),
            fmt_duration(f.age)
        ),
        _ => monitor::backup_problem(b),
    }
}

/// One line for alerts: "CPU 12% · RAM 18% · / 64% · 59°C".
pub fn summary_line(s: &Snapshot) -> String {
    let mut parts = Vec::new();
    if let Some(p) = s.cpu_pct {
        parts.push(format!("CPU {p:.0}%"));
    }
    if let Some(m) = s.mem {
        parts.push(format!("RAM {:.0}%", m.pct()));
    }
    for d in &s.disks {
        parts.push(format!("`{}` {:.0}%", d.mount, d.usage.pct()));
    }
    if let Some(t) = s.cpu_temp {
        parts.push(format!("CPU {t:.0}°C"));
    }
    if let Some(g) = s.gpu {
        parts.push(format!("GPU {:.0}°C", g.temp));
    }
    if parts.is_empty() {
        "?".into()
    } else {
        parts.join(" · ")
    }
}

fn bar(pct: f32) -> String {
    let filled = ((pct / 10.0).round() as usize).min(10);
    let fill = if pct >= 90.0 {
        "🟥"
    } else if pct >= 75.0 {
        "🟧"
    } else {
        "🟩"
    };
    format!(
        "{}{}",
        fill.repeat(filled.div_ceil(2)),
        "⬜".repeat(5 - filled.div_ceil(2))
    )
}

pub fn fmt_bytes(b: u64) -> String {
    let gb = b as f64 / 1024f64.powi(3);
    if gb >= 1.0 {
        format!("{gb:.1} GB")
    } else {
        format!("{:.0} MB", b as f64 / 1024f64.powi(2))
    }
}

pub fn fmt_usage(u: Usage) -> String {
    format!("{} / {}", fmt_bytes(u.used), fmt_bytes(u.total))
}

pub fn fmt_duration(d: Duration) -> String {
    let m = d.as_secs() / 60;
    match (m / 1440, (m / 60) % 24, m % 60) {
        (0, 0, m) => format!("{m} phút"),
        (0, h, m) => format!("{h} giờ {m} phút"),
        (d, h, _) => format!("{d} ngày {h} giờ"),
    }
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_else(|_| "server".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_naturally() {
        assert_eq!(fmt_duration(Duration::from_secs(5 * 60)), "5 phút");
        assert_eq!(fmt_duration(Duration::from_secs(125 * 60)), "2 giờ 5 phút");
        assert_eq!(fmt_duration(Duration::from_secs(26 * 3600)), "1 ngày 2 giờ");
    }

    #[test]
    fn bar_has_five_cells() {
        for p in [0.0, 33.0, 95.0, 100.0] {
            assert_eq!(bar(p).chars().count(), 5, "{p}");
        }
    }
}
