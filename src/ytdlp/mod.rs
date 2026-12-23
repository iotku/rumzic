//! Looks up tracks with yt-dlp, limited to URLs on a whitelist.

use std::path::PathBuf;

use async_trait::async_trait;
use image::DynamicImage;

use crate::types::{Lookup, UserError};

/// Whether text looks like a URL of any scheme, as opposed to a search or track ID.
pub fn is_url(_text: &str) -> bool {
    todo!()
}

/// Arguments for yt-dlp which write the audio of a (whitelisted) URL to its standard output.
pub fn stream_args(_url: &str) -> Vec<String> {
    todo!()
}

pub struct YtDlp {}

impl YtDlp {
    /// Loads the whitelist. Without a usable one nothing is allowed, which is logged.
    pub fn new(_whitelist: PathBuf) -> YtDlp {
        todo!()
    }

    /// Loads the whitelist again, keeping the previous one if that fails. Returns the number of entries.
    pub fn reload(&self) -> Result<usize, UserError> {
        todo!()
    }
}

#[async_trait]
impl Lookup for YtDlp {
    fn is_allowed(&self, _url: &str) -> bool {
        todo!()
    }
    async fn title(&self, _url: &str) -> Result<String, UserError> {
        todo!()
    }
    async fn search(&self, _query: &str) -> Result<String, UserError> {
        todo!()
    }
    async fn thumbnail(&self, _url: &str) -> Result<DynamicImage, UserError> {
        todo!()
    }
}
