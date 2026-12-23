//! The task behind `Player`. As it handles one event at a time, changes such as stopping one track and starting the
//! next can't get in the way of each other.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use futures_util::FutureExt;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinError, JoinSet};

use super::Dependencies;
use super::list::List;
use crate::types::{NowPlaying, QueueItem, Skipped, StreamControl, StreamEnd, Track, UserError};

/// Radio gives up after this many unplayable tracks in a row.
const MAX_RADIO_FAILURES: u32 = 5;
const NOT_PLAYING: &str = "Not Playing.";
const UNPLAYABLE: &str = "could not be played";

type Reply<T> = oneshot::Sender<T>;

pub(super) enum Command {
    Resume(Reply<()>),
    Enqueue(Vec<Track>, Reply<()>),
    EnqueueNext(Track, Reply<()>),
    PlayNow(Track, Reply<()>),
    Skip(usize, Reply<Skipped>),
    Stop(Reply<()>),
    EnableRadio(Reply<Result<(), UserError>>),
    DisableRadio(Reply<bool>),
    Remaining(Reply<Vec<QueueItem>>),
    SetVolume(f32, Reply<()>),
    Disconnected(Reply<()>),
    Reconnected(Reply<()>),
    Shutdown(Reply<Vec<Track>>),
}

/// The current stream and everything we're waiting for because of it. These are only ever dropped together, so
/// whatever happens to a stream which is no longer the current one goes unnoticed.
struct Playing {
    control: Box<dyn StreamControl>,
    ended: oneshot::Receiver<StreamEnd>,
    /// Holds a single task, which is aborted on drop
    message: JoinSet<String>,
}

enum Event {
    /// None once there are no handles left
    Command(Option<Command>),
    Ended(StreamEnd),
    Rendered(Result<String, JoinError>),
}

pub(super) struct Actor {
    dependencies: Dependencies,
    list: List,
    /// None if nothing is playing
    playing: Option<Playing>,
    volume: watch::Sender<f32>,
    is_radio: bool,
    /// Unplayable tracks in a row
    failures: u32,
    /// Whether there's no connection
    is_suspended: bool,
    /// Whether to play the current track once there's a connection again, only set while suspended
    play_later: bool,
    is_shut_down: bool,
}

impl Actor {
    pub fn new(dependencies: Dependencies, volume: watch::Sender<f32>, tracks: Vec<Track>) -> Self {
        let mut list = List::default();
        list.add(tracks);
        Self {
            dependencies,
            list,
            playing: None,
            volume,
            is_radio: false,
            failures: 0,
            is_suspended: false,
            play_later: false,
            is_shut_down: false,
        }
    }

    pub async fn run(mut self, mut commands: mpsc::Receiver<Command>) {
        loop {
            match self.next_event(&mut commands).await {
                Event::Command(Some(command)) => self.handle(command).await,
                Event::Command(None) => break,
                Event::Ended(end) => self.ended(end).await,
                Event::Rendered(Ok(message)) => {
                    self.dependencies.announcer.say(message.clone());
                    self.dependencies.announcer.set_comment(message);
                }
                Event::Rendered(Err(error)) => tracing::error!("rendering the now playing message: {error}"),
            }
        }
        self.halt().await;
    }

    async fn next_event(&mut self, commands: &mut mpsc::Receiver<Command>) -> Event {
        let Some(playing) = &mut self.playing else {
            return Event::Command(commands.recv().await);
        };
        // In random order, so neither lots of commands nor lots of unplayable tracks can hold up the other
        tokio::select! {
            command = commands.recv() => Event::Command(command),
            end = &mut playing.ended => Event::Ended(end.unwrap_or_else(|_| StreamEnd {
                error: Some("stream has vanished".into()),
                ..StreamEnd::default()
            })),
            Some(message) = playing.message.join_next() => Event::Rendered(message),
        }
    }

