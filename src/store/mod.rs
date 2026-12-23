//! What the bot remembers between runs. Compatible with the files written by mumzic.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, bail};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::types::Track;

/// Used for servers we haven't seen before.
pub const DEFAULT_MEDIA_DB: &str = "./media.db";

const DEFAULT_VOLUME: f32 = 0.3;
const DEFAULT_PREFIX: &str = "!";
const DEFAULT_MAX_LINES: usize = 5;

/// Directory for playlists, inside of the data directory
const PLAYLISTS: &str = "playlists";

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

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
        if self.channel.is_empty() {
            return None;
        }
        // Older versions only saved the name of the channel
        Some(serde_json::from_str(&self.channel).unwrap_or_else(|_| vec![self.channel.clone()]))
    }

    pub fn set_channel_path(&mut self, path: &[String]) {
        self.channel = serde_json::Value::from(path).to_string();
    }

    fn new(hostname: &str) -> Config {
        Config {
            hostname: hostname.to_owned(),
            volume: DEFAULT_VOLUME,
            prefix: DEFAULT_PREFIX.to_owned(),
            channel: String::new(),
            media_db: DEFAULT_MEDIA_DB.to_owned(),
            max_lines: DEFAULT_MAX_LINES,
        }
    }

    /// Falls back to defaults for values which aren't usable, as SQLite doesn't enforce types.
    fn from_row(hostname: &str, row: &Row) -> rusqlite::Result<Config> {
        let defaults = Config::new(hostname);
        // NULL is possible after the migration
        let max_lines = number(row.get_ref("MaxLines")?).map_or(defaults.max_lines, |lines| lines as usize);
        Ok(Config {
            hostname: defaults.hostname,
            volume: valid_volume(number(row.get_ref("VolumeLevel")?).map_or(f32::NAN, |volume| volume as f32)),
            prefix: text(row.get_ref("CmdPrefix")?).unwrap_or(defaults.prefix),
            channel: text(row.get_ref("LastChannel")?).unwrap_or(defaults.channel),
            media_db: text(row.get_ref("SongDB")?).unwrap_or(defaults.media_db),
            max_lines: max_lines.max(1),
        })
    }
}

fn number(value: ValueRef) -> Option<f64> {
    match value {
        ValueRef::Integer(number) => Some(number as f64),
        ValueRef::Real(number) => Some(number),
        ValueRef::Text(text) => str::from_utf8(text).ok()?.trim().parse().ok(),
        _ => None,
    }
}

fn text(value: ValueRef) -> Option<String> {
    match value {
        ValueRef::Null => None,
        ValueRef::Integer(number) => Some(number.to_string()),
        ValueRef::Real(number) => Some(number.to_string()),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
    }
}

fn valid_volume(volume: f32) -> f32 {
    let valid = if volume.is_nan() {
        DEFAULT_VOLUME
    } else {
        volume.clamp(0.01, 1.0)
    };
    if valid != volume {
        warn!("Volume {volume} is out of range, using {valid}");
    }
    valid
}

/// `config.db`
pub struct ConfigStore {
    db: Mutex<Connection>,
}

impl ConfigStore {
    /// Opens `config.db` inside of `dir`, creating both as necessary.
    pub fn open(dir: &Path) -> anyhow::Result<ConfigStore> {
        create_dir(dir)?;
        let path = dir.join("config.db");
        let db = prepare(&path).with_context(|| format!("could not open {}", path.display()))?;
        Ok(ConfigStore { db: Mutex::new(db) })
    }

    /// Creates a default configuration for servers we haven't seen before.
    pub fn load(&self, hostname: &str) -> anyhow::Result<Config> {
        let db = self.db();
        let existing = db
            .query_row(
                "SELECT VolumeLevel, LastChannel, CmdPrefix, SongDB, MaxLines FROM config WHERE Hostname = ?",
                [hostname],
                |row| Config::from_row(hostname, row),
            )
            .optional()
            .context("loading config")?;
        if let Some(config) = existing {
            return Ok(config);
        }
        let config = Config::new(hostname);
        insert(&db, &config).context("creating config")?;
        Ok(config)
    }

    pub fn save(&self, config: &Config) -> anyhow::Result<()> {
        info!("Writing configuration to disk");
        self.try_save(config).context("saving config")
    }

    fn try_save(&self, config: &Config) -> rusqlite::Result<()> {
        let mut db = self.db();
        let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = transaction.execute(
            "UPDATE config SET VolumeLevel = ?, LastChannel = ?, CmdPrefix = ?, MaxLines = ? WHERE Hostname = ?",
            params![
                f64::from(valid_volume(config.volume)),
                config.channel,
                config.prefix,
                max_lines(config),
                config.hostname
            ],
        )?;
        if updated == 0 {
            insert(&transaction, config)?;
        }
        transaction.commit()
    }

