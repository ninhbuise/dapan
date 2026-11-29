//! Picking the local voice for /say and auto-read messages: per message, or a saved
//! default per user (/voice).

use anyhow::{Result, bail};
use poise::CreateReply;
use poise::serenity_prelude::{self as serenity, CreateEmbed};

use super::local;
use crate::notify::PINK;
use crate::{Context, Data};

/// Stored or typed value meaning "a different random voice each time".
pub const RANDOM: &str = "random";

/// Lower-case without Vietnamese accents, so "ngoc huyen" matches "Ngọc Huyền".
pub fn fold(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'à' | 'á' | 'ả' | 'ã' | 'ạ' | 'ă' | 'ằ' | 'ắ' | 'ẳ' | 'ẵ' | 'ặ' | 'â' | 'ầ' | 'ấ'
            | 'ẩ' | 'ẫ' | 'ậ' => 'a',
            'è' | 'é' | 'ẻ' | 'ẽ' | 'ẹ' | 'ê' | 'ề' | 'ế' | 'ể' | 'ễ' | 'ệ' => {
                'e'
            }
            'ì' | 'í' | 'ỉ' | 'ĩ' | 'ị' => 'i',
            'ò' | 'ó' | 'ỏ' | 'õ' | 'ọ' | 'ô' | 'ồ' | 'ố' | 'ổ' | 'ỗ' | 'ộ' | 'ơ' | 'ờ' | 'ớ'
            | 'ở' | 'ỡ' | 'ợ' => 'o',
            'ù' | 'ú' | 'ủ' | 'ũ' | 'ụ' | 'ư' | 'ừ' | 'ứ' | 'ử' | 'ữ' | 'ự' => {
                'u'
            }
            'ỳ' | 'ý' | 'ỷ' | 'ỹ' | 'ỵ' => 'y',
            'đ' => 'd',
            c => c,
        })
        .collect()
}

fn is_random(s: &str) -> bool {
    matches!(fold(s).as_str(), "random" | "ngau nhien" | "🎲 ngau nhien")
}

fn is_default(s: &str) -> bool {
    matches!(fold(s).as_str(), "default" | "mac dinh" | "reset")
}

/// Every voice of the local server, or empty when it isn't configured or is down.
async fn all(data: &Data) -> Vec<String> {
    match &data.cfg.tts_local_url {
        Some(url) => local::voices(&data.http, url).await.unwrap_or_default(),
        None => Vec::new(),
    }
}

/// The server's spelling of `name` (accents and case may differ in what was typed).
fn canonical<'a>(voices: &'a [String], name: &str) -> Option<&'a String> {
    let f = fold(name);
    voices.iter().find(|v| fold(v) == f)
}

/// Turns a choice (typed, saved, or `None`) into the voice to use for one message.
/// "random" picks one now; `None` means the bot's default voice.
pub async fn resolve(data: &Data, user: u64, typed: Option<&str>) -> Result<Option<String>> {
    let choice = match typed {
        Some(t) if is_default(t) => return Ok(None),
        Some(t) => Some(t.to_string()),
        None => saved(data, user).await?,
    };
    let Some(choice) = choice else {
        return Ok(None);
    };
    let voices = all(data).await;
    if voices.is_empty() {
        // Local server down or not set up: Edge speaks with its own voice anyway.
        return Ok(None);
    }
    if is_random(&choice) {
        return Ok(Some(voices[super::random_below(voices.len())].clone()));
    }
    match canonical(&voices, &choice) {
        Some(v) => Ok(Some(v.clone())),
        None if typed.is_some() => bail!(
            "Dapan không có giọng \"{choice}\" 🥺 Gõ vài chữ trong ô giọng để chọn trong danh sách nha"
        ),
        // A saved voice that was removed from the server: fall back quietly.
        None => Ok(None),
    }
}

async fn saved(data: &Data, user: u64) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT voice FROM user_voices WHERE user_id = ?")
            .bind(user as i64)
            .fetch_optional(&data.db)
            .await?,
    )
}

