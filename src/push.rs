//! Local push endpoint: other programs on this machine ask Dapan to post an alert.
//!
//! `POST /push` on `PUSH_LISTEN` (default `127.0.0.1:7690`, loopback only; `off` disables it)
//! with a JSON body:
//!
//! ```json
//! {"title": "🚨 Person in the yard", "message": "Outdoor camera · 02:13",
//!  "channel_id": "123…", "image_url": "http://127.0.0.1:5000/api/…/snapshot.jpg",
//!  "url": "https://cctv.example/review"}
//! ```
//!
//! Only `title` is required. Without `channel_id` the alert goes where Dapan's other
//! notifications go (`NOTIFY_CHANNEL_ID` and/or a DM to `OWNER_USER_ID`). `image_url` must be
//! on this machine (127.0.0.1/localhost): Dapan downloads it and attaches it. With `speak`
//! (text), Dapan also reads it aloud on the server's speaker (chime + voice, see speaker.rs),
//! whether or not the Discord post works. `"discord": false` only speaks (alarm repeats).
//! `mention_owner` pings OWNER_USER_ID in the message, so a channel alert still buzzes the
//! phone. `voice` ("female" / "male" / a voice name of the local TTS server) and `pitch`
//! (semitones, -6..6) pick how `speak` sounds.
//! `ack_url` (on this machine, like image_url) adds a "✅ I'm on it" button: a click
//! POSTs `{"by": "<name>"}` there (the cameras page stops repeating a fire alarm) and the
//! button is replaced by who acknowledged. The cameras page
//! (~/apps/cctv, sync/alerts.py) uses this for its alert rules.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use poise::serenity_prelude::{
    ButtonStyle, ChannelId, ComponentInteraction, Context as SerenityContext, CreateActionRow,
    CreateAttachment, CreateButton, CreateEmbed, CreateEmbedFooter, CreateInteractionResponse,
    CreateInteractionResponseMessage, CreateMessage, Http, Timestamp, UserId,
};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::config::Config;
use crate::tts::local::Gender;

/// Red, so camera alerts stand out from the bot's pink embeds.
const ALERT_RED: u32 = 0xFF4D5E;
const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 64 * 1024;
const MAX_IMAGE: usize = 8 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct Push {
    title: String,
    #[serde(default)]
    message: String,
    #[serde(default, deserialize_with = "id_from_str_or_num")]
    channel_id: Option<u64>,
    #[serde(default)]
    image_url: Option<String>,
    #[serde(default)]
    url: Option<String>,
    /// Read this aloud on the server's speaker too (empty = don't).
    #[serde(default)]
    speak: Option<String>,
    /// "female", "male" or a voice's name for `speak` (empty = any).
    #[serde(default)]
    voice: Option<String>,
    /// Semitones higher (negative = lower) for `speak`.
    #[serde(default)]
    pitch: f32,
    /// false = don't post on Discord (only speak).
    #[serde(default = "yes")]
    discord: bool,
    #[serde(default)]
    mention_owner: bool,
    /// Local URL a "✅ I'm on it" button POSTs to.
    #[serde(default)]
    ack_url: Option<String>,
}

fn yes() -> bool {
    true
}

/// custom_id prefix of the acknowledge button; the rest is the ack URL.
const ACK: &str = "push_ack:";

/// Discord ids don't fit in a JS number, so accept them as strings too.
fn id_from_str_or_num<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Id {
        Num(u64),
        Str(String),
    }
    match Option::<Id>::deserialize(d)? {
        None => Ok(None),
        Some(Id::Num(n)) => Ok(Some(n)),
        Some(Id::Str(s)) if s.trim().is_empty() => Ok(None),
        Some(Id::Str(s)) => s.trim().parse().map(Some).map_err(serde::de::Error::custom),
    }
}

pub async fn run(http: Arc<Http>, cfg: Arc<Config>, client: reqwest::Client) {
    let Some(addr) = cfg.push_listen else {
        return;
    };
    if !addr.ip().is_loopback() {
        tracing::error!("PUSH_LISTEN must be a loopback address (127.0.0.1:…), got {addr}");
        return;
    }
    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("push endpoint: cannot listen on {addr}: {e}");
            return;
        }
    };
    tracing::info!("push endpoint on http://{addr}/push");
    loop {
        let Ok((stream, peer)) = listener.accept().await else {
            continue;
        };
        let (http, cfg, client) = (http.clone(), cfg.clone(), client.clone());
        tokio::spawn(async move {
            let res = tokio::time::timeout(
                Duration::from_secs(30),
                handle(stream, peer, &http, cfg, &client),
            )
            .await;
            if res.is_err() {
                tracing::warn!("push from {peer}: timed out");
            }
        });
    }
}

