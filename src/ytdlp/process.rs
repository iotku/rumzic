//! Runs yt-dlp for short lookups.

use std::path::Path;
use std::pin::pin;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail};
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::timeout;

const MAX_LINE: usize = 64 * 1024;
const MAX_LOGGED_ERRORS: usize = 1000;
/// How long to wait for processes and their pipes after killing them
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);

pub struct Output {
    pub text: String,
    /// Why the program failed, if it did
    pub error: Option<String>,
}

/// Runs a program and returns the first non-empty line it prints, which is empty if there is none. The program and its
/// children are killed after `limit`, and if the future is dropped.
pub async fn first_line(program: &Path, args: &[&str], limit: Duration) -> anyhow::Result<String> {
    let output = run(program, args, limit, MAX_LINE).await?;
    if let Some(error) = output.error {
        bail!("{error}");
    }
    let line = output.text.lines().map(str::trim).find(|line| !line.is_empty());
    Ok(line.unwrap_or_default().to_owned())
}

/// Like `first_line`, but returns up to `max_output` bytes of what it prints, even if it fails.
pub async fn run(program: &Path, args: &[&str], limit: Duration, max_output: usize) -> anyhow::Result<Output> {
    let mut child = Command::new(program)
        .args(args)
        .env_remove("MUMZIC_PASSWORD") // none of its business
        .env_remove("MUMZIC_WEB_PASSWORD")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("can't run {}", program.display()))?;
    // Declared after the child, so that it's dropped first and the group still has its leader
    let group = ProcessGroup::new(child.id());

    let stdout = child.stdout.take().context("no stdout")?;
    let stderr = child.stderr.take().context("no stderr")?;
    let (mut output, mut errors) = (Vec::new(), Vec::new());
    let status = {
        let mut readers = pin!(async {
            tokio::join!(
                read_start(stdout, &mut output, max_output),
                read_end(stderr, &mut errors)
            );
        });
        let mut closed = false;
        let status = timeout(limit, async {
            loop {
                tokio::select! {
                    status = child.wait() => break status,
                    () = &mut readers, if !closed => closed = true,
                }
            }
        })
        .await;

        // Children may outlive yt-dlp, and keep the pipes open
        drop(group);
        if !closed {
            let _ = timeout(CLEANUP_TIMEOUT, readers).await;
        }
        status
    };

    let errors = String::from_utf8_lossy(&errors);
    let errors = errors.trim();
    let Ok(status) = status else {
        let _ = timeout(CLEANUP_TIMEOUT, child.wait()).await;
        bail!("timed out after {limit:?}: {errors}");
    };
    let status = status.context("can't wait for process")?;
    Ok(Output {
        text: String::from_utf8_lossy(&output).into_owned(),
        error: (!status.success()).then(|| format!("{status}: {errors}")),
    })
}

/// Kills all processes of a group when dropped.
struct ProcessGroup(Option<Pid>);

impl ProcessGroup {
    fn new(leader: Option<u32>) -> Self {
        Self(leader.and_then(|id| i32::try_from(id).ok()).and_then(Pid::from_raw))
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // Fails if all of them have exited already
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

/// Reads everything, but only keeps the beginning.
async fn read_start(mut pipe: impl AsyncRead + Unpin, kept: &mut Vec<u8>, limit: usize) {
    let mut buffer = [0; 4096];
    while let Ok(length @ 1..) = pipe.read(&mut buffer).await {
        kept.extend_from_slice(&buffer[..length.min(limit - kept.len())]);
    }
}

/// Reads everything, but only keeps the end.
async fn read_end(mut pipe: impl AsyncRead + Unpin, kept: &mut Vec<u8>) {
    let mut buffer = [0; 4096];
    while let Ok(length @ 1..) = pipe.read(&mut buffer).await {
        kept.extend_from_slice(&buffer[..length]);
        kept.drain(..kept.len().saturating_sub(MAX_LOGGED_ERRORS));
    }
}
