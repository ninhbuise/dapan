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

pub struct Dictionary {
    words: HashSet<&'static str>,
    by_first_letter: HashMap<char, Vec<&'static str>>,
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
                tracing::info!("từ điển nối từ: {} từ", dictionary.words.len());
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
    let text: &'static str = Box::leak(format!("{vietnamese}\n{english}").into_boxed_str());
    Ok(Dictionary::new(text.lines()))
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
    /// `words` must already be lowercase NFC, as the saved files are.
    fn new(words: impl Iterator<Item = &'static str>) -> Self {
        let mut set = HashSet::new();
        let mut by_first_letter: HashMap<char, Vec<&'static str>> = HashMap::new();
        for word in words.map(str::trim).filter(|w| !w.is_empty()) {
            if set.insert(word)
                && let Some(first) = word.chars().find(|c| c.is_alphabetic())
            {
                by_first_letter.entry(first).or_default().push(word);
            }
        }
        Self {
            words: set,
            by_first_letter,
        }
    }

    /// Whether `word` (lowercase NFC, single spaces) is a Vietnamese or English word.
    pub fn contains(&self, word: &str) -> bool {
        self.words.contains(word)
    }

    /// A random word starting with `first` that `skip` does not reject, if there is one.
    pub fn random_starting_with(
        &self,
        first: char,
        skip: impl Fn(&str) -> bool,
    ) -> Option<&'static str> {
        let candidates = self.by_first_letter.get(&first)?;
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

    #[test]
    fn picks_a_word_with_the_right_first_letter_and_skips_used_ones() {
        let dictionary = Dictionary::new(["hoa", "học", "apple"].into_iter());
        assert!(dictionary.contains("học"));
        assert!(!dictionary.contains("Apple"));
        assert_eq!(
            dictionary.random_starting_with('a', |_| false),
            Some("apple")
        );
        assert_eq!(
            dictionary.random_starting_with('h', |w| w == "hoa"),
            Some("học")
        );
        assert_eq!(dictionary.random_starting_with('h', |_| true), None);
        assert_eq!(dictionary.random_starting_with('z', |_| false), None);
    }

    /// Downloads the real lists into `data/dict/` (network): `cargo test -- --ignored dictionary`.
    #[tokio::test]
    #[ignore]
    async fn downloads_and_loads_the_real_lists() {
        let dictionary = load(&reqwest::Client::new()).await.unwrap();
        for word in ["bánh mì", "học sinh", "nhà", "apple", "house"] {
            assert!(dictionary.contains(word), "{word}");
        }
        assert!(dictionary.words.len() > 100_000);
    }
}
