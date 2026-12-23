//! Chat commands and the messages sent in response.

use std::sync::Arc;

use crate::types::{Admin, Catalog, Lookup, NowPlaying, Playback, Server};

pub struct Dependencies {
    pub server: Arc<dyn Server>,
    pub playback: Arc<dyn Playback>,
    pub catalog: Arc<dyn Catalog>,
    pub lookup: Arc<dyn Lookup>,
    pub admin: Arc<dyn Admin>,
}

/// Runs the commands sent by users in the order they've been received.
pub struct Dispatcher {}

impl Dispatcher {
    /// Must be called from within a tokio runtime.
    pub fn new(_dependencies: Dependencies, _prefix: String, _max_lines: usize) -> Dispatcher {
        todo!()
    }

    /// Runs the command contained in `message` (as received, so it may contain HTML), if there is any. Doesn't wait
    /// for the command to complete.
    pub fn dispatch(&self, _sender: &str, _message: &str, _private: bool) {
        todo!()
    }
}

/// Renders the "Now Playing" message with artwork, in at most `max_length` characters. May take several seconds.
pub async fn render_now_playing(_lookup: &dyn Lookup, _now_playing: &NowPlaying, _max_length: usize) -> String {
    todo!()
}
