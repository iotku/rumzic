use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{oneshot, watch};

use super::*;
use crate::types::{MAX_QUEUE, NowPlaying, PlayerState, SearchResults, Status, StreamControl, StreamEnd, TrackId};

const PLAYED: StreamEnd = StreamEnd {
    played: Duration::from_secs(1),
    error: None,
};

struct FakeStream {
    name: String,
    /// None once it has ended
    ended: Option<oneshot::Sender<StreamEnd>>,
    volume: f32,
    played: Duration,
    /// Only for stations
    title: Option<watch::Sender<Option<String>>>,
}

#[derive(Default)]
struct State {
    /// Paths of tracks to be downloaded in advance, `-` for None
    preloads: Vec<String>,
    streams: Vec<FakeStream>,
    said: Vec<String>,
    comments: Vec<String>,
    rendered: Vec<NowPlaying>,
    /// Paths of random tracks, the last one is repeated forever
    randoms: Vec<&'static str>,
    /// Whether a stream was started while another one was still playing
    has_overlap: bool,
}

/// Stands in for everything the player depends on. Tracks named missing* fail to start, broken* end without playing
/// anything, vanish* drop their sender, panic* panic. The artwork of slow* isn't available until `artwork` is true.
struct Fake {
    state: Mutex<State>,
    artwork: watch::Sender<bool>,
}

struct FakeControl {
    fake: Arc<FakeStreams>,
    index: usize,
}

struct FakeStreams(Arc<Fake>);

impl Fake {
    fn end(&self, index: usize, end: StreamEnd) {
        let sender = self.state.lock().unwrap().streams[index].ended.take();
        if let Some(sender) = sender {
            _ = sender.send(end);
        }
    }
}

impl StreamFactory for FakeStreams {
    fn start(
        &self,
        track: &Track,
        volume: f32,
        ended: oneshot::Sender<StreamEnd>,
    ) -> Result<Box<dyn StreamControl>, UserError> {
        assert!(!track.path.starts_with("panic"), "requested by test");
        if track.path.starts_with("missing") {
            return Err(UserError::new("file <not> found"));
        }
        let mut state = self.0.state.lock().unwrap();
        state.has_overlap |= state.streams.iter().any(|stream| stream.ended.is_some());
        let ended = if track.path.starts_with("broken") {
            _ = ended.send(StreamEnd {
                played: Duration::ZERO,
                error: Some("exit code 1".into()),
            });
            None
        } else if track.path.starts_with("vanish") {
            None
        } else {
            Some(ended)
        };
        state.streams.push(FakeStream {
            name: track.path.clone(),
            ended,
            volume,
            played: Duration::ZERO,
            title: None,
        });
        let index = state.streams.len() - 1;
        Ok(Box::new(FakeControl {
            fake: Arc::new(FakeStreams(self.0.clone())),
            index,
        }))
    }

    fn start_station(
        &self,
        station: &Station,
        volume: f32,
        ended: oneshot::Sender<StreamEnd>,
        title: watch::Sender<Option<String>>,
    ) -> Result<Box<dyn StreamControl>, UserError> {
        let control = self.start(&track(&station.url), volume, ended)?;
        self.0.state.lock().unwrap().streams.last_mut().unwrap().title = Some(title);
        Ok(control)
    }

    fn preload(&self, track: Option<&Track>) {
        let path = track.map_or("-", |track| &track.path).to_owned();
        self.0.state.lock().unwrap().preloads.push(path);
    }
}

#[async_trait]
impl StreamControl for FakeControl {
    fn set_volume(&self, volume: f32) {
        self.fake.0.state.lock().unwrap().streams[self.index].volume = volume;
    }

    fn played(&self) -> Duration {
        self.fake.0.state.lock().unwrap().streams[self.index].played
    }

    async fn stop(self: Box<Self>) {
        tokio::task::yield_now().await; // stopping takes some time
        self.fake.0.end(self.index, PLAYED);
    }
}

impl Drop for FakeControl {
    fn drop(&mut self) {
        self.fake.0.end(self.index, PLAYED);
    }
}

impl Catalog for Fake {
    fn random(&self, _amount: usize) -> Result<Vec<Track>, UserError> {
        let mut state = self.state.lock().unwrap();
        let name = match state.randoms.len() {
            0 => return Ok(Vec::new()),
            1 => state.randoms[0],
            _ => state.randoms.remove(0),
        };
        drop(state);
        match name {
            "database error" => Err(UserError::new("<database error>")),
            "database panic" => panic!("requested by test"),
            _ => Ok(vec![track(name)]),
        }
    }
    fn by_id(&self, _id: i64) -> Result<Option<Track>, UserError> {
        unimplemented!()
    }
    fn search(&self, _query: &str) -> Result<SearchResults, UserError> {
        unimplemented!()
    }
}

