//! Turns tracks into Opus packets, using ffmpeg and yt-dlp.

use std::sync::Arc;

use tokio::sync::oneshot;

use crate::types::{AudioSink, Lookup, StreamControl, StreamEnd, StreamFactory, Track, UserError};

/// Plays tracks through a `AudioSink`.
pub struct Streams {
    pub sink: Arc<dyn AudioSink>,
    /// The whitelist may have changed since a track was added, so it's checked again before playing
    pub lookup: Arc<dyn Lookup>,
}

impl StreamFactory for Streams {
    fn start(
        &self,
        _track: &Track,
        _volume: f32,
        _ended: oneshot::Sender<StreamEnd>,
    ) -> Result<Box<dyn StreamControl>, UserError> {
        todo!()
    }
}
