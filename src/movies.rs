//! Watches Jellyfin and posts newly added movies and episodes to a Discord channel.
//!
//! Every minute it asks Jellyfin for the most recently added items. Items it has not seen
//! before are announced once, then remembered in the `jellyfin_seen` table. The first run
//! only records what is already in the library, so turning the feature on doesn't post
//! the whole collection. `/movies setup` picks the channel (per server, bot owner only).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use poise::CreateReply;
use poise::serenity_prelude::{
    self as serenity, ChannelId, CreateAttachment, CreateEmbed, CreateEmbedFooter, CreateMessage,
    Http,
};
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::config::Config;
use crate::notify::PINK;
use crate::{Context, Data, Error};

const POLL: Duration = Duration::from_secs(60);
/// Jellyfin lists an item as soon as it finds the file and fetches the title and poster
/// a little later, so wait this long after it was added before announcing it.
const SETTLE_SECS: i64 = 90;
/// With more new movies than this in one go, post a single list instead of one per movie.
const MAX_SINGLE_POSTS: usize = 5;
/// Episodes listed per series before "và N tập nữa".
const MAX_EPISODE_LINES: usize = 15;
const INIT_KEY: &str = "jellyfin_initialized";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Item {
    id: String,
    name: String,
    #[serde(rename = "Type")]
    kind: String,
    date_created: Option<DateTime<Utc>>,
    production_year: Option<i32>,
    overview: Option<String>,
    series_name: Option<String>,
    series_id: Option<String>,
    parent_index_number: Option<i32>,
    index_number: Option<i32>,
    run_time_ticks: Option<i64>,
    #[serde(default)]
    genres: Vec<String>,
    community_rating: Option<f32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ItemsResponse {
    items: Vec<Item>,
}

struct Jellyfin {
    client: reqwest::Client,
    base: String,
    key: String,
}

impl Jellyfin {
    fn from_config(cfg: &Config, client: reqwest::Client) -> Option<Self> {
        Some(Self {
            client,
            base: cfg.jellyfin_url.clone(),
            key: cfg.jellyfin_api_key.clone()?,
        })
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .get(format!("{}{path}", self.base))
            .header(
                "Authorization",
                format!("MediaBrowser Token=\"{}\"", self.key),
            )
            .timeout(Duration::from_secs(20))
    }

    async fn server_id(&self) -> Result<String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Info {
            id: String,
        }
        let info: Info = self
            .get("/System/Info/Public")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(info.id)
    }

    async fn latest(&self) -> Result<Vec<Item>> {
        let resp: ItemsResponse = self
            .get("/Items")
            .query(&[
                ("Recursive", "true"),
                ("IncludeItemTypes", "Movie,Episode"),
                ("SortBy", "DateCreated"),
                ("SortOrder", "Descending"),
                ("Limit", "100"),
                (
                    "Fields",
                    "DateCreated,Overview,Genres,ProductionYear,SeriesName,SeriesId,ParentIndexNumber,IndexNumber",
                ),
            ])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp.items)
    }

    /// The item's poster, if it has one (Discord can't reach Jellyfin, so it is attached).
    async fn poster(&self, id: &str) -> Option<Vec<u8>> {
        let resp = self
            .get(&format!("/Items/{id}/Images/Primary"))
            .query(&[("maxWidth", "500"), ("quality", "85")])
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.bytes().await.ok().map(|b| b.to_vec())
    }
}

pub fn commands() -> Vec<poise::Command<Data, Error>> {
    vec![movies()]
}