async fn handle(
    mut stream: TcpStream,
    peer: SocketAddr,
    http: &Http,
    cfg: Arc<Config>,
    client: &reqwest::Client,
) {
    let (code, body) = match read_request(&mut stream).await {
        Ok(mut push) => {
            if let Some(text) = push.speak.take().filter(|t| !t.trim().is_empty()) {
                let v = push.voice.clone().unwrap_or_default();
                let (gender, named) = match v.trim().to_ascii_lowercase().as_str() {
                    "female" => (Some(Gender::Female), None),
                    "male" => (Some(Gender::Male), None),
                    "" | "any" => (None, None),
                    _ => (None, Some(v.trim().to_string())),
                };
                speak(cfg.clone(), client.clone(), text, gender, named, push.pitch);
            }
            let res = if push.discord {
                deliver(http, &cfg, client, push).await
            } else {
                Ok(())
            };
            match res {
                Ok(()) => (200, r#"{"ok":true}"#.to_string()),
                Err(e) => {
                    tracing::warn!("push from {peer}: {e:#}");
                    (
                        502,
                        serde_json::json!({ "error": format!("{e:#}") }).to_string(),
                    )
                }
            }
        }
        Err((code, e)) => (code, serde_json::json!({ "error": e }).to_string()),
    };
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        _ => "Bad Gateway",
    };
    let resp = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Reads one HTTP/1.1 request and parses its JSON body. Errors are (status, message).
async fn read_request(stream: &mut TcpStream) -> Result<Push, (u16, String)> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| (400, e.to_string()))?;
        if n == 0 {
            return Err((400, "connection closed".into()));
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > MAX_HEADER {
            return Err((413, "headers too large".into()));
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.lines();
    let mut start = lines.next().unwrap_or_default().split_whitespace();
    let (method, path) = (start.next().unwrap_or(""), start.next().unwrap_or(""));
    if path.split('?').next() != Some("/push") {
        return Err((404, "not found: use POST /push".into()));
    }
    if method != "POST" {
        return Err((405, "use POST".into()));
    }
    let len: usize = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse().ok())
        .ok_or((400, "Content-Length is required".to_string()))?;
    if len > MAX_BODY {
        return Err((413, "body too large".into()));
    }
    let mut body = buf[head_end..].to_vec();
    while body.len() < len {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| (400, e.to_string()))?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    let push: Push = serde_json::from_slice(&body).map_err(|e| (400, format!("bad JSON: {e}")))?;
    if push.title.trim().is_empty() {
        return Err((400, "title is required".into()));
    }
    Ok(push)
}

/// Reads an alert aloud on the server's speaker in the background, so the HTTP answer (and the
/// Discord post) doesn't wait for the voice. Announcements queue up, never talk over each other.
fn speak(
    cfg: Arc<Config>,
    client: reqwest::Client,
    text: String,
    gender: Option<Gender>,
    named: Option<String>,
    pitch: f32,
) {
    let text: String = text.chars().take(300).collect();
    tokio::spawn(async move {
        match crate::speaker::announce_pitched(
            &cfg,
            &client,
            &text,
            gender,
            named.as_deref(),
            pitch,
            true,
        )
        .await
        {
            Ok(_) => tracing::info!("push: spoke on the speaker: {text}"),
            Err(e) => tracing::warn!("push: speaker failed: {e:#}"),
        }
    });
}

/// Only http://127.0.0.1 / localhost: the endpoint is open to every local program.
fn local_url(url: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(url).context("not a URL")?;
    let local = matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    if parsed.scheme() != "http" || !local {
        bail!("must be http://127.0.0.1/… or http://localhost/…");
    }
    Ok(parsed)
}

/// A click on an alert's "✅ I'm on it" button: tell the program that sent the alert, then
/// replace the button with who acknowledged it. Returns false for other components.
pub async fn on_component(
    ctx: &SerenityContext,
    client: &reqwest::Client,
    i: &ComponentInteraction,
) -> bool {
    let Some(url) = i.data.custom_id.strip_prefix(ACK) else {
        return false;
    };
    let by = i
        .user
        .global_name
        .clone()
        .unwrap_or_else(|| i.user.name.clone());
    let sent = async {
        let resp = client
            .post(local_url(url)?)
            .header("X-Requested-With", "cctv")
            .json(&serde_json::json!({ "by": by }))
            .timeout(Duration::from_secs(10))
            .send()
            .await?;
        if !resp.status().is_success() {
            bail!(
                "{}: {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            );
        }
        Ok(())
    }
    .await;
    let reply = match &sent {
        Ok(()) => {
            tracing::info!("push: {by} acknowledged {url}");
            CreateInteractionResponse::UpdateMessage(
                CreateInteractionResponseMessage::new()
                    .content(format!("✅ Acknowledged by **{by}**"))
                    .components(vec![]),
            )
        }
        Err(e) => {
            tracing::warn!("push: acknowledge {url} failed: {e:#}");
            CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(format!("⚠️ Couldn't acknowledge: {e:#}"))
                    .ephemeral(true),
            )
        }
    };
    if let Err(e) = i.create_response(&ctx.http, reply).await {
        tracing::warn!("push: acknowledge reply failed: {e}");
    }
    true
}

