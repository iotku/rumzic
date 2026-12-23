//! Types and traits shared between modules, so each of them can be tested without the others.

use std::time::Duration;

use async_trait::async_trait;
use image::DynamicImage;
use tokio::sync::oneshot;

/// Identifies a user for as long as they're connected.
pub type SessionId = u32;

/// Something which can be played.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Track {
    /// Filesystem path or URL
    pub path: String,
    /// "Human friendly" title. Plain text, so it must be escaped before being sent as HTML.
    pub human: String,
}

/// Identifies an entry of the queue, which unlike its position never changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TrackId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueItem {
    pub id: TrackId,
    pub track: Track,
}

/// What a skip did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Skipped {
    /// How many tracks were skipped
    pub skipped: usize,
    /// How many tracks there were to skip to
    pub available: usize,
}

/// Failures which are shown to users. Messages are plain text.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct UserError(pub String);

impl UserError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

// ---------------------------------------------------------------- audio

/// How a stream ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamEnd {
    /// How much audio was sent
    pub played: Duration,
    /// Why it ended early, if it did. Plain text, suitable for logs.
    pub error: Option<String>,
}

/// Starts playing tracks. Implemented by `audio`.
pub trait StreamFactory: Send + Sync {
    /// Starts playing `track`. `ended` fires exactly once when the stream has ended for whatever reason, including
    /// `StreamControl::stop`, unless this returns an error. Must be called from within a tokio runtime and not block.
    fn start(
        &self,
        track: &Track,
        volume: f32,
        ended: oneshot::Sender<StreamEnd>,
    ) -> Result<Box<dyn StreamControl>, UserError>;
}

/// A stream which is currently playing. Dropping it stops the stream as well.
#[async_trait]
pub trait StreamControl: Send + Sync {
    /// 0.0 to 1.0, applies to audio which hasn't been sent yet.
    fn set_volume(&self, volume: f32);

    /// Stops playback. Once this returns the stream won't send any more audio, and its processes have been killed.
    async fn stop(self: Box<Self>);
}

/// Where encoded audio goes. Implemented by `mumble::Client`.
pub trait AudioSink: Send + Sync {
    /// Queues an Opus packet with `duration` of audio (a multiple of 10ms), `last` marks the end of a stream. Never
    /// blocks: packets are dropped if there is no connection or it can't keep up.
    fn send_audio(&self, opus: Vec<u8>, duration: Duration, last: bool);

    /// The server's bandwidth limit in bits per second, including overhead. None if unknown.
    fn max_bandwidth(&self) -> Option<u32>;
}

// ---------------------------------------------------------------- player

/// Controls playback. Implemented by `player::Player`, whose tests define the exact behavior.
#[async_trait]
pub trait Playback: Send + Sync {
    /// Plays the current track, or the one after it if that has already finished. Does nothing during playback.
    async fn resume(&self);
    /// Adds tracks to the end of the queue and starts playback if necessary.
    async fn enqueue(&self, tracks: Vec<Track>);
    /// Adds a track to be played after the current one, without starting playback.
    async fn enqueue_next(&self, track: Track);
    /// Replaces the current track.
    async fn play_now(&self, track: Track);
    /// Moves ahead by `amount` tracks, or just one if there are less than that.
    async fn skip(&self, amount: usize) -> Skipped;
    /// Ends playback and radio mode.
    async fn stop(&self);
    /// Keeps playing random tracks whenever the queue runs out. Fails if there are none.
    async fn enable_radio(&self) -> Result<(), UserError>;
    /// Returns whether radio mode was enabled before.
    async fn disable_radio(&self) -> bool;
    /// The tracks which haven't finished playing, beginning with the current one.
    async fn remaining(&self) -> Vec<QueueItem>;
    async fn volume(&self) -> f32;
    async fn set_volume(&self, volume: f32);
}

/// What the "Now Playing" message is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NowPlaying {
    pub track: Track,
    pub radio: bool,
    /// Tracks which haven't finished playing, including this one
    pub queued: usize,
}

/// Tells users what the player is doing. Implemented by `app`.
#[async_trait]
pub trait Announcer: Send + Sync {
    /// Sends HTML to the channel. Never blocks.
    fn say(&self, html: String);
    /// Sets the bot's own comment to HTML. Never blocks.
    fn set_comment(&self, html: String);
    /// Renders the "Now Playing" message including artwork, which may take several seconds.
    async fn render(&self, now_playing: &NowPlaying) -> String;
}

// ---------------------------------------------------------------- tracks

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchResults {
    /// Plain text such as `#12 | Artist - Title (Album)`
    pub rows: Vec<String>,
    /// Whether there were more than `MAX_SEARCH_RESULTS`
    pub has_more: bool,
}

pub const MAX_SEARCH_RESULTS: usize = 25;

/// The local tracks. Without a usable database all of these are empty rather than errors. Implemented by `library`.
pub trait Catalog: Send + Sync {
    /// Up to `amount` different random tracks.
    fn random(&self, amount: usize) -> Result<Vec<Track>, UserError>;
    /// None if there is no such track.
    fn by_id(&self, id: i64) -> Result<Option<Track>, UserError>;
    /// Finds tracks whose "artist title" contains `query`, ignoring case.
    fn search(&self, query: &str) -> Result<SearchResults, UserError>;
}

/// Looks up tracks on the internet. Implemented by `ytdlp`.
#[async_trait]
pub trait Lookup: Send + Sync {
    /// Whether the whitelist allows playing `url`.
    fn is_allowed(&self, url: &str) -> bool;
    /// The title for a URL, or an error if there's nothing playable. Callers must check `is_allowed` first.
    async fn title(&self, url: &str) -> Result<String, UserError>;
    /// The URL of the first YouTube result.
    async fn search(&self, query: &str) -> Result<String, UserError>;
    async fn thumbnail(&self, url: &str) -> Result<DynamicImage, UserError>;
}

// ---------------------------------------------------------------- server

/// What chat commands need from the Mumble server. Implemented by `mumble::Client`. None of these block.
pub trait Server: Send + Sync {
    /// Empty while disconnected.
    fn own_name(&self) -> String;
    /// SHA-1 hash of the bot's certificate as known by the server, empty if it has none.
    fn own_hash(&self) -> String;
    /// Sends HTML to the current channel.
    fn say(&self, html: String);
    /// Sends HTML to a single user.
    fn tell(&self, username: &str, html: String);
    /// Asks to be moved to the channel `username` is in.
    fn follow(&self, username: &str);
    /// Sends audio directly to a user, no matter which channel they're in.
    fn add_target(&self, username: &str);
    fn remove_target(&self, username: &str);
    /// Sends the current list of targets again.
    fn refresh_targets(&self);
}

/// Commands which concern the bot as a whole. Implemented by `app`.
#[async_trait]
pub trait Admin: Send + Sync {
    /// Writes volume and channel to the configuration database.
    async fn save_config(&self) -> Result<(), UserError>;
    /// Loads the whitelist and library again. Returns a plain text message for the user.
    async fn reload(&self) -> Result<String, UserError>;
}