/// Thông báo phim mới từ Jellyfin: chọn kênh, tắt, gửi thử
#[poise::command(
    slash_command,
    guild_only,
    owners_only,
    subcommands("setup", "off", "test"),
    subcommand_required
)]
async fn movies(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// Chọn kênh nhận thông báo khi có phim / tập mới
#[poise::command(slash_command, guild_only, owners_only)]
async fn setup(
    ctx: Context<'_>,
    #[description = "Kênh nhận thông báo (mặc định: kênh này)"]
    #[channel_types("Text", "News")]
    channel: Option<serenity::GuildChannel>,
) -> Result<(), Error> {
    let guild = ctx.guild_id().context("guild only")?;
    let ch = channel.map_or(ctx.channel_id(), |c| c.id);

    // Prove the bot can post there (with an attachment-capable embed) before saving.
    let hello = CreateEmbed::new()
        .title("🍿 Đã bật thông báo phim mới")
        .description(
            "Mỗi khi có phim hoặc tập mới trong Jellyfin, Dapan sẽ đăng vào đây kèm poster nha ✨\n\
             Dùng `/movies test` để xem thử, `/movies off` để tắt.",
        )
        .color(PINK);
    ch.send_message(ctx.http(), CreateMessage::new().embed(hello))
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "Dapan không gửi được vào <#{ch}> ({e}). Cho Dapan quyền View Channel, Send Messages, Embed Links và Attach Files ở kênh đó nha"
            )
        })?;

    sqlx::query("INSERT OR REPLACE INTO movie_channels (guild_id, channel_id) VALUES (?, ?)")
        .bind(guild.get() as i64)
        .bind(ch.get() as i64)
        .execute(&ctx.data().db)
        .await?;

    let mut reply = format!("Xong! Phim mới sẽ được đăng vào <#{ch}> 🎬");
    if ctx.data().cfg.jellyfin_api_key.is_none() {
        reply.push_str(
            "\n⚠️ Chưa có `JELLYFIN_API_KEY` trong `.env` nên Dapan chưa xem được Jellyfin. Thêm key rồi khởi động lại bot nha.",
        );
    }
    ctx.send(CreateReply::default().content(reply).ephemeral(true))
        .await?;
    Ok(())
}

/// Tắt thông báo phim mới ở server này
#[poise::command(slash_command, guild_only, owners_only)]
async fn off(ctx: Context<'_>) -> Result<(), Error> {
    let guild = ctx.guild_id().context("guild only")?;
    let done = sqlx::query("DELETE FROM movie_channels WHERE guild_id = ?")
        .bind(guild.get() as i64)
        .execute(&ctx.data().db)
        .await?
        .rows_affected();
    let msg = if done > 0 {
        "Đã tắt thông báo phim mới ở server này 🔕"
    } else {
        "Server này vốn chưa bật thông báo phim mới mà 🤔"
    };
    ctx.send(CreateReply::default().content(msg).ephemeral(true))
        .await?;
    Ok(())
}

/// Gửi thử phim mới nhất trong thư viện vào kênh thông báo
#[poise::command(slash_command, guild_only, owners_only)]
async fn test(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    let guild = ctx.guild_id().context("guild only")?;
    let data = ctx.data();
    let ch: i64 = sqlx::query_scalar("SELECT channel_id FROM movie_channels WHERE guild_id = ?")
        .bind(guild.get() as i64)
        .fetch_optional(&data.db)
        .await?
        .context("chưa chọn kênh, dùng `/movies setup` trước nha")?;
    let ch = ChannelId::new(ch as u64);
    let jf = Jellyfin::from_config(&data.cfg, data.http.clone())
        .context("chưa có `JELLYFIN_API_KEY` trong `.env`")?;
    let items = jf.latest().await.context("không kết nối được Jellyfin")?;
    let item = items
        .iter()
        .find(|i| i.kind == "Movie")
        .or(items.first())
        .cloned()
        .context("thư viện Jellyfin chưa có phim nào")?;
    let title = title_with_year(&item);
    let server_id = jf.server_id().await.ok();
    let posts = build_posts(&data.cfg, &jf, server_id.as_deref(), vec![item]).await;
    let mut ok = true;
    for p in &posts {
        ok &= send(ctx.http(), ch, p).await;
    }
    let msg = if ok {
        format!("Đã gửi thử **{title}** vào <#{ch}> 📨")
    } else {
        format!("Không gửi được vào <#{ch}>, xem lại quyền của Dapan ở kênh đó nha")
    };
    ctx.send(CreateReply::default().content(msg).ephemeral(true))
        .await?;
    Ok(())
}

pub async fn run(http: Arc<Http>, cfg: Arc<Config>, client: reqwest::Client, db: SqlitePool) {
    let Some(jf) = Jellyfin::from_config(&cfg, client) else {
        return;
    };
    tracing::info!("Phim mới: theo dõi {}", cfg.jellyfin_url);

    let mut server_id: Option<String> = None;
    let mut failing = false;
    let mut tick = tokio::time::interval(POLL);
    loop {
        tick.tick().await;
        if server_id.is_none() {
            server_id = jf.server_id().await.ok();
        }
        match poll(&http, &cfg, &jf, &db, server_id.as_deref()).await {
            Ok(()) => {
                if failing {
                    tracing::info!("jellyfin: reachable again");
                }
                failing = false;
            }
            // Log once per outage, not every minute.
            Err(e) if !failing => {
                failing = true;
                tracing::warn!("jellyfin: {e:#}");
            }
            Err(_) => {}
        }
    }
}

