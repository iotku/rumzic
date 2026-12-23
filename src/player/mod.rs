//! Plays the tracks of a queue one after another.

use std::sync::Arc;

use async_trait::async_trait;

use crate::types::{Announcer, Catalog, Playback, QueueItem, Skipped, StreamFactory, Track, UserError};

pub struct Dependencies {
    pub streams: Arc<dyn StreamFactory>,
    pub catalog: Arc<dyn Catalog>,
    pub announcer: Arc<dyn Announcer>,
}

/// Handle for the task which owns all playback state.
#[derive(Clone)]
pub struct Player {}

impl Player {
    /// Starts the task with `tracks` queued, without playing them.
    pub fn spawn(_dependencies: Dependencies, _volume: f32, _tracks: Vec<Track>) -> Player {
        todo!()
    }

    /// Stops the current stream because the connection was lost, remembering whether something was playing. Until
    /// `reconnected` the queue may be changed, but nothing is played.
    pub async fn disconnected(&self) {
        todo!()
    }

    /// Undoes `disconnected`, beginning the interrupted track again if there was one.
    pub async fn reconnected(&self) {
        todo!()
    }

    /// Stops playback for good and returns the tracks which haven't finished playing.
    pub async fn shutdown(&self) -> Vec<Track> {
        todo!()
    }
}

#[async_trait]
impl Playback for Player {
    async fn resume(&self) {
        todo!()
    }
    async fn enqueue(&self, _tracks: Vec<Track>) {
        todo!()
    }
    async fn enqueue_next(&self, _track: Track) {
        todo!()
    }
    async fn play_now(&self, _track: Track) {
        todo!()
    }
    async fn skip(&self, _amount: usize) -> Skipped {
        todo!()
    }
    async fn stop(&self) {
        todo!()
    }
    async fn enable_radio(&self) -> Result<(), UserError> {
        todo!()
    }
    async fn disable_radio(&self) -> bool {
        todo!()
    }
    async fn remaining(&self) -> Vec<QueueItem> {
        todo!()
    }
    async fn volume(&self) -> f32 {
        todo!()
    }
    async fn set_volume(&self, _volume: f32) {
        todo!()
    }
}
