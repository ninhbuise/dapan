//! `/spotify`: drives the server's Spotify Connect speaker ("Marshall Stanmore IV", Spotify Soloist
//! on the same laptop as the music library's speaker) through `soloist ctl`. Owner only, like
//! `/speaker`, and only server admins even see it in the command list. Starting Spotify pauses the library speaker (spotify-pauses-music.service in the
//! music repo), so the two never play over each other. SOLOIST_BIN overrides the binary path
//! (default ~/.local/soloist/soloist).

use anyhow::{Context as _, Result, bail};
use poise::CreateReply;
use poise::serenity_prelude::{self as serenity, CreateEmbed};
use serde_json::Value;
use tokio::process::Command;

use crate::library::{is_owner, owner_only};
use crate::music::resolve::{Query, classify};
use crate::{Context, Data, Error};

/// Spotify green, so these replies don't look like the library speaker's.
const GREEN: u32 = 0x1ed760;

pub fn commands() -> Vec<poise::Command<Data, Error>> {
    vec![spotify()]
}

fn soloist() -> String {
    std::env::var("SOLOIST_BIN").unwrap_or_else(|_| {
        format!(
            "{}/.local/soloist/soloist",
            std::env::var("HOME").unwrap_or_default()
        )
    })
}

/// Runs `soloist ctl <args>` and returns its stdout.
async fn ctl(args: &[&str]) -> Result<String> {
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        Command::new(soloist()).arg("ctl").args(args).output(),
    )
    .await
    .context("Spotify speaker didn't answer")?
    .context("Spotify speaker (Soloist) isn't installed on the server")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim().trim_start_matches("error: ");
        bail!(
            "Spotify speaker: {}",
            if err.is_empty() { "not running" } else { err }
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Makes the server the active Spotify device (Spotify forgets it after a while idle).
async fn activate() -> Result<()> {
    ctl(&["activate"]).await.map(|_| ())
}

struct Now {
    status: String,
    title: String,
    artists: String,
    album: String,
    pos_ms: u64,
    dur_ms: u64,
    volume: u64,
    active: bool,
}

async fn now() -> Result<Option<Now>> {
    let raw = ctl(&["now", "--json"]).await?;
    let Some(v) = raw
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str::<Value>(l).ok())
    else {
        return Ok(None);
    };
    let item = &v["item"];
    let title = item["decorations"]["identity"]["name"]
        .as_str()
        .unwrap_or_default();
    if title.is_empty() {
        return Ok(None);
    }
    let artists = item["creators"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|c| c["entity"]["decorations"]["identity"]["name"].as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    Ok(Some(Now {
        status: v["status"].as_str().unwrap_or("stopped").to_string(),
        title: title.to_string(),
        artists,
        album: item["parent"]["entity"]["decorations"]["identity"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        pos_ms: v["position"]["position_ms"].as_u64().unwrap_or(0),
        dur_ms: item["playback"]["duration_ms"].as_u64().unwrap_or(0),
        volume: v["volume"].as_u64().unwrap_or(0),
        active: v["is_active"].as_bool().unwrap_or(false),
    }))
}

fn mmss(ms: u64) -> String {
    format!("{}:{:02}", ms / 60_000, ms / 1000 % 60)
}

fn embed(title: &str, desc: impl Into<String>) -> CreateEmbed {
    CreateEmbed::new()
        .title(title)
        .description(desc)
        .color(GREEN)
}

async fn reply(ctx: Context<'_>, e: CreateEmbed) -> Result<(), Error> {
    ctx.send(CreateReply::default().embed(e).ephemeral(true))
        .await?;
    Ok(())
}

/// "**Song** – Artist" for what's playing now, or "" when Soloist can't tell yet.
async fn current() -> String {
    match now().await {
        Ok(Some(n)) => format!("**{}** – {}", n.title, n.artists),
        _ => String::new(),
    }
}

/// Spotify on the home speaker (Marshall Stanmore IV)
#[poise::command(
    slash_command,
    subcommands(
        "s_play", "s_pause", "s_resume", "s_next", "s_prev", "s_volume", "s_now"
    ),
    subcommand_required,
    // Hidden from everyone but server admins (Discord can't show a command to one user only);
    // owner_only still turns away any admin who isn't the owner.
    default_member_permissions = "ADMINISTRATOR",
    check = "owner_only"
)]
async fn spotify(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// Search suggestions from Spotify (value: spotify:track:<id>). Empty for anyone but the owner.
async fn suggest(ctx: Context<'_>, partial: &str) -> serenity::CreateAutocompleteResponse {
    let mut res = serenity::CreateAutocompleteResponse::new();
    let q = partial.trim();
    if !is_owner(ctx.data(), ctx.author().id) || q.is_empty() || q.contains("://") {
        return res;
    }
    let search = ctx.data().spotify.search(q, 20);
    let Ok(Ok(found)) = tokio::time::timeout(std::time::Duration::from_millis(2500), search).await
    else {
        return res;
    };
    let mut choices = Vec::new();
    for t in found {
        let Some(id) = t.id else { continue };
        let mut name = if t.artist.is_empty() {
            t.title
        } else {
            format!("{} – {}", t.title, t.artist)
        };
        if name.chars().count() > 100 {
            name = name.chars().take(99).collect::<String>() + "…";
        }
        choices.push(serenity::AutocompleteChoice::new(
            name,
            format!("spotify:track:{id}"),
        ));
    }
    res = res.set_choices(choices);
    res
}

/// Turns a search, Spotify link or spotify: URI into a URI Soloist can play, plus a name to show.
async fn resolve(data: &Data, input: &str) -> Result<(String, String)> {
    let input = input.trim();
    if input.contains("://") || input.starts_with("spotify:") {
        if let Query::Spotify(kind, id) = classify(input) {
            let uri = format!("spotify:{}:{id}", kind.as_str());
            let name = match data.spotify.tracks(kind, &id).await {
                Ok(list) if list.len() > 1 => {
                    format!("Spotify {} · {} songs", kind.as_str(), list.len())
                }
                Ok(list) if !list.is_empty() => {
                    format!("**{}** – {}", list[0].title, list[0].artist)
                }
                _ => format!("Spotify {}", kind.as_str()),
            };
            return Ok((uri, name));
        }
        bail!("That isn't a Spotify link. Send a song name or an open.spotify.com link");
    }
    let found = data.spotify.search(input, 1).await?;
    let t = found
        .first()
        .context(format!("Nothing on Spotify matches \"{input}\""))?;
    let id = t.id.clone().context("Spotify gave that song no id")?;
    Ok((
        format!("spotify:track:{id}"),
        format!("**{}** – {}", t.title, t.artist),
    ))
}

/// Play a song, album or playlist from Spotify on the speaker
#[poise::command(slash_command, rename = "play", check = "owner_only")]
async fn s_play(
    ctx: Context<'_>,
    #[description = "Song name, or an open.spotify.com song / album / playlist link"]
    #[autocomplete = "suggest"]
    song: String,
) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    let (uri, name) = resolve(ctx.data(), &song).await?;
    activate().await?;
    ctl(&["play", &uri]).await?;
    reply(ctx, embed("🟢 Spotify on the speaker", name)).await
}