/// Channels that get the posts: the ones set with `/movies setup`, or else
/// MOVIE_CHANNEL_ID / NOTIFY_CHANNEL_ID from `.env`.
async fn target_channels(cfg: &Config, db: &SqlitePool) -> Result<Vec<ChannelId>> {
    let rows: Vec<i64> = sqlx::query_scalar("SELECT channel_id FROM movie_channels")
        .fetch_all(db)
        .await?;
    if !rows.is_empty() {
        return Ok(rows.into_iter().map(|c| ChannelId::new(c as u64)).collect());
    }
    Ok(cfg
        .movie_channel_id
        .or(cfg.notify_channel_id)
        .map(ChannelId::new)
        .into_iter()
        .collect())
}

async fn poll(
    http: &Http,
    cfg: &Config,
    jf: &Jellyfin,
    db: &SqlitePool,
    server_id: Option<&str>,
) -> Result<()> {
    let items = jf.latest().await?;
    let seen: HashSet<String> = sqlx::query_scalar("SELECT item_id FROM jellyfin_seen")
        .fetch_all(db)
        .await?
        .into_iter()
        .collect();
    let first_run = sqlx::query_scalar::<_, String>("SELECT value FROM kv WHERE key = ?")
        .bind(INIT_KEY)
        .fetch_optional(db)
        .await?
        .is_none();

    let fresh = pick_fresh(items, &seen, Utc::now());
    let now = Utc::now().timestamp();
    for item in &fresh {
        sqlx::query("INSERT OR IGNORE INTO jellyfin_seen (item_id, seen_at) VALUES (?, ?)")
            .bind(&item.id)
            .bind(now)
            .execute(db)
            .await?;
    }
    if first_run {
        sqlx::query("INSERT OR REPLACE INTO kv (key, value) VALUES (?, ?)")
            .bind(INIT_KEY)
            .bind(now.to_string())
            .execute(db)
            .await?;
        tracing::info!(
            "Phim mới: lần đầu chạy, ghi nhận {} mục có sẵn (không thông báo)",
            fresh.len()
        );
        return Ok(());
    }
    if fresh.is_empty() {
        return Ok(());
    }
    let channels = target_channels(cfg, db).await?;
    if channels.is_empty() {
        tracing::info!(
            "Phim mới: {} mục mới nhưng chưa có kênh (dùng /movies setup)",
            fresh.len()
        );
        return Ok(());
    }
    tracing::info!("Phim mới: {} mục mới", fresh.len());
    let posts = build_posts(cfg, jf, server_id, fresh).await;
    for ch in channels {
        for p in &posts {
            send(http, ch, p).await;
        }
    }
    Ok(())
}

/// Items not announced yet that Jellyfin has had time to fill in, oldest first.
fn pick_fresh(items: Vec<Item>, seen: &HashSet<String>, now: DateTime<Utc>) -> Vec<Item> {
    let mut fresh: Vec<Item> = items
        .into_iter()
        .filter(|i| !seen.contains(&i.id))
        .filter(|i| {
            i.date_created
                .is_none_or(|d| (now - d).num_seconds() >= SETTLE_SECS)
        })
        .collect();
    fresh.reverse();
    fresh
}

/// One Discord message: an embed, optional text above it, and an optional poster.
struct Post {
    content: Option<&'static str>,
    embed: CreateEmbed,
    /// Poster bytes, and whether it shows small (thumbnail) or large (image).
    poster: Option<(Vec<u8>, bool)>,
}

