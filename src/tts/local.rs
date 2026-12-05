//! Client for the local VieNeu-TTS server in `tts-server/` (runs on your GPU).

use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use serde::Serialize;

#[derive(Serialize)]
struct Req<'a> {
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    voice: Option<&'a str>,
}

/// Synthesises one chunk of text. Returns WAV bytes.
pub async fn synthesize(
    http: &reqwest::Client,
    base_url: &str,
    voice: Option<&str>,
    text: &str,
) -> Result<Vec<u8>> {
    let resp = http
        .post(format!("{}/tts", base_url.trim_end_matches('/')))
        .json(&Req { text, voice })
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .context("không kết nối được máy chủ giọng nói local (tts-server)")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("tts-server lỗi {status}: {body}");
    }
    let bytes = resp.bytes().await?.to_vec();
    if bytes.len() < 100 {
        bail!("tts-server trả về âm thanh rỗng");
    }
    Ok(bytes)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Gender {
    Female,
    Male,
}

#[derive(serde::Deserialize)]
struct Voices {
    voices: Vec<String>,
    /// Missing from older servers, and for cloned voices.
    #[serde(default)]
    genders: std::collections::HashMap<String, Gender>,
}

/// Names of every voice the local server offers.
pub async fn voices(http: &reqwest::Client, base_url: &str) -> Result<Vec<String>> {
    Ok(voice_list(http, base_url).await?.voices)
}

/// Names of the local voices with this gender (empty if the server doesn't say).
pub async fn voices_of(
    http: &reqwest::Client,
    base_url: &str,
    gender: Gender,
) -> Result<Vec<String>> {
    let list = voice_list(http, base_url).await?;
    Ok(list
        .voices
        .into_iter()
        .filter(|v| list.genders.get(v) == Some(&gender))
        .collect())
}

async fn voice_list(http: &reqwest::Client, base_url: &str) -> Result<Voices> {
    let v: Voices = http
        .get(format!("{}/voices", base_url.trim_end_matches('/')))
        .timeout(Duration::from_secs(5))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_genders_and_works_without_them() {
        let v: Voices = serde_json::from_str(
            r#"{"voices":["Trúc Ly","Adam","clone"],"default":"Trúc Ly",
                "genders":{"Trúc Ly":"female","Adam":"male"}}"#,
        )
        .unwrap();
        assert_eq!(v.genders.get("Adam"), Some(&Gender::Male));
        assert_eq!(v.genders.get("clone"), None);
        let old: Voices = serde_json::from_str(r#"{"voices":["Trúc Ly"]}"#).unwrap();
        assert!(old.genders.is_empty());
    }
}
