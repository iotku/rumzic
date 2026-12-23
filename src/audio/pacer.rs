//! Sends decoded audio in real time.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::encoder::{BYTES_PER_SAMPLE, Format, FrameEncoder, SAMPLE_RATE};
use crate::types::AudioSink;

const BYTES_PER_SECOND: usize = SAMPLE_RATE * BYTES_PER_SAMPLE;
/// How much audio is decoded in advance
const CAPACITY: usize = 5 * BYTES_PER_SECOND;
/// How much audio is needed to start, or continue after running out of it. Must be more than the longest frame.
const PREBUFFER: usize = BYTES_PER_SECOND / 5;
/// How much is sent at once after this thread was held up. Anything beyond that is delayed instead.
const MAX_CATCH_UP: Duration = Duration::from_millis(100);
/// How long to wait for more audio before telling listeners that there's a break
const SPURT_TIMEOUT: Duration = Duration::from_millis(500);

/// Connects the task reading audio, the thread sending it and whoever controls the stream.
pub struct Shared {
    state: Mutex<State>,
    /// Signals changes of `state` to the sending thread
    changed: Condvar,
    /// Signals the reading task that there may be space
    space: Notify,
    /// Cancelled when `State::stopped` is set
    stopped: CancellationToken,
    /// Bits of a f32
    volume: AtomicU32,
    /// Samples per channel which were sent
    played: AtomicU64,
}

struct State {
    pcm: VecDeque<u8>,
    /// There won't be more audio
    complete: bool,
    stopped: bool,
    last_data: Instant,
}

/// Why the sending thread ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Everything was sent
    Finished,
    Stopped,
    Failed(String),
}

enum Next {
    Frame {
        last: bool,
    },
    /// There's not enough audio at the moment
    Underrun,
    /// There was no audio at all
    Nothing,
    Stopped,
}

impl Shared {
    pub fn new(volume: f32) -> Self {
        let shared = Self {
            state: Mutex::new(State {
                pcm: VecDeque::new(),
                complete: false,
                stopped: false,
                last_data: Instant::now(),
            }),
            changed: Condvar::new(),
            space: Notify::new(),
            stopped: CancellationToken::new(),
            volume: AtomicU32::new(0),
            played: AtomicU64::new(0),
        };
        shared.set_volume(volume);
        shared
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_volume(&self, volume: f32) {
        let volume = if volume.is_nan() { 0.0 } else { volume.clamp(0.0, 1.0) };
        self.volume.store(volume.to_bits(), Ordering::Relaxed);
    }

    fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    pub fn played(&self) -> Duration {
        let samples = self.played.load(Ordering::Relaxed);
        Duration::from_nanos(samples * 1_000_000_000 / SAMPLE_RATE as u64)
    }

    pub fn stop(&self) {
        self.lock().stopped = true;
        self.changed.notify_all();
        self.stopped.cancel();
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.is_cancelled()
    }

    pub async fn stopped(&self) {
        self.stopped.cancelled().await;
    }

    /// Adds audio, waiting for space if necessary.
    pub async fn push(&self, pcm: &[u8]) {
        loop {
            {
                let mut state = self.lock();
                if state.pcm.len() + pcm.len() <= CAPACITY {
                    state.pcm.extend(pcm);
                    state.last_data = Instant::now();
                    break;
                }
            }
            self.space.notified().await;
        }
        self.changed.notify_all();
    }

    /// Marks the end of the audio.
    pub fn complete(&self) {
        self.lock().complete = true;
        self.changed.notify_all();
    }

    /// Returns false if the stream was stopped.
    fn sleep_until(&self, deadline: Instant) -> bool {
        let mut state = self.lock();
        loop {
            if state.stopped {
                return false;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return true;
            }
            state = self.wait(state, remaining);
        }
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>, timeout: Duration) -> MutexGuard<'a, State> {
        let result = self.changed.wait_timeout(state, timeout);
        result.unwrap_or_else(PoisonError::into_inner).0
    }

    /// Moves up to `length` bytes into `frame`.
    fn take(&self, frame: &mut Vec<u8>, length: usize) -> Next {
        let mut state = self.lock();
        if state.stopped {
            return Next::Stopped;
        }
        let available = state.pcm.len();
        if available == 0 && state.complete {
            return Next::Nothing;
        }
        // Some audio must remain unless this is the end, because that's when the last frame has to be marked
        if available <= length && !state.complete {
            return Next::Underrun;
        }
        frame.clear();
        frame.extend(state.pcm.drain(..length.min(available)));
        let last = state.pcm.is_empty();
        drop(state);
        self.space.notify_one();
        Next::Frame { last }
    }
}

