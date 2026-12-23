//! The task behind `Player`. As it handles one event at a time, changes such as stopping one track and starting the
//! next can't get in the way of each other.

use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinError, JoinSet};
use tokio::time::{Instant, Interval, MissedTickBehavior};

use super::Dependencies;
use super::list::List;
use crate::types::{
    MAX_QUEUE, NowPlaying, PlayerState, Position, QueueItem, Skipped, Station, Status, StreamControl, StreamEnd, Track,
    TrackId, UserError,
};

/// Radio gives up after this many unplayable tracks in a row.
const MAX_RADIO_FAILURES: u32 = 5;
/// How often to look at what a stream is doing
const TICK: Duration = Duration::from_millis(500);
/// How long a track has to play before the next one is downloaded. Skipping through the queue shouldn't download all of
/// it.
const PRELOAD_AFTER: Duration = Duration::from_secs(30);
/// How long the next track has to remain the next one, as someone may be changing the order
const PRELOAD_SETTLED: Duration = Duration::from_secs(5);
/// How often to try to get a station back, the time in between doubles from a second
const MAX_STATION_RETRIES: u32 = 5;
/// A station which was played for this long gets all of its retries again
const STATION_STABLE: Duration = Duration::from_secs(60);
/// How long to wait for the title before announcing a station without it
const TITLE_TIMEOUT: Duration = Duration::from_secs(3);
/// Some stations change their title all the time
const TITLE_INTERVAL: Duration = Duration::from_secs(10);
const NOT_PLAYING: &str = "Not Playing.";
const UNPLAYABLE: &str = "could not be played";

type Reply<T> = oneshot::Sender<T>;

pub(super) enum Command {
    Add(Vec<Track>, Position, Reply<usize>),
    Remove(HashSet<TrackId>, Reply<()>),
    Clear(Reply<()>),
    Move(HashSet<TrackId>, Option<TrackId>, Reply<()>),
    JumpTo(TrackId, Reply<bool>),
    PlayStation(Station, Reply<Result<(), UserError>>),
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
    /// Never changes for tracks
    title: watch::Receiver<Option<String>>,
}

enum Event {
    /// None once there are no handles left
    Command(Option<Command>),
    Ended(StreamEnd),
    Rendered(Result<String, JoinError>),
    Tick,
}

/// Internet radio, which is played instead of the queue
struct Tuned {
    station: Station,
    /// How often it failed since it last worked
    retries: u32,
    /// When to try again, None while it's playing
    retry_at: Option<Instant>,
    /// When something was last announced, and which title that was
    announced: Option<(Instant, Option<String>)>,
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
    tuned: Option<Tuned>,
    /// The track after the current one, and since when it has been that
    next: Option<(TrackId, Instant)>,
    /// The track which was last downloaded in advance
    preloaded: Option<TrackId>,
    timer: Interval,
    state: watch::Sender<Arc<PlayerState>>,
}

