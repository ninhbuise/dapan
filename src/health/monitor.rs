//! Checks the server every minute and posts to each guild's health channel when something
//! goes wrong, reminds while it stays wrong, and says when it is fine again.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use poise::serenity_prelude::{
    ChannelId, CreateAllowedMentions, CreateEmbed, CreateEmbedFooter, CreateMessage, Http, RoleId,
    UserId,
};
use sqlx::SqlitePool;

use super::probe::{self, Snapshot};
use super::{fmt_duration, hostname, summary_line};

const TICK: Duration = Duration::from_secs(60);
/// CPU must stay high this many ticks in a row (a short spike is normal).
const CPU_WINDOW: usize = 3;
/// While a problem lasts, ping again this often.
const REMIND_EVERY: Duration = Duration::from_secs(2 * 3600);
/// A problem only counts as fixed once it is this far below the limit, so a value
/// hovering around the limit does not send a message every minute.
const PCT_MARGIN: f32 = 5.0;
const TEMP_MARGIN: f32 = 10.0;
pub const CPU_TEMP_LIMIT: f32 = 90.0;
pub const GPU_TEMP_LIMIT: f32 = 85.0;
const BATTERY_LOW: f32 = 20.0;
/// Disks that are meant to stay full (Frigate fills /srv/cctv and deletes the oldest
/// recordings itself): still shown in /health, but never alerted on.
const QUIET_DISKS: &[&str] = &["/srv/cctv"];
/// Uptime below this when the bot starts means the machine itself just booted.
const FRESH_BOOT: Duration = Duration::from_secs(15 * 60);

pub const RED: u32 = 0xE74C3C;
pub const ORANGE: u32 = 0xF39C12;
pub const GREEN: u32 = 0x2ECC71;

/// One guild's alert settings (table `health_alerts`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AlertConfig {
    pub guild_id: i64,
    pub channel_id: i64,
    pub threshold: i64,
    pub ping_role: Option<i64>,
    pub ping_user: Option<i64>,
}

pub async fn configs(db: &SqlitePool) -> sqlx::Result<Vec<AlertConfig>> {
    sqlx::query_as(
        "SELECT guild_id, channel_id, threshold, ping_role, ping_user FROM health_alerts",
    )
    .fetch_all(db)
    .await
}

#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    /// Stable id, e.g. "disk:/" — used to tell new problems from ongoing ones.
    pub key: String,
    pub text: String,
}