/// Sends the audio in `shared` until it ends, is stopped, or there's no new audio for `stall_timeout`.
pub fn run(shared: &Shared, sink: &dyn AudioSink, stall_timeout: Duration) -> Outcome {
    let format = Format::for_bandwidth(sink.max_bandwidth());
    let encoder = match FrameEncoder::new(format, shared.volume()) {
        Ok(encoder) => encoder,
        Err(err) => return Outcome::Failed(format!("Couldn't create encoder: {err}")),
    };
    let mut pacer = Pacer {
        shared,
        sink,
        stall_timeout,
        encoder,
        talking: false,
    };
    let outcome = pacer
        .run()
        .unwrap_or_else(|err| Outcome::Failed(format!("Couldn't encode audio: {err}")));
    if let Err(err) = pacer.end_spurt() {
        tracing::warn!("Couldn't encode silence: {err}");
    }
    outcome
}

struct Pacer<'a> {
    shared: &'a Shared,
    sink: &'a dyn AudioSink,
    stall_timeout: Duration,
    encoder: FrameEncoder,
    /// Whether listeners are still waiting for a packet marked as the last one
    talking: bool,
}

impl Pacer<'_> {
    fn run(&mut self) -> opus::Result<Outcome> {
        let mut frame = Vec::new();
        if let Some(outcome) = self.prebuffer()? {
            return Ok(outcome);
        }
        let mut deadline = Instant::now();
        loop {
            if !self.shared.sleep_until(deadline) {
                return Ok(Outcome::Stopped);
            }
            if let Some(earliest) = Instant::now().checked_sub(MAX_CATCH_UP) {
                deadline = deadline.max(earliest);
            }

            let format = Format::for_bandwidth(self.sink.max_bandwidth());
            self.encoder.set_format(format)?;
            match self.shared.take(&mut frame, format.pcm_bytes()) {
                Next::Frame { last } => {
                    self.send(&frame, last)?;
                    if last {
                        return Ok(Outcome::Finished);
                    }
                    deadline += format.duration();
                }
                Next::Underrun => {
                    if let Some(outcome) = self.prebuffer()? {
                        return Ok(outcome);
                    }
                    // The delay can't be made up for, a burst would only overflow the listeners' buffers
                    deadline = Instant::now();
                }
                Next::Nothing => return Ok(Outcome::Finished),
                Next::Stopped => return Ok(Outcome::Stopped),
            }
        }
    }

    /// Waits until there's enough audio to play without interruptions. Returns an outcome if there won't be any.
    fn prebuffer(&mut self) -> opus::Result<Option<Outcome>> {
        let start = Instant::now();
        let mut state = self.shared.lock();
        loop {
            if state.stopped {
                return Ok(Some(Outcome::Stopped));
            }
            if state.complete || state.pcm.len() >= PREBUFFER {
                return Ok(None);
            }
            let stalled = state.last_data.elapsed();
            if stalled >= self.stall_timeout {
                let seconds = self.stall_timeout.as_secs_f32();
                return Ok(Some(Outcome::Failed(format!(
                    "No audio received for {seconds} seconds"
                ))));
            }
            let mut timeout = self.stall_timeout - stalled;
            if self.talking {
                let waited = start.elapsed();
                if waited >= SPURT_TIMEOUT {
                    drop(state);
                    self.end_spurt()?;
                    state = self.shared.lock();
                    continue;
                }
                timeout = timeout.min(SPURT_TIMEOUT - waited);
            }
            state = self.shared.wait(state, timeout);
        }
    }

    fn send(&mut self, pcm: &[u8], last: bool) -> opus::Result<()> {
        let packet = self.encoder.encode(pcm, self.shared.volume())?;
        self.sink.send_audio(packet, self.encoder.format().duration(), last);
        self.talking = !last;
        let samples = pcm.len() / BYTES_PER_SAMPLE;
        self.shared.played.fetch_add(samples as u64, Ordering::Relaxed);
        Ok(())
    }

    /// Sends a silent packet marked as the last one, unless that has already happened.
    fn end_spurt(&mut self) -> opus::Result<()> {
        if self.talking {
            self.send(&[], true)?;
        }
        Ok(())
    }
}
