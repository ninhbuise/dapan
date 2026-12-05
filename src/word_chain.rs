use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use poise::CreateReply;
use poise::serenity_prelude::{
    self as serenity, Builder, ChannelId, ChannelType, CreateAllowedMentions, CreateMessage,
    CreateThread, EditThread, Message, UserId,
};
use tokio::sync::Mutex;
use unicode_normalization::UnicodeNormalization;

use crate::dictionary::Language;
use crate::{Context, Data, Error};

/// Seconds per turn when /word-chain is started without `thoi_gian`.
const DEFAULT_TURN_SECONDS: u32 = 30;

#[derive(Default, Clone)]
pub struct GameState {
    games: Arc<Mutex<HashMap<ChannelId, Arc<Mutex<Game>>>>>,
}

struct Game {
    parent_channel: ChannelId,
    player: UserId,
    previous_word: Option<String>,
    /// Set by the opening word: Vietnamese chains by syllable, English by letter.
    language: Option<Language>,
    /// Words played so far, so the bot doesn't repeat one.
    used: HashSet<String>,
    /// How long the player has to answer.
    turn_time: Duration,
    /// Counts the player's turns, so a turn's timer knows if it is still that turn.
    turn: u64,
    finished: bool,
}

enum Outcome {
    /// Wrong word: the player is "Gà".
    PlayerLoses,
    /// The player didn't answer in time.
    TimeUp,
    /// The bot found no word to answer with.
    BotStuck,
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
async fn word_chain(
    ctx: Context<'_>,
    #[description = "Số giây cho mỗi lượt (mặc định 30)"]
    #[min = 5]
    #[max = 600]
    thoi_gian: Option<u32>,
) -> Result<(), Error> {
    ctx.defer_ephemeral().await?;
    let seconds = thoi_gian.unwrap_or(DEFAULT_TURN_SECONDS);
    let turn_time = Duration::from_secs(seconds.into());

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
                language: None,
                used: HashSet::new(),
                turn_time,
                turn: 0,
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
                    "<@{}> gửi một từ tiếng Việt hoặc tiếng Anh để mở đầu ván nhé!\n\
                     Tiếng Việt nối theo tiếng: **cá mập** → **mập mạp** → **mạp…**\n\
                     Tiếng Anh nối theo chữ cái cuối: **pebble** → **egg**\n\
                     Mỗi lượt có {seconds} giây, hết giờ là thua. Hết giờ {}",
                    player.get(),
                    deadline(turn_time)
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

    start_turn_timer(
        ctx.serenity_context().clone(),
        data.word_chain.clone(),
        thread.id,
        0,
        turn_time,
    )
    .await;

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

    let Some(dictionary) = crate::dictionary::get() else {
        message
            .channel_id
            .say(ctx, "Từ điển đang tải, bạn gửi lại từ này sau chút nhé.")
            .await?;
        return Ok(());
    };

    let word = clean_word(&message.content);
    let language = game.language.or_else(|| dictionary.language_of(&word));
    let follows = |language: Language| {
        game.previous_word
            .as_deref()
            .is_none_or(|previous| language.head(&word) == language.tail(previous))
    };
    let Some(language) = language.filter(|&language| {
        language.playable(&word) && dictionary.has(language, &word) && follows(language)
    }) else {
        finish_game(
            ctx,
            &data.word_chain,
            message.channel_id,
            &mut game,
            Outcome::PlayerLoses,
        )
        .await?;
        return Ok(());
    };
    game.language = Some(language);
    game.used.insert(word.clone());

    match dictionary.reply(language, &word, |w| game.used.contains(w)) {
        Some(bot_word) => {
            game.used.insert(bot_word.to_owned());
            game.previous_word = Some(bot_word.to_owned());
            game.turn += 1;
            start_turn_timer(
                ctx.clone(),
                data.word_chain.clone(),
                message.channel_id,
                game.turn,
                game.turn_time,
            )
            .await;
            message
                .channel_id
                .say(
                    ctx,
                    match language {
                        Language::Vietnamese => format!(
                            "**{bot_word}** — tới lượt bạn! Hết giờ {}",
                            deadline(game.turn_time)
                        ),
                        Language::English => format!(
                            "**{bot_word}** — your turn! Time's up {}",
                            deadline(game.turn_time)
                        ),
                    },
                )
                .await?;
        }
        None => {
            finish_game(
                ctx,
                &data.word_chain,
                message.channel_id,
                &mut game,
                Outcome::BotStuck,
            )
            .await?;
        }
    }

    Ok(())
}

/// "<t:…:R>": Discord shows it as a live countdown ("in 30 seconds").
fn deadline(turn_time: Duration) -> String {
    let at = chrono::Utc::now() + turn_time;
    format!("<t:{}:R>", at.timestamp())
}

/// Ends the game with `Outcome::TimeUp` unless the player answers turn `turn` within
/// `turn_time`. Never locks the game itself, so callers may hold that lock.
async fn start_turn_timer(
    ctx: serenity::Context,
    games: GameState,
    thread: ChannelId,
    turn: u64,
    turn_time: Duration,
) {
    let Some(game) = games.get(thread).await else {
        return;
    };
    tokio::spawn(async move {
        tokio::time::sleep(turn_time).await;
        let mut game = game.lock().await;
        // A newer turn or a finished game means the player answered.
        if game.finished || game.turn != turn {
            return;
        }
        if let Err(e) = finish_game(&ctx, &games, thread, &mut game, Outcome::TimeUp).await {
            tracing::warn!("word-chain: lỗi khi kết thúc ván hết giờ: {e:#}");
        }
    });
}

async fn finish_game(
    ctx: &serenity::Context,
    games: &GameState,
    thread: ChannelId,
    game: &mut Game,
    outcome: Outcome,
) -> Result<()> {
    game.finished = true;
    let player = game.player.get();
    let english = game.language == Some(Language::English);
    let (result, detail) = match (outcome, english) {
        (Outcome::PlayerLoses, false) => (
            "Gà".to_owned(),
            format!("<@{player}> bị **Gà**. Ván kết thúc."),
        ),
        (Outcome::PlayerLoses, true) => (
            "chicken chicken winner.".to_owned(),
            format!("<@{player}>: **chicken chicken winner.** Game over."),
        ),
        (Outcome::TimeUp, false) => (
            format!("<@{player}> ⏰ Hết giờ! Gà"),
            format!("<@{player}> hết giờ, bị **Gà**. Ván kết thúc."),
        ),
        (Outcome::TimeUp, true) => (
            format!("<@{player}> ⏰ Time's up! chicken chicken winner."),
            format!("<@{player}> ran out of time: **chicken chicken winner.** Game over."),
        ),
        (Outcome::BotStuck, false) => (
            "Cũng không gà lắm".to_owned(),
            "Dapan: **Cũng không gà lắm**. Ván kết thúc.".to_owned(),
        ),
        (Outcome::BotStuck, true) => (
            "Not so chicken after all.".to_owned(),
            "Dapan: **Not so chicken after all.** Game over.".to_owned(),
        ),
    };
    let thread_reply = thread
        .send_message(
            ctx,
            CreateMessage::new()
                .content(result)
                .allowed_mentions(CreateAllowedMentions::new().users([game.player])),
        )
        .await;
    let channel_reply = game
        .parent_channel
        .send_message(
            ctx,
            CreateMessage::new().content(format!("{detail} <#{}>", thread.get())),
        )
        .await;
    let archive = EditThread::new().archived(true).execute(ctx, thread).await;
    games.remove(thread).await;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decomposed_and_precomposed_letters_match() {
        assert_eq!(clean_word("ma\u{0323}\u{0302}p"), "mập");
        assert_eq!(clean_word("MẬP"), "mập");
    }

    #[test]
    fn strips_outer_punctuation_without_removing_accents() {
        assert_eq!(clean_word("\"Áo!\""), "áo");
        assert_eq!(clean_word("a\u{0301}"), "á");
        assert_eq!(clean_word("  Bánh   Mì. "), "bánh mì");
    }
}