/// What is wrong in `s`. `active` holds the keys that were already wrong last time; those
/// get the lower "fixed" limit so they do not flap.
pub fn problems(s: &Snapshot, threshold: f32, active: &HashSet<String>) -> Vec<Problem> {
    let mut out = Vec::new();
    let mut check = |key: String, value: f32, limit: f32, margin: f32, text: String| {
        let limit = if active.contains(&key) {
            limit - margin
        } else {
            limit
        };
        if value >= limit {
            out.push(Problem { key, text });
        }
    };

    if let Some(cpu) = s.cpu_pct {
        check(
            "cpu".into(),
            cpu,
            threshold,
            PCT_MARGIN,
            format!("🔥 CPU **{cpu:.0}%** suốt {CPU_WINDOW} phút"),
        );
    }
    if let Some(m) = s.mem {
        let p = m.pct();
        check(
            "ram".into(),
            p,
            threshold,
            PCT_MARGIN,
            format!("🧠 RAM **{p:.0}%** ({})", super::fmt_usage(m)),
        );
    }
    if let Some(m) = s.swap {
        let p = m.pct();
        check(
            "swap".into(),
            p,
            threshold,
            PCT_MARGIN,
            format!("💤 Swap **{p:.0}%** ({})", super::fmt_usage(m)),
        );
    }
    for d in s
        .disks
        .iter()
        .filter(|d| !QUIET_DISKS.contains(&d.mount.as_str()))
    {
        let p = d.usage.pct();
        check(
            format!("disk:{}", d.mount),
            p,
            threshold,
            PCT_MARGIN,
            format!(
                "💾 Ổ đĩa `{}` **{p:.0}%** (còn trống {})",
                d.mount,
                super::fmt_bytes(d.usage.total - d.usage.used)
            ),
        );
    }
    if let Some(t) = s.cpu_temp {
        check(
            "cpu_temp".into(),
            t,
            CPU_TEMP_LIMIT,
            TEMP_MARGIN,
            format!("🌡️ CPU nóng **{t:.0}°C**"),
        );
    }
    if let Some(g) = s.gpu {
        check(
            "gpu_temp".into(),
            g.temp,
            GPU_TEMP_LIMIT,
            TEMP_MARGIN,
            format!("🌡️ GPU nóng **{:.0}°C**", g.temp),
        );
        let p = g.mem.pct();
        check(
            "vram".into(),
            p,
            threshold,
            PCT_MARGIN,
            format!("🎮 VRAM **{p:.0}%** ({})", super::fmt_usage(g.mem)),
        );
    }
    if let Some(b) = s.battery {
        if !b.on_ac {
            out.push(Problem {
                key: "on_battery".into(),
                text: format!("🔌 Mất điện / rút sạc — đang chạy pin **{:.0}%**", b.pct),
            });
        }
        // Low battery only matters while unplugged.
        if !b.on_ac && b.pct <= BATTERY_LOW {
            out.push(Problem {
                key: "battery_low".into(),
                text: format!("🪫 Pin sắp hết **{:.0}%** — server sắp tắt!", b.pct),
            });
        }
    }
    for u in &s.failed_units {
        out.push(Problem {
            key: format!("unit:{u}"),
            text: format!("💥 Dịch vụ lỗi `{u}`"),
        });
    }
    for (name, state) in &s.down_services {
        out.push(Problem {
            key: format!("service:{name}"),
            text: format!("⛔ Dịch vụ `{name}` không chạy ({state})"),
        });
    }
    if let Some(b) = s.backup.as_ref().filter(|b| b.is_stale()) {
        out.push(Problem {
            key: "backup".into(),
            text: backup_problem(b),
        });
    }
    out
}

/// Why the backup counts as stale, e.g. "🗄️ Bản sao lưu mới nhất đã cũ 2 ngày 3 giờ".
pub fn backup_problem(b: &probe::Backup) -> String {
    match &b.newest {
        Err(e) => format!(
            "🗄️ Không đọc được thư mục sao lưu `{}` (ổ backup chưa gắn?): {e}",
            b.dir
        ),
        Ok(None) => format!("🗄️ Chưa có bản sao lưu nào trong `{}`", b.dir),
        Ok(Some(f)) => format!(
            "🗄️ Bản sao lưu mới nhất đã cũ **{}** (`{}`)",
            fmt_duration(f.age),
            f.name
        ),
    }
}

struct Ongoing {
    text: String,
    since: Instant,
    last_ping: Instant,
}

