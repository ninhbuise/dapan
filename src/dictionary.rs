//! Vietnamese/English word lists for the /word-chain game. They are not in the repo: on the
//! first start the bot downloads the sources, filters them and saves them to `data/dict/`
//! (git ignores `data/`). Later starts read the saved files, so you can add words to them.
//!
//! - `vi.txt`: Viet74K (Hồ Ngọc Đức's list, GPL), only entries made of Vietnamese syllables.
//! - `en.txt`: SCOWL/ESDB size 50 (© Kevin Atkinson), lowercase entries only, so no names
//!   or acronyms.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context as _, Result};
use unicode_normalization::UnicodeNormalization;

const DIR: &str = "data/dict";
const VIETNAMESE_URL: &str =
    "https://raw.githubusercontent.com/duyet/vietnamese-wordlist/master/Viet74K.txt";
const ENGLISH_URL: &str = "https://app.aspell.net/create?max_size=50&spelling=US&spelling=GBs\
    &max_variant=0&diacritic=strip&download=wordlist&encoding=utf-8&format=inline";
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// Vietnamese letters without tone marks (no f, j, w, z).
const VI_LETTERS: &str = "aăâbcdđeêghiklmnoôơpqrstuưvxy";
/// Huyền, sắc, ngã, hỏi, nặng.
const TONES: [char; 5] = ['\u{300}', '\u{301}', '\u{303}', '\u{309}', '\u{323}'];

static DICTIONARY: OnceLock<Dictionary> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Language {
    Vietnamese,
    English,
}

impl Language {
    /// Whether `word` has the shape to be played: Vietnamese words need two syllables or
    /// more ("cá mập"), English words two letters or more.
    pub fn playable(self, word: &str) -> bool {
        match self {
            Self::Vietnamese => word.split(' ').count() >= 2,
            Self::English => word.chars().count() >= 2,
        }
    }

    /// What the next word must start with: the last syllable in Vietnamese ("cá mập" →
    /// "mập"), the last letter in English ("pebble" → "e").
    pub fn tail(self, word: &str) -> &str {
        match self {
            Self::Vietnamese => word.rsplit(' ').next().unwrap_or(word),
            Self::English => word.char_indices().last().map_or(word, |(i, _)| &word[i..]),
        }
    }

    /// What `word` starts with, in the same unit as `tail`.
    pub fn head(self, word: &str) -> &str {
        match self {
            Self::Vietnamese => word.split(' ').next().unwrap_or(word),
            Self::English => word.chars().next().map_or(word, |c| &word[..c.len_utf8()]),
        }
    }
}

pub struct Dictionary {
    vietnamese: HashSet<&'static str>,
    english: HashSet<&'static str>,
    /// Words the bot may answer with, by language and `head`.
    replies: HashMap<Language, HashMap<&'static str, Vec<&'static str>>>,
}

/// The dictionary, or `None` while it is still loading (or failed to load).
pub fn get() -> Option<&'static Dictionary> {
    DICTIONARY.get()
}

/// Loads the word lists in the background, downloading them first if needed.
pub fn spawn_load(http: reqwest::Client) {
    tokio::spawn(async move {
        match load(&http).await {
            Ok(dictionary) => {
                tracing::info!(
                    "từ điển nối từ: {} từ Việt, {} từ Anh",
                    dictionary.vietnamese.len(),
                    dictionary.english.len()
                );
                let _ = DICTIONARY.set(dictionary);
            }
            Err(e) => tracing::error!("không tải được từ điển nối từ: {e:#}"),
        }
    });
}

async fn load(http: &reqwest::Client) -> Result<Dictionary> {
    let vietnamese = list(http, "vi.txt", VIETNAMESE_URL, vietnamese_words).await?;
    let english = list(http, "en.txt", ENGLISH_URL, english_words).await?;
    // Read once and kept for the whole run, so the words can be `&'static str`.
    let vietnamese: &'static str = Box::leak(vietnamese.into_boxed_str());
    let english: &'static str = Box::leak(english.into_boxed_str());
    Ok(Dictionary::new(vietnamese.lines(), english.lines()))
}

