//! Wraps songbird's `YoutubeDl` so a fresh YouTube stream link gets time to start working.
//!
//! A link that yt-dlp has just handed out answers 403 Forbidden for about a second, then
//! plays normally. Songbird asks for it straight away and gives up on the 403, so every
//! song failed. Here we run yt-dlp once and ask for that same link again until it works.
//! (Running yt-dlp again would only give another new link with the same problem.)

use std::time::Duration;

use async_trait::async_trait;
use songbird::input::{AudioStream, AudioStreamError, AuxMetadata, Compose, Input, YoutubeDl};
use symphonia::core::io::MediaSource;

/// How many times to ask for the link, and how long to wait in between (about 6 s in all).
const ATTEMPTS: u32 = 12;
const WAIT: Duration = Duration::from_millis(500);

pub struct Ytdl(pub YoutubeDl<'static>);

impl From<Ytdl> for Input {
    fn from(val: Ytdl) -> Self {
        Input::Lazy(Box::new(val))
    }
}

fn is_forbidden(err: &AudioStreamError) -> bool {
    matches!(err, AudioStreamError::Fail(e) if e.to_string().contains("403"))
}

#[async_trait]
impl Compose for Ytdl {
    fn create(&mut self) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
        Err(AudioStreamError::Unsupported)
    }

    async fn create_async(
        &mut self,
    ) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
        // `query` returns at least one result when it succeeds.
        let result = self.0.query(1).await?.swap_remove(0);
        let mut attempt = 1;
        loop {
            match self.0.get_stream(&result).await {
                Err(e) if attempt < ATTEMPTS && is_forbidden(&e) => {
                    attempt += 1;
                    tokio::time::sleep(WAIT).await;
                }
                Err(e) => {
                    tracing::warn!("stream failed after {attempt} attempt(s): {e}");
                    return Err(e);
                }
                Ok(stream) => {
                    if attempt > 1 {
                        tracing::debug!("stream ready after {attempt} attempts");
                    }
                    return Ok(stream);
                }
            }
        }
    }

    fn should_create_async(&self) -> bool {
        true
    }

    async fn aux_metadata(&mut self) -> Result<AuxMetadata, AudioStreamError> {
        self.0.aux_metadata().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs network and yt-dlp: `cargo test -- --ignored fresh_link_plays`
    #[tokio::test]
    #[ignore]
    async fn fresh_link_plays() {
        let src = YoutubeDl::new(reqwest::Client::new(), "https://youtu.be/odiomCsgL_A");
        let mut plain = src.clone();
        let plain_ok = plain.create_async().await.is_ok();
        let ok = Ytdl(src).create_async().await;
        println!(
            "plain songbird ok: {plain_ok}; with retry ok: {}",
            ok.is_ok()
        );
        assert!(ok.is_ok(), "{:?}", ok.err());
    }
}
