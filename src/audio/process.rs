//! Runs ffmpeg and yt-dlp.

use std::fmt;
use std::io::{self, ErrorKind};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tracing::warn;

use super::feed::{self, Feed};
use super::preload::Download;
use crate::types::UserError;

const STDERR_TAIL_BYTES: usize = 1000;
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Where encoded audio comes from.
pub enum Source {
    File(String),
    /// A track which has been, or still is being downloaded
    Download(Download),
    Station(feed::Station),
    /// The address of a HLS playlist, which ffmpeg has to download by itself
    Hls(String),
    /// A program which writes to its standard output
    Command {
        program: String,
        args: Vec<String>,
    },
}

impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Source::File(path) => write!(f, "{path:?}"),
            Source::Download(_) => write!(f, "a download"),
            Source::Station(station) => write!(f, "{:?}", station.url),
            Source::Hls(url) => write!(f, "{url:?}"),
            Source::Command { program, args } => write!(f, "{program} {args:?}"),
        }
    }
}

pub struct Spawned {
    /// ffmpeg is the last one
    pub processes: Vec<Process>,
    /// Of ffmpeg
    pub stdout: ChildStdout,
    /// Has to be written to ffmpeg's standard input
    pub feed: Option<(Feed, ChildStdin)>,
}

/// Starts the processes for a source.
pub fn spawn(source: Source) -> Result<Spawned, UserError> {
    let mut processes = Vec::new();
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg.env_remove("MUMZIC_PASSWORD").env_remove("MUMZIC_WEB_PASSWORD"); // none of its business
    let mut feed = None;
    // Downloads are untrusted, and could be playlists which refer to local files or internal servers. This has to be
    // `pipe:0`, as recent versions use a different protocol for `-`.
    const FROM_PIPE: [&str; 4] = ["-protocol_whitelist", "pipe", "-i", "pipe:0"];
    ffmpeg.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
    match source {
        Source::File(path) => {
            // The prefix keeps names from being taken as options or other protocols. The whitelist keeps playlists
            // from accessing the network.
            ffmpeg.args(["-protocol_whitelist", "file", "-i"]);
            ffmpeg.arg(format!("file:{path}"));
            ffmpeg.stdin(Stdio::null());
        }
        Source::Download(download) => {
            processes.push(download.process);
            feed = Some(Feed::Download(download.file));
        }
        Source::Station(station) => feed = Some(Feed::Station(station)),
        Source::Hls(url) => {
            ffmpeg.args(["-protocol_whitelist", "http,https,tcp,tls,crypto", "-i", &url]);
            ffmpeg.stdin(Stdio::null());
        }
        Source::Command { program, args } => {
            let (reader, writer) =
                io::pipe().map_err(|err| UserError::new(format!("Couldn't create a pipe: {err}")))?;
            let mut command = Command::new(&program);
            command.env_remove("MUMZIC_PASSWORD").env_remove("MUMZIC_WEB_PASSWORD");
            command.args(args).stdin(Stdio::null()).stdout(writer);
            processes.push(Process::spawn(command, &program)?);
            ffmpeg.args(FROM_PIPE);
            ffmpeg.stdin(reader);
        }
    }
    if feed.is_some() {
        ffmpeg.args(FROM_PIPE).stdin(Stdio::piped());
    }
    ffmpeg.args(["-vn", "-ac", "2", "-ar", "48000", "-f", "s16le", "pipe:1"]);
    ffmpeg.stdout(Stdio::piped());
    let mut ffmpeg = Process::spawn(ffmpeg, "ffmpeg")?;
    let stdout = ffmpeg.child.stdout.take();
    let feed = feed.zip(ffmpeg.child.stdin.take());
    processes.push(ffmpeg);
    let stdout = stdout.ok_or_else(|| UserError::new("ffmpeg has no output"))?;
    Ok(Spawned {
        processes,
        stdout,
        feed,
    })
}

/// A process and all of its descendants, which are killed when this is dropped.
pub struct Process {
    name: String,
    child: Child,
    /// None once it has been reaped, since then the ID may belong to something else
    group: Option<Pid>,
    /// Whether it ended without being killed by us
    exited: bool,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_reader: JoinHandle<()>,
}