/// The saved list `name`, or else the source at `url` filtered by `filter` and saved.
async fn list(
    http: &reqwest::Client,
    name: &str,
    url: &str,
    filter: fn(&str) -> Vec<String>,
) -> Result<String> {
    let path = Path::new(DIR).join(name);
    if let Ok(text) = tokio::fs::read_to_string(&path).await {
        return Ok(text);
    }
    tracing::info!("từ điển nối từ: đang tải {name} lần đầu…");
    let source = http
        .get(url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("tải {url}"))?
        .text()
        .await?;
    let words = filter(&source);
    anyhow::ensure!(words.len() > 1000, "{url} chỉ có {} từ", words.len());
    let text = words.join("\n") + "\n";

    tokio::fs::create_dir_all(DIR).await?;
    let partial = path.with_extension("txt.part");
    tokio::fs::write(&partial, &text).await?;
    tokio::fs::rename(&partial, &path).await?;
    Ok(text)
}

fn word_set(words: impl Iterator<Item = &'static str>) -> HashSet<&'static str> {
    words.map(str::trim).filter(|w| !w.is_empty()).collect()
}

/// Lowercase NFC entries of Viet74K made only of Vietnamese syllables, with single spaces.
fn vietnamese_words(source: &str) -> Vec<String> {
    let mut words: Vec<String> = source
        .lines()
        .map(|line| {
            let line = line.nfc().collect::<String>().to_lowercase();
            line.split_whitespace().collect::<Vec<_>>().join(" ")
        })
        .filter(|word| word.chars().count() > 1 && word.split(' ').all(is_vietnamese_syllable))
        .collect();
    words.sort();
    words.dedup();
    words
}

/// Vietnamese letters with at most one tone mark.
fn is_vietnamese_syllable(syllable: &str) -> bool {
    let decomposed: String = syllable.nfd().collect();
    let tones = decomposed.chars().filter(|c| TONES.contains(c)).count();
    let base: String = decomposed
        .chars()
        .filter(|c| !TONES.contains(c))
        .nfc()
        .collect();
    tones <= 1 && !base.is_empty() && base.chars().all(|c| VI_LETTERS.contains(c))
}

/// The lowercase a–z words of a SCOWL list (its header ends at a `---` line).
fn english_words(source: &str) -> Vec<String> {
    let body = source
        .split_once("\n---\n")
        .map_or(source, |(_, body)| body);
    let mut words: Vec<String> = body
        .split_whitespace()
        .filter(|w| w.len() > 1 && w.chars().all(|c| c.is_ascii_lowercase()))
        .map(str::to_owned)
        .collect();
    words.sort();
    words.dedup();
    words
}

impl Dictionary {
    /// The words must already be lowercase NFC, as the saved files are.
    fn new(
        vietnamese: impl Iterator<Item = &'static str>,
        english: impl Iterator<Item = &'static str>,
    ) -> Self {
        let vietnamese = word_set(vietnamese);
        let english = word_set(english);

        let mut replies: HashMap<Language, HashMap<&'static str, Vec<&'static str>>> =
            HashMap::new();
        let candidates = vietnamese
            .iter()
            // The bot answers with two-syllable words, the classic "nối từ" kind.
            .filter(|w| w.split(' ').count() == 2)
            .map(|w| (Language::Vietnamese, *w))
            .chain(english.iter().map(|w| (Language::English, *w)));
        for (language, word) in candidates {
            if language.playable(word) {
                let by_head = replies.entry(language).or_default();
                by_head.entry(language.head(word)).or_default().push(word);
            }
        }
        for list in replies.values_mut().flat_map(HashMap::values_mut) {
            list.sort_unstable();
        }
        Self {
            vietnamese,
            english,
            replies,
        }
    }

    /// Whether `word` (lowercase NFC, single spaces) is in the `language` list.
    pub fn has(&self, language: Language, word: &str) -> bool {
        match language {
            Language::Vietnamese => self.vietnamese.contains(word),
            Language::English => self.english.contains(word),
        }
    }

    /// The language a game opened with `word` is played in, or `None` if it is in neither
    /// list. A word with spaces or Vietnamese letters is Vietnamese; a plain a–z word in
    /// both lists ("album") is English.
    pub fn language_of(&self, word: &str) -> Option<Language> {
        let plain = word.chars().all(|c| c.is_ascii_lowercase());
        match (self.vietnamese.contains(word), self.english.contains(word)) {
            (true, true) if plain => Some(Language::English),
            (true, _) => Some(Language::Vietnamese),
            (false, true) => Some(Language::English),
            (false, false) => None,
        }
    }

    /// A random `language` word that follows `previous` (see `Language::tail`) and that
    /// `skip` does not reject, if there is one.
    pub fn reply(
        &self,
        language: Language,
        previous: &str,
        skip: impl Fn(&str) -> bool,
    ) -> Option<&'static str> {
        let candidates = self.replies.get(&language)?.get(language.tail(previous))?;
        let start = crate::tts::random_below(candidates.len());
        // Walk from a random point so every word can come up, while skipping used ones.
        (0..candidates.len())
            .map(|i| candidates[(start + i) % candidates.len()])
            .find(|word| !skip(word))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_vietnamese_syllables_and_drops_loanwords() {
        let source = "Bánh  mì\nhọc sinh\npizza\nla-mát\nnhà\nhọc sinh\nx\nzô\nhoá\n";
        assert_eq!(
            vietnamese_words(source),
            ["bánh mì", "hoá", "học sinh", "nhà"]
        );
        // Decomposed input counts the same as precomposed.
        assert_eq!(vietnamese_words("nha\u{300}"), ["nhà"]);
        // Two tone marks on one syllable is not Vietnamese.
        assert!(!is_vietnamese_syllable("a\u{301}\u{300}"));
    }

    #[test]
    fn keeps_lowercase_english_words_after_the_header() {
        let source = "Copyright notice words\n---\nA\nAIDS\nApple's\napple\napples\nisn't\ncat\n";
        assert_eq!(english_words(source), ["apple", "apples", "cat"]);
    }

    const VI: Language = Language::Vietnamese;
    const EN: Language = Language::English;

    fn sample() -> Dictionary {
        Dictionary::new(
            [
                "cá mập",
                "mập mạp",
                "mập mờ",
                "mấp máy",
                "phở bò",
                "mập",
                "album",
                "to như cỗ giỗ",
            ]
            .into_iter(),
            ["pebble", "album", "egg", "a"].into_iter(),
        )
    }

    #[test]
    fn chains_vietnamese_by_syllable_and_english_by_letter() {
        assert_eq!(VI.tail("cá mập"), "mập");
        assert_eq!(VI.head("mập mạp"), "mập");
        assert_eq!(EN.tail("pebble"), "e");
        assert_eq!(EN.head("egg"), "e");
        assert!(VI.playable("cá mập") && !VI.playable("mập"));
        assert!(EN.playable("egg") && !EN.playable("a"));
    }

    #[test]
    fn tells_the_language_of_an_opening_word() {
        let dictionary = sample();
        assert_eq!(dictionary.language_of("cá mập"), Some(VI));
        assert_eq!(dictionary.language_of("pebble"), Some(EN));
        assert_eq!(dictionary.language_of("album"), Some(EN));
        assert_eq!(dictionary.language_of("Pebble"), None);
        assert!(dictionary.has(VI, "album") && dictionary.has(EN, "album"));
        assert!(!dictionary.has(VI, "pebble"));
    }

    #[test]
    fn answers_with_a_two_syllable_word_starting_with_the_last_syllable() {
        let dictionary = sample();
        // "cá mập" → "mập mạp" or "mập mờ", never "mấp máy" (other tone) or "pebble".
        let reply = dictionary.reply(VI, "cá mập", |_| false).unwrap();
        assert!(["mập mạp", "mập mờ"].contains(&reply), "{reply}");
        assert_eq!(
            dictionary.reply(VI, "cá mập", |w| w == "mập mạp"),
            Some("mập mờ")
        );
        assert_eq!(dictionary.reply(VI, "cá mập", |_| true), None);
        // Only two-syllable answers: nothing starts with "to" except a long idiom.
        assert_eq!(dictionary.reply(VI, "con to", |_| false), None);
        assert_eq!(dictionary.reply(EN, "pebble", |_| false), Some("egg"));
    }

    /// Downloads the real lists into `data/dict/` (network): `cargo test -- --ignored dictionary`.
    #[tokio::test]
    #[ignore]
    async fn downloads_and_loads_the_real_lists() {
        let dictionary = load(&reqwest::Client::new()).await.unwrap();
        for word in ["bánh mì", "học sinh", "nhà", "cá mập"] {
            assert_eq!(
                dictionary.language_of(word),
                Some(Language::Vietnamese),
                "{word}"
            );
        }
        for word in ["apple", "house", "pebble"] {
            assert_eq!(
                dictionary.language_of(word),
                Some(Language::English),
                "{word}"
            );
        }
        assert!(dictionary.vietnamese.len() + dictionary.english.len() > 100_000);
    }
}
