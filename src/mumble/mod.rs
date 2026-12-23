//! Connection to a Mumble server.

use std::path::PathBuf;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::types::{AudioSink, Server, SessionId};

#[derive(Clone, Debug, Default)]
pub enum Verification {
    /// Certificate must be valid according to the system's roots
    #[default]
    System,
    /// Certificate must have this SHA-256 fingerprint, nothing else is checked
    Pinned([u8; 32]),
    /// Accept anything
    Insecure,
}

#[derive(Clone, Debug)]
pub struct Options {
    /// `host`, `host:port`, `1.2.3.4:port`, `[::1]:port` or `::1`. The port defaults to 64738.
    pub server: String,
    pub username: String,
    pub password: Option<String>,
    /// PEM files with the client certificate and its key. The key may be in the same file.
    pub certificate: Option<PathBuf>,
    pub key: Option<PathBuf>,
    pub verification: Verification,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Users and channels are known, everything may be used now.
    Connected,
    Text {
        sender: String,
        /// As received, so it may contain HTML
        message: String,
        /// Sent to the bot itself, rather than to a channel or a tree of channels
        private: bool,
    },
}

/// Why a session has ended.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Disconnect {
    /// The server refused us and will do so again (wrong password, name in use, banned...)
    #[error("rejected by server: {0}")]
    Rejected(String),
    /// Refused for now, trying again may help (server full)
    #[error("server is not available: {0}")]
    Unavailable(String),
    #[error("kicked: {0}")]
    Kicked(String),
    #[error("banned: {0}")]
    Banned(String),
    /// Could not connect, or lost the connection
    #[error("connection failed: {0}")]
    Lost(String),
    /// `Client::disconnect` was called
    #[error("disconnected")]
    Closed,
}

/// Limits announced by the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Longest text message in characters
    pub message_length: usize,
    /// Longest text message including embedded images. 0 means unlimited.
    pub image_message_length: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            message_length: 5000,
            image_message_length: 131_072,
        }
    }
}

/// Handle for the connection. It stays valid across reconnects, everything sent while disconnected is dropped.
#[derive(Clone)]
pub struct Client {}

impl Client {
    /// Reads the certificates, but doesn't connect yet. Must be called from within a tokio runtime.
    pub fn new(_options: Options) -> anyhow::Result<(Client, mpsc::Receiver<Event>)> {
        todo!()
    }

    /// Runs a single session: connects, sends `Event::Connected` and returns once disconnected.
    /// `connect_timeout` applies to everything before `Event::Connected`.
    pub async fn run(&self, _connect_timeout: Duration) -> Disconnect {
        todo!()
    }

    /// Ends the current session after giving messages already being sent a moment to go out.
    pub async fn disconnect(&self) {
        todo!()
    }

    pub fn is_connected(&self) -> bool {
        todo!()
    }

    pub fn limits(&self) -> Limits {
        todo!()
    }

    /// Sets the bot's own comment to HTML. Queued and rate limited like messages.
    pub fn set_comment(&self, _html: String) {
        todo!()
    }

    /// Names of the channels leading from (but excluding) the root to the one the bot is in. None if disconnected.
    pub fn channel_path(&self) -> Option<Vec<String>> {
        todo!()
    }

    /// Like `channel_path`, but remembers the last one after losing the connection. None if never connected.
    pub fn last_channel_path(&self) -> Option<Vec<String>> {
        todo!()
    }

    /// Asks to be moved to the channel with this path. Returns false if there is none.
    pub fn join(&self, _path: &[String]) -> bool {
        todo!()
    }

    pub fn session_of(&self, _username: &str) -> Option<SessionId> {
        todo!()
    }
}

impl AudioSink for Client {
    fn send_audio(&self, _opus: Vec<u8>, _duration: Duration, _last: bool) {
        todo!()
    }
    fn max_bandwidth(&self) -> Option<u32> {
        todo!()
    }
}

impl Server for Client {
    fn own_name(&self) -> String {
        todo!()
    }
    fn own_hash(&self) -> String {
        todo!()
    }
    fn say(&self, _html: String) {
        todo!()
    }
    fn tell(&self, _username: &str, _html: String) {
        todo!()
    }
    fn follow(&self, _username: &str) {
        todo!()
    }
    fn add_target(&self, _username: &str) {
        todo!()
    }
    fn remove_target(&self, _username: &str) {
        todo!()
    }
    fn refresh_targets(&self) {
        todo!()
    }
}