async fn simple(ctx: Context<'_>, args: &[&str], done: &str) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    if !matches!(now().await, Ok(Some(Now { active: true, .. }))) {
        activate().await?;
    }
    ctl(args).await?;
    tokio::time::sleep(std::time::Duration::from_millis(700)).await; // let the track change land
    let what = current().await;
    let sep = if what.is_empty() { "" } else { " · " };
    ctx.send(
        CreateReply::default()
            .content(format!("{done}{sep}{what}"))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Pause Spotify on the speaker
#[poise::command(slash_command, rename = "pause", check = "owner_only")]
async fn s_pause(ctx: Context<'_>) -> Result<(), Error> {
    simple(ctx, &["pause"], "⏸️ Paused").await
}

/// Resume Spotify on the speaker (also takes over from your phone)
#[poise::command(slash_command, rename = "resume", check = "owner_only")]
async fn s_resume(ctx: Context<'_>) -> Result<(), Error> {
    simple(ctx, &["play"], "▶️ Playing").await
}

/// Next song
#[poise::command(slash_command, rename = "next", check = "owner_only")]
async fn s_next(ctx: Context<'_>) -> Result<(), Error> {
    simple(ctx, &["next"], "⏭️ Next").await
}

/// Previous song
#[poise::command(slash_command, rename = "prev", check = "owner_only")]
async fn s_prev(ctx: Context<'_>) -> Result<(), Error> {
    simple(ctx, &["prev"], "⏮️ Previous").await
}

/// Set Spotify's volume on the speaker (0–100)
#[poise::command(slash_command, rename = "volume", check = "owner_only")]
async fn s_volume(
    ctx: Context<'_>,
    #[description = "0 – 100"]
    #[min = 0]
    #[max = 100]
    level: u32,
) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    ctl(&["volume", &level.to_string()]).await?;
    ctx.send(
        CreateReply::default()
            .content(format!("🔉 Spotify volume: {level}%"))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// What Spotify is playing on the speaker
#[poise::command(slash_command, rename = "now", check = "owner_only")]
async fn s_now(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    let e = match now().await? {
        Some(n) => {
            let icon = match n.status.as_str() {
                "playing" => "▶️",
                "paused" => "⏸️",
                _ => "⏹️",
            };
            let album = if n.album.is_empty() {
                String::new()
            } else {
                format!("\n💿 {}", n.album)
            };
            let mut d = format!(
                "{icon} **{}** – {}{album}\n{} / {} · volume {}%",
                n.title,
                n.artists,
                mmss(n.pos_ms),
                mmss(n.dur_ms),
                n.volume
            );
            if !n.active {
                d.push_str("\nPlaying on another device, not the speaker");
            }
            embed("🟢 Spotify · Marshall Stanmore IV", d)
        }
        None => embed("🟢 Spotify · Marshall Stanmore IV", "Nothing playing"),
    };
    reply(ctx, e).await
}