async fn build_posts(
    cfg: &Config,
    jf: &Jellyfin,
    server_id: Option<&str>,
    fresh: Vec<Item>,
) -> Vec<Post> {
    let link = |id: &str| -> Option<String> {
        Some(format!(
            "{}/web/#/details?id={id}&serverId={}",
            cfg.jellyfin_public_url.as_deref()?,
            server_id?
        ))
    };
    let (movies, episodes): (Vec<Item>, Vec<Item>) =
        fresh.into_iter().partition(|i| i.kind == "Movie");
    let mut posts = Vec::new();

    if movies.len() <= MAX_SINGLE_POSTS {
        for m in &movies {
            let mut embed = movie_embed(m);
            if let Some(url) = link(&m.id) {
                embed = embed.url(url);
            }
            posts.push(Post {
                content: Some("🍿 Có phim mới về nè!"),
                embed,
                poster: jf.poster(&m.id).await.map(|b| (b, false)),
            });
        }
    } else {
        let lines: Vec<String> = movies
            .iter()
            .take(25)
            .map(|m| match link(&m.id) {
                Some(url) => format!("• [{}]({url})", title_with_year(m)),
                None => format!("• {}", title_with_year(m)),
            })
            .collect();
        let mut text = lines.join("\n");
        if movies.len() > 25 {
            text.push_str(&format!("\n…và {} phim nữa", movies.len() - 25));
        }
        posts.push(Post {
            content: None,
            embed: CreateEmbed::new()
                .title(format!("🍿 {} phim mới về nè!", movies.len()))
                .description(text)
                .color(PINK),
            poster: None,
        });
    }

    for (series, eps) in group_episodes(&episodes) {
        let mut embed = CreateEmbed::new()
            .title(format!("📺 Tập mới: {series}"))
            .description(episode_list(&eps))
            .color(PINK)
            .footer(CreateEmbedFooter::new(format!("{} tập mới", eps.len())));
        let series_id = eps[0].series_id.clone();
        if let Some(url) = series_id.as_deref().and_then(link) {
            embed = embed.url(url);
        }
        let poster = match &series_id {
            Some(id) => jf.poster(id).await.map(|b| (b, true)),
            None => None,
        };
        posts.push(Post {
            content: None,
            embed,
            poster,
        });
    }
    posts
}

async fn send(http: &Http, channel: ChannelId, p: &Post) -> bool {
    let mut embed = p.embed.clone();
    let mut msg = CreateMessage::new();
    if let Some(c) = p.content {
        msg = msg.content(c);
    }
    if let Some((bytes, small)) = &p.poster {
        embed = if *small {
            embed.thumbnail("attachment://poster.jpg")
        } else {
            embed.image("attachment://poster.jpg")
        };
        msg = msg.add_file(CreateAttachment::bytes(bytes.clone(), "poster.jpg"));
    }
    match channel.send_message(http, msg.embed(embed)).await {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!("new-movie post to {channel} failed: {e}");
            false
        }
    }
}

fn movie_embed(m: &Item) -> CreateEmbed {
    let mut e = CreateEmbed::new()
        .title(format!("🎬 {}", title_with_year(m)))
        .color(PINK)
        .footer(CreateEmbedFooter::new("Mở bằng Tailscale nha (｡•̀ᴗ-)✧"));
    if let Some(o) = m.overview.as_deref().filter(|o| !o.trim().is_empty()) {
        e = e.description(truncate(o.trim(), 350));
    }
    if let Some(t) = m.run_time_ticks.and_then(fmt_runtime) {
        e = e.field("⏱️ Thời lượng", t, true);
    }
    if !m.genres.is_empty() {
        e = e.field(
            "🎭 Thể loại",
            m.genres
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            true,
        );
    }
    if let Some(r) = m.community_rating.filter(|r| *r > 0.0) {
        e = e.field("⭐ Điểm", format!("{r:.1}/10"), true);
    }
    e
}

fn title_with_year(i: &Item) -> String {
    match i.production_year {
        Some(y) => format!("{} ({y})", i.name),
        None => i.name.clone(),
    }
}

/// Episodes grouped by series, series in the order they first appear.
fn group_episodes(episodes: &[Item]) -> Vec<(String, Vec<Item>)> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<Item>> = HashMap::new();
    for ep in episodes {
        let series = ep
            .series_name
            .clone()
            .unwrap_or_else(|| "Không rõ tên".into());
        if !groups.contains_key(&series) {
            order.push(series.clone());
        }
        groups.entry(series).or_default().push(ep.clone());
    }
    order
        .into_iter()
        .map(|s| {
            let eps = groups.remove(&s).unwrap_or_default();
            (s, eps)
        })
        .collect()
}

fn episode_list(eps: &[Item]) -> String {
    // Sorted by season, then episode; unknown numbers last.
    let mut sorted: BTreeMap<(i32, i32, usize), &Item> = BTreeMap::new();
    for (n, ep) in eps.iter().enumerate() {
        let key = (
            ep.parent_index_number.unwrap_or(i32::MAX),
            ep.index_number.unwrap_or(i32::MAX),
            n,
        );
        sorted.insert(key, ep);
    }
    let mut lines: Vec<String> = sorted
        .values()
        .take(MAX_EPISODE_LINES)
        .map(|ep| format!("• {}", episode_label(ep)))
        .collect();
    if eps.len() > MAX_EPISODE_LINES {
        lines.push(format!("…và {} tập nữa", eps.len() - MAX_EPISODE_LINES));
    }
    lines.join("\n")
}

