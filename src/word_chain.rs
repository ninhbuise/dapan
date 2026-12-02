use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use poise::CreateReply;
use poise::serenity_prelude::{
    self as serenity, Builder, ChannelId, ChannelType, CreateAllowedMentions, CreateMessage,
    CreateThread, EditThread, Message, UserId,
};
use serde::Deserialize;
use tokio::sync::Mutex;
use unicode_normalization::UnicodeNormalization;

use crate::{Context, Data, Error};

const VI_WIKTIONARY: &str = "https://vi.wiktionary.org/w/api.php";
const EN_WIKTIONARY: &str = "https://en.wiktionary.org/w/api.php";
const WIKTIONARY_TIMEOUT: Duration = Duration::from_secs(8);
const BOT_SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
const PREFIX_RESULTS_PER_PAGE: &str = "50";

#[derive(Default)]
pub struct GameState {
    games: Mutex<HashMap<ChannelId, Arc<Mutex<Game>>>>,
}

struct Game {
    parent_channel: ChannelId,
    player: UserId,
    previous_word: Option<String>,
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

#[derive(Clone, Copy)]
enum Language {
    Vietnamese,
    English,
}

impl Language {
    fn api(self) -> &'static str {
        match self {
            Self::Vietnamese => VI_WIKTIONARY,
            Self::English => EN_WIKTIONARY,
        }
    }

    fn heading(self) -> &'static str {
        match self {
            Self::Vietnamese => "Tiếng Việt",
            Self::English => "English",
        }
    }

    fn parts_of_speech(self) -> &'static [&'static str] {
        match self {
            Self::Vietnamese => &[
                "danh từ",
                "danh từ riêng",
                "động từ",
                "tính từ",
                "đại từ",
                "phó từ",
                "thán từ",
                "trợ từ",
                "quan hệ từ",
                "giới từ",
                "liên từ",
                "số từ",
                "định từ",
                "từ tượng thanh",
                "từ láy",
                "thành ngữ",
                "cụm từ",
            ],
            Self::English => &[
                "noun",
                "proper noun",
                "verb",
                "adjective",
                "adverb",
                "pronoun",
                "preposition",
                "conjunction",
                "interjection",
                "determiner",
                "numeral",
                "article",
                "particle",
                "prefix",
                "suffix",
                "phrase",
                "proverb",
                "abbreviation",
                "symbol",
            ],
        }
    }
}

#[derive(Deserialize)]
struct WikiResponse {
    query: Option<WikiQuery>,
    #[serde(default)]
    batchcomplete: bool,
    #[serde(rename = "continue")]
    continuation: Option<HashMap<String, serde_json::Value>>,
}

#[derive(Deserialize)]
struct WikiQuery {
    #[serde(default)]
    pages: Vec<WikiPage>,
}

#[derive(Deserialize)]
struct WikiPage {
    title: String,
    #[serde(default)]
    extract: String,
    #[serde(default)]
    missing: bool,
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

    match is_dictionary_word(&data.http, &word).await {
        Ok(true) => {}
        Ok(false) => {
            finish_game(ctx, data, message.channel_id, &mut game, "Gà").await?;
            return Ok(());
        }
        Err(error) => {
            tracing::warn!("word-chain: không tra được từ điển: {error:#}");
            message
                .channel_id
                .say(
                    ctx,
                    "Từ điển đang không truy cập được, bạn gửi lại từ này sau nhé.",
                )
                .await?;
            return Ok(());
        }
    }

    let Some(required) = last_letter(&word) else {
        finish_game(ctx, data, message.channel_id, &mut game, "Gà").await?;
        return Ok(());
    };