#[async_trait]
impl Announcer for Fake {
    fn say(&self, html: String) {
        self.state.lock().unwrap().said.push(html);
    }
    fn set_comment(&self, html: String) {
        self.state.lock().unwrap().comments.push(html);
    }
    async fn render(&self, now_playing: &NowPlaying) -> String {
        self.state.lock().unwrap().rendered.push(now_playing.clone());
        if now_playing.track.path.starts_with("slow") {
            _ = self.artwork.subscribe().wait_for(|available| *available).await;
        }
        format!("now playing {}", now_playing.track.path)
    }
    fn render_station(&self, station: &Station, title: Option<&str>) -> String {
        format!("station {} {}", station.url, title.unwrap_or("-"))
    }
}

struct Harness {
    player: Player,
    fake: Arc<Fake>,
}

fn track(name: &str) -> Track {
    Track::new(name, name)
}

fn tracks(names: &str) -> Vec<Track> {
    names.split_whitespace().map(track).collect()
}

impl Harness {
    fn new() -> Self {
        Self::with_queue("")
    }

    fn with_queue(names: &str) -> Self {
        let fake = Arc::new(Fake {
            state: Mutex::default(),
            artwork: watch::Sender::new(false),
        });
        let dependencies = Dependencies {
            streams: Arc::new(FakeStreams(fake.clone())),
            catalog: fake.clone(),
            announcer: fake.clone(),
        };
        Self {
            player: Player::spawn(dependencies, 0.5, tracks(names)),
            fake,
        }
    }

    async fn enqueue(&self, names: &str) {
        self.player.enqueue(tracks(names)).await;
    }