fn episode_label(ep: &Item) -> String {
    match (ep.parent_index_number, ep.index_number) {
        (Some(s), Some(e)) => format!("S{s:02}E{e:02} · {}", ep.name),
        (None, Some(e)) => format!("Tập {e} · {}", ep.name),
        _ => ep.name.clone(),
    }
}

/// Jellyfin run time (100 ns ticks) as "1h 52m" or "45m".
fn fmt_runtime(ticks: i64) -> Option<String> {
    let minutes = ticks / 600_000_000;
    match minutes {
        m if m <= 0 => None,
        m if m < 60 => Some(format!("{m}m")),
        m => Some(format!("{}h {:02}m", m / 60, m % 60)),
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let cut: String = s.chars().take(max_chars).collect();
    // End on a word boundary when there is one nearby.
    let cut = match cut.rfind(' ') {
        Some(i) if i > cut.len() * 3 / 4 => cut[..i].to_string(),
        _ => cut,
    };
    format!("{}…", cut.trim_end_matches([',', '.', ';', ' ']))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, kind: &str, added_secs_ago: Option<i64>, now: DateTime<Utc>) -> Item {
        Item {
            id: id.into(),
            name: format!("Name {id}"),
            kind: kind.into(),
            date_created: added_secs_ago.map(|s| now - chrono::Duration::seconds(s)),
            production_year: None,
            overview: None,
            series_name: None,
            series_id: None,
            parent_index_number: None,
            index_number: None,
            run_time_ticks: None,
            genres: Vec::new(),
            community_rating: None,
        }
    }

    #[test]
    fn parses_jellyfin_items() {
        let json = r#"{"Items":[{"Name":"Inception","Id":"abc","Type":"Movie",
            "DateCreated":"2026-11-29T01:23:45.1234567Z","ProductionYear":2010,
            "RunTimeTicks":88800000000,"Genres":["Action","Sci-Fi"],"CommunityRating":8.4}],
            "TotalRecordCount":1}"#;
        let r: ItemsResponse = serde_json::from_str(json).unwrap();
        let m = &r.items[0];
        assert_eq!(m.kind, "Movie");
        assert_eq!(title_with_year(m), "Inception (2010)");
        assert_eq!(
            m.run_time_ticks.and_then(fmt_runtime).as_deref(),
            Some("2h 28m")
        );
        assert!(m.date_created.is_some());
    }

    #[test]
    fn fresh_skips_seen_and_unsettled_items() {
        let now = Utc::now();
        // Jellyfin returns newest first.
        let items = vec![
            item("new-unsettled", "Movie", Some(10), now),
            item("seen", "Movie", Some(500), now),
            item("b", "Movie", Some(200), now),
            item("a", "Movie", Some(300), now),
            item("no-date", "Episode", None, now),
        ];
        let seen: HashSet<String> = ["seen".to_string()].into();
        let ids: Vec<String> = pick_fresh(items, &seen, now)
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, ["no-date", "a", "b"]);
    }

    #[test]
    fn episodes_are_grouped_and_sorted() {
        let now = Utc::now();
        let ep = |id: &str, series: &str, s: i32, e: i32| {
            let mut i = item(id, "Episode", Some(200), now);
            i.series_name = Some(series.into());
            i.parent_index_number = Some(s);
            i.index_number = Some(e);
            i
        };
        let eps = vec![
            ep("1", "Show A", 1, 2),
            ep("2", "Show B", 2, 1),
            ep("3", "Show A", 1, 1),
        ];
        let groups = group_episodes(&eps);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "Show A");
        assert_eq!(
            episode_list(&groups[0].1),
            "• S01E01 · Name 3\n• S01E02 · Name 1"
        );
    }

    #[test]
    fn runtime_and_truncate() {
        assert_eq!(fmt_runtime(0), None);
        assert_eq!(fmt_runtime(45 * 600_000_000).as_deref(), Some("45m"));
        assert_eq!(fmt_runtime(65 * 600_000_000).as_deref(), Some("1h 05m"));
        assert_eq!(truncate("ngắn", 10), "ngắn");
        let long = "Một hai ba bốn năm sáu bảy tám chín mười";
        let t = truncate(long, 20);
        assert!(t.ends_with('…'));
        assert!(t.chars().count() <= 21);
    }
}