/// Downloads a picture from this machine (never from elsewhere: the endpoint is open to every
/// local program, so it must not become a way to make Dapan fetch arbitrary URLs).
async fn fetch_local_image(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let parsed = local_url(url).context("image_url")?;
    let resp = client
        .get(parsed)
        .timeout(Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?;
    let bytes = resp.bytes().await?;
    if bytes.len() > MAX_IMAGE {
        bail!("image is larger than {MAX_IMAGE} bytes");
    }
    Ok(bytes.to_vec())
}

async fn deliver(http: &Http, cfg: &Config, client: &reqwest::Client, p: Push) -> Result<()> {
    let image = match p.image_url.as_deref() {
        Some(u) if !u.is_empty() => match fetch_local_image(client, u).await {
            Ok(b) => Some(b),
            Err(e) => {
                // Still send the alert: the text matters more than the picture.
                tracing::warn!("push: no picture ({e:#})");
                None
            }
        },
        _ => None,
    };
    let mut embed = CreateEmbed::new()
        .title(p.title.chars().take(256).collect::<String>())
        .description(p.message.chars().take(4000).collect::<String>())
        .color(ALERT_RED)
        .timestamp(Timestamp::now())
        .footer(CreateEmbedFooter::new("📹 Home Cameras"));
    if let Some(u) = p
        .url
        .as_deref()
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
    {
        embed = embed.url(u);
    }
    if image.is_some() {
        embed = embed.image("attachment://snapshot.jpg");
    }
    let ack = match p.ack_url.as_deref().filter(|u| !u.is_empty()) {
        Some(u) => {
            local_url(u).context("ack_url")?;
            let id = format!("{ACK}{u}");
            if id.len() > 100 {
                bail!(
                    "ack_url is too long for a Discord button (max {})",
                    100 - ACK.len()
                );
            }
            Some(CreateActionRow::Buttons(vec![
                CreateButton::new(id)
                    .label("I'm on it")
                    .emoji('✅')
                    .style(ButtonStyle::Success),
            ]))
        }
        None => None,
    };
    let mention = match (p.mention_owner, cfg.owner_user_id) {
        (true, Some(uid)) => Some(format!("<@{uid}>")),
        _ => None,
    };
    let message = || {
        let mut m = CreateMessage::new().embed(embed.clone());
        if let Some(c) = &mention {
            m = m.content(c.clone());
        }
        if let Some(row) = &ack {
            m = m.components(vec![row.clone()]);
        }
        if let Some(b) = &image {
            m = m.add_file(CreateAttachment::bytes(b.clone(), "snapshot.jpg"));
        }
        m
    };

    let mut targets = 0;
    if let Some(ch) = p.channel_id {
        ChannelId::new(ch)
            .send_message(http, message())
            .await
            .with_context(|| format!("cannot post in channel {ch} (is Dapan in it?)"))?;
        return Ok(());
    }
    if let Some(ch) = cfg.notify_channel_id {
        ChannelId::new(ch).send_message(http, message()).await?;
        targets += 1;
    }
    if let Some(uid) = cfg.owner_user_id {
        let dm = UserId::new(uid).create_dm_channel(http).await?;
        dm.send_message(http, message()).await?;
        targets += 1;
    }
    if targets == 0 {
        bail!("no channel_id given and neither NOTIFY_CHANNEL_ID nor OWNER_USER_ID is set");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_fields_default() {
        let p: Push = serde_json::from_str(r#"{"title":"t"}"#).unwrap();
        assert!(p.discord && !p.mention_owner && p.ack_url.is_none());
        let p: Push = serde_json::from_str(
            r#"{"title":"t","discord":false,"ack_url":"http://127.0.0.1:1/a"}"#,
        )
        .unwrap();
        assert!(!p.discord);
        assert!(local_url(p.ack_url.as_deref().unwrap()).is_ok());
        assert!(local_url("https://evil.example/a").is_err());
    }

    #[test]
    fn channel_id_as_string_or_number() {
        let p: Push = serde_json::from_str(r#"{"title":"t","channel_id":"123"}"#).unwrap();
        assert_eq!(p.channel_id, Some(123));
        let p: Push = serde_json::from_str(r#"{"title":"t","channel_id":456}"#).unwrap();
        assert_eq!(p.channel_id, Some(456));
        let p: Push = serde_json::from_str(r#"{"title":"t","channel_id":""}"#).unwrap();
        assert_eq!(p.channel_id, None);
        let p: Push = serde_json::from_str(r#"{"title":"t"}"#).unwrap();
        assert_eq!(p.channel_id, None);
    }

    #[tokio::test]
    async fn only_local_images() {
        let c = reqwest::Client::new();
        for bad in [
            "https://example.com/a.jpg",
            "http://10.0.0.1/a.jpg",
            "file:///etc/passwd",
        ] {
            assert!(
                fetch_local_image(&c, bad).await.is_err(),
                "{bad} should be refused"
            );
        }
    }
}
