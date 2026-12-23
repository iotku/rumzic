//! `rumzic scan`: creates and updates `media.db` from a directory of music.

use std::path::PathBuf;

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Directory to search for music
    pub root: PathBuf,
    /// Database to create or update
    pub db: PathBuf,
    /// Removed from the beginning of paths before storing them
    pub trim: String,
    /// Added to the beginning of paths (after trimming) before storing them
    pub prefix: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub added: usize,
    pub errors: usize,
    pub removed: usize,
    /// Tracks in the database afterwards
    pub total: usize,
}

/// Updates the database, replacing it atomically so a running bot is never affected. `progress` receives a line for
/// each file which was added, removed or could not be read.
pub fn run(_options: &Options, _progress: &mut dyn FnMut(&str)) -> anyhow::Result<Summary> {
    todo!()
}
