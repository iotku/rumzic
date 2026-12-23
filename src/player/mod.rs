//! Plays the tracks of a queue one after another.

mod actor;
mod list;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot, watch};

use crate::types::{
    Announcer, Catalog, Playback, PlayerState, Position, QueueItem, Skipped, Station, StreamFactory, Track, TrackId,
    UserError,
};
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
    state: watch::Receiver<Arc<PlayerState>>,
}

impl Player {
    /// Starts the task with `tracks` queued, without playing them.
    pub fn spawn(dependencies: Dependencies, volume: f32, tracks: Vec<Track>) -> Player {
        let (commands, receiver) = mpsc::channel(COMMAND_BUFFER);
        let (volume_sender, volume) = watch::channel(volume);
        let (actor, state) = Actor::new(dependencies, volume_sender, tracks);
        tokio::spawn(actor.run(receiver));
        Player {
            commands,
            volume,
            state,
        }
    }

    /// Changes whenever anything about the player does, except for the position within a track.
    pub fn state(&self) -> watch::Receiver<Arc<PlayerState>> {
        self.state.clone()
    }

    /// Adds as many tracks as there's space for, and returns how many that were. Unlike the functions of `Playback`
    /// this doesn't end internet radio, unless the tracks are to be played now.
    pub async fn add(&self, tracks: Vec<Track>, position: Position) -> usize {
        self.request(|reply| Command::Add(tracks, position, reply))
            .await
            .unwrap_or_default()
    }

    /// Continues with the next track if this includes the current one.
    pub async fn remove(&self, ids: HashSet<TrackId>) {
        self.request(|reply| Command::Remove(ids, reply)).await;
    }

    /// Removes everything except for the track which is playing.
    pub async fn clear(&self) {
        self.request(Command::Clear).await;
    }

    /// Moves tracks in front of another one, or to the end.
    pub async fn move_before(&self, ids: HashSet<TrackId>, before: Option<TrackId>) {
        self.request(|reply| Command::Move(ids, before, reply)).await;
    }

    /// Plays a track of the queue in place of the current one. Returns whether it exists.
    pub async fn jump_to(&self, id: TrackId) -> bool {
        self.request(|reply| Command::JumpTo(id, reply))
            .await
            .unwrap_or_default()
    }

    /// Plays a station until it's stopped or something else is played. The queue is kept.
    pub async fn play_station(&self, station: Station) -> Result<(), UserError> {
        self.request(|reply| Command::PlayStation(station, reply))
            .await
            .unwrap_or_else(|| Err(UserError::new("the player has been shut down")))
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