    match tokio::time::timeout(BOT_SEARCH_TIMEOUT, find_bot_word(&data.http, required)).await {
        Ok(Ok(Some(bot_word))) => {
            message
                .channel_id
                .say(ctx, format!("**{bot_word}** — tới lượt bạn!"))
                .await?;
            game.previous_word = Some(bot_word);
        }
        Ok(Ok(None)) => {
            finish_game(
                ctx,
                data,
                message.channel_id,
                &mut game,
                "Cũng không gà lắm",
            )
            .await?;
        }
        Ok(Err(error)) => {
            tracing::warn!("word-chain: không tra được từ để nối: {error:#}");
            message
                .channel_id
                .say(
                    ctx,
                    "Từ điển đang không truy cập được, thử gửi lại từ vừa rồi nhé.",
                )
                .await?;
        }
        Err(_) => {
            tracing::warn!("word-chain: tìm từ nối quá thời gian chờ");
            message
                .channel_id
                .say(ctx, "Tìm từ đang lâu quá, thử gửi lại từ vừa rồi nhé.")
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

async fn is_dictionary_word(http: &reqwest::Client, word: &str) -> Result<bool> {
    let (vietnamese, english) = tokio::join!(
        lookup_word_in_language(http, word, Language::Vietnamese),
        lookup_word_in_language(http, word, Language::English),
    );
    match (vietnamese, english) {
        (Ok(true), _) | (_, Ok(true)) => Ok(true),
        (Ok(false), Ok(false)) => Ok(false),
        (Err(error), _) | (_, Err(error)) => Err(error),
    }
}

async fn lookup_word_in_language(
    http: &reqwest::Client,
    word: &str,
    language: Language,
) -> Result<bool> {
    let response: WikiResponse = http
        .get(language.api())
        .query(&[
            ("action", "query"),
            ("prop", "extracts"),
            ("explaintext", "1"),
            ("titles", word),
            ("format", "json"),
            ("formatversion", "2"),
        ])
        .timeout(WIKTIONARY_TIMEOUT)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let canonical = normalize(word);
    let pages = match response.query {
        Some(query) => query.pages,
        None if response.batchcomplete => Vec::new(),
        None => bail!("Wiktionary không trả về danh sách mục từ"),
    };
    Ok(pages.into_iter().any(|page| {
        !page.missing
            && normalize(&page.title) == canonical
            && has_definition(&page.extract, language)
    }))
}

async fn find_bot_word(http: &reqwest::Client, first: char) -> Result<Option<String>> {
    let mut searches = tokio::task::JoinSet::new();
    for language in [Language::Vietnamese, Language::English] {
        let http = http.clone();
        searches.spawn(async move { find_in_language(&http, first, language).await });
    }

    let mut search_error = None;
    while let Some(result) = searches.join_next().await {
        match result {
            Ok(Ok(Some(word))) => {
                searches.abort_all();
                return Ok(Some(word));
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => {
                search_error.get_or_insert(error);
            }
            Err(error) => {
                search_error.get_or_insert(error.into());
            }
        };
    }
    match search_error {
        Some(error) => Err(error),
        None => Ok(None),
    }
}

async fn find_in_language(
    http: &reqwest::Client,
    first: char,
    language: Language,
) -> Result<Option<String>> {
    let initial = first.to_string();
    let mut continuation = None;
    loop {
        let mut request = http
            .get(language.api())
            .query(&[
                ("action", "query"),
                ("generator", "prefixsearch"),
                ("gpssearch", initial.as_str()),
                ("gpsnamespace", "0"),
                ("gpslimit", PREFIX_RESULTS_PER_PAGE),
                ("format", "json"),
                ("formatversion", "2"),
            ])
            .timeout(WIKTIONARY_TIMEOUT);
        if let Some(cursor) = &continuation {
            request = request.query(cursor);
        }

        let response: WikiResponse = request.send().await?.error_for_status()?.json().await?;
        let pages = match response.query {
            Some(query) => query.pages,
            None if response.batchcomplete => Vec::new(),
            None => bail!("Wiktionary không trả về danh sách mục từ"),
        };
        for page in pages {
            let word = normalize(&page.title);
            if !page.missing
                && letters(&word).len() > 1
                && first_letter(&word) == Some(first)
                && lookup_word_in_language(http, &page.title, language).await?
            {
                return Ok(Some(page.title));
            }
        }

        let Some(next) = response.continuation else {
            return Ok(None);
        };
        continuation = Some(next);
    }
}

fn has_definition(extract: &str, language: Language) -> bool {
    let marker = format!("\n== {} ==\n", language.heading());
    let Some((_, rest)) = extract.split_once(&marker) else {
        return false;
    };
    let section = rest.split("\n== ").next().unwrap_or(rest);
    section.lines().any(|line| {
        let line = line.trim();
        let level = line
            .chars()
            .take_while(|character| *character == '=')
            .count();
        if !(3..=4).contains(&level) {
            return false;
        }
        let part_of_speech = line.trim_matches('=').trim();
        let part_of_speech = normalize(part_of_speech);
        language
            .parts_of_speech()
            .iter()
            .any(|candidate| part_of_speech == *candidate)
    })
}

fn normalize(text: &str) -> String {
    text.nfc()
        .collect::<String>()
        .to_lowercase()
        .nfc()
        .collect()
}

fn clean_word(text: &str) -> String {
    normalize(text.trim())
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_owned()
}

fn letters(word: &str) -> Vec<char> {
    word.chars().filter(|c| c.is_alphabetic()).collect()
}

fn first_letter(word: &str) -> Option<char> {
    letters(word).first().copied()
}

fn last_letter(word: &str) -> Option<char> {
    letters(word).last().copied()
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn accepts_only_a_definition_in_the_selected_language() {
        let english = "\n== English ==\n\n=== Noun ===\na definition\n\n== French ==\n";
        let nested_english =
            "\n== English ==\n\n=== Etymology 1 ===\n\n==== Noun ====\na definition\n";
        let vietnamese = "\n== Tiếng Việt ==\n\n=== Danh từ ===\nnghĩa\n";
        assert!(has_definition(english, Language::English));
        assert!(has_definition(nested_english, Language::English));
        assert!(!has_definition(english, Language::Vietnamese));
        assert!(has_definition(vietnamese, Language::Vietnamese));
    }

    #[test]
    fn reads_wiktionary_prefix_pagination_tokens() {
        let response: WikiResponse = serde_json::from_str(
            r#"{"continue":{"continue":"gpsoffset||","gpsoffset":50},"query":{"pages":[]}}"#,
        )
        .unwrap();
        let continuation = response.continuation.unwrap();
        assert_eq!(
            continuation
                .get("continue")
                .and_then(serde_json::Value::as_str),
            Some("gpsoffset||")
        );
        assert_eq!(
            continuation
                .get("gpsoffset")
                .and_then(serde_json::Value::as_u64),
            Some(50)
        );
    }

    #[test]
    fn strips_outer_punctuation_without_removing_accents() {
        assert_eq!(clean_word("\"Áo!\""), "áo");
        assert_eq!(clean_word("a\u{0301}"), "á");
    }
}
