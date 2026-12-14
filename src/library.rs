//! The home music library (~/projects/music, lossless files on the server): `/speaker` drives its
//! player on the laptop's 3.5 mm jack (the Marshall speaker), `/flac` plays a library song in
//! Discord voice. Owner only (OWNER_USER_ID): nobody else can touch the speaker or the library,
//! not even see its song names in the suggestions. Needs MUSIC_TOKEN (the music server's .env);
//! MUSIC_URL defaults to http://127.0.0.1:8310.

use anyhow::{Context as _, Result, bail};
use poise::CreateReply;
use poise::serenity_prelude::{self as serenity, CreateEmbed};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::music::{
    TrackInfo, auto::next_id, ensure_call, fmt_duration, player, user_voice_channel,
};
use crate::notify::PINK;
use crate::{Context, Data, Error};

pub fn commands() -> Vec<poise::Command<Data, Error>> {
    vec![speaker(), flac()]
}

#[derive(Deserialize, Clone)]
struct Track {
    id: String,
    title: String,
    artist: String,
    album: String,
    duration: f64,
    codec: String,
    rate: u32,
    #[serde(default)]
    bits: u32,
    lossless: bool,
}

#[derive(Deserialize)]
struct Album {
    id: String,
    title: String,
    artist: String,
    tracks: u32,
}

#[derive(Deserialize)]
struct State {
    state: String,
    queue: Vec<String>,
    index: usize,
    pos: f64,
    volume: u32,
    #[serde(default)]
    error: Option<String>,
    track: Option<Track>,
}

pub(crate) fn is_owner(data: &Data, user: serenity::UserId) -> bool {
    data.cfg.owner_user_id == Some(user.get())
}

/// Every command here: the bot owner only.
pub(crate) async fn owner_only(ctx: Context<'_>) -> Result<bool, Error> {
    if is_owner(ctx.data(), ctx.author().id) {
        return Ok(true);
    }
    ctx.send(
        CreateReply::default()
            .content("🔒 The home music library and speaker are for the bot owner only")
            .ephemeral(true),
    )
    .await?;
    Ok(false)
}

fn base(data: &Data) -> Result<(String, String)> {
    let token = data
        .cfg
        .music_token
        .clone()
        .context("MUSIC_TOKEN is not set (copy it from ~/projects/music/.env), so Dapan can't reach the music library")?;
    Ok((data.cfg.music_url.trim_end_matches('/').to_string(), token))
}

async fn get<T: for<'de> Deserialize<'de>>(data: &Data, path: &str) -> Result<T> {
    let (url, token) = base(data)?;
    let r = data
        .http
        .get(format!("{url}/music/api/{path}"))
        .bearer_auth(token)
        .send()
        .await
        .context("the music library is not answering (is music.service running?)")?;
    if !r.status().is_success() {
        bail!("the music library returned {}", r.status());
    }
    // an empty list may come back as null
    let v: Value = r.json().await?;
    Ok(serde_json::from_value(if v.is_null() {
        json!([])
    } else {
        v
    })?)
}

