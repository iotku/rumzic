//! Turns tracks into Opus packets, using ffmpeg and yt-dlp.
//!
//! Each stream consists of
//! - ffmpeg, and yt-dlp piped directly into it for URLs (`process`)
//! - a task which reads the decoded audio, and finally cleans everything up (`stream`)
//! - a thread which encodes and sends that audio in real time (`pacer`, `encoder`)

mod encoder;
mod feed;
mod pacer;
mod preload;
mod process;
mod stream;
#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{oneshot, watch};

use crate::types::{AudioSink, Lookup, Station, StreamControl, StreamEnd, StreamFactory, Track, UserError};
use crate::ytdlp;
use preload::Preload;
use process::Source;

/// Plays tracks through a `AudioSink`.
pub struct Streams {
    pub sink: Arc<dyn AudioSink>,
    /// The whitelist may have changed since a track was added, so it's checked again before playing
    pub lookup: Arc<dyn Lookup>,
    preload: Mutex<Option<Preload>>,
    /// For stations. None if there's no usable TLS setup, which shouldn't prevent the bot from playing anything else.
    client: Option<reqwest::Client>,
}

impl Streams {
    pub fn new(sink: Arc<dyn AudioSink>, lookup: Arc<dyn Lookup>) -> Streams {
        let client = feed::client()
            .inspect_err(|error| tracing::error!("internet radio is unavailable: {error}"))
            .ok();
        Streams {
            sink,
            lookup,
            preload: Mutex::default(),
            client,
        }
    }

    fn preload(&self) -> MutexGuard<'_, Option<Preload>> {
        self.preload.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stream(
        &self,
        source: Source,
        volume: f32,
        ended: oneshot::Sender<StreamEnd>,
    ) -> Result<Box<dyn StreamControl>, UserError> {
        let stream = stream::start(source, self.sink.clone(), volume, stream::STALL_TIMEOUT, ended)?;
        Ok(Box::new(stream))
    }
}

impl StreamFactory for Streams {
    fn start(
        &self,
        track: &Track,
        volume: f32,
        ended: oneshot::Sender<StreamEnd>,
    ) -> Result<Box<dyn StreamControl>, UserError> {
        let source = if ytdlp::is_url(&track.path) {
            let source = remote_source(&*self.lookup, &track.path)?;
            let preload = self.preload().take_if(|preload| preload.path == track.path);
            preload.and_then(Preload::take).map_or(source, Source::Download)
        } else {
            local_source(&track.path)?
        };
        self.stream(source, volume, ended)
    }

    fn start_station(
        &self,
        station: &Station,
        volume: f32,
        ended: oneshot::Sender<StreamEnd>,
        title: watch::Sender<Option<String>>,
    ) -> Result<Box<dyn StreamControl>, UserError> {
        let source = if station.use_ytdlp {
            remote_source(&*self.lookup, &station.url)?
        } else {
            let url = reqwest::Url::parse(&station.url).map_err(|_| UserError::new("invalid address"))?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err(UserError::new("not a HTTP address"));
            }
            if url.path().to_ascii_lowercase().ends_with(".m3u8") {
                Source::Hls(url.into())
            } else {
                Source::Station(feed::Station {
                    client: self
                        .client
                        .clone()
                        .ok_or_else(|| UserError::new("internet radio is unavailable"))?,
                    url: url.into(),
                    title,
                })
            }
        };
        self.stream(source, volume, ended)
    }

    fn preload(&self, track: Option<&Track>) {
        let mut preload = self.preload();
        *preload = None; // ends the previous one first
        // Without a known length it may be a live stream
        let Some(track) = track.filter(|track| {
            track.duration.is_some_and(|duration| duration <= MAX_PRELOAD)
                && ytdlp::is_url(&track.path)
                && self.lookup.is_allowed(&track.path)
        }) else {
            return;
        };
        match Preload::start(track.path.clone(), "yt-dlp", &ytdlp::stream_args(&track.path)) {
            Ok(new) => {
                tracing::debug!(path = track.path, "downloading the next track");
                *preload = Some(new);
            }
            Err(error) => tracing::warn!("Can't download the next track in advance: {error}"),
        }
    }
}

/// Longer tracks are likely too large
const MAX_PRELOAD: Duration = Duration::from_secs(2 * 60 * 60);

fn remote_source(lookup: &dyn Lookup, url: &str) -> Result<Source, UserError> {
    if !lookup.is_allowed(url) {
        return Err(UserError::new("URL doesn't meet whitelist"));
    }
    Ok(Source::Command {
        program: "yt-dlp".into(),
        args: ytdlp::stream_args(url),
    })
}

fn local_source(path: &str) -> Result<Source, UserError> {
    match std::fs::metadata(Path::new(path)) {
        Ok(metadata) if !metadata.is_dir() => Ok(Source::File(path.to_owned())),
        _ => Err(UserError::new("file not found")),
    }
}
