//! The local tracks listed in `media.db`, which may be replaced at any time while the bot is running.

pub mod schema;

use std::path::PathBuf;
use std::time::Duration;

use crate::types::{Catalog, SearchResults, Track, UserError};

/// In-memory copy of `media.db`. The file itself is only open while loading it.
#[derive(Clone)]
pub struct Library {}

impl Library {
    /// Loads the database at `path`. Problems are only logged, as the bot can still play URLs without it.
    pub fn open(_path: PathBuf) -> Library {
        todo!()
    }

    /// Loads the database again, keeping the previous copy if that fails. Returns the number of tracks. Blocks.
    pub fn reload(&self) -> Result<usize, UserError> {
        todo!()
    }

    /// Number of tracks, 0 without a database.
    pub fn len(&self) -> usize {
        todo!()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Loads the database whenever the file has changed. Never returns.
    pub async fn watch(&self, _interval: Duration) {
        todo!()
    }
}

impl Catalog for Library {
    fn random(&self, _amount: usize) -> Result<Vec<Track>, UserError> {
        todo!()
    }
    fn by_id(&self, _id: i64) -> Result<Option<Track>, UserError> {
        todo!()
    }
    fn search(&self, _query: &str) -> Result<SearchResults, UserError> {
        todo!()
    }
}
