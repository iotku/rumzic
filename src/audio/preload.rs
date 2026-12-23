//! Downloads the next track while the current one is still playing.

use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::process::Command;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use super::process::Process;
use crate::types::UserError;

/// Anything larger isn't worth the space, and is downloaded while it's playing instead
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// A download into a file without a name, so it vanishes by itself. Dropping this ends it.
pub struct Preload {
    pub path: String,
    process: Arc<Mutex<Option<Process>>>,
    file: File,
    limiter: JoinHandle<()>,
}

/// Parts of a download which may still be running
pub struct Download {
    pub process: Process,
    pub file: File,
}

impl Preload {
    /// Runs a program which writes the audio to its standard output. Must be called from within a tokio runtime.
    pub fn start(path: String, program: &str, args: &[String]) -> Result<Preload, UserError> {
        Self::with_limit(path, program, args, MAX_BYTES)
    }

    pub(super) fn with_limit(path: String, program: &str, args: &[String], limit: u64) -> Result<Preload, UserError> {
        let failure = |err| UserError::new(format!("Couldn't create a temporary file: {err}"));
        let file = tempfile::tempfile().map_err(failure)?;
        let mut command = Command::new(program);
        command
            .env_remove("MUMZIC_PASSWORD")
            .env_remove("MUMZIC_WEB_PASSWORD")
            .args(args)
            .stdin(Stdio::null())
            .stdout(file.try_clone().map_err(failure)?);
        let process = Arc::new(Mutex::new(Some(Process::spawn(command, program)?)));

        let limited = process.clone();
        let watched = file.try_clone().map_err(failure)?;
        let limiter = tokio::spawn(async move {
            loop {
                tokio::time::sleep(CHECK_INTERVAL).await;
                let mut process = limited.lock().unwrap_or_else(PoisonError::into_inner);
                if watched.metadata().is_ok_and(|metadata| metadata.size() > limit) {
                    debug!("The next track is too large to be downloaded in advance");
                    *process = None;
                }
                if process.as_mut().is_none_or(|process| process.exit().is_some()) {
                    break;
                }
            }
        });
        Ok(Preload {
            path,
            process,
            file,
            limiter,
        })
    }

    /// None if it has failed, in which case it's worth trying again.
    pub fn take(self) -> Option<Download> {
        let mut process = self.process.lock().unwrap_or_else(PoisonError::into_inner).take()?;
        if let Some(success) = process.exit() {
            let is_empty = self.file.metadata().is_ok_and(|metadata| metadata.size() == 0);
            if !success || is_empty {
                warn!("Downloading {} in advance failed: {}", self.path, process.stderr());
                return None;
            }
        }
        let file = self.file.try_clone().ok()?;
        Some(Download { process, file })
    }
}

impl Drop for Preload {
    fn drop(&mut self) {
        self.limiter.abort();
        // The task may not have been dropped yet
        self.process.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}