    /// Replies fail if the caller has lost interest, which is fine.
    async fn handle(&mut self, command: Command) {
        match command {
            Command::Remaining(reply) => _ = reply.send(self.list.remaining().cloned().collect()),
            Command::SetVolume(volume, reply) => {
                self.volume.send_replace(volume);
                if let Some(playing) = &self.playing {
                    playing.control.set_volume(volume);
                }
                _ = reply.send(());
            }
            Command::Shutdown(reply) => {
                self.halt().await;
                self.is_radio = false;
                self.is_shut_down = true;
                _ = reply.send(self.list.remaining().map(|item| item.track.clone()).collect());
            }
            // The remaining tracks have been handed over, so nothing may change anymore
            _ if self.is_shut_down => {}

            Command::Resume(reply) => {
                self.resume().await;
                _ = reply.send(());
            }
            Command::Enqueue(tracks, reply) => {
                self.enqueue(tracks).await;
                _ = reply.send(());
            }
            Command::EnqueueNext(track, reply) => {
                self.list.add_next(track);
                _ = reply.send(());
            }
            Command::PlayNow(track, reply) => {
                self.halt().await;
                self.list.interrupt(track);
                self.play().await;
                _ = reply.send(());
            }
            Command::Skip(amount, reply) => _ = reply.send(self.skip(amount).await),
            Command::Stop(reply) => {
                self.is_radio = false;
                if self.halt().await {
                    self.dependencies.announcer.set_comment(NOT_PLAYING.into());
                }
                _ = reply.send(());
            }
            Command::EnableRadio(reply) => _ = reply.send(self.enable_radio().await),
            Command::DisableRadio(reply) => _ = reply.send(std::mem::take(&mut self.is_radio)),
            Command::Disconnected(reply) => {
                self.disconnected().await;
                _ = reply.send(());
            }
            Command::Reconnected(reply) => {
                self.is_suspended = false;
                if std::mem::take(&mut self.play_later) {
                    self.play().await;
                } else if self.playing.is_none() {
                    // The server may still have an old one, as nothing could be sent since losing the connection. It
                    // even remembers those of registered users from before a restart.
                    self.dependencies.announcer.set_comment(NOT_PLAYING.into());
                }
                _ = reply.send(());
            }
        }
    }

    /// Whether something is playing, or would be if there was a connection.
    fn is_active(&self) -> bool {
        self.playing.is_some() || self.play_later
    }

    async fn resume(&mut self) {
        if self.is_active() {
            return;
        }
        if self.list.is_finished() {
            self.list.skip(1);
        }
        self.play().await;
    }

    async fn enqueue(&mut self, tracks: Vec<Track>) {
        if tracks.is_empty() {
            return;
        }
        // When we've stopped at the last track, continue with the new ones rather than repeating it
        let is_done = self.list.current().is_some()
            && (self.list.is_finished() || (!self.list.is_pending() && self.list.upcoming() == 0));
        self.list.add(tracks);
        if self.is_active() {
            return;
        }
        if is_done {
            self.list.skip(1);
        }
        self.play().await;
    }

    async fn skip(&mut self, amount: usize) -> Skipped {
        self.halt().await;
        if self.is_radio {
            self.play_next().await; // never runs out of tracks
            return Skipped {
                skipped: 1,
                available: amount,
            };
        }

        let available = self.list.upcoming();
        let skipped = self.list.skip(amount);
        if skipped == 0 {
            self.finish();
        } else {
            self.play().await;
        }
        Skipped { skipped, available }
    }

    async fn enable_radio(&mut self) -> Result<(), UserError> {
        self.random().await?;
        self.is_radio = true;
        self.failures = 0;
        if self.is_active() {
            return Ok(());
        }
        if self.list.is_pending() {
            self.play().await;
        } else {
            self.play_next().await;
        }
        Ok(())
    }

    async fn disconnected(&mut self) {
        if self.is_suspended {
            return;
        }
        let was_playing = self.halt().await;
        self.is_suspended = true;
        if !was_playing {
            return;
        }
        if self.list.is_finished() {
            self.play_next().await;
        } else {
            self.play().await;
        }
    }

    /// Starts the current track, moving on to the following ones for as long as they fail to start. While suspended
    /// this only remembers to do so.
    async fn play(&mut self) {
        while let Some(item) = self.list.current() {
            if self.is_suspended {
                self.play_later = true;
                if self.list.is_finished() {
                    self.list.mark_started(); // it's going to be repeated
                }
                return;
            }

            let track = item.track.clone();
            let (sender, ended) = oneshot::channel();
            let volume = *self.volume.borrow();
            let result = catch_unwind(AssertUnwindSafe(|| {
                self.dependencies.streams.start(&track, volume, sender)
            }))
            .unwrap_or_else(|_| Err(UserError::new(UNPLAYABLE)));
            self.list.mark_started();
            match result {
                Ok(control) => {
                    let message = self.render(track);
                    self.playing = Some(Playing {
                        control,
                        ended,
                        message,
                    });
                    return;
                }
                Err(error) => self.report_failure(&track, &error.0, None),
            }

            if !self.advance().await {
                self.finish();
                return;
            }
            // There may be lots of unplayable tracks, so let others do something as well
            tokio::task::yield_now().await;
        }
    }

