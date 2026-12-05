use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use poise::CreateReply;
use poise::serenity_prelude::{
    self as serenity, Builder, ChannelId, ChannelType, CreateAllowedMentions, CreateMessage,
    CreateThread, EditThread, Message, UserId,
};
use tokio::sync::Mutex;
use unicode_normalization::UnicodeNormalization;

use crate::{Context, Data, Error};

#[derive(Default)]
pub struct GameState {
    games: Mutex<HashMap<ChannelId, Arc<Mutex<Game>>>>,
}

struct Game {
    parent_channel: ChannelId,
    player: UserId,
    previous_word: Option<String>,
    /// Words played so far, so the bot doesn't repeat one.
    used: HashSet<String>,
    finished: bool,
}

impl GameState {
    async fn get(&self, thread: ChannelId) -> Option<Arc<Mutex<Game>>> {
        self.games.lock().await.get(&thread).cloned()
    }

    async fn insert(&self, thread: ChannelId, game: Game) {
        self.games
            .lock()
            .await
            .insert(thread, Arc::new(Mutex::new(game)));
    }

    async fn remove(&self, thread: ChannelId) {
        self.games.lock().await.remove(&thread);
    }
}

pub fn commands() -> Vec<poise::Command<Data, Error>> {
    vec![word_chain()]
}

/// Starts a Vietnamese/English word-chain game in its own public thread.
#[poise::command(slash_command, guild_only, rename = "word-chain")]
async fn word_chain(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;

    let http = ctx.http();
    let parent = ctx.channel_id();
    let player = ctx.author().id;
    let starter = parent
        .send_message(
            http,
            CreateMessage::new().content("🔤 Bắt đầu nối từ Việt/Anh! Vào thread để chơi nha."),
        )
        .await?;

    let thread = CreateThread::new(format!("word-chain-{}", player.get()))
        .kind(ChannelType::PublicThread)
        .execute(ctx.serenity_context(), (parent, Some(starter.id)))
        .await?;

    if let Err(error) = thread.id.add_thread_member(http, player).await {
        if let Err(archive_error) = EditThread::new()
            .archived(true)
            .execute(ctx.serenity_context(), thread.id)
            .await
        {
            tracing::warn!(
                "word-chain: không archive được thread sau lỗi add member: {archive_error}"
            );
        }
        return Err(error.into());
    }

    let data = ctx.data();
    data.word_chain
        .insert(
            thread.id,
            Game {
                parent_channel: parent,
                player,
                previous_word: None,
                used: HashSet::new(),
                finished: false,
            },
        )
        .await;

    if let Err(error) = thread
        .id
        .send_message(
            http,
            CreateMessage::new()
                .content(format!(
                    "<@{}> gửi một từ tiếng Việt hoặc tiếng Anh để mở đầu ván nhé!",
                    player.get()
                ))
                .allowed_mentions(CreateAllowedMentions::new().users([player])),
        )
        .await
    {
        data.word_chain.remove(thread.id).await;
        if let Err(archive_error) = EditThread::new()
            .archived(true)
            .execute(ctx.serenity_context(), thread.id)
            .await
        {
            tracing::warn!(
                "word-chain: không archive được thread sau lỗi gửi lời mời: {archive_error}"
            );
        }
        return Err(error.into());
    }

    ctx.send(
        CreateReply::default()
            .content(format!("Đã mở ván trong <#{}>.", thread.id.get()))
            .ephemeral(true),
    )
    .await?;

    Ok(())
}