impl Process {
    /// Consumes the command, as that holds our copies of the pipes. Each end has to be closed for the other process to
    /// notice when its peer is gone.
    pub fn spawn(mut command: Command, name: &str) -> Result<Self, UserError> {
        command.stderr(Stdio::piped()).process_group(0).kill_on_drop(true);
        let mut child = command.spawn().map_err(|err| match err.kind() {
            ErrorKind::NotFound => UserError::new(format!("{name} is not installed")),
            _ => UserError::new(format!("Couldn't start {name}: {err}")),
        })?;
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let pipe = child.stderr.take();
        let tail = stderr.clone();
        let stderr_reader = tokio::spawn(async move {
            if let Some(pipe) = pipe {
                read_tail(pipe, &tail).await;
            }
        });
        Ok(Self {
            name: name.to_owned(),
            group: child.id().and_then(|id| Pid::from_raw(id as i32)),
            child,
            exited: false,
            stderr,
            stderr_reader,
        })
    }

    #[cfg(test)]
    pub fn id(&self) -> Option<Pid> {
        self.group
    }

    /// Waits until the process ends by itself. It's not reaped yet, which keeps its ID reserved so that `kill` can't
    /// hit an unrelated process group.
    pub async fn wait_for_exit(&mut self) {
        while self.exit().is_none() {
            sleep(POLL_INTERVAL).await;
        }
    }

    /// Whether it was successful, or None if it's still running. Like above it's not reaped yet.
    pub fn exit(&mut self) -> Option<bool> {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
        let Some(pid) = self.group else {
            return Some(false);
        };
        match waitid(WaitId::Pid(pid), options) {
            Ok(None) | Err(rustix::io::Errno::INTR) => None,
            Ok(Some(status)) => {
                self.exited = true;
                Some(status.exit_status() == Some(0))
            }
            Err(_) => Some(false),
        }
    }

    /// Kills the process if it's still running, and everything it started.
    pub fn kill(&self) {
        if let Some(group) = self.group {
            // Fails if everything has ended already
            let _ = kill_process_group(group, Signal::KILL);
        }
    }

    /// Reaps the process after it has been killed. Returns why it failed if it did so by itself.
    pub async fn reap(&mut self) -> Option<String> {
        let status = match timeout(Duration::from_secs(5), self.child.wait()).await {
            Ok(Ok(status)) => {
                self.group = None;
                Some(status)
            }
            Ok(Err(err)) => {
                warn!("Couldn't wait for {}: {err}", self.name);
                None
            }
            // Tokio continues to wait for it in the background
            Err(_) => {
                warn!("{} doesn't end after being killed", self.name);
                None
            }
        };
        // The pipe might have been inherited by a daemon, so it isn't necessarily closed
        let _ = timeout(Duration::from_millis(200), &mut self.stderr_reader).await;
        let status = status.filter(|status| self.exited && !status.success())?;
        Some(match self.stderr() {
            stderr if stderr.is_empty() => format!("{} failed ({status})", self.name),
            stderr => format!("{} failed ({status}): {stderr}", self.name),
        })
    }

    /// The last output as a single line, which may be empty.
    pub fn stderr(&self) -> String {
        let tail = self.stderr.lock().unwrap_or_else(PoisonError::into_inner);
        let text = String::from_utf8_lossy(&tail);
        let lines = text.split(['\n', '\r']).map(str::trim).filter(|line| !line.is_empty());
        let line = lines.collect::<Vec<_>>().join(" | ");
        line.chars().filter(|c| !c.is_control()).collect()
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.kill();
        self.stderr_reader.abort();
    }
}

async fn read_tail(mut pipe: impl AsyncRead + Unpin, tail: &Mutex<Vec<u8>>) {
    let mut buffer = [0; 1024];
    while let Ok(length @ 1..) = pipe.read(&mut buffer).await {
        let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
        tail.extend_from_slice(&buffer[..length]);
        let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
        tail.drain(..excess);
    }
}