pub async fn run(
    http: Arc<Http>,
    db: SqlitePool,
    services: Vec<String>,
    backup: Option<crate::config::BackupWatch>,
) {
    if !cfg!(target_os = "linux") {
        tracing::info!("health monitor: chỉ chạy trên Linux, bỏ qua");
        return;
    }
    announce_boot(&http, &db).await;

    let mut tick = tokio::time::interval(TICK);
    let mut cpu_samples: VecDeque<f32> = VecDeque::new();
    let mut last_cpu = probe::cpu_times();
    let mut state: HashMap<i64, HashMap<String, Ongoing>> = HashMap::new();
    tick.tick().await; // the first tick fires at once; start measuring CPU from here

    loop {
        tick.tick().await;
        let now_cpu = probe::cpu_times();
        if let Some(p) = last_cpu
            .zip(now_cpu)
            .and_then(|(a, b)| probe::cpu_pct(a, b))
        {
            cpu_samples.push_back(p);
            if cpu_samples.len() > CPU_WINDOW {
                cpu_samples.pop_front();
            }
        }
        last_cpu = now_cpu;

        let cfgs = match configs(&db).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("health: đọc cấu hình lỗi: {e}");
                continue;
            }
        };
        state.retain(|g, _| cfgs.iter().any(|c| c.guild_id == *g));
        if cfgs.is_empty() {
            continue;
        }

        let mut snap = probe::snapshot(&services).await;
        if let Some(w) = &backup {
            snap.backup = Some(probe::backup(w).await);
        }
        // Report the lowest of the last few minutes: high only if it stayed high.
        snap.cpu_pct = (cpu_samples.len() == CPU_WINDOW)
            .then(|| cpu_samples.iter().copied().fold(f32::MAX, f32::min));

        for cfg in &cfgs {
            let ongoing = state.entry(cfg.guild_id).or_default();
            let active: HashSet<String> = ongoing.keys().cloned().collect();
            let found = problems(&snap, cfg.threshold as f32, &active);
            let now = Instant::now();

            let fixed: Vec<(String, Ongoing)> = active
                .iter()
                .filter(|k| !found.iter().any(|p| &p.key == *k))
                .filter_map(|k| ongoing.remove_entry(k))
                .collect();
            let mut new = Vec::new();
            let mut remind = false;
            for p in found {
                match ongoing.get_mut(&p.key) {
                    Some(o) => {
                        o.text = p.text;
                        remind |= now.duration_since(o.last_ping) >= REMIND_EVERY;
                    }
                    None => {
                        new.push(p.text.clone());
                        ongoing.insert(
                            p.key,
                            Ongoing {
                                text: p.text,
                                since: now,
                                last_ping: now,
                            },
                        );
                    }
                }
            }

            if !new.is_empty() {
                let e = alert_embed("🚨 Server có vấn đề rồi!", RED, &new, &snap, cfg);
                send(&http, cfg, e, true).await;
            } else if remind {
                let lines: Vec<String> = ongoing
                    .values()
                    .map(|o| format!("{} · đã {}", o.text, fmt_duration(now - o.since)))
                    .collect();
                let e = alert_embed("⏰ Server vẫn chưa ổn", ORANGE, &lines, &snap, cfg);
                send(&http, cfg, e, true).await;
            }
            if !new.is_empty() || remind {
                ongoing.values_mut().for_each(|o| o.last_ping = now);
            }
            if !fixed.is_empty() {
                let lines: Vec<String> = fixed
                    .iter()
                    .map(|(_, o)| {
                        format!("~~{}~~ · kéo dài {}", o.text, fmt_duration(now - o.since))
                    })
                    .collect();
                let e = alert_embed("✅ Ổn lại rồi nè", GREEN, &lines, &snap, cfg);
                send(&http, cfg, e, false).await;
            }
        }
    }
}

/// When the machine itself has just booted (power cut, crash, restart), say so.
/// A bot-only restart (deploy) is not reported.
async fn announce_boot(http: &Http, db: &SqlitePool) {
    let Some(up) = probe::snapshot(&[]).await.uptime else {
        return;
    };
    if up > FRESH_BOOT {
        return;
    }
    let booted = chrono::Utc::now() - chrono::Duration::from_std(up).unwrap_or_default();
    let e = CreateEmbed::new()
        .title("🔌 Server vừa bật lại")
        .description(format!(
            "Máy khởi động lúc <t:{0}:T> (<t:{0}:R>).\nCó thể do **mất điện**, treo máy hoặc ai đó khởi động lại.",
            booted.timestamp()
        ))
        .footer(CreateEmbedFooter::new(hostname()))
        .color(ORANGE);
    for cfg in configs(db).await.unwrap_or_default() {
        send(http, &cfg, e.clone(), true).await;
    }
}

fn alert_embed(
    title: &str,
    color: u32,
    lines: &[String],
    snap: &Snapshot,
    cfg: &AlertConfig,
) -> CreateEmbed {
    let body: String = lines
        .iter()
        .map(|l| format!("• {l}"))
        .collect::<Vec<_>>()
        .join("\n");
    CreateEmbed::new()
        .title(title)
        .description(body.chars().take(3500).collect::<String>())
        .field("Hiện tại", summary_line(snap), false)
        .footer(CreateEmbedFooter::new(format!(
            "{} · ngưỡng {}% · /health status để xem chi tiết",
            hostname(),
            cfg.threshold
        )))
        .timestamp(poise::serenity_prelude::Timestamp::now())
        .color(color)
}

