//! Ties processes and the sending thread together.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::AsyncReadExt;
use tokio::process::ChildStdout;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{debug, warn};

use super::pacer::{self, Outcome, Shared};
use super::process::{self, Process, Source, Spawned};
use crate::types::{AudioSink, StreamControl, StreamEnd, UserError};

/// How long a stream may go without receiving any audio
pub const STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long processes may take to exit after their output has ended
const EXIT_TIMEOUT: Duration = Duration::from_secs(2);

pub struct Stream {
    shared: Arc<Shared>,
    supervisor: Option<JoinHandle<()>>,
    #[cfg(test)]
    pub pids: Vec<rustix::process::Pid>,
}

#[async_trait]
impl StreamControl for Stream {
    fn set_volume(&self, volume: f32) {
        self.shared.set_volume(volume);
    }

    fn played(&self) -> Duration {
        self.shared.played()
    }

    async fn stop(mut self: Box<Self>) {
        self.shared.stop();
        if let Some(supervisor) = self.supervisor.take()
            && let Err(err) = supervisor.await
        {
            warn!("Stream wasn't cleaned up properly: {err}");
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // The supervisor does the rest in the background
        self.shared.stop();
    }
}

/// Stops the sending thread even if the supervisor is dropped because the runtime shuts down.
struct StopOnDrop(Arc<Shared>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.stop();
    }
}

pub fn start(
    source: Source,
    sink: Arc<dyn AudioSink>,
    volume: f32,
    stall_timeout: Duration,
    ended: oneshot::Sender<StreamEnd>,
) -> Result<Stream, UserError> {
    let source_name = format!("{source:?}");
    let spawned = process::spawn(source)?;
    #[cfg(test)]
    let pids = spawned.processes.iter().filter_map(Process::id).collect();

    let shared = Arc::new(Shared::new(volume));
    let (outcome_sender, outcome) = oneshot::channel();
    let thread_shared = shared.clone();
    std::thread::Builder::new()
        .name("audio".into())
        .spawn(move || {
            let outcome = pacer::run(&thread_shared, &*sink, stall_timeout);
            // Release everything first, so nothing of the stream remains once it's reported as ended
            drop((thread_shared, sink));
            let _ = outcome_sender.send(outcome);
        })
        .map_err(|err| UserError::new(format!("Couldn't start audio thread: {err}")))?;

    let guard = StopOnDrop(shared.clone());
    let supervisor = tokio::spawn(async move {
        let end = supervise(spawned, &guard.0, outcome).await;
        match &end.error {
            // Being stopped isn't worth a warning
            Some(error) if guard.0.is_stopped() => debug!("Playback of {source_name} ended: {error}"),
            Some(error) => warn!("Playback of {source_name} failed: {error}"),
            None => debug!("Played {:?} of {source_name}", end.played),
        }
        let _ = ended.send(end);
    });
    Ok(Stream {
        shared,
        supervisor: Some(supervisor),
        #[cfg(test)]
        pids,
    })
}

async fn supervise(spawned: Spawned, shared: &Shared, mut thread: oneshot::Receiver<Outcome>) -> StreamEnd {
    let Spawned {
        mut processes,
        stdout,
        feed,
    } = spawned;
    let mut feed_error = None;
    let feeding = async {
        if let Some((feed, stdin)) = feed {
            let downloader = processes.split_last_mut().and_then(|(_, others)| others.first_mut());
            feed_error = feed.run(stdin, downloader).await.err();
        }
    };
    let mut outcome = tokio::select! {
        outcome = &mut thread => Some(thread_outcome(outcome)),
        _ = async { tokio::join!(pump(stdout, shared), feeding) } => None,
    };
    if matches!(outcome, None | Some(Outcome::Finished)) {
        // There's no more output, so they should exit on their own, which tells whether they were successful
        let exits = async {
            for process in &mut processes {
                process.wait_for_exit().await;
            }
        };
        tokio::select! {
            _ = timeout(EXIT_TIMEOUT, exits) => {}
            () = shared.stopped() => {}
        }
    }
    for process in &processes {
        process.kill();
    }
    let mut failures = Vec::new();
    for process in &mut processes {
        failures.extend(process.reap().await);
    }

    // Decoding is ahead of playback, so usually there's still audio left
    let outcome = match outcome.take() {
        Some(outcome) => outcome,
        None => thread_outcome(thread.await),
    };
    let played = shared.played();
    let error = match outcome {
        Outcome::Finished if feed_error.is_some() => feed_error,
        Outcome::Finished if !failures.is_empty() => Some(failures.join("; ")),
        Outcome::Finished if played.is_zero() => Some(with_stderr("There is no audio", &processes)),
        Outcome::Finished => None,
        Outcome::Stopped if played.is_zero() => Some("Stopped before there was any audio".into()),
        Outcome::Stopped => None,
        Outcome::Failed(error) => Some(with_stderr(&error, &processes)),
    };
    StreamEnd { played, error }
}

fn thread_outcome(result: Result<Outcome, oneshot::error::RecvError>) -> Outcome {
    result.unwrap_or_else(|_| Outcome::Failed("Audio thread panicked".into()))
}

fn with_stderr(error: &str, processes: &[Process]) -> String {
    let mut message = error.to_owned();
    for process in processes {
        let stderr = process.stderr();
        if !stderr.is_empty() {
            message.push_str(&format!("; {}: {stderr}", process.name()));
        }
    }
    message
}

/// Reads all of ffmpeg's output.
async fn pump(mut stdout: ChildStdout, shared: &Shared) {
    let mut buffer = vec![0; 16 * 1024];
    loop {
        match stdout.read(&mut buffer).await {
            Ok(0) => break,
            Ok(length) => shared.push(&buffer[..length]).await,
            Err(err) => {
                warn!("Couldn't read from ffmpeg: {err}");
                break;
            }
        }
    }
    shared.complete();
}