/// Suggestions for a voice option: random first, then the server's voices matching what
/// was typed (accents optional). Discord shows at most 25.
pub async fn autocomplete(ctx: Context<'_>, partial: &str) -> serenity::CreateAutocompleteResponse {
    let p = fold(partial);
    let mut choices = vec![serenity::AutocompleteChoice::new("🎲 Ngẫu nhiên", RANDOM)];
    choices.extend(
        all(ctx.data())
            .await
            .into_iter()
            .filter(|v| fold(v).contains(&p))
            .map(|v| serenity::AutocompleteChoice::new(v.clone(), v)),
    );
    if !p.is_empty() && !"ngau nhien random".contains(&p) {
        let _ = choices.remove(0);
    }
    choices.truncate(25);
    serenity::CreateAutocompleteResponse::new().set_choices(choices)
}

/// Chọn giọng đọc mặc định của bạn cho /say và tin nhắn tự đọc
#[poise::command(slash_command, rename = "voice")]
pub async fn voice(
    ctx: Context<'_>,
    #[description = "Giọng muốn dùng (🎲 ngẫu nhiên, hoặc \"default\" để về giọng mặc định). Bỏ trống để xem"]
    #[autocomplete = "autocomplete"]
    giong: Option<String>,
) -> Result<(), anyhow::Error> {
    let data = ctx.data();
    let user = ctx.author().id.get();
    let voices = all(data).await;

    let Some(giong) = giong else {
        let current = match saved(data, user).await? {
            Some(v) if is_random(&v) => "🎲 Ngẫu nhiên".to_string(),
            Some(v) => v,
            None => format!(
                "Mặc định ({})",
                data.cfg.tts_local_voice.as_deref().unwrap_or("Trúc Ly")
            ),
        };
        let list = if voices.is_empty() {
            "Máy chủ giọng nói local đang tắt, Dapan đang dùng giọng Microsoft".to_string()
        } else {
            voices.join(" · ")
        };
        let e = CreateEmbed::new()
            .title("🎙️ Giọng đọc của bạn")
            .field("Đang dùng", current, false)
            .field(format!("Có {} giọng", voices.len()), list, false)
            .footer(serenity::CreateEmbedFooter::new(
                "Đổi: /voice giong:<tên> · Một lần: /say giong:<tên>",
            ))
            .color(PINK);
        ctx.send(CreateReply::default().embed(e).ephemeral(true))
            .await?;
        return Ok(());
    };

    let reply = if is_default(&giong) {
        sqlx::query("DELETE FROM user_voices WHERE user_id = ?")
            .bind(user as i64)
            .execute(&data.db)
            .await?;
        "Đã về giọng mặc định 🎀".to_string()
    } else {
        let value = if is_random(&giong) {
            RANDOM.to_string()
        } else {
            match canonical(&voices, &giong) {
                Some(v) => v.clone(),
                None if voices.is_empty() => {
                    bail!("Máy chủ giọng nói local đang tắt, chưa đổi giọng được 🥺")
                }
                None => bail!(
                    "Dapan không có giọng \"{giong}\" 🥺 Gõ vài chữ trong ô giọng để chọn trong danh sách nha"
                ),
            }
        };
        sqlx::query(
            "INSERT INTO user_voices (user_id, voice) VALUES (?, ?)
             ON CONFLICT(user_id) DO UPDATE SET voice = excluded.voice",
        )
        .bind(user as i64)
        .bind(&value)
        .execute(&data.db)
        .await?;
        if value == RANDOM {
            "Từ giờ mỗi lần Dapan đọc cho bạn sẽ là một giọng ngẫu nhiên 🎲".to_string()
        } else {
            format!("Từ giờ Dapan đọc cho bạn bằng giọng **{value}** 🎙️")
        }
    };
    ctx.send(CreateReply::default().content(reply).ephemeral(true))
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_accents() {
        assert_eq!(fold("Ngọc Huyền"), "ngoc huyen");
        assert_eq!(fold("Thiền Tâm Đức"), "thien tam duc");
        assert!(is_random("Ngẫu nhiên") && is_random("random"));
        assert!(is_default("Mặc định"));
    }

    #[test]
    fn finds_voice_without_accents() {
        let v = vec!["Mai Anh".to_string(), "Ngọc Huyền".to_string()];
        assert_eq!(canonical(&v, "ngoc huyen"), Some(&v[1]));
        assert_eq!(canonical(&v, "MAI ANH"), Some(&v[0]));
        assert_eq!(canonical(&v, "Bob"), None);
    }
}