    fn set_randoms(&self, names: &[&'static str]) {
        self.fake.state.lock().unwrap().randoms = names.to_vec();
    }

    /// Lets the most recently started stream play until its end.
    fn end(&self) {
        let index = self.fake.state.lock().unwrap().streams.len() - 1;
        self.fake.end(index, PLAYED);
    }

    fn history(&self) -> String {
        let state = self.fake.state.lock().unwrap();
        state
            .streams
            .iter()
            .map(|stream| stream.name.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn playing(&self) -> usize {
        self.fake
            .state
            .lock()
            .unwrap()
            .streams
            .iter()
            .filter(|stream| stream.ended.is_some())
            .count()
    }

    /// Checks which streams have been started, of which at most the last may still be playing.
    #[track_caller]
    fn check(&self, history: &str, is_playing: bool) {
        assert_eq!(
            (self.history().as_str(), self.playing()),
            (history, usize::from(is_playing))
        );
        let state = self.fake.state.lock().unwrap();
        assert!(!is_playing || state.streams.last().unwrap().ended.is_some());
        assert!(!state.has_overlap, "streams overlapped");
    }

    async fn remaining(&self) -> String {
        let items = self.player.remaining().await;
        items
            .iter()
            .map(|item| item.track.path.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn said(&self) -> Vec<String> {
        self.fake.state.lock().unwrap().said.clone()
    }

    fn said_count(&self, text: &str) -> usize {
        self.said().iter().filter(|message| message.contains(text)).count()
    }

    fn comment(&self) -> String {
        self.fake
            .state
            .lock()
            .unwrap()
            .comments
            .last()
            .cloned()
            .unwrap_or_default()
    }
}

/// Waits until no task has anything left to do, as time only advances then if it's paused.
async fn idle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

macro_rules! expect {
    ($harness:expr, $history:expr, $is_playing:expr) => {
        idle().await;
        $harness.check($history, $is_playing);
    };
}

#[tokio::test(start_paused = true)]
async fn plays_in_order() {
    let h = Harness::new();
    h.enqueue("a").await;
    h.enqueue("b").await;
    expect!(h, "a", true);
    assert_eq!(h.comment(), "now playing a");
    h.end();
    expect!(h, "a b", true);
    h.end();
    expect!(h, "a b", false);
    assert_eq!(h.comment(), "Not Playing.");
    assert_eq!(h.remaining().await, "", "finished track remains");
    h.enqueue("c").await;
    expect!(h, "a b c", true);
    assert_eq!(h.said(), ["now playing a", "now playing b", "now playing c"]);
}

#[tokio::test(start_paused = true)]
async fn initial_queue_is_not_played() {
    let h = Harness::with_queue("a b");
    expect!(h, "", false);
    assert_eq!(h.remaining().await, "a b");
    h.player.resume().await;
    expect!(h, "a", true);
    h.player.resume().await;
    expect!(h, "a", true);
}

#[tokio::test(start_paused = true)]
async fn now_playing_counts_remaining_tracks() {
    let h = Harness::new();
    h.set_randoms(&["r"]);
    h.enqueue("a b").await;
    idle().await;
    h.player.enable_radio().await.unwrap();
    h.player.skip(1).await;
    idle().await;
    let rendered = h.fake.state.lock().unwrap().rendered.clone();
    assert_eq!(
        rendered,
        [
            NowPlaying {
                track: track("a"),
                radio: false,
                queued: 2
            },
            NowPlaying {
                track: track("b"),
                radio: true,
                queued: 1
            },
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn skip_during_announcement() {
    let h = Harness::new();
    h.enqueue("slow-a slow-b c d").await;
    idle().await; // slow-a is being rendered
    h.player.skip(1).await;
    expect!(h, "slow-a slow-b", true);
    assert!(h.said().is_empty());
    h.fake.artwork.send_replace(true);
    idle().await;
    assert_eq!(h.said(), ["now playing slow-b"]);
    assert_eq!(h.fake.state.lock().unwrap().comments, ["now playing slow-b"]);

    h.end();
    expect!(h, "slow-a slow-b c", true); // reacting to the end of slow-a would have moved on to d
}

#[tokio::test(start_paused = true)]
async fn stop_during_announcement() {
    let h = Harness::new();
    h.enqueue("slow").await;
    idle().await;
    h.player.stop().await;
    h.fake.artwork.send_replace(true);
    idle().await;
    assert!(h.said().is_empty());
    assert_eq!(h.comment(), "Not Playing.");
}

#[tokio::test(start_paused = true)]
async fn unplayable_tracks_are_skipped() {
    let h = Harness::new();
    h.enqueue("a missing broken vanish panic b").await;
    h.end();
    expect!(h, "a broken vanish b", true);
    let error = r#"<b style="color:red">Error: </b>"#;
    assert_eq!(
        h.said()[1..5],
        [
            format!("{error}missing: file &lt;not&gt; found"),
            format!("{error}broken: could not be played"),
            format!("{error}vanish: could not be played"),
            format!("{error}panic: could not be played"),
        ]
    );

    let h = Harness::new();
    h.enqueue("missing broken").await;
    expect!(h, "broken", false);
    assert_eq!(h.comment(), "Not Playing.");
    assert_eq!(h.remaining().await, "");
}

#[tokio::test(start_paused = true)]
async fn titles_are_escaped() {
    let h = Harness::new();
    h.player
        .enqueue(vec![Track::new("missing", "<img src=\"x\"> & 'y'")])
        .await;
    let said = h.said();
    assert!(
        said[0].contains("&lt;img src=&quot;x&quot;&gt; &amp; &#x27;y&#x27;: file"),
        "{said:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn many_unplayable_tracks() {
    let h = Harness::new();
    h.enqueue(&"missing broken ".repeat(5000)).await;
    h.enqueue("a").await;
    idle().await;
    assert!(h.history().ends_with("broken a"));
    assert_eq!(h.said_count("Error"), 10_000);
    assert_eq!(h.playing(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_skips() {
    let h = Harness::new();
    let names: Vec<_> = (0..=20).map(|number| number.to_string()).collect();
    h.enqueue(&names.join(" ")).await;
    let skips: Vec<_> = (0..20)
        .map(|_| {
            let player = h.player.clone();
            tokio::spawn(async move { player.skip(1).await })
        })
        .collect();
    for skip in skips {
        assert_eq!(skip.await.unwrap().skipped, 1);
    }
    h.check(&names.join(" "), true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_commands() {
    let h = Harness::new();
    h.set_randoms(&["r", "missing", "broken", "r"]);
    let tasks: Vec<_> = (0..16)
        .map(|seed| {
            let (player, fake) = (h.player.clone(), h.fake.clone());
            tokio::spawn(async move {
                for step in 0..100 {
                    match (seed * 7 + step * 5) % 13 {
                        0 => player.enqueue(tracks("a broken b")).await,
                        1 => player.enqueue_next(track("missing")).await,
                        2 => player.play_now(track("x")).await,
                        3 | 4 => _ = player.skip(step % 3).await,
                        5 => player.stop().await,
                        6 => player.resume().await,
                        7 => _ = player.enable_radio().await,
                        8 => _ = player.disable_radio().await,
                        9 => player.disconnected().await,
                        10 => player.reconnected().await,
                        11 => player.set_volume(0.1).await,
                        _ => {
                            let count = fake.state.lock().unwrap().streams.len();
                            if count > 0 {
                                fake.end(count - 1, PLAYED);
                            }
                        }
                    }
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    h.player.reconnected().await;
    h.player.play_now(track("last")).await;
    assert_eq!(h.fake.state.lock().unwrap().streams.last().unwrap().name, "last");
    assert_eq!(h.playing(), 1);
    h.player.shutdown().await;
    assert_eq!(h.playing(), 0);
    assert!(!h.fake.state.lock().unwrap().has_overlap);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_during_advance() {
    for _ in 0..200 {
        let h = Harness::new();
        h.enqueue("a b").await;
        let fake = h.fake.clone();
        let end = tokio::spawn(async move { fake.end(0, PLAYED) });
        h.player.stop().await;
        end.await.unwrap();
        h.player.remaining().await; // would come after anything stop has left behind
        h.check(&h.history(), false);
    }
}

#[tokio::test(start_paused = true)]
async fn end_races_with_command() {
    // The player's task doesn't run between the end and the command, so both are waiting for it. It may pick either
    // one first, but must not lose or repeat a track.
    for _ in 0..50 {
        let h = Harness::new();
        h.enqueue("a b c d").await;
        h.end();
        h.player.stop().await;
        expect!(h, &h.history(), false);
        assert_eq!(h.remaining().await, "b c d", "a has been played until its end");

        let h = Harness::new();
        h.enqueue("a b c d").await;
        h.end();
        h.player.skip(1).await;
        idle().await;
        let history = h.history();
        assert!(history == "a b" || history == "a b c", "{history}");
        assert_eq!(h.playing(), 1);

        let h = Harness::new();
        h.enqueue("a b").await;
        h.end();
        h.player.disconnected().await;
        assert_eq!(h.remaining().await, "b");
        h.player.reconnected().await;
        idle().await;
        assert!(["a b", "a b b"].contains(&h.history().as_str()));

        let h = Harness::new();
        h.enqueue("a b").await;
        h.end();
        assert_eq!(h.player.shutdown().await, tracks("b"));
    }
}

#[tokio::test(start_paused = true)]
async fn skip_amounts() {
    let h = Harness::new();
    h.enqueue("a b c d").await;
    assert_eq!(
        h.player.skip(12).await,
        Skipped {
            skipped: 1,
            available: 3
        }
    );
    expect!(h, "a b", true);
    assert_eq!(
        h.player.skip(2).await,
        Skipped {
            skipped: 2,
            available: 2
        }
    );
    expect!(h, "a b d", true);
    assert_eq!(
        h.player.skip(1).await,
        Skipped {
            skipped: 0,
            available: 0
        }
    );
    expect!(h, "a b d", false);
    assert_eq!(h.remaining().await, "");
    assert_eq!(h.comment(), "Not Playing.");
}

#[tokio::test(start_paused = true)]
async fn stop_and_resume() {
    let h = Harness::new();
    h.player.resume().await; // nothing to play
    h.player.stop().await;
    assert_eq!(h.comment(), "", "there was nothing to stop");
    h.enqueue("a").await;
    h.player.stop().await;
    expect!(h, "a", false);
    assert_eq!(h.comment(), "Not Playing.");
    h.player.resume().await;
    expect!(h, "a a", true);
    h.player.stop().await;
    h.enqueue("").await; // nothing new, so there's no reason to start
    expect!(h, "a a", false);
    h.enqueue("b").await; // continues with b rather than repeating a
    expect!(h, "a a b", true);
    h.end();
    expect!(h, "a a b", false);
    h.player.resume().await; // there's nothing else
    expect!(h, "a a b b", true);
}

#[tokio::test(start_paused = true)]
async fn pending_tracks_are_kept() {
    let h = Harness::new();
    h.player.enqueue_next(track("a")).await;
    expect!(h, "", false);
    h.enqueue("b").await;
    expect!(h, "a", true);
    h.end();
    expect!(h, "a b", true);

    let h = Harness::with_queue("a b");
    h.player.play_now(track("x")).await;
    expect!(h, "x", true);
    assert_eq!(h.remaining().await, "x a b");
}

#[tokio::test(start_paused = true)]
async fn play_now() {
    let h = Harness::new();
    h.enqueue("a b").await;
    h.player.play_now(track("x")).await;
    expect!(h, "a x", true);
    h.end();
    expect!(h, "a x b", true);
}

#[tokio::test(start_paused = true)]
async fn volume() {
    let h = Harness::new();
    assert_eq!(h.player.volume().await, 0.5);
    h.enqueue("a b").await;
    h.player.set_volume(0.25).await;
    assert_eq!(h.player.volume().await, 0.25);
    h.player.skip(1).await;
    let volumes: Vec<_> = h
        .fake
        .state
        .lock()
        .unwrap()
        .streams
        .iter()
        .map(|stream| stream.volume)
        .collect();
    assert_eq!(volumes, [0.25, 0.25]);
}

#[tokio::test(start_paused = true)]
async fn ids_stay_with_their_track() {
    let h = Harness::new();
    h.enqueue("a a a").await;
    let before = h.player.remaining().await;
    assert_eq!(before.iter().map(|item| item.id).collect::<HashSet<TrackId>>().len(), 3);
    h.player.skip(1).await;
    assert_eq!(h.player.remaining().await, before[1..]);
    h.enqueue("a").await;
    assert!(!before.contains(h.player.remaining().await.last().unwrap()));
}

#[tokio::test(start_paused = true)]
async fn radio() {
    let h = Harness::new();
    assert_eq!(
        h.player.enable_radio().await,
        Err(UserError::new("no local tracks available"))
    );
    assert!(!h.player.disable_radio().await, "radio enabled without tracks");

    h.set_randoms(&["r"]);
    h.player.enable_radio().await.unwrap();
    expect!(h, "r", true);
    h.player.enqueue_next(track("x")).await;
    h.end();
    expect!(h, "r x", true); // queued tracks come before random ones
    h.end();
    expect!(h, "r x r", true);
    assert_eq!(
        h.player.skip(5).await,
        Skipped {
            skipped: 1,
            available: 5
        }
    );
    expect!(h, "r x r r", true);
    assert_eq!(h.remaining().await, "r");
    h.player.stop().await;
    expect!(h, "r x r r", false);
    assert!(!h.player.disable_radio().await, "radio still enabled after stop");
}

#[tokio::test(start_paused = true)]
async fn radio_gives_up() {
    for name in ["missing", "broken", "panic"] {
        let h = Harness::new();
        h.set_randoms(&[name]);
        h.player.enable_radio().await.unwrap();
        idle().await;
        assert_eq!(h.playing(), 0);
        assert_eq!(h.said_count("Error"), 5, "{name}");
        assert_eq!(
            h.said().last().unwrap(),
            "Disabled Radio Mode, too many tracks could not be played."
        );
        assert_eq!(h.said().len(), 6);
        assert!(!h.player.disable_radio().await);
    }
}

#[tokio::test(start_paused = true)]
async fn radio_failures_must_be_consecutive() {
    let h = Harness::new();
    h.set_randoms(&["a", "missing", "broken", "missing", "broken", "b", "missing", "c"]);
    h.player.enable_radio().await.unwrap();
    expect!(h, "broken broken b", true); // a was only used to check whether there are any tracks
    h.end();
    expect!(h, "broken broken b c", true);
    assert!(h.player.disable_radio().await);
}

#[tokio::test(start_paused = true)]
async fn radio_runs_out_of_tracks() {
    for (random, message) in [
        ("database error", "Disabled Radio Mode: &lt;database error&gt;"),
        ("database panic", "Disabled Radio Mode: could not get a random track"),
    ] {
        let h = Harness::new();
        h.set_randoms(&["r", "r", random]);
        h.player.enable_radio().await.unwrap();
        expect!(h, "r", true);
        h.end();
        expect!(h, "r", false);
        assert_eq!(h.said().last().unwrap(), message);
        assert!(!h.player.disable_radio().await);
        h.enqueue("a").await;
        expect!(h, "r a", true);
    }
}

#[tokio::test(start_paused = true)]
async fn reconnecting_repeats_interrupted_track() {
    let h = Harness::new();
    h.enqueue("a b").await;
    idle().await;
    h.player.disconnected().await;
    h.player.disconnected().await;
    expect!(h, "a", false);
    assert_eq!(h.remaining().await, "a b");
    h.player.resume().await;
    expect!(h, "a", false);
    h.player.reconnected().await;
    expect!(h, "a a", true);
    h.player.reconnected().await;
    expect!(h, "a a", true);
    assert_eq!(h.said(), ["now playing a", "now playing a"], "counted as failure");
    h.end();
    expect!(h, "a a b", true);
}

#[tokio::test(start_paused = true)]
async fn reconnecting_without_playback() {
    let h = Harness::with_queue("a");
    h.player.reconnected().await;
    expect!(h, "", false);
    assert_eq!(h.comment(), "Not Playing.");
    h.player.disconnected().await;
    h.player.reconnected().await;
    expect!(h, "", false);
    assert_eq!(h.comment(), "Not Playing.");
}

#[tokio::test(start_paused = true)]
async fn playback_requested_while_disconnected() {
    // Queued before, whether it was playing by then, command, played after reconnecting, remaining
    for (queue, was_playing, command, played, remaining) in [
        ("", false, "enqueue", "x", "x"),
        ("a", false, "enqueue", "a", "a x"),
        ("a", true, "enqueue", "a a", "a x"),
        ("a", false, "play_now", "x", "x a"),
        ("a", true, "play_now", "a x", "x"),
        ("a", false, "resume", "a", "a"),
        ("", false, "resume", "", ""),
        ("a", false, "enqueue_next", "", "a x"),
        ("a", true, "enqueue_next", "a a", "a x"),
        ("", false, "radio", "r", "r"),
        ("a", false, "radio", "a", "a"),
        ("a", true, "radio", "a a", "a"),
        ("a b", true, "skip", "a b", "b"),
        ("a", true, "skip", "a", ""),
        ("a b", true, "stop", "a", "a b"),
    ] {
        let h = Harness::with_queue(queue);
        h.set_randoms(&["r"]);
        if was_playing {
            h.player.resume().await;
        }
        h.player.disconnected().await;
        let before = h.history();
        match command {
            "enqueue" => h.enqueue("x").await,
            "enqueue_next" => h.player.enqueue_next(track("x")).await,
            "play_now" => h.player.play_now(track("x")).await,
            "resume" => h.player.resume().await,
            "radio" => h.player.enable_radio().await.unwrap(),
            "skip" => _ = h.player.skip(1).await,
            "stop" => h.player.stop().await,
            _ => unreachable!(),
        }
        expect!(h, &before, false);
        h.player.reconnected().await;
        idle().await;
        let context = format!("{command} with {queue:?}, playing: {was_playing}");
        assert_eq!(h.history(), played, "{context}");
        assert_eq!(h.playing(), usize::from(played != before), "{context}");
        assert_eq!(h.remaining().await, remaining, "{context}");
    }
}

#[tokio::test(start_paused = true)]
async fn stop_while_disconnected_forgets_requests() {
    let h = Harness::new();
    h.player.disconnected().await;
    h.enqueue("a b").await;
    h.player.play_now(track("x")).await;
    assert_eq!(h.remaining().await, "x a b", "a hasn't been played");
    h.player.stop().await;
    h.player.reconnected().await;
    expect!(h, "", false);
    h.player.resume().await;
    expect!(h, "x", true);
}

#[tokio::test(start_paused = true)]
async fn finished_track_requested_while_disconnected() {
    let h = Harness::new();
    h.enqueue("a").await;
    h.end();
    expect!(h, "a", false);
    h.player.disconnected().await;
    h.player.resume().await;
    assert_eq!(h.remaining().await, "a");
    h.player.reconnected().await;
    expect!(h, "a a", true);
}

#[tokio::test(start_paused = true)]
async fn radio_survives_disconnect() {
    let h = Harness::new();
    h.set_randoms(&["r"]);
    h.player.enable_radio().await.unwrap();
    for _ in 0..10 {
        h.player.disconnected().await;
        h.player.reconnected().await;
    }
    idle().await;
    assert_eq!(h.playing(), 1);
    assert_eq!(h.said_count("Error"), 0);
    h.end();
    idle().await;
    assert_eq!(h.playing(), 1);
    assert_eq!(h.history().split(' ').count(), 12);
    assert!(h.player.disable_radio().await);
}

#[tokio::test(start_paused = true)]
async fn shutdown() {
    let h = Harness::new();
    h.set_randoms(&["r"]);
    h.enqueue("a b").await;
    h.player.set_volume(0.75).await;
    assert_eq!(h.player.shutdown().await, tracks("a b"));
    h.check("a", false);

    h.enqueue("c").await;
    h.player.play_now(track("c")).await;
    h.player.resume().await;
    h.player.skip(1).await;
    assert!(h.player.enable_radio().await.is_err());
    h.player.disconnected().await;
    h.player.reconnected().await;
    expect!(h, "a", false);
    // These may be written to disk more than once
    assert_eq!(h.player.shutdown().await, tracks("a b"));
    assert_eq!(h.player.volume().await, 0.75);

    let h = Harness::new();
    h.enqueue("a").await;
    h.end();
    idle().await;
    assert_eq!(h.player.shutdown().await, []);

    let h = Harness::new();
    h.enqueue("a b").await;
    h.player.disconnected().await;
    assert_eq!(h.player.shutdown().await, tracks("a b"));
}

#[tokio::test(start_paused = true)]
async fn task_ends_with_its_handles() {
    let Harness { player, fake } = Harness::new();
    let other = player.clone();
    player.enqueue(tracks("slow b")).await;
    drop(player);
    idle().await;
    other.resume().await;
    assert!(fake.state.lock().unwrap().streams[0].ended.is_some());
    drop(other);
    idle().await;
    assert!(fake.state.lock().unwrap().streams[0].ended.is_none());
    assert_eq!(Arc::strong_count(&fake), 1, "something is still running");
}

#[tokio::test]
async fn commands_without_task() {
    let (commands, _) = mpsc::channel(1);
    let player = Player {
        commands,
        volume: watch::channel(0.5).1,
        state: watch::channel(Arc::new(PlayerState {
            status: Status::Stopped,
            elapsed: Duration::ZERO,
            measured: tokio::time::Instant::now(),
            queue: Vec::new(),
            station: None,
            station_title: None,
            shuffle: false,
            volume: 0.5,
        }))
        .1,
    };
    player.enqueue(tracks("a")).await;
    player.disconnected().await;
    assert_eq!(
        player.skip(1).await,
        Skipped {
            skipped: 0,
            available: 0
        }
    );
    assert!(player.enable_radio().await.is_err());
    assert!(player.remaining().await.is_empty());
    assert_eq!(player.volume().await, 0.5);
    assert!(player.shutdown().await.is_empty());
}

impl Harness {
    /// Lets time pass while the current stream is playing
    async fn play_for(&self, seconds: u64) {
        for _ in 0..seconds * 4 {
            tokio::time::sleep(TICK).await;
            if let Some(stream) = self.fake.state.lock().unwrap().streams.last_mut() {
                stream.played += TICK;
            }
        }
    }

    fn preloads(&self) -> String {
        std::mem::take(&mut self.fake.state.lock().unwrap().preloads).join(" ")
    }

    fn set_title(&self, title: &str) {
        let state = self.fake.state.lock().unwrap();
        let sender = state.streams.last().unwrap().title.as_ref().unwrap();
        sender.send_replace(Some(title.into()));
    }

    fn fail(&self) {
        let index = self.fake.state.lock().unwrap().streams.len() - 1;
        self.fake.end(index, StreamEnd::default());
    }

    async fn ids(&self, names: &str) -> HashSet<TrackId> {
        let items = self.player.remaining().await.into_iter();
        items
            .filter(|item| names.split_whitespace().any(|name| name == item.track.path))
            .map(|item| item.id)
            .collect()
    }

    async fn id(&self, name: &str) -> TrackId {
        self.ids(name).await.into_iter().next().unwrap()
    }

    async fn tune(&self, url: &str) {
        self.player.play_station(station(url)).await.unwrap();
    }
}

const TICK: Duration = Duration::from_millis(250);

fn station(url: &str) -> Station {
    Station {
        url: url.into(),
        ..Station::default()
    }
}

#[tokio::test(start_paused = true)]
async fn adding_several_tracks() {
    let h = Harness::new();
    assert_eq!(h.player.add(tracks("a b"), Position::End).await, 2);
    expect!(h, "a", true);
    h.player.add(tracks("x y"), Position::Next).await;
    assert_eq!(h.remaining().await, "a x y b");
    h.player.add(tracks("m n"), Position::Now).await;
    expect!(h, "a m", true);
    assert_eq!(h.remaining().await, "m n x y b");

    let many = (0..MAX_QUEUE).map(|n| track(&n.to_string())).collect();
    assert_eq!(h.player.add(many, Position::End).await, MAX_QUEUE - 5);
    assert_eq!(h.player.add(tracks("z"), Position::Now).await, 0);
    expect!(h, "a m", true);
}

#[tokio::test(start_paused = true)]
async fn removing_tracks() {
    let h = Harness::new();
    h.enqueue("a b c d e").await;
    h.player.remove(h.ids("b d").await).await;
    expect!(h, "a", true);
    assert_eq!(h.remaining().await, "a c e");
    h.player.remove(h.ids("a c").await).await;
    expect!(h, "a e", true);
    h.player.remove(h.ids("e").await).await;
    expect!(h, "a e", false);
    assert_eq!(
        (h.remaining().await.as_str(), h.comment().as_str()),
        ("", "Not Playing.")
    );

    h.enqueue("f g h").await;
    h.player.clear().await;
    assert_eq!(h.remaining().await, "f");
    h.player.stop().await;
    h.player.remove(h.ids("f").await).await;
    h.enqueue("i").await;
    expect!(h, "a e f i", true);
    h.player.stop().await;
    h.player.clear().await;
    assert_eq!(h.remaining().await, "");
    h.player.resume().await;
    expect!(h, "a e f i", false);
}

#[tokio::test(start_paused = true)]
async fn removing_the_current_track_continues_shuffling() {
    let h = Harness::new();
    h.set_randoms(&["r1", "r1", "r2"]);
    h.player.enable_radio().await.unwrap();
    expect!(h, "r1", true);
    h.player.remove(h.ids("r1").await).await;
    expect!(h, "r1 r2", true);
}

#[tokio::test(start_paused = true)]
async fn reordering_and_jumping() {
    let h = Harness::new();
    h.enqueue("a b c d").await;
    let before = h.id("b").await;
    h.player.move_before(h.ids("d").await, Some(before)).await;
    assert_eq!(h.remaining().await, "a d b c");
    let c = h.id("c").await;
    assert!(h.player.jump_to(c).await);
    expect!(h, "a c", true);
    assert_eq!(h.remaining().await, "c d b");
    assert!(!h.player.jump_to(TrackId(12345)).await);
    expect!(h, "a c", true);
    assert!(h.player.jump_to(c).await, "can't start over");
    expect!(h, "a c c", true);
}

#[tokio::test(start_paused = true)]
async fn next_track_is_preloaded() {
    let h = Harness::new();
    h.enqueue("a b c").await;
    h.play_for(29).await;
    assert_eq!(h.preloads(), "");
    h.play_for(3).await;
    assert_eq!(h.preloads(), "b");
    h.play_for(60).await;
    assert_eq!(h.preloads(), "", "downloaded again");

    // Only once it's clear which track will be next
    for name in ["c", "b", "c"] {
        let first = h.player.remaining().await[1].id;
        h.player.move_before(h.ids(name).await, Some(first)).await;
        h.play_for(2).await;
    }
    assert_eq!(h.preloads(), "");
    h.play_for(5).await;
    assert_eq!(h.preloads(), "c");

    h.player.skip(1).await;
    h.play_for(20).await;
    assert_eq!(h.preloads(), "", "skipping downloads everything");
    h.play_for(12).await;
    assert_eq!(h.preloads(), "b");
    h.player.remove(h.ids("b").await).await;
    h.play_for(1).await;
    assert_eq!(h.preloads(), "-", "removed track is still downloaded");
    h.enqueue("d").await;
    h.play_for(6).await;
    assert_eq!(h.preloads(), "d");
    h.player.stop().await;
    assert_eq!(h.preloads(), "-");
}

#[tokio::test(start_paused = true)]
async fn stations_interrupt_the_queue() {
    let h = Harness::new();
    h.enqueue("a b").await;
    h.tune("s1").await;
    expect!(h, "a s1", true);
    assert_eq!(h.remaining().await, "a b");
    h.play_for(40).await;
    assert_eq!(h.preloads(), "");
    assert_eq!(h.player.add(tracks("c"), Position::End).await, 1);
    h.enqueue_next("x").await;
    h.tune("s2").await;
    expect!(h, "a s1 s2", true);

    // Each of these returns to the queue, beginning the interrupted track again
    assert_eq!(h.player.skip(1).await.skipped, 1);
    expect!(h, "a s1 s2 a", true);
    h.tune("s").await;
    h.player.resume().await;
    expect!(h, "a s1 s2 a s a", true);
    h.tune("s").await;
    h.player.jump_to(h.id("c").await).await;
    expect!(h, "a s1 s2 a s a s c", true);
    h.tune("s").await;
    h.player.stop().await;
    expect!(h, "a s1 s2 a s a s c s", false);
    assert_eq!(h.comment(), "Not Playing.");
    assert_eq!(h.player.state().borrow().station, None);

    assert!(h.player.play_station(station("missing")).await.is_err());
    idle().await;
    let state = h.player.state().borrow().clone();
    assert_eq!((state.status, &state.station), (Status::Stopped, &None));
}

impl Harness {
    async fn enqueue_next(&self, name: &str) {
        self.player.enqueue_next(track(name)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn stations_are_announced_with_their_title() {
    let h = Harness::new();
    h.tune("s").await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(h.said().is_empty(), "announced without any audio");
    h.play_for(5).await;
    assert_eq!(h.said(), ["station s -"]);
    h.set_title("A");
    h.play_for(2).await;
    h.set_title("B");
    h.play_for(1).await;
    assert_eq!(h.player.state().borrow().station_title.as_deref(), Some("B"));
    h.play_for(20).await;
    assert_eq!(h.said(), ["station s -", "station s B"]);
    assert_eq!(h.comment(), "station s B");
}

#[tokio::test(start_paused = true)]
async fn stations_are_tuned_in_again() {
    let h = Harness::new();
    h.enqueue("a").await;
    h.tune("s").await;
    h.play_for(70).await;
    for _ in 0..5 {
        h.fail();
        idle().await;
        assert_eq!(h.player.state().borrow().status, Status::Loading);
        tokio::time::sleep(Duration::from_secs(20)).await;
    }
    expect!(h, "a s s s s s s", true);
    h.fail();
    tokio::time::sleep(Duration::from_secs(60)).await;
    expect!(h, "a s s s s s s", false);
    assert_eq!(h.said_count("could not be played"), 1);
    assert_eq!(h.remaining().await, "a", "the queue has changed");

    // Stopping while waiting
    h.tune("t").await;
    h.fail();
    idle().await;
    h.player.stop().await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    expect!(h, "a s s s s s s t", false);
}

#[tokio::test(start_paused = true)]
async fn stations_survive_disconnects() {
    let h = Harness::new();
    h.enqueue("a").await;
    h.tune("s").await;
    h.player.disconnected().await;
    expect!(h, "a s", false);
    h.player.reconnected().await;
    expect!(h, "a s s", true);
    h.player.disconnected().await;
    h.player.resume().await;
    h.player.reconnected().await;
    expect!(h, "a s s a", true);
}

#[tokio::test(start_paused = true)]
async fn state_is_published() {
    let h = Harness::with_queue("a b");
    let mut receiver = h.player.state();
    assert_eq!(receiver.borrow_and_update().queue.len(), 2);
    h.player.resume().await;
    receiver.changed().await.unwrap();
    assert_eq!(receiver.borrow_and_update().status, Status::Loading);
    h.play_for(2).await;
    let state = receiver.borrow_and_update().clone();
    assert_eq!(state.status, Status::Playing);
    h.play_for(20).await;
    assert!(!receiver.has_changed().unwrap(), "nothing happened");
    tokio::time::sleep(Duration::from_secs(3)).await; // without any audio
    assert!(receiver.has_changed().unwrap());
    let late = receiver.borrow_and_update().elapsed;
    assert!((21..24).contains(&late.as_secs()), "{late:?}");
    h.player.set_volume(0.7).await;
    assert_eq!(receiver.borrow_and_update().volume, 0.7);
    h.set_randoms(&["r"]);
    h.player.enable_radio().await.unwrap();
    idle().await;
    assert!(receiver.borrow_and_update().shuffle);
}