    /// A panic elsewhere can't leave the connection in a bad state, as unfinished transactions are rolled back.
    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn max_lines(config: &Config) -> i64 {
    i64::try_from(config.max_lines).unwrap_or(i64::MAX).max(1)
}

fn insert(db: &Connection, config: &Config) -> rusqlite::Result<usize> {
    db.execute(
        "INSERT INTO config (Hostname, VolumeLevel, LastChannel, CmdPrefix, SongDB, MaxLines) VALUES (?, ?, ?, ?, ?, ?)",
        params![
            config.hostname,
            f64::from(valid_volume(config.volume)),
            config.channel,
            config.prefix,
            config.media_db,
            max_lines(config)
        ],
    )
}

/// Brings a new, empty or outdated configuration database up to the current schema.
fn prepare(path: &Path) -> rusqlite::Result<Connection> {
    let mut db = Connection::open(path)?;
    db.busy_timeout(BUSY_TIMEOUT)?;
    if has_max_lines(&db)? {
        return Ok(db);
    }

    // Another bot may be doing the same, so check again once nobody else can write
    let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute_batch(
        r#"CREATE TABLE IF NOT EXISTS "config" (
            "Hostname" TEXT NOT NULL,
            "VolumeLevel" REAL NOT NULL,
            "LastChannel" TEXT NOT NULL,
            "CmdPrefix" TEXT NOT NULL,
            "SongDB" TEXT NOT NULL,
            "MaxLines" INTEGER NOT NULL DEFAULT 5
        )"#,
    )?;
    if !has_max_lines(&transaction)? {
        transaction.execute_batch("ALTER TABLE config ADD COLUMN MaxLines INTEGER DEFAULT 5")?;
        info!("Config Migration: Added MaxLines column to config.");
    }
    transaction.commit()?;
    Ok(db)
}

fn has_max_lines(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT COUNT(*) > 0 FROM pragma_table_info('config') WHERE name = 'MaxLines' COLLATE NOCASE",
        [],
        |row| row.get(0),
    )
}

fn create_dir(dir: &Path) -> anyhow::Result<()> {
    let result = DirBuilder::new().recursive(true).mode(0o700).create(dir);
    result.with_context(|| format!("could not create {}", dir.display()))
}

/// Writes `playlists/<hostname>` inside of `dir`.
pub fn save_playlist(dir: &Path, hostname: &str, tracks: &[Track]) -> anyhow::Result<()> {
    try_save_playlist(dir, hostname, tracks).context("saving playlist")
}

fn try_save_playlist(dir: &Path, hostname: &str, tracks: &[Track]) -> anyhow::Result<()> {
    let path = playlist_path(dir, hostname)?;
    let entries: Vec<_> = tracks.iter().map(Entry::from).collect();
    let output = serde_json::to_vec(&entries)?;

    let playlists = dir.join(PLAYLISTS);
    create_dir(&playlists)?;

    // Replace the file as a whole, so we're never left with half of a playlist
    let temporary = playlists.join(format!(".{hostname}.tmp"));
    let result = write_new(&temporary, &output).and_then(|()| fs::rename(&temporary, &path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.with_context(|| format!("could not write {}", path.display()))?;

    // Makes the rename itself durable. Not all filesystems support this, and the playlist is intact either way.
    let _ = File::open(&playlists).and_then(|playlists| playlists.sync_all());
    Ok(())
}

fn write_new(path: &Path, content: &[u8]) -> std::io::Result<()> {
    // Left over from a crash, and possibly with other permissions
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    file.write_all(content)?;
    file.sync_all()
}

/// Empty if there is no saved playlist. One which can't be used is renamed, as it would be overwritten later.
pub fn load_playlist(dir: &Path, hostname: &str) -> anyhow::Result<Vec<Track>> {
    let result = try_load_playlist(dir, hostname).context("loading playlist");
    if result.is_err()
        && let Ok(path) = playlist_path(dir, hostname)
    {
        let kept = dir.join(PLAYLISTS).join(format!("{hostname}.damaged"));
        if let Err(error) = fs::rename(&path, &kept) {
            warn!("could not rename {} to {}: {error}", path.display(), kept.display());
        }
    }
    result
}

fn try_load_playlist(dir: &Path, hostname: &str) -> anyhow::Result<Vec<Track>> {
    let path = playlist_path(dir, hostname)?;
    let content = match fs::read(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        result => result.with_context(|| format!("could not read {}", path.display()))?,
    };
    let entries: Vec<Entry> =
        serde_json::from_slice(&content).with_context(|| format!("{} is damaged", path.display()))?;
    Ok(entries.into_iter().map(Track::from).collect())
}

/// mumzic only writes the first form, but reads both as long as everything is a string
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Entry {
    Plain(String, String),
    /// With the length in seconds
    Timed(String, String, String),
}

impl From<&Track> for Entry {
    fn from(track: &Track) -> Entry {
        let (path, human) = (track.path.clone(), track.human.clone());
        match track.duration {
            Some(duration) => Entry::Timed(path, human, duration.as_secs_f64().to_string()),
            None => Entry::Plain(path, human),
        }
    }
}

impl From<Entry> for Track {
    fn from(entry: Entry) -> Track {
        match entry {
            Entry::Plain(path, human) => Track::new(path, human),
            Entry::Timed(path, human, seconds) => Track {
                duration: seconds
                    .parse()
                    .ok()
                    .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()),
                ..Track::new(path, human)
            },
        }
    }
}

fn playlist_path(dir: &Path, hostname: &str) -> anyhow::Result<PathBuf> {
    if matches!(hostname, "" | "." | "..") || hostname.contains(['/', '\\', '\0']) {
        bail!("{hostname:?} can't be used as a file name");
    }
    Ok(dir.join(PLAYLISTS).join(hostname))
}

#[cfg(test)]
mod tests;