/// The text part of an alert: the mentions that make phones buzz.
pub fn ping_content(cfg: &AlertConfig) -> String {
    let mut parts = Vec::new();
    if let Some(r) = cfg.ping_role {
        parts.push(format!("<@&{r}>"));
    }
    if let Some(u) = cfg.ping_user {
        parts.push(format!("<@{u}>"));
    }
    parts.join(" ")
}

pub async fn send(http: &Http, cfg: &AlertConfig, embed: CreateEmbed, ping: bool) {
    let mut msg = CreateMessage::new().embed(embed);
    if ping {
        let mentions = CreateAllowedMentions::new()
            .roles(cfg.ping_role.map(|r| RoleId::new(r as u64)))
            .users(cfg.ping_user.map(|u| UserId::new(u as u64)));
        msg = msg.content(ping_content(cfg)).allowed_mentions(mentions);
    }
    if let Err(e) = ChannelId::new(cfg.channel_id as u64)
        .send_message(http, msg)
        .await
    {
        tracing::warn!("health: không gửi được vào kênh {}: {e}", cfg.channel_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::probe::{Disk, Usage};

    fn snap(ram_pct: u64, disk_pct: u64) -> Snapshot {
        Snapshot {
            mem: Some(Usage {
                used: ram_pct,
                total: 100,
            }),
            disks: vec![Disk {
                mount: "/".into(),
                usage: Usage {
                    used: disk_pct,
                    total: 100,
                },
            }],
            ..Default::default()
        }
    }

    fn keys(p: &[Problem]) -> Vec<&str> {
        p.iter().map(|p| p.key.as_str()).collect()
    }

    #[test]
    fn reports_values_at_or_over_threshold() {
        let p = problems(&snap(95, 50), 95.0, &HashSet::new());
        assert_eq!(keys(&p), ["ram"]);
        let p = problems(&snap(94, 99), 95.0, &HashSet::new());
        assert_eq!(keys(&p), ["disk:/"]);
    }

    #[test]
    fn cctv_disk_never_alerts() {
        let mut s = snap(0, 0);
        s.disks[0].mount = "/srv/cctv".into();
        s.disks[0].usage.used = 99;
        assert!(problems(&s, 95.0, &HashSet::new()).is_empty());
    }

    #[test]
    fn ongoing_problem_clears_only_well_below_threshold() {
        let active: HashSet<String> = ["ram".to_string()].into();
        assert_eq!(keys(&problems(&snap(92, 0), 95.0, &active)), ["ram"]);
        assert!(problems(&snap(89, 0), 95.0, &active).is_empty());
    }

    #[test]
    fn failed_units_and_power_loss_are_problems() {
        let s = Snapshot {
            failed_units: vec!["dapan-tts.service (user)".into()],
            battery: Some(probe::Battery {
                pct: 15.0,
                on_ac: false,
            }),
            ..Default::default()
        };
        let p = problems(&s, 95.0, &HashSet::new());
        assert_eq!(
            keys(&p),
            ["on_battery", "battery_low", "unit:dapan-tts.service (user)"]
        );
    }

    #[test]
    fn stale_or_missing_backup_is_a_problem() {
        let backup = |newest| Snapshot {
            backup: Some(probe::Backup {
                dir: "/mnt/data/linux-backups".into(),
                max_age: Duration::from_secs(26 * 3600),
                newest,
            }),
            ..Default::default()
        };
        let file = |hours: u64| {
            Ok(Some(probe::BackupFile {
                name: "x.tar.zst".into(),
                age: Duration::from_secs(hours * 3600),
                size: 1,
            }))
        };
        let none = HashSet::new();
        assert!(problems(&backup(file(10)), 95.0, &none).is_empty());
        assert_eq!(keys(&problems(&backup(file(30)), 95.0, &none)), ["backup"]);
        assert_eq!(keys(&problems(&backup(Ok(None)), 95.0, &none)), ["backup"]);
        assert_eq!(
            keys(&problems(&backup(Err("not found".into())), 95.0, &none)),
            ["backup"]
        );
    }

    #[test]
    fn ping_content_lists_role_and_user() {
        let cfg = AlertConfig {
            guild_id: 1,
            channel_id: 2,
            threshold: 95,
            ping_role: Some(10),
            ping_user: Some(20),
        };
        assert_eq!(ping_content(&cfg), "<@&10> <@20>");
    }
}