impl Actor {
    pub fn new(
        dependencies: Dependencies,
        volume: watch::Sender<f32>,
        tracks: Vec<Track>,
    ) -> (Self, watch::Receiver<Arc<PlayerState>>) {
        let mut list = List::default();
        list.add(tracks);
        let (state, receiver) = watch::channel(Arc::new(PlayerState {
            status: Status::Stopped,
            elapsed: Duration::ZERO,
            measured: Instant::now(),
            queue: list.remaining().cloned().collect(),
            station: None,
            station_title: None,
            shuffle: false,
            volume: *volume.borrow(),
        }));
        let mut timer = tokio::time::interval(TICK);
        timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let actor = Self {
            dependencies,
            list,
            playing: None,
            volume,
            is_radio: false,
            failures: 0,
            is_suspended: false,
            play_later: false,
            is_shut_down: false,
            tuned: None,
            next: None,
            preloaded: None,
            timer,
            state,
        };
        (actor, receiver)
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
                Event::Tick => self.tick().await,
            }
            self.publish();
        }
        self.halt().await;
    }

    async fn next_event(&mut self, commands: &mut mpsc::Receiver<Command>) -> Event {
        let Some(playing) = &mut self.playing else {
            let is_waiting = self.tuned.as_ref().is_some_and(|tuned| tuned.retry_at.is_some());
            return tokio::select! {
                command = commands.recv() => Event::Command(command),
                _ = self.timer.tick(), if is_waiting => Event::Tick,
            };
        };
        // In random order, so neither lots of commands nor lots of unplayable tracks can hold up the other
        tokio::select! {
            command = commands.recv() => Event::Command(command),
            end = &mut playing.ended => Event::Ended(end.unwrap_or_else(|_| StreamEnd {
                error: Some("stream has vanished".into()),
                ..StreamEnd::default()
            })),
            Some(message) = playing.message.join_next() => Event::Rendered(message),
            _ = self.timer.tick() => Event::Tick,
        }
    }

    /// Tells everyone who is interested about changes.
    fn publish(&self) {
        let played = self.playing.as_ref().map(|playing| playing.control.played());
        let status = match played {
            Some(played) if !played.is_zero() => Status::Playing,
            Some(_) => Status::Loading,
            None if self.is_active() => Status::Loading,
            None => Status::Stopped,
        };
        let elapsed = played.unwrap_or_default();
        let title = self.playing.as_ref().and_then(|playing| playing.title.borrow().clone());
        let station = self.tuned.as_ref().map(|tuned| &tuned.station);
        let volume = *self.volume.borrow();
        self.state.send_if_modified(|state| {
            // Others can calculate the position by themselves until playback was held up
            let is_on_time =
                status != Status::Playing || (state.elapsed + state.measured.elapsed()).abs_diff(elapsed) < TICK * 2;
            let is_same = state.status == status
                && is_on_time
                && state.shuffle == self.is_radio
                && state.volume == volume
                && state.station.as_ref() == station
                && state.station_title == title
                && state.queue.iter().eq(self.list.remaining());
            if is_same {
                return false;
            }
            *state = Arc::new(PlayerState {
                status,
                elapsed,
                measured: Instant::now(),
                queue: self.list.remaining().cloned().collect(),
                station: station.cloned(),
                station_title: title,
                shuffle: self.is_radio,
                volume,
            });
            true
        });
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
                self.forget_preload();
                self.is_radio = false;
                self.tuned = None;
                self.is_shut_down = true;
                _ = reply.send(self.list.remaining().map(|item| item.track.clone()).collect());
            }
            // The remaining tracks have been handed over, so nothing may change anymore
            _ if self.is_shut_down => {}

            Command::Add(tracks, position, reply) => _ = reply.send(self.add(tracks, position).await),
            Command::Remove(ids, reply) => {
                self.remove(&ids).await;
                _ = reply.send(());
            }
            Command::Clear(reply) => {
                let is_current_kept = self.is_active() && self.tuned.is_none();
                let ids = self.list.remaining().skip(usize::from(is_current_kept));
                let ids = ids.map(|item| item.id).collect();
                self.list.remove(&ids);
                _ = reply.send(());
            }
            Command::Move(ids, before, reply) => {
                self.list.move_before(&ids, before);
                _ = reply.send(());
            }
            Command::JumpTo(id, reply) => {
                let exists = self.list.remaining().any(|item| item.id == id);
                if exists {
                    self.halt_all().await;
                    // It may have ended just now
                    if self.list.jump_to(id) || self.list.skip(1) > 0 {
                        self.play().await;
                    } else {
                        self.finish();
                    }
                }
                _ = reply.send(exists);
            }
            Command::PlayStation(station, reply) => {
                self.halt_all().await;
                self.tuned = Some(Tuned {
                    station,
                    retries: 0,
                    retry_at: None,
                    announced: None,
                });
                _ = reply.send(self.play_station());
            }
            Command::Resume(reply) => {
                self.leave_station().await;
                self.resume().await;
                _ = reply.send(());
            }
            Command::Enqueue(tracks, reply) => {
                self.leave_station().await;
                self.enqueue(tracks).await;
                _ = reply.send(());
            }
            Command::EnqueueNext(track, reply) => {
                self.list.add_next([track]);
                _ = reply.send(());
            }
            Command::PlayNow(track, reply) => {
                self.halt_all().await;
                self.list.interrupt(track);
                self.play().await;
                _ = reply.send(());
            }
            Command::Skip(amount, reply) => _ = reply.send(self.skip(amount).await),
            Command::Stop(reply) => {
                self.is_radio = false;
                self.forget_preload();
                if self.halt_all().await {
                    self.dependencies.announcer.set_comment(NOT_PLAYING.into());
                }
                _ = reply.send(());
            }
            Command::EnableRadio(reply) => {
                let result = self.enable_radio().await;
                _ = reply.send(result);
            }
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
        self.playing.is_some() || self.play_later || self.tuned.as_ref().is_some_and(|tuned| tuned.retry_at.is_some())
    }

    /// Like `halt`, but also ends internet radio.
    async fn halt_all(&mut self) -> bool {
        let was_active = self.halt().await;
        self.tuned = None;
        was_active
    }

    /// Goes back to the queue if there's a station.
    async fn leave_station(&mut self) {
        if self.tuned.is_some() {
            self.halt_all().await;
            self.dependencies.announcer.set_comment(NOT_PLAYING.into());
        }
    }

    async fn add(&mut self, mut tracks: Vec<Track>, position: Position) -> usize {
        tracks.truncate(MAX_QUEUE.saturating_sub(self.list.remaining().count()));
        let amount = tracks.len();
        match position {
            _ if amount == 0 => {}
            Position::End if self.tuned.is_some() => self.list.add(tracks),
            Position::End => self.enqueue(tracks).await,
            Position::Next => self.list.add_next(tracks),
            Position::Now => {
                self.halt_all().await;
                let mut tracks = tracks.into_iter();
                if let Some(first) = tracks.next() {
                    self.list.interrupt(first);
                }
                self.list.add_next(tracks);
                self.play().await;
            }
        }
        amount
    }

    async fn remove(&mut self, ids: &HashSet<TrackId>) {
        let is_current = self.list.remaining().next().is_some_and(|item| ids.contains(&item.id));
        if !is_current || self.tuned.is_some() || !self.is_active() {
            self.list.remove(ids);
            return;
        }
        self.halt().await;
        self.list.remove(ids);
        if self.list.is_pending() {
            self.play().await;
        } else {
            self.play_next().await;
        }
    }

    /// Called regularly while something is playing, or a station is about to.
    async fn tick(&mut self) {
        let Some(playing) = &self.playing else {
            let retry_at = self.tuned.as_ref().and_then(|tuned| tuned.retry_at);
            if retry_at.is_some_and(|at| at <= Instant::now()) {
                _ = self.play_station();
            }
            return;
        };
        let played = playing.control.played();
        if let Some(tuned) = &mut self.tuned {
            let title = playing.title.borrow().clone();
            let is_due = match &tuned.announced {
                None => !played.is_zero() && (title.is_some() || played >= TITLE_TIMEOUT),
                Some((at, announced)) => title.is_some() && title != *announced && at.elapsed() >= TITLE_INTERVAL,
            };
            if is_due {
                let announcer = &self.dependencies.announcer;
                let message = announcer.render_station(&tuned.station, title.as_deref());
                announcer.say(message.clone());
                announcer.set_comment(message);
                tuned.announced = Some((Instant::now(), title));
            }
        } else {
            self.preload_next(played);
        }
    }

    /// Downloads the track after the current one if it's likely to be played.
    fn preload_next(&mut self, played: Duration) {
        if self.preloaded.is_some_and(|id| !self.list.contains(id)) {
            self.forget_preload();
        }
        let next = self.list.remaining().nth(1);
        let id = next.map(|item| item.id);
        if self.next.map(|(id, _)| id) != id {
            self.next = id.map(|id| (id, Instant::now()));
        }
        let Some((next, (id, since))) = next.zip(self.next) else {
            return;
        };
        if played >= PRELOAD_AFTER && since.elapsed() >= PRELOAD_SETTLED && self.preloaded != Some(id) {
            self.dependencies.streams.preload(Some(&next.track));
            self.preloaded = Some(id);
        }
    }

    fn forget_preload(&mut self) {
        if self.preloaded.take().is_some() {
            self.dependencies.streams.preload(None);
        }
    }

    /// Fails if there's no point in trying again. While suspended this only remembers to do so.
    fn play_station(&mut self) -> Result<(), UserError> {
        let Some(tuned) = &mut self.tuned else {
            return Ok(());
        };
        tuned.retry_at = None;
        if self.is_suspended {
            self.play_later = true;
            return Ok(());
        }
        let (sender, ended) = oneshot::channel();
        let (title_sender, title) = watch::channel(None);
        let volume = *self.volume.borrow();
        let result = self
            .dependencies
            .streams
            .start_station(&tuned.station, volume, sender, title_sender);
        match result {
            Ok(control) => {
                self.playing = Some(Playing {
                    control,
                    ended,
                    message: JoinSet::new(),
                    title,
                });
                Ok(())
            }
            Err(error) => {
                self.give_up_station(&error.0);
                Err(error)
            }
        }
    }

    fn give_up_station(&mut self, reason: &str) {
        if let Some(tuned) = self.tuned.take() {
            tracing::warn!(url = tuned.station.url, "station failed: {reason}");
            self.report(&format!("{}: {UNPLAYABLE}", tuned.station.name));
            self.dependencies.announcer.set_comment(NOT_PLAYING.into());
        }
    }

    /// Stations aren't supposed to end, so this tries to get it back.
    fn station_ended(&mut self, end: StreamEnd) {
        let error = end.error.unwrap_or_else(|| "the station has ended".into());
        let Some(tuned) = &mut self.tuned else { return };
        if end.played >= STATION_STABLE {
            tuned.retries = 0;
        }
        if tuned.retries >= MAX_STATION_RETRIES {
            return self.give_up_station(&error);
        }
        let delay = Duration::from_secs(1 << tuned.retries);
        tuned.retries += 1;
        tuned.retry_at = Some(Instant::now() + delay);
        tracing::warn!(
            url = tuned.station.url,
            "station ended, trying again in {delay:?}: {error}"
        );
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
        if self.tuned.is_some() {
            self.leave_station().await;
            self.resume().await;
            return Skipped {
                skipped: 1,
                available: amount,
            };
        }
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
        self.leave_station().await;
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
        if self.tuned.is_none() && self.list.is_finished() {
            self.play_next().await;
        } else {
            self.play().await;
        }
    }

    /// Starts the current track, moving on to the following ones for as long as they fail to start. While suspended
    /// this only remembers to do so.
    async fn play(&mut self) {
        if self.tuned.is_some() {
            _ = self.play_station();
            return;
        }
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
                        title: watch::channel(None).1,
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
        if let Some(tuned) = &mut self.tuned {
            tuned.retry_at = None;
        }
        if let Some(mut playing) = self.playing.take() {
            // Otherwise a track which was played completely would be repeated by whatever follows
            if self.tuned.is_none() && playing.ended.try_recv().is_ok_and(|end| !end.played.is_zero()) {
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
        if self.tuned.is_some() {
            return self.station_ended(end);
        }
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
        self.report(&format!("{}: {message}", track.human));
    }

    fn report(&self, text: &str) {
        self.dependencies
            .announcer
            .say(format!(r#"<b style="color:red">Error: </b>{}"#, escape(text)));
    }
}

fn escape(text: &str) -> std::borrow::Cow<'_, str> {
    html_escape::encode_quoted_attribute(text)
}
