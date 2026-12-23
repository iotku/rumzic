//! Plays the tracks of a queue one after another.

mod actor;
mod list;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot, watch};

use crate::types::{Announcer, Catalog, Playback, QueueItem, Skipped, StreamFactory, Track, UserError};
use actor::{Actor, Command};

/// Everyone waits for the reply to their command, so there are never more than a few.
const COMMAND_BUFFER: usize = 32;

pub struct Dependencies {
    pub streams: Arc<dyn StreamFactory>,
    pub catalog: Arc<dyn Catalog>,
    pub announcer: Arc<dyn Announcer>,
}

/// Handle for the task which owns all playback state.
#[derive(Clone)]
pub struct Player {
    commands: mpsc::Sender<Command>,
    volume: watch::Receiver<f32>,
}

impl Player {
    /// Starts the task with `tracks` queued, without playing them.
    pub fn spawn(dependencies: Dependencies, volume: f32, tracks: Vec<Track>) -> Player {
        let (commands, receiver) = mpsc::channel(COMMAND_BUFFER);
        let (volume_sender, volume) = watch::channel(volume);
        tokio::spawn(Actor::new(dependencies, volume_sender, tracks).run(receiver));
        Player { commands, volume }
    }

    /// Stops the current stream because the connection was lost, remembering whether something was playing. Until
    /// `reconnected` the queue may be changed, but nothing is played.
    pub async fn disconnected(&self) {
        self.request(Command::Disconnected).await;
    }

    /// Undoes `disconnected`, beginning the interrupted track again if there was one.
    pub async fn reconnected(&self) {
        self.request(Command::Reconnected).await;
    }

    /// Stops playback for good and returns the tracks which haven't finished playing.
    pub async fn shutdown(&self) -> Vec<Track> {
        self.request(Command::Shutdown).await.unwrap_or_default()
    }

    /// Waits until the command was carried out. None if it wasn't, because the player has been shut down.
    async fn request<T>(&self, command: impl FnOnce(oneshot::Sender<T>) -> Command) -> Option<T> {
        let (reply, receiver) = oneshot::channel();
        self.commands.send(command(reply)).await.ok()?;
        receiver.await.ok()
    }
}

#[async_trait]
impl Playback for Player {
    async fn resume(&self) {
        self.request(Command::Resume).await;
    }

    async fn enqueue(&self, tracks: Vec<Track>) {
        self.request(|reply| Command::Enqueue(tracks, reply)).await;
    }

    async fn enqueue_next(&self, track: Track) {
        self.request(|reply| Command::EnqueueNext(track, reply)).await;
    }

    async fn play_now(&self, track: Track) {
        self.request(|reply| Command::PlayNow(track, reply)).await;
    }

    async fn skip(&self, amount: usize) -> Skipped {
        self.request(|reply| Command::Skip(amount, reply))
            .await
            .unwrap_or(Skipped {
                skipped: 0,
                available: 0,
            })
    }

    async fn stop(&self) {
        self.request(Command::Stop).await;
    }

    async fn enable_radio(&self) -> Result<(), UserError> {
        self.request(Command::EnableRadio)
            .await
            .unwrap_or_else(|| Err(UserError::new("the player has been shut down")))
    }

    async fn disable_radio(&self) -> bool {
        self.request(Command::DisableRadio).await.unwrap_or_default()
    }

    async fn remaining(&self) -> Vec<QueueItem> {
        self.request(Command::Remaining).await.unwrap_or_default()
    }

    async fn volume(&self) -> f32 {
        *self.volume.borrow()
    }

    async fn set_volume(&self, volume: f32) {
        self.request(|reply| Command::SetVolume(volume, reply)).await;
    }
}