pub async fn on_message(
    ctx: &serenity::Context,
    data: &Data,
    message: &Message,
) -> Result<(), Error> {
    if message.author.bot {
        return Ok(());
    }
    let Some(game) = data.word_chain.get(message.channel_id).await else {
        return Ok(());
    };

    let mut game = game.lock().await;
    if game.finished {
        return Ok(());
    }
    if message.author.id != game.player {
        return Ok(());
    }

    let word = clean_word(&message.content);
    let letters = letters(&word);
    if letters.len() <= 1
        || game
            .previous_word
            .as_deref()
            .and_then(last_letter)
            .is_some_and(|expected| letters.first().copied() != Some(expected))
    {
        finish_game(ctx, data, message.channel_id, &mut game, "Gà").await?;
        return Ok(());
    }

    let Some(dictionary) = crate::dictionary::get() else {
        message
            .channel_id
            .say(ctx, "Từ điển đang tải, bạn gửi lại từ này sau chút nhé.")
            .await?;
        return Ok(());
    };
    if !dictionary.contains(&word) {
        finish_game(ctx, data, message.channel_id, &mut game, "Gà").await?;
        return Ok(());
    }
    game.used.insert(word.clone());

    let Some(required) = last_letter(&word) else {
        finish_game(ctx, data, message.channel_id, &mut game, "Gà").await?;
        return Ok(());
    };

    match dictionary.random_starting_with(required, |w| game.used.contains(w)) {
        Some(bot_word) => {
            message
                .channel_id
                .say(ctx, format!("**{bot_word}** — tới lượt bạn!"))
                .await?;
            game.used.insert(bot_word.to_owned());
            game.previous_word = Some(bot_word.to_owned());
        }
        None => {
            finish_game(
                ctx,
                data,
                message.channel_id,
                &mut game,
                "Cũng không gà lắm",
            )
            .await?;
        }
    }

    Ok(())
}

async fn finish_game(
    ctx: &serenity::Context,
    data: &Data,
    thread: ChannelId,
    game: &mut Game,
    result: &str,
) -> Result<()> {
    game.finished = true;
    let detail = match result {
        "Gà" => format!("<@{}> bị **Gà**. Ván kết thúc.", game.player.get()),
        _ => format!("Dapan: **{result}**. Ván kết thúc."),
    };
    let thread_reply = thread.say(ctx, result).await;
    let channel_reply = game
        .parent_channel
        .send_message(
            ctx,
            CreateMessage::new().content(format!("{detail} <#{}>", thread.get())),
        )
        .await;
    let archive = EditThread::new().archived(true).execute(ctx, thread).await;
    data.word_chain.remove(thread).await;

    thread_reply?;
    channel_reply?;
    archive?;
    Ok(())
}

fn normalize(text: &str) -> String {
    text.nfc()
        .collect::<String>()
        .to_lowercase()
        .nfc()
        .collect()
}

/// The word as the dictionary stores it: lowercase, no outer punctuation, single spaces.
fn clean_word(text: &str) -> String {
    normalize(text.trim())
        .trim_matches(|c: char| !c.is_alphanumeric())
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn letters(word: &str) -> Vec<char> {
    word.chars().filter(|c| c.is_alphabetic()).collect()
}

fn last_letter(word: &str) -> Option<char> {
    letters(word).last().copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first_letter(word: &str) -> Option<char> {
        letters(word).first().copied()
    }

    #[test]
    fn chain_letters_keep_vietnamese_diacritics_but_ignore_case() {
        assert_eq!(last_letter(&normalize("BÁNH")), Some('h'));
        assert_eq!(first_letter(&normalize("Áo")), Some('á'));
        assert_ne!(first_letter(&normalize("Áo")), first_letter("ao"));
    }

    #[test]
    fn counts_vietnamese_precomposed_and_decomposed_letters_as_one() {
        assert_eq!(letters(&normalize("a\u{0301}")).len(), 1);
        assert_eq!(letters(&normalize("á")).len(), 1);
        assert_eq!(letters(&normalize("áo")).len(), 2);
    }

    #[test]
    fn strips_outer_punctuation_without_removing_accents() {
        assert_eq!(clean_word("\"Áo!\""), "áo");
        assert_eq!(clean_word("a\u{0301}"), "á");
        assert_eq!(clean_word("  Bánh   Mì. "), "bánh mì");
    }
}