    /// Begins to render the "Now Playing" message. Getting the artwork may take longer than it takes to skip.
    fn render(&self, track: Track) -> JoinSet<String> {
        let now_playing = NowPlaying {
            track,
            radio: self.is_radio,
            queued: self.list.remaining().count(),
        };
        let announcer = Arc::clone(&self.dependencies.announcer);
        let mut tasks = JoinSet::new();
        tasks.spawn(async move { announcer.render(&now_playing).await });
        tasks
    }

    /// Plays the track after the current one, if there is any.
    async fn play_next(&mut self) {
        if self.advance().await {
            self.play().await;
        } else {
            self.finish();
        }
    }

    /// Makes the next track the current one and returns whether there was any.
    async fn advance(&mut self) -> bool {
        if self.list.upcoming() > 0 {
            return self.list.skip(1) == 1;
        }
        if !self.is_radio {
            return false;
        }

        if self.failures >= MAX_RADIO_FAILURES {
            self.is_radio = false;
            self.dependencies
                .announcer
                .say("Disabled Radio Mode, too many tracks could not be played.".into());
            return false;
        }
        match self.random().await {
            Ok(track) => {
                self.list.mark_finished();
                self.list.interrupt(track);
                true
            }
            Err(error) => {
                self.is_radio = false;
                self.dependencies
                    .announcer
                    .say(format!("Disabled Radio Mode: {}", escape(&error.0)));
                false
            }
        }
    }

    async fn random(&self) -> Result<Track, UserError> {
        let catalog = Arc::clone(&self.dependencies.catalog);
        // It reads from a database, and a panic would only affect that task
        let tracks = tokio::task::spawn_blocking(move || catalog.random(1))
            .await
            .unwrap_or_else(|error| {
                tracing::error!("getting a random track: {error}");
                Err(UserError::new("could not get a random track"))
            })?;
        tracks
            .into_iter()
            .next()
            .ok_or_else(|| UserError::new("no local tracks available"))
    }

    /// Called when there is nothing left to play.
    fn finish(&mut self) {
        self.list.mark_finished();
        self.dependencies.announcer.set_comment(NOT_PLAYING.into());
    }

    /// Stops playback without touching the queue, except for noting that a track has just finished by itself.
    /// Returns whether there was anything to stop.
    async fn halt(&mut self) -> bool {
        let was_active = self.is_active();
        self.play_later = false;
        if let Some(mut playing) = self.playing.take() {
            // Otherwise a track which was played completely would be repeated by whatever follows
            if playing.ended.try_recv().is_ok_and(|end| !end.played.is_zero()) {
                self.failures = 0;
                self.list.mark_finished();
            }
            // Waits, so programs used to look up artwork are gone afterwards
            playing.message.shutdown().await;
            if AssertUnwindSafe(playing.control.stop()).catch_unwind().await.is_err() {
                tracing::error!("panic while stopping a stream");
            }
        }
        was_active
    }

    /// The current stream has ended by itself.
    async fn ended(&mut self, end: StreamEnd) {
        self.playing = None;
        let track = self.list.current().map(|item| item.track.clone());
        if let Some(track) = track {
            if end.played.is_zero() {
                self.report_failure(&track, UNPLAYABLE, end.error.as_deref());
            } else {
                self.failures = 0;
                if let Some(error) = end.error {
                    tracing::warn!(path = track.path, played = ?end.played, "stream ended early: {error}");
                }
            }
        }
        self.play_next().await;
    }

    fn report_failure(&mut self, track: &Track, message: &str, details: Option<&str>) {
        self.failures += 1;
        tracing::warn!(path = track.path, details, "playing failed: {message}");
        let text = format!("{}: {message}", track.human);
        self.dependencies
            .announcer
            .say(format!(r#"<b style="color:red">Error: </b>{}"#, escape(&text)));
    }
}

fn escape(text: &str) -> std::borrow::Cow<'_, str> {
    html_escape::encode_quoted_attribute(text)
}
