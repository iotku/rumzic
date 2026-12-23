//! Turns tracks into Opus packets, using ffmpeg and yt-dlp.
//!
//! Each stream consists of
//! - ffmpeg, and yt-dlp piped directly into it for URLs (`process`)
//! - a task which reads the decoded audio, and finally cleans everything up (`stream`)
//! - a thread which encodes and sends that audio in real time (`pacer`, `encoder`)

mod encoder;
mod pacer;
mod process;
mod stream;
#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::Arc;

use tokio::sync::oneshot;

use crate::types::{AudioSink, Lookup, StreamControl, StreamEnd, StreamFactory, Track, UserError};
use crate::ytdlp;
use process::Source;

/// Plays tracks through a `AudioSink`.
pub struct Streams {
    pub sink: Arc<dyn AudioSink>,
    /// The whitelist may have changed since a track was added, so it's checked again before playing
    pub lookup: Arc<dyn Lookup>,
}

impl StreamFactory for Streams {
    fn start(
        &self,
        track: &Track,
        volume: f32,
        ended: oneshot::Sender<StreamEnd>,
    ) -> Result<Box<dyn StreamControl>, UserError> {
        let source = if ytdlp::is_url(&track.path) {
            remote_source(&*self.lookup, &track.path)?
        } else {
            local_source(&track.path)?
        };
        let stream = stream::start(source, self.sink.clone(), volume, stream::STALL_TIMEOUT, ended)?;
        Ok(Box::new(stream))
    }
}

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
