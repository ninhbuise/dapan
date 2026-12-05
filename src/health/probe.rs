//! Reads the machine's state from /proc, /sys and a few commands (df, systemctl, nvidia-smi).
//! Linux only: on other systems the readings simply come back empty.

use std::time::Duration;

use tokio::process::Command;

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// CPU busy %, averaged over the sampling window.
    pub cpu_pct: Option<f32>,
    pub cores: usize,
    pub load: Option<(f32, f32, f32)>,
    pub mem: Option<Usage>,
    pub swap: Option<Usage>,
    pub disks: Vec<Disk>,
    /// Hottest CPU sensor, °C.
    pub cpu_temp: Option<f32>,
    pub gpu: Option<Gpu>,
    pub battery: Option<Battery>,
    pub uptime: Option<Duration>,
    /// Units systemd reports as failed (system and user).
    pub failed_units: Vec<String>,
    /// Watched user services (HEALTH_SERVICES) that are not active: (name, state).
    pub down_services: Vec<(String, String)>,
    /// Newest nightly backup, when HEALTH_BACKUP_DIR is set.
    pub backup: Option<Backup>,
}

#[derive(Debug, Clone)]
pub struct Backup {
    pub dir: String,
    pub max_age: Duration,
    /// `Ok(None)`: the folder has no archive. `Err`: the folder can't be read (disk not mounted?).
    pub newest: Result<Option<BackupFile>, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BackupFile {
    pub name: String,
    pub age: Duration,
    pub size: u64,
}

impl Backup {
    /// True when the newest archive is missing or too old.
    pub fn is_stale(&self) -> bool {
        !matches!(&self.newest, Ok(Some(f)) if f.age <= self.max_age)
    }
}

/// Reads the backup folder (off the async threads: a sleeping USB/NTFS disk can be slow).
pub async fn backup(w: &crate::config::BackupWatch) -> Backup {
    let dir = w.dir.clone();
    let suffix = w.suffix.clone();
    let newest = tokio::task::spawn_blocking(move || {
        let now = std::time::SystemTime::now();
        let entries = std::fs::read_dir(&dir).map_err(|e| e.to_string())?;
        let files = entries.filter_map(|e| {
            let e = e.ok()?;
            let meta = e.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let age = now
                .duration_since(meta.modified().ok()?)
                .unwrap_or_default();
            Some((
                e.file_name().to_string_lossy().into_owned(),
                age,
                meta.len(),
            ))
        });
        Ok(newest_backup(files, &suffix))
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    Backup {
        dir: w.dir.display().to_string(),
        max_age: w.max_age,
        newest,
    }
}

/// The youngest non-empty file ending in `suffix` (half-written `.partial` files don't match).
fn newest_backup(
    files: impl Iterator<Item = (String, Duration, u64)>,
    suffix: &str,
) -> Option<BackupFile> {
    files
        .filter(|(name, _, size)| name.ends_with(suffix) && *size > 0)
        .min_by_key(|(_, age, _)| *age)
        .map(|(name, age, size)| BackupFile { name, age, size })
}

#[derive(Debug, Clone, Copy)]
pub struct Usage {
    pub used: u64,
    pub total: u64,
}

impl Usage {
    pub fn pct(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            self.used as f32 * 100.0 / self.total as f32
        }
    }
}

#[derive(Debug, Clone)]
pub struct Disk {
    pub mount: String,
    pub usage: Usage,
}

#[derive(Debug, Clone, Copy)]
pub struct Gpu {
    pub temp: f32,
    pub util: f32,
    pub mem: Usage,
}

#[derive(Debug, Clone, Copy)]
pub struct Battery {
    pub pct: f32,
    /// False while running on battery (power cut or unplugged).
    pub on_ac: bool,
}

/// Busy/total jiffies from the first line of /proc/stat.
#[derive(Debug, Clone, Copy)]
pub struct CpuTimes {
    busy: u64,
    total: u64,
}

pub fn cpu_times() -> Option<CpuTimes> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    parse_cpu_line(stat.lines().next()?)
}

fn parse_cpu_line(line: &str) -> Option<CpuTimes> {
    let nums: Vec<u64> = line
        .strip_prefix("cpu ")?
        .split_whitespace()
        .filter_map(|n| n.parse().ok())
        .collect();
    if nums.len() < 4 {
        return None;
    }
    // user nice system idle iowait irq softirq steal (guest is already counted in user)
    let total: u64 = nums.iter().take(8).sum();
    let idle = nums[3] + nums.get(4).copied().unwrap_or(0);
    Some(CpuTimes {
        busy: total - idle,
        total,
    })
}

/// CPU busy % between two readings.
pub fn cpu_pct(before: CpuTimes, after: CpuTimes) -> Option<f32> {
    let total = after.total.checked_sub(before.total)?;
    let busy = after.busy.checked_sub(before.busy)?;
    (total > 0).then(|| busy as f32 * 100.0 / total as f32)
}

/// Everything except CPU %, which the caller measures over its own window.
pub async fn snapshot(services: &[String]) -> Snapshot {
    let (mem, swap) = meminfo();
    let (disks, failed_units, down_services, gpu) =
        tokio::join!(disks(), failed_units(), down_services(services), gpu());
    Snapshot {
        cpu_pct: None,
        cores: std::thread::available_parallelism().map_or(1, |n| n.get()),
        load: loadavg(),
        mem,
        swap,
        disks,
        cpu_temp: cpu_temp(),
        gpu,
        battery: battery(),
        uptime: uptime(),
        failed_units,
        down_services,
        backup: None,
    }
}

/// A snapshot with CPU % measured over `window` (for /health status).
pub async fn snapshot_now(services: &[String], window: Duration) -> Snapshot {
    let before = cpu_times();
    tokio::time::sleep(window).await;
    let mut s = snapshot(services).await;
    s.cpu_pct = before.zip(cpu_times()).and_then(|(a, b)| cpu_pct(a, b));
    s
}

fn meminfo() -> (Option<Usage>, Option<Usage>) {
    let Ok(text) = std::fs::read_to_string("/proc/meminfo") else {
        return (None, None);
    };
    parse_meminfo(&text)
}

fn parse_meminfo(text: &str) -> (Option<Usage>, Option<Usage>) {
    let get = |key: &str| -> Option<u64> {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
            .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
            .map(|kb| kb * 1024)
    };
    let mem = get("MemTotal")
        .zip(get("MemAvailable"))
        .map(|(t, a)| Usage {
            used: t.saturating_sub(a),
            total: t,
        });
    let swap = get("SwapTotal")
        .zip(get("SwapFree"))
        .filter(|(t, _)| *t > 0)
        .map(|(t, f)| Usage {
            used: t.saturating_sub(f),
            total: t,
        });
    (mem, swap)
}

fn loadavg() -> Option<(f32, f32, f32)> {
    let text = std::fs::read_to_string("/proc/loadavg").ok()?;
    let mut it = text.split_whitespace().map(|v| v.parse::<f32>().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

fn uptime() -> Option<Duration> {
    let text = std::fs::read_to_string("/proc/uptime").ok()?;
    let secs: f64 = text.split_whitespace().next()?.parse().ok()?;
    Some(Duration::from_secs_f64(secs))
}

fn read_trim(path: impl AsRef<std::path::Path>) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

/// Hottest reading of the CPU sensor (coretemp on Intel, k10temp/zenpower on AMD).
fn cpu_temp() -> Option<f32> {
    let dirs = std::fs::read_dir("/sys/class/hwmon").ok()?;
    let mut best: Option<f32> = None;
    for dir in dirs.flatten().map(|d| d.path()) {
        let name = read_trim(dir.join("name")).unwrap_or_default();
        if !matches!(name.as_str(), "coretemp" | "k10temp" | "zenpower") {
            continue;
        }
        for f in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let fname = f.file_name().to_string_lossy().to_string();
            if fname.starts_with("temp")
                && fname.ends_with("_input")
                && let Some(c) = read_trim(f.path()).and_then(|v| v.parse::<f32>().ok())
            {
                let c = c / 1000.0;
                best = Some(best.map_or(c, |b| b.max(c)));
            }
        }
    }
    best
}

fn battery() -> Option<Battery> {
    let dirs = std::fs::read_dir("/sys/class/power_supply").ok()?;
    let (mut pct, mut on_ac) = (None, None);
    for dir in dirs.flatten().map(|d| d.path()) {
        match read_trim(dir.join("type")).as_deref() {
            Some("Battery") => {
                pct = pct.or(read_trim(dir.join("capacity")).and_then(|v| v.parse().ok()))
            }
            Some("Mains") => on_ac = Some(read_trim(dir.join("online")).as_deref() == Some("1")),
            _ => {}
        }
    }
    // Without a battery there is nothing useful to report: a power cut just turns it off.
    Some(Battery {
        pct: pct?,
        on_ac: on_ac.unwrap_or(true),
    })
}

async fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new(cmd).args(args).kill_on_drop(true).output(),
    )
    .await
    .ok()?
    .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn disks() -> Vec<Disk> {
    let Some(out) = run(
        "df",
        &[
            "-P", "-l", "-B1", "-x", "tmpfs", "-x", "devtmpfs", "-x", "squashfs", "-x", "efivarfs",
            "-x", "overlay",
        ],
    )
    .await
    else {
        return Vec::new();
    };
    parse_df(&out)
}

fn parse_df(out: &str) -> Vec<Disk> {
    out.lines()
        .skip(1)
        .filter_map(|l| {
            let c: Vec<&str> = l.split_whitespace().collect();
            if c.len() < 6 {
                return None;
            }
            let used: u64 = c[2].parse().ok()?;
            let avail: u64 = c[3].parse().ok()?;
            let mount = c[5..].join(" ");
            // Tiny boot/firmware partitions and snap mounts are not worth watching.
            if mount.starts_with("/snap") || mount.starts_with("/boot") || used + avail == 0 {
                return None;
            }
            // Same formula as df's Use%: reserved root blocks count as unavailable.
            Some(Disk {
                mount,
                usage: Usage {
                    used,
                    total: used + avail,
                },
            })
        })
        .collect()
}

async fn failed_units() -> Vec<String> {
    let args = ["--failed", "--plain", "--no-legend", "--no-pager"];
    let user_args: Vec<&str> = std::iter::once("--user").chain(args).collect();
    let (system, user) = tokio::join!(run("systemctl", &args), run("systemctl", &user_args));
    let mut units = unit_names(&system.unwrap_or_default(), "");
    units.extend(unit_names(&user.unwrap_or_default(), " (user)"));
    units
}

/// First column of `systemctl --failed --plain --no-legend`.
fn unit_names(out: &str, suffix: &str) -> Vec<String> {
    out.lines()
        .filter_map(|l| l.split_whitespace().next())
        .map(|n| n.trim_start_matches('●'))
        .filter(|n| !n.is_empty())
        .map(|n| format!("{n}{suffix}"))
        .collect()
}

async fn down_services(services: &[String]) -> Vec<(String, String)> {
    if services.is_empty() {
        return Vec::new();
    }
    let mut args = vec!["--user", "is-active"];
    args.extend(services.iter().map(String::as_str));
    let Some(out) = run("systemctl", &args).await else {
        return Vec::new();
    };
    services
        .iter()
        .zip(out.lines())
        .filter(|(_, state)| *state != "active")
        .map(|(name, state)| (name.clone(), state.to_string()))
        .collect()
}

async fn gpu() -> Option<Gpu> {
    let out = run(
        "nvidia-smi",
        &[
            "--query-gpu=temperature.gpu,utilization.gpu,memory.used,memory.total",
            "--format=csv,noheader,nounits",
        ],
    )
    .await?;
    let v: Vec<f32> = out
        .lines()
        .next()?
        .split(',')
        .filter_map(|x| x.trim().parse().ok())
        .collect();
    let mib = 1024 * 1024;
    match v[..] {
        [temp, util, used, total] => Some(Gpu {
            temp,
            util,
            mem: Usage {
                used: used as u64 * mib,
                total: total as u64 * mib,
            },
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_backup_skips_partial_empty_and_other_files() {
        let h = |n: u64| Duration::from_secs(n * 3600);
        let files = vec![
            ("a-root-1.tar.zst".to_string(), h(30), 10),
            ("a-root-2.tar.zst".to_string(), h(5), 10),
            ("a-root-3.tar.zst.partial".to_string(), h(1), 10),
            ("empty.tar.zst".to_string(), h(0), 0),
            ("a-fstab-2.txt".to_string(), h(0), 10),
        ];
        let f = newest_backup(files.into_iter(), ".tar.zst").unwrap();
        assert_eq!(f.name, "a-root-2.tar.zst");
        assert!(newest_backup(std::iter::empty(), ".tar.zst").is_none());
    }

    #[test]
    fn cpu_percent_from_proc_stat() {
        let a = parse_cpu_line("cpu  100 0 100 800 0 0 0 0 0 0").unwrap();
        let b = parse_cpu_line("cpu  200 0 200 1000 0 0 0 0 0 0").unwrap();
        assert_eq!(cpu_pct(a, b), Some(50.0));
    }

    #[test]
    fn meminfo_uses_available_memory() {
        let text = "MemTotal: 1000 kB\nMemFree: 100 kB\nMemAvailable: 250 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n";
        let (mem, swap) = parse_meminfo(text);
        let mem = mem.unwrap();
        assert_eq!(mem.used, 750 * 1024);
        assert!((mem.pct() - 75.0).abs() < 0.01);
        assert!(swap.is_none(), "no swap configured");
    }

    #[test]
    fn df_output_skips_boot_and_snap() {
        let out = "Filesystem 1-blocks Used Available Capacity Mounted on\n\
            /dev/sda3 52000 30000 18000 63% /\n\
            /dev/sda1 500 100 400 20% /boot/efi\n\
            /dev/loop0 100 100 0 100% /snap/core/1\n\
            /dev/sdb1 1000 950 50 95% /mnt/my data\n";
        let d = parse_df(out);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].mount, "/");
        assert_eq!(d[1].mount, "/mnt/my data");
        assert!((d[1].usage.pct() - 95.0).abs() < 0.01);
    }
}

#[cfg(test)]
mod live {
    /// Prints what this machine reports: `cargo test -- --ignored live_snapshot --nocapture`
    #[tokio::test]
    #[ignore]
    async fn live_snapshot() {
        let services = vec!["dapan-tts".to_string(), "no-such-service".to_string()];
        let s = super::snapshot_now(&services, std::time::Duration::from_millis(500)).await;
        println!("{s:#?}");
        println!("summary: {}", crate::health::summary_line(&s));
        let p = crate::health::monitor::problems(&s, 95.0, &Default::default());
        println!("problems: {p:#?}");
        assert!(s.mem.is_some() && !s.disks.is_empty() && s.uptime.is_some());
        assert!(p.iter().any(|p| p.key == "service:no-such-service"));
    }
}
