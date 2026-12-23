use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{oneshot, watch};

use super::*;
use crate::types::{NowPlaying, SearchResults, StreamControl, StreamEnd, TrackId};

const PLAYED: StreamEnd = StreamEnd {
    played: Duration::from_secs(1),
    error: None,
};

struct FakeStream {
    name: String,
    /// None once it has ended
    ended: Option<oneshot::Sender<StreamEnd>>,
    volume: f32,
}

#[derive(Default)]
struct State {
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
        });
        let index = state.streams.len() - 1;
        Ok(Box::new(FakeControl {
            fake: Arc::new(FakeStreams(self.0.clone())),
            index,
        }))
    }
}

#[async_trait]
impl StreamControl for FakeControl {
    fn set_volume(&self, volume: f32) {
        self.fake.0.state.lock().unwrap().streams[self.index].volume = volume;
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
}

struct Harness {
    player: Player,
    fake: Arc<Fake>,
}

fn track(name: &str) -> Track {
    Track {
        path: name.into(),
        human: name.into(),
    }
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
        .enqueue(vec![Track {
            path: "missing".into(),
            human: "<img src=\"x\"> & 'y'".into(),
        }])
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
