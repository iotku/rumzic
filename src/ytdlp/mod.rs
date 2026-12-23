//! Looks up tracks with yt-dlp, limited to URLs on a whitelist.

mod process;
mod thumbnail;
mod whitelist;

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use image::DynamicImage;
use tokio::sync::Semaphore;

use crate::types::{Lookup, UserError};
use thumbnail::Downloader;
use whitelist::Whitelist;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LOOKUPS: usize = 3;
const MAX_TITLE_CHARS: usize = 300;

/// Whether text looks like a URL of any scheme, as opposed to a search or track ID.
pub fn is_url(text: &str) -> bool {
    if text.starts_with("//") {
        return true;
    }
    text.split_once(':').is_some_and(|(scheme, rest)| {
        rest.starts_with("//")
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    })
}

/// Arguments for yt-dlp which write the audio of a (whitelisted) URL to its standard output.
pub fn stream_args(url: &str) -> Vec<String> {
    [
        "--no-playlist",
        "--playlist-items",
        "1",
        "-f",
        "bestaudio/best",
        "-q",
        "-o",
        "-",
        "--",
        url,
    ]
    .map(String::from)
    .to_vec()
}

pub struct YtDlp {
    program: PathBuf,
    timeout: Duration,
    whitelist: Whitelist,
    lookups: Semaphore,
    downloader: Downloader,
}

impl YtDlp {
    /// Loads the whitelist. Without a usable one nothing is allowed, which is logged.
    pub fn new(whitelist: PathBuf) -> YtDlp {
        Self::with(whitelist, "yt-dlp".into(), LOOKUP_TIMEOUT, Downloader::new(false))
    }

    fn with(whitelist: PathBuf, program: PathBuf, timeout: Duration, downloader: Downloader) -> YtDlp {
        let whitelist = Whitelist::new(whitelist);
        // Failures are logged, and leave the whitelist empty
        let _ = whitelist.reload();
        YtDlp {
            program,
            timeout,
            whitelist,
            lookups: Semaphore::new(MAX_LOOKUPS),
            downloader,
        }
    }

    /// Loads the whitelist again, keeping the previous one if that fails. Returns the number of entries.
    pub fn reload(&self) -> Result<usize, UserError> {
        self.whitelist.reload()
    }

    /// Returns the first line yt-dlp prints for `target`, or None if it fails, which is logged.
    async fn lookup(&self, args: &[&str], target: &str) -> Option<String> {
        let Ok(Ok(_permit)) = tokio::time::timeout(self.timeout, self.lookups.acquire()).await else {
            tracing::warn!(target_url = target, "too many yt-dlp lookups are running");
            return None;
        };

        let mut all = vec!["--no-playlist", "--playlist-items", "1", "--socket-timeout", "10"];
        all.extend_from_slice(args);
        all.extend_from_slice(&["--", target]);
        match process::first_line(&self.program, &all, self.timeout).await {
            Ok(line) => Some(line),
            Err(error) => {
                tracing::warn!(target_url = target, "yt-dlp failed: {error:#}");
                None
            }
        }
    }
}

#[async_trait]
impl Lookup for YtDlp {
    fn is_allowed(&self, url: &str) -> bool {
        self.whitelist.allows(url)
    }

    async fn title(&self, url: &str) -> Result<String, UserError> {
        let title = self
            .lookup(&["-e"], url)
            .await
            .ok_or_else(|| UserError::new(format!("YDL failed to get title for: {url}")))?;
        let title = clean_title(&title);
        Ok(if title.is_empty() { url.to_owned() } else { title })
    }

    async fn search(&self, query: &str) -> Result<String, UserError> {
        if !self.is_allowed("https://www.youtube.com/") {
            return Err(UserError::new("YouTube is not whitelisted"));
        }

        // Without the prefix yt-dlp would fetch any URL it's given, whitelisted or not. A flat playlist skips
        // looking up the video itself, so whether it's available is only known after looking up the title.
        let id = self
            .lookup(&["--flat-playlist", "--get-id"], &format!("ytsearch1:{query}"))
            .await
            .ok_or_else(|| UserError::new(format!("YouTube search failed for: {query}")))?;
        if !is_video_id(&id) {
            return Err(UserError::new("YouTube search found no results"));
        }
        Ok(format!("https://www.youtube.com/watch?v={id}"))
    }

    async fn thumbnail(&self, url: &str) -> Result<DynamicImage, UserError> {
        let address = self
            .lookup(&["--get-thumbnail"], url)
            .await
            .ok_or_else(|| UserError::new(format!("YDL failed to get thumbnail for: {url}")))?;
        self.downloader.fetch(&address).await.map_err(|error| {
            tracing::warn!(url, address, "failed to get thumbnail: {error:#}");
            UserError::new(format!("Failed to download thumbnail for: {url}"))
        })
    }
}

fn clean_title(title: &str) -> String {
    let printable: String = title.chars().filter(|c| !c.is_control()).collect();
    let short: String = printable.trim().chars().take(MAX_TITLE_CHARS).collect();
    short.trim_end().to_owned()
}

fn is_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

#[cfg(test)]
mod tests;
