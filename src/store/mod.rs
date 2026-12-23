//! What the bot remembers between runs. Compatible with the files written by mumzic.

use std::path::Path;

use crate::types::Track;

/// Used for servers we haven't seen before.
pub const DEFAULT_MEDIA_DB: &str = "./media.db";

/// Configuration of a single server.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// As given by the user, not normalized
    pub hostname: String,
    pub volume: f32,
    /// Prefix for commands in channel chat
    pub prefix: String,
    /// Raw `LastChannel` value, see `channel_path`
    pub channel: String,
    /// Path to the database of local tracks
    pub media_db: String,
    /// Most lines to show before more/less
    pub max_lines: usize,
}

impl Config {
    /// Names of the channels leading from (but excluding) the root to the last one, or None if there is none.
    pub fn channel_path(&self) -> Option<Vec<String>> {
        todo!()
    }
    pub fn set_channel_path(&mut self, _path: &[String]) {
        todo!()
    }
}

/// `config.db`
pub struct ConfigStore {}

impl ConfigStore {
    /// Opens `config.db` inside of `dir`, creating both as necessary.
    pub fn open(_dir: &Path) -> anyhow::Result<ConfigStore> {
        todo!()
    }
    /// Creates a default configuration for servers we haven't seen before.
    pub fn load(&self, _hostname: &str) -> anyhow::Result<Config> {
        todo!()
    }
    pub fn save(&self, _config: &Config) -> anyhow::Result<()> {
        todo!()
    }
}

/// Writes `playlists/<hostname>` inside of `dir`.
pub fn save_playlist(_dir: &Path, _hostname: &str, _tracks: &[Track]) -> anyhow::Result<()> {
    todo!()
}

/// Empty if there is no saved playlist.
pub fn load_playlist(_dir: &Path, _hostname: &str) -> anyhow::Result<Vec<Track>> {
    todo!()
}