async fn control(data: &Data, body: Value) -> Result<State> {
    let (url, token) = base(data)?;
    let r = data
        .http
        .post(format!("{url}/music/api/speaker"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .context("the music library is not answering (is music.service running?)")?;
    let ok = r.status().is_success();
    let v: Value = r.json().await?;
    if !ok {
        bail!("{}", v["error"].as_str().unwrap_or("unknown error"));
    }
    Ok(serde_json::from_value(v)?)
}

fn badge(t: &Track) -> String {
    let codec = match t.codec.as_str() {
        c if c.starts_with("pcm_") => "PCM".to_string(),
        c => c.to_uppercase(),
    };
    if !t.lossless {
        return codec;
    }
    let khz = t.rate as f64 / 1000.0;
    let khz = if t.rate.is_multiple_of(1000) {
        format!("{khz:.0}")
    } else {
        format!("{khz:.1}")
    };
    if t.bits > 0 {
        format!("{codec} {}/{khz}", t.bits)
    } else {
        format!("{codec} {khz}")
    }
}

fn dur(s: f64) -> String {
    fmt_duration(Some(std::time::Duration::from_secs_f64(s.max(0.0))))
}

/// Suggestions: albums ("💿 …", value a:<id>) then songs (value t:<id>). Empty for anyone but the owner.
async fn suggest(ctx: Context<'_>, partial: &str) -> serenity::CreateAutocompleteResponse {
    serenity::CreateAutocompleteResponse::new().set_choices(library_choices(ctx, partial).await)
}

/// /speaker play: the library's matches, then Spotify's (value sp:<id>), so a song that isn't
/// in the library can still be picked. Empty for anyone but the owner.
async fn suggest_any(ctx: Context<'_>, partial: &str) -> serenity::CreateAutocompleteResponse {
    if !is_owner(ctx.data(), ctx.author().id) {
        return serenity::CreateAutocompleteResponse::new();
    }
    let q = partial.trim();
    let spotify = async {
        if q.is_empty() {
            return Vec::new();
        }
        let search = ctx.data().spotify.search(q, 10);
        match tokio::time::timeout(std::time::Duration::from_millis(2000), search).await {
            Ok(Ok(v)) => v,
            _ => Vec::new(),
        }
    };
    let (mut choices, found) = tokio::join!(library_choices(ctx, partial), spotify);
    // leave room for Spotify when the library has plenty
    let room = 25usize.saturating_sub(found.len().min(10));
    choices.truncate(room);
    for t in found {
        let Some(id) = t.id.clone() else { continue };
        let name = if t.artist.is_empty() {
            format!("🟢 {} · Spotify", t.title)
        } else {
            format!("🟢 {} – {} · Spotify", t.title, t.artist)
        };
        choices.push(serenity::AutocompleteChoice::new(
            cut(&name),
            format!("sp:{id}"),
        ));
    }
    choices.truncate(25);
    serenity::CreateAutocompleteResponse::new().set_choices(choices)
}

async fn library_choices(ctx: Context<'_>, partial: &str) -> Vec<serenity::AutocompleteChoice> {
    let mut choices = Vec::new();
    if is_owner(ctx.data(), ctx.author().id) {
        let q = urlencode(partial);
        if let Ok(albums) = get::<Vec<Album>>(ctx.data(), &format!("albums?q={q}")).await {
            for a in albums.into_iter().take(8) {
                let name = format!("💿 {} – {} ({} songs)", a.title, a.artist, a.tracks);
                choices.push(serenity::AutocompleteChoice::new(
                    cut(&name),
                    format!("a:{}", a.id),
                ));
            }
        }
        if let Ok(tracks) = get::<Vec<Track>>(ctx.data(), &format!("search?q={q}&limit=25")).await {
            for t in tracks {
                let name = format!("🎵 {} – {} · {}", t.title, t.artist, badge(&t));
                choices.push(serenity::AutocompleteChoice::new(
                    cut(&name),
                    format!("t:{}", t.id),
                ));
            }
        }
    }
    choices.truncate(25);
    choices
}

fn cut(s: &str) -> String {
    s.chars().take(100).collect()
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// What the user picked: a suggestion (a:/t:) or free text (the first album, else first song, that matches).
async fn pick(data: &Data, input: &str) -> Result<(Vec<Track>, String)> {
    if let Some(id) = input.strip_prefix("a:") {
        let tracks: Vec<Track> = get(data, &format!("album/{}", urlencode(id))).await?;
        let name = tracks
            .first()
            .map(|t| format!("💿 **{}** – {}", t.album, t.artist))
            .unwrap_or_default();
        if tracks.is_empty() {
            bail!("That album is no longer in the library");
        }
        return Ok((tracks, name));
    }
    if let Some(id) = input.strip_prefix("t:") {
        let v: Value = get(data, &format!("track/{}", urlencode(id))).await?;
        let t: Track = serde_json::from_value(v["track"].clone())?;
        let name = format!("**{}** – {}", t.title, t.artist);
        return Ok((vec![t], name));
    }
    let q = urlencode(input);
    // typed an album's name: the whole album
    let albums: Vec<Album> = get(data, &format!("albums?q={q}")).await?;
    let want = fold(input);
    if let Some(a) = albums
        .into_iter()
        .find(|a| fold(&a.title).contains(want.trim()))
    {
        return Box::pin(pick(data, &format!("a:{}", a.id))).await;
    }
    let tracks: Vec<Track> = get(data, &format!("search?q={q}&limit=1")).await?;
    let Some(t) = tracks.into_iter().next() else {
        bail!(
            "\"{input}\" isn't in your music library. Join a voice channel and /play again to stream it from YouTube"
        );
    };
    let name = format!("**{}** – {}", t.title, t.artist);
    Ok((vec![t], name))
}

/// A song from outside the library, for the speaker: yt-dlp fetches `source` (a URL or a search).
fn stream(id: String, title: &str, artist: &str, album: &str, secs: f64, source: String) -> Value {
    json!({ "id": id, "title": title, "artist": artist, "album": album, "duration": secs, "source": source })
}

fn spotify_stream(t: &crate::music::spotify::SpotifyTrack) -> Value {
    let id = match &t.id {
        Some(id) => format!("sp:{id}"),
        None => format!("sq:{}", t.search_query()),
    };
    let secs = t.duration.map(|d| d.as_secs_f64()).unwrap_or(0.0);
    stream(
        id,
        &t.title,
        &t.artist,
        "Spotify",
        secs,
        format!("ytsearch1:{}", t.search_query()),
    )
}

fn spotify_name(t: &crate::music::spotify::SpotifyTrack) -> String {
    if t.artist.is_empty() {
        format!("**{}** · Spotify", t.title)
    } else {
        format!("**{}** – {} · Spotify", t.title, t.artist)
    }
}

/// For the speaker: the library first (like `pick`), else Spotify (sp:<id> suggestions, Spotify
/// links, or the best Spotify match for free text), else YouTube. Returns library tracks,
/// streams for the music server, and a name to show.
async fn pick_any(data: &Data, input: &str) -> Result<(Vec<Track>, Vec<Value>, String)> {
    use crate::music::resolve::{Query, SpotifyKind, classify};
    let input = input.trim();
    if let Some(id) = input.strip_prefix("sp:") {
        let t = data
            .spotify
            .tracks(SpotifyKind::Track, id)
            .await?
            .into_iter()
            .next()
            .context("Spotify doesn't know that song")?;
        return Ok((vec![], vec![spotify_stream(&t)], spotify_name(&t)));
    }
    if input.contains("://") || input.starts_with("spotify:") {
        return match classify(input) {
            Query::Spotify(kind, id) => {
                let list = data.spotify.tracks(kind, &id).await?;
                let first = list.first().context("No songs in that Spotify link")?;
                let name = if list.len() > 1 {
                    format!(
                        "Spotify {} · starting with {}",
                        kind.as_str(),
                        spotify_name(first)
                    )
                } else {
                    spotify_name(first)
                };
                Ok((vec![], list.iter().map(spotify_stream).collect(), name))
            }
            Query::YoutubePlaylist(_) => {
                bail!(
                    "The speaker can't take YouTube playlists yet. Send one song's link or a Spotify playlist"
                )
            }
            Query::Url(url) | Query::Search(url) => Ok((
                vec![],
                vec![stream(
                    format!("url:{url}"),
                    &url,
                    "",
                    "Link",
                    0.0,
                    url.clone(),
                )],
                format!("<{url}>"),
            )),
        };
    }
    match pick(data, input).await {
        Ok((tracks, name)) => return Ok((tracks, vec![], name)),
        Err(e) if input.starts_with("a:") || input.starts_with("t:") => return Err(e),
        Err(_) => {} // not in the library
    }
    match data.spotify.search(input, 1).await {
        Ok(found) if !found.is_empty() => {
            let t = &found[0];
            Ok((vec![], vec![spotify_stream(t)], spotify_name(t)))
        }
        Ok(_) => bail!("Nothing matches \"{input}\" in the library or on Spotify"),
        Err(e) => {
            // Spotify is down or not set up: let YouTube find it
            tracing::info!("Spotify search failed ({e}); using YouTube for the speaker");
            Ok((
                vec![],
                vec![stream(
                    format!("yt:{input}"),
                    input,
                    "",
                    "YouTube",
                    0.0,
                    format!("ytsearch1:{input} audio"),
                )],
                format!("**{input}** · YouTube"),
            ))
        }
    }
}

/// Lower case, accents dropped (Vietnamese titles typed without them still match).
fn fold(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    s.to_lowercase()
        .replace('đ', "d")
        .nfd()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect()
}

fn embed(title: &str, desc: impl Into<String>) -> CreateEmbed {
    CreateEmbed::new()
        .title(title)
        .description(desc)
        .color(PINK)
}

/// Home speaker (Marshall on the server's 3.5 mm jack): play lossless music from the library
#[poise::command(
    slash_command,
    subcommands(
        "sp_play",
        "sp_pause",
        "sp_resume",
        "sp_next",
        "sp_prev",
        "sp_stop",
        "sp_volume",
        "sp_now"
    ),
    subcommand_required,
    default_member_permissions = "ADMINISTRATOR", // hidden from non-admins; owner_only still checks
    check = "owner_only"
)]
async fn speaker(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// Play a song or album on the home speaker (library first, else Spotify)
#[poise::command(slash_command, rename = "play", check = "owner_only")]
async fn sp_play(
    ctx: Context<'_>,
    #[description = "Song or album name (not in the library: found on Spotify)"]
    #[autocomplete = "suggest_any"]
    song: String,
    #[description = "Add to the end of the queue instead of playing now"] queue: Option<bool>,
) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    play_on_speaker(ctx, &song, queue.unwrap_or(false)).await
}

/// /play from the owner while nobody is in voice: the home speaker instead.
pub fn wants_speaker(data: &Data, user: serenity::UserId) -> bool {
    is_owner(data, user) && data.cfg.music_token.is_some()
}

/// Finds `input` (library, else Spotify) and plays it (or adds it, `add`) on the home speaker. The reply
/// follows whatever defer the caller made.
pub async fn play_on_speaker(ctx: Context<'_>, input: &str, add: bool) -> Result<(), Error> {
    let (tracks, streams, name) = pick_any(ctx.data(), input).await?;
    let ids: Vec<&str> = tracks.iter().map(|t| t.id.as_str()).collect();
    let count = ids.len() + streams.len();
    let st = control(
        ctx.data(),
        json!({ "action": if add { "add" } else { "play" }, "ids": ids, "streams": streams }),
    )
    .await?;
    let title = if add {
        "➕ Added to the speaker queue"
    } else {
        "🔊 Playing on the speaker"
    };
    let extra = if count > 1 {
        format!(" · {count} songs")
    } else {
        String::new()
    };
    let fmt = match tracks.first() {
        Some(t) => badge(t),
        None => "Spotify → YouTube audio".to_string(),
    };
    ctx.send(
        CreateReply::default()
            .embed(embed(
                title,
                format!("{name}{extra}\n`{fmt}` · volume {}%", st.volume),
            ))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

async fn simple(ctx: Context<'_>, action: &str, done: &str) -> Result<(), Error> {
    let st = control(ctx.data(), json!({ "action": action })).await?;
    let now = st
        .track
        .map(|t| format!(" · {} – {}", t.title, t.artist))
        .unwrap_or_default();
    ctx.send(
        CreateReply::default()
            .content(format!("{done}{now}"))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Pause the speaker
#[poise::command(slash_command, rename = "pause", check = "owner_only")]
async fn sp_pause(ctx: Context<'_>) -> Result<(), Error> {
    simple(ctx, "pause", "⏸️ Paused").await
}

/// Resume the speaker
#[poise::command(slash_command, rename = "resume", check = "owner_only")]
async fn sp_resume(ctx: Context<'_>) -> Result<(), Error> {
    simple(ctx, "resume", "▶️ Resumed").await
}

/// Next song on the speaker
#[poise::command(slash_command, rename = "next", check = "owner_only")]
async fn sp_next(ctx: Context<'_>) -> Result<(), Error> {
    simple(ctx, "next", "⏭️ Next").await
}

/// Previous song on the speaker
#[poise::command(slash_command, rename = "prev", check = "owner_only")]
async fn sp_prev(ctx: Context<'_>) -> Result<(), Error> {
    simple(ctx, "prev", "⏮️ Previous").await
}

/// Stop the speaker
#[poise::command(slash_command, rename = "stop", check = "owner_only")]
async fn sp_stop(ctx: Context<'_>) -> Result<(), Error> {
    simple(ctx, "stop", "⏹️ Stopped").await
}

/// Set the speaker volume (0–100)
#[poise::command(slash_command, rename = "volume", check = "owner_only")]
async fn sp_volume(
    ctx: Context<'_>,
    #[description = "0 – 100"]
    #[min = 0]
    #[max = 100]
    level: u32,
) -> Result<(), Error> {
    let st = control(ctx.data(), json!({ "action": "volume", "volume": level })).await?;
    ctx.send(
        CreateReply::default()
            .content(format!("🔉 Speaker volume: {}%", st.volume))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// What the speaker is playing
#[poise::command(slash_command, rename = "now", check = "owner_only")]
async fn sp_now(ctx: Context<'_>) -> Result<(), Error> {
    let st: State = get(ctx.data(), "speaker").await?;
    let e = match &st.track {
        Some(t) => {
            let icon = match st.state.as_str() {
                "playing" => "▶️",
                "paused" => "⏸️",
                _ => "⏹️",
            };
            let mut d = format!(
                "{icon} **{}** – {}\n💿 {} · `{}`\n{} / {} · song {}/{} · volume {}%",
                t.title,
                t.artist,
                t.album,
                badge(t),
                dur(st.pos),
                dur(t.duration),
                st.index + 1,
                st.queue.len(),
                st.volume
            );
            if let Some(err) = &st.error {
                d.push_str(&format!("\n⚠️ {err}"));
            }
            embed("🔊 Home speaker", d)
        }
        None => embed("🔊 Home speaker", "Nothing playing"),
    };
    ctx.send(CreateReply::default().embed(e).ephemeral(true))
        .await?;
    Ok(())
}

/// Play a song or album from the home library in voice chat (owner only)
#[poise::command(
    slash_command,
    guild_only,
    default_member_permissions = "ADMINISTRATOR", // hidden from non-admins; owner_only still checks
    check = "owner_only"
)]
async fn flac(
    ctx: Context<'_>,
    #[description = "Song or album name"]
    #[autocomplete = "suggest"]
    song: String,
) -> Result<(), Error> {
    ctx.defer().await?;
    let data = ctx.data();
    let guild = ctx
        .guild_id()
        .context("This command only works in a server")?;
    let (tracks, name) = pick(data, &song).await?;
    let channel = user_voice_channel(ctx.serenity_context(), guild, ctx.author().id);
    let call = ensure_call(data, guild, channel).await?;
    let p = player(ctx);
    p.with(guild, |g| {
        g.stopped = false;
        g.channel = Some(ctx.channel_id());
    });
    // the files' paths on this machine (the bot runs next to the music server)
    let mut files = Vec::new();
    for t in &tracks {
        let v: Value = get(data, &format!("track/{}", urlencode(&t.id))).await?;
        let path = v["file"]
            .as_str()
            .context("the library did not say where the file is")?
            .to_string();
        files.push((t.clone(), path));
    }
    let mut handler = call.lock().await;
    let was_empty = handler.queue().is_empty();
    for (t, path) in files {
        let info = TrackInfo {
            id: next_id(),
            title: format!("{} – {}", t.title, t.artist),
            url: None,
            duration: Some(std::time::Duration::from_secs_f64(t.duration.max(0.0))),
            requested_by: ctx.author().id,
            auto: false,
            file: Some(path.clone()),
        };
        p.enqueue(
            guild,
            &mut handler,
            info,
            songbird::input::File::new(path).into(),
        )
        .await;
    }
    drop(handler);
    let fmt = tracks.first().map(badge).unwrap_or_default();
    let extra = if tracks.len() > 1 {
        format!(" · {} songs", tracks.len())
    } else {
        String::new()
    };
    let title = if was_empty {
        "🎶 Playing (library)"
    } else {
        "➕ Added (library)"
    };
    ctx.send(CreateReply::default().embed(embed(
        title,
        format!(
            "{name}{extra}\n`{fmt}` · Discord compresses voice audio; for true lossless use /speaker"
        ),
    )))
    .await?;
    Ok(())
}
