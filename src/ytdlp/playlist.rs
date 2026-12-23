//! Lists search results and the contents of playlists.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use super::{YtDlp, clean_title, is_url, is_video_id, process, to_duration};
use crate::types::{Lookup, UserError};

/// Looking at large playlists takes a while
const TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ENTRIES: usize = 500;
const SEARCH_RESULTS: usize = 30;
const MAX_OUTPUT: usize = 4 * 1024 * 1024;
const FIELDS: &str = "%(.{id,url,webpage_url,ie_key,title,duration,channel,uploader,playlist_title})j";

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Playlist {
    /// Empty for search results and single videos
    pub title: String,
    pub entries: Vec<Entry>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Entry {
    pub url: String,
    pub title: String,
    pub channel: String,
    pub seconds: Option<f64>,
}

#[derive(Deserialize)]
struct Raw {
    id: Option<String>,
    url: Option<String>,
    webpage_url: Option<String>,
    ie_key: Option<String>,
    title: Option<String>,
    duration: Option<f64>,
    channel: Option<String>,
    uploader: Option<String>,
    playlist_title: Option<String>,
}

impl YtDlp {
    /// What there is at a whitelisted URL, or else the results of searching YouTube. Only includes what may be played.
    pub async fn list(&self, input: &str) -> Result<Playlist, UserError> {
        let input = input.trim();
        let is_url = is_url(input);
        let target = if input.is_empty() {
            return Err(UserError::new("nothing to search for"));
        } else if !is_url {
            if !self.is_allowed("https://www.youtube.com/") {
                return Err(UserError::new("YouTube is not whitelisted"));
            }
            format!("ytsearch{SEARCH_RESULTS}:{input}")
        } else if self.is_allowed(input) {
            input.to_owned()
        } else {
            return Err(UserError::new("URL doesn't meet whitelist"));
        };

        let Ok(Ok(_permit)) = timeout(self.timeout, self.lookups.acquire()).await else {
            return Err(UserError::new("too many lookups are running, please try again later"));
        };
        let last = MAX_ENTRIES.to_string();
        let args = [
            "--flat-playlist",
            "--playlist-end",
            &last,
            "--socket-timeout",
            "10",
            "--print",
            FIELDS,
            "--",
            &target,
        ];
        let output = process::run(&self.program, &args, TIMEOUT.max(self.timeout), MAX_OUTPUT)
            .await
            .map_err(|error| {
                tracing::warn!(target, "yt-dlp failed: {error:#}");
                UserError::new("yt-dlp could not look this up")
            })?;

        let mut playlist = Playlist::default();
        // Some of a playlist may be unavailable, which is no reason to ignore the others
        for raw in output
            .text
            .lines()
            .filter_map(|line| serde_json::from_str::<Raw>(line).ok())
        {
            if is_url && playlist.title.is_empty() {
                playlist.title = clean_title(raw.playlist_title.as_deref().unwrap_or_default());
            }
            playlist.entries.extend(self.entry(raw));
        }
        if playlist.entries.is_empty() {
            if let Some(error) = output.error {
                tracing::warn!(target, "yt-dlp failed: {error}");
                return Err(UserError::new("yt-dlp could not look this up"));
            }
            return Err(UserError::new("nothing found"));
        }
        Ok(playlist)
    }

    fn entry(&self, raw: Raw) -> Option<Entry> {
        let title = clean_title(raw.title.as_deref().unwrap_or_default());
        // Searches also find channels and playlists, which aren't a single track
        let is_list = raw.ie_key.as_deref() == Some("YoutubeTab");
        if is_list || matches!(title.as_str(), "[Deleted video]" | "[Private video]") {
            return None;
        }
        // For single videos `url` is the address of the audio, which expires
        let url = raw
            .id
            .filter(|id| raw.ie_key.as_deref() == Some("Youtube") && is_video_id(id))
            .map(|id| format!("https://www.youtube.com/watch?v={id}"))
            .or(raw.webpage_url)
            .or(raw.url)
            .filter(|url| self.is_allowed(url))?;
        Some(Entry {
            title: if title.is_empty() { url.clone() } else { title },
            url,
            channel: clean_title(&raw.channel.or(raw.uploader).unwrap_or_default()),
            seconds: to_duration(raw.duration).map(|duration| duration.as_secs_f64()),
        })
    }
}
