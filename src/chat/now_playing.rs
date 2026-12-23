//! The "Now Playing" message.

use std::path::PathBuf;
use std::time::Duration;

use tokio::task::spawn_blocking;
use tokio::time::timeout;
use tracing::{debug, warn};

use super::artwork;
use super::html::{escape, length, truncate};
use crate::types::{Lookup, NowPlaying, Station};
use crate::ytdlp::is_url;

const THUMBNAIL_TIMEOUT: Duration = Duration::from_secs(45);

const MAX_STATION_TEXT: usize = 300;

/// A link is left out if there would be less space than this for the title
const MIN_TITLE_LENGTH: usize = 20;

const BEFORE_ARTWORK: &str = "<h2><u>Now Playing</u></h2><table><tr><td>";

pub async fn render(lookup: &dyn Lookup, now_playing: &NowPlaying, max_length: usize) -> String {
    let Some(after_artwork) = render_text(now_playing, max_length.saturating_sub(length(BEFORE_ARTWORK))) else {
        warn!(max_length, "no space for the Now Playing message");
        return String::new();
    };
    let budget = max_length - length(BEFORE_ARTWORK) - length(&after_artwork);
    let artwork = render_artwork(lookup, &now_playing.track.path, budget)
        .await
        .unwrap_or_default();
    format!("{BEFORE_ARTWORK}{artwork}{after_artwork}")
}

pub fn render_station(station: &Station, title: Option<&str>) -> String {
    let row = |text: &str| format!("<tr><td>{}</td></tr>", escape(&truncate(text, MAX_STATION_TEXT)));
    let title = title.map(row).unwrap_or_default();
    let genre = Some(&station.genre).filter(|genre| !genre.is_empty());
    let genre = genre.map(|genre| row(genre)).unwrap_or_default();
    let name = escape(&truncate(&station.name, MAX_STATION_TEXT));
    format!("<h2><u>Now Playing</u></h2><table><tr><td><b>Internet Radio:</b> {name}</td></tr>{title}{genre}</table>")
}

/// Everything after the artwork. The title is shortened if necessary, None means that even that isn't enough.
fn render_text(now_playing: &NowPlaying, max_length: usize) -> Option<String> {
    let title = &now_playing.track.human;
    let title_length = title.chars().count();

    // The largest limit for the title which results in an acceptable length
    let largest_fit = |with_link: bool| {
        // An ellipsis may take more space than what it replaces, so the search below could miss this
        let html = text_html(now_playing, title, with_link);
        if length(&html) <= max_length {
            return Some((title_length, html));
        }
        let (mut low, mut high) = (1, title_length.clamp(1, max_length.max(1)));
        let mut best = None;
        while low <= high {
            let limit = low + (high - low) / 2;
            let html = text_html(now_playing, &truncate(title, limit), with_link);
            if length(&html) <= max_length {
                best = Some((limit, html));
                low = limit + 1;
            } else {
                high = limit - 1;
            }
        }
        best
    };

    largest_fit(true)
        .filter(|(limit, _)| *limit >= title_length.min(MIN_TITLE_LENGTH))
        .or_else(|| largest_fit(false))
        .map(|(_, html)| html)
}

fn text_html(now_playing: &NowPlaying, title: &str, with_link: bool) -> String {
    let path = &now_playing.track.path;
    let mut link = escape(title);
    if with_link {
        let url = if is_url(path) {
            escape(path)
        } else {
            let query: String = url::form_urlencoded::byte_serialize(title.as_bytes()).collect();
            escape(&format!("https://youtube.com/search?q={query}"))
        };
        link = format!("<a href=\"{url}\">{link}</a>");
    }
    let status = if now_playing.radio {
        "<b>Radio</b> Mode: <b>Enabled</b>".to_owned()
    } else {
        format!("<b>{}</b> songs queued", now_playing.queued)
    };
    format!("</td><td><table><tr><td>{link}</td></tr><tr><td>{status}</td></tr></table></td></tr></table>")
}

/// An `<img>` of at most `budget` characters. Artwork is optional, so all failures are merely logged.
async fn render_artwork(lookup: &dyn Lookup, path: &str, budget: usize) -> Option<String> {
    let remote = if is_url(path) {
        match timeout(THUMBNAIL_TIMEOUT, lookup.thumbnail(path)).await {
            Ok(Ok(image)) => Some(image),
            Ok(Err(error)) => {
                debug!(path, %error, "no thumbnail");
                return None;
            }
            Err(_) => {
                warn!(path, "timed out while waiting for a thumbnail");
                return None;
            }
        }
    } else {
        None
    };

    let local = PathBuf::from(path);
    let result = spawn_blocking(move || {
        let image = match remote {
            Some(image) => image,
            None => artwork::find_local(&local)?,
        };
        artwork::to_html(&image, budget)
    });
    match result.await {
        Ok(Ok(html)) => Some(html),
        Ok(Err(error)) => {
            debug!(path, error = format!("{error:#}"), "no artwork");
            None
        }
        Err(error) => {
            warn!(path, %error, "generating artwork failed");
            None
        }
    }
}
