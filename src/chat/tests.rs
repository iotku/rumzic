//! Runs commands against fakes of everything they control. Time is paused, so sleeping merely waits until all of the
//! tasks have nothing left to do.

use std::path::Path;
use std::process::Command as Process;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::{DynamicImage, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};
use regex::Regex;
use tokio::time::{Instant, sleep};

use super::html::length;
use super::*;
use crate::types::{QueueItem, SearchResults, Skipped, Track, TrackId, UserError};
use crate::ytdlp::is_url;

const EVIL: &str = r#"<img src=x> "quoted" & 'single'"#;
const EVIL_ESCAPED: &str = "&lt;img src=x&gt; &quot;quoted&quot; &amp; &#x27;single&#x27;";

#[derive(Default)]
struct State {
    events: Vec<String>,
    radio: bool,
    volume: f32,
    remaining: Vec<Track>,
    skipped: Option<Skipped>,
    local: Vec<Track>,
    results: SearchResults,
    hash: String,
    /// Makes everything which can fail do so
    error: Option<String>,
    title_error: bool,
    title: String,
    delay: Duration,
    thumbnail: Option<DynamicImage>,
}

#[derive(Default)]
struct Fake(Mutex<State>);

impl Fake {
    fn log(&self, event: impl Into<String>) {
        self.0.lock().unwrap().events.push(event.into());
    }

    fn with<T>(&self, action: impl FnOnce(&mut State) -> T) -> T {
        action(&mut self.0.lock().unwrap())
    }

    fn check(&self) -> Result<(), UserError> {
        self.with(|state| state.error.clone().map_or(Ok(()), |error| Err(UserError(error))))
    }

    async fn delay(&self) {
        let delay = self.with(|state| state.delay);
        if !delay.is_zero() {
            sleep(delay).await;
        }
    }
}

impl Server for Fake {
    fn own_name(&self) -> String {
        "Bot".into()
    }
    fn own_hash(&self) -> String {
        self.with(|state| state.hash.clone())
    }
    fn say(&self, html: String) {
        assert_well_formed(&html);
        self.log(format!("say {html}"));
    }
    fn tell(&self, username: &str, html: String) {
        assert_well_formed(&html);
        self.log(format!("tell {username} {html}"));
    }
    fn follow(&self, username: &str) {
        self.log(format!("follow {username}"));
    }
    fn add_target(&self, username: &str) {
        self.log(format!("target {username}"));
    }
    fn remove_target(&self, username: &str) {
        self.log(format!("untarget {username}"));
    }
    fn refresh_targets(&self) {
        self.log("refresh");
    }
}

fn paths(tracks: &[Track]) -> String {
    tracks
        .iter()
        .map(|track| format!("{}={}", track.path, track.human))
        .collect::<Vec<_>>()
        .join(",")
}

#[async_trait]
impl Playback for Fake {
    async fn resume(&self) {
        self.log("resume");
    }
    async fn enqueue(&self, tracks: Vec<Track>) {
        self.log(format!("enqueue {}", paths(&tracks)));
    }
    async fn enqueue_next(&self, track: Track) {
        self.log(format!("next {}", paths(&[track])));
    }
    async fn play_now(&self, track: Track) {
        self.log(format!("now {}", paths(&[track])));
    }
    async fn skip(&self, amount: usize) -> Skipped {
        self.log(format!("skip {amount}"));
        self.with(|state| state.skipped).expect("no result for skip")
    }
    async fn stop(&self) {
        self.log("stop");
    }
    async fn enable_radio(&self) -> Result<(), UserError> {
        self.check()?;
        self.with(|state| state.radio = true);
        Ok(())
    }
    async fn disable_radio(&self) -> bool {
        self.with(|state| std::mem::take(&mut state.radio))
    }
    async fn remaining(&self) -> Vec<QueueItem> {
        let tracks = self.with(|state| state.remaining.clone());
        tracks
            .into_iter()
            .enumerate()
            .map(|(i, track)| QueueItem {
                id: TrackId(i as u64),
                track,
            })
            .collect()
    }
    async fn volume(&self) -> f32 {
        self.with(|state| state.volume)
    }
    async fn set_volume(&self, volume: f32) {
        self.with(|state| state.volume = volume);
    }
}

impl Catalog for Fake {
    fn random(&self, amount: usize) -> Result<Vec<Track>, UserError> {
        self.check()?;
        Ok(self.with(|state| state.local.iter().take(amount).cloned().collect()))
    }
    fn by_id(&self, id: i64) -> Result<Option<Track>, UserError> {
        self.check()?;
        Ok(self.with(|state| usize::try_from(id).ok().and_then(|id| state.local.get(id).cloned())))
    }
    fn search(&self, query: &str) -> Result<SearchResults, UserError> {
        self.check()?;
        self.log(format!("find {query}"));
        Ok(self.with(|state| state.results.clone()))
    }
}

#[async_trait]
impl Lookup for Fake {
    fn is_allowed(&self, url: &str) -> bool {
        url.starts_with("https://good/")
    }
    async fn track(&self, url: &str) -> Result<Track, UserError> {
        assert!(self.is_allowed(url));
        self.delay().await;
        self.check()?;
        self.with(|state| {
            if state.title_error {
                Err(UserError::new("no title"))
            } else {
                Ok(Track::new(url, &state.title))
            }
        })
    }
    async fn search(&self, query: &str) -> Result<String, UserError> {
        self.check()?;
        Ok(format!("https://good/{}", query.replace(' ', "_")))
    }
    async fn thumbnail(&self, _url: &str) -> Result<DynamicImage, UserError> {
        self.delay().await;
        self.with(|state| state.thumbnail.clone())
            .ok_or_else(|| UserError::new("no thumbnail"))
    }
}

#[async_trait]
impl Admin for Fake {
    async fn save_config(&self) -> Result<(), UserError> {
        self.check()
    }
    async fn reload(&self) -> Result<String, UserError> {
        self.check()?;
        Ok(format!("Loaded {EVIL}"))
    }
}

struct Bot {
    fake: Arc<Fake>,
    dispatcher: Dispatcher,
}

fn bot_with(prefix: &str, max_lines: usize) -> Bot {
    let fake = Arc::new(Fake::default());
    fake.with(|state| state.title = "Title".into());
    let dependencies = Dependencies {
        server: fake.clone(),
        playback: fake.clone(),
        catalog: fake.clone(),
        lookup: fake.clone(),
        admin: fake.clone(),
    };
    Bot {
        fake,
        dispatcher: Dispatcher::new(dependencies, prefix.into(), max_lines),
    }
}

fn bot() -> Bot {
    bot_with("!", 5)
}

impl Bot {
    /// Everything which happened until now
    async fn events(&self) -> Vec<String> {
        sleep(Duration::from_millis(1)).await;
        self.fake.with(|state| std::mem::take(&mut state.events))
    }

    /// Runs a command sent to the channel
    async fn run(&self, command: &str) -> Vec<String> {
        self.dispatcher.dispatch("user", &format!("!{command}"), false);
        self.events().await
    }

    async fn run_private(&self, command: &str) -> Vec<String> {
        self.dispatcher.dispatch("user", command, true);
        self.events().await
    }

    fn fail(&self) {
        self.fake.with(|state| state.error = Some(EVIL.into()));
    }
}

fn track(path: &str, human: &str) -> Track {
    Track::new(path, human)
}

/// Panics unless every element is closed in the right order, and there are no stray special characters.
fn assert_well_formed(html: &str) {
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"^<(/?)([a-z0-9]+)((?: [a-z]+="[^"<]*")*)( ?/)?>"#).unwrap());
    static ENTITY: LazyLock<Regex> = LazyLock::new(|| Regex::new("^&(amp|lt|gt|quot|#x27);").unwrap());
    assert!(
        !html.chars().any(|c| c.is_control() && !"\t\r\n".contains(c)),
        "control characters: {html:?}"
    );

    let mut open = Vec::new();
    let mut rest = html;
    while let Some(position) = rest.find(['<', '&']) {
        rest = &rest[position..];
        if let Some(entity) = ENTITY.find(rest) {
            rest = &rest[entity.end()..];
            continue;
        }
        let tag = TAG
            .captures(rest)
            .unwrap_or_else(|| panic!("stray character at {rest:?}"));
        if &tag[1] == "/" {
            assert_eq!(open.pop(), Some(tag[2].to_owned()), "{html}");
        } else if tag.get(4).is_none() {
            open.push(tag[2].to_owned());
        }
        for (position, _) in tag[3].match_indices('&') {
            assert!(ENTITY.is_match(&tag[3][position..]), "stray & in {}", &tag[3]);
        }
        rest = &rest[tag[0].len()..];
    }
    assert!(open.is_empty(), "{open:?} not closed: {html}");
}

#[test]
fn well_formed_check_works() {
    assert_well_formed("<a href=\"x&amp;y\">b</a><br />");
    assert!(std::panic::catch_unwind(|| assert_well_formed("<b><i></b></i>")).is_err());
    assert!(std::panic::catch_unwind(|| assert_well_formed("a & b")).is_err());
}

#[test]
fn recognizes_urls() {
    for url in ["https://a", "HTTP://a", "//a", "x+y-z.1://a"] {
        assert!(is_url(url), "{url}");
    }
    for text in ["", "a", "12", "a b://c", "/a", "https:/a", "1a://b"] {
        assert!(!is_url(text), "{text}");
    }
}

// ---------------------------------------------------------------- commands

#[tokio::test(start_paused = true)]
async fn simple_commands() {
    let bot = bot();
    bot.fake.with(|state| state.hash = "abc".into());
    for (command, expected) in [
        ("play", "resume"),
        ("add", "resume"),
        ("STOP", "stop"),
        ("target", "target user"),
        ("untarget", "untarget user"),
        ("summon", "follow user"),
    ] {
        assert_eq!(bot.run(command).await, [expected], "{command}");
        assert_eq!(bot.run_private(command).await, [expected], "{command}");
    }
    for (command, expected) in [
        ("help", "https://github.com/iotku/rumzic/blob/main/USAGE.md"),
        ("uinfo", "abc"),
        ("saveconf", "Saved configuration."),
        ("reload", &format!("Loaded {EVIL_ESCAPED}")),
    ] {
        assert_eq!(bot.run(command).await, [format!("say {expected}")]);
        assert_eq!(bot.run_private(command).await, [format!("tell user {expected}")]);
    }
    assert_eq!(bot.run("retarget").await, ["refresh", "say Updated audio targets."]);

    bot.fake.with(|state| state.hash.clear());
    assert_eq!(bot.run("uinfo").await, ["say I don't have a certificate."]);

    bot.fail();
    assert_eq!(bot.run("saveconf").await, [format!("say Error: {EVIL_ESCAPED}")]);
    assert_eq!(bot.run("reload").await, [format!("say Reload failed: {EVIL_ESCAPED}")]);
}

#[tokio::test(start_paused = true)]
async fn ignores_everything_else() {
    let bot = bot();
    for message in ["stop", "hello", "!unknown", "!", "", "Botstop"] {
        bot.dispatcher.dispatch("user", message, false);
    }
    bot.dispatcher.dispatch("user", "hello bot", true);
    bot.dispatcher
        .dispatch("user", &format!("!play {}", "a".repeat(5000)), false);
    assert!(bot.events().await.is_empty());

    let bot = bot_with("", 5);
    bot.dispatcher.dispatch("user", "stop", false);
    assert!(bot.events().await.is_empty());
    bot.dispatcher.dispatch("user", "Bot: stop", false);
    assert_eq!(bot.events().await, ["stop"]);
}

#[tokio::test(start_paused = true)]
async fn adds_tracks() {
    let bot = bot();
    bot.fake.with(|state| {
        state.title = EVIL.into();
        state.local = vec![track("/0", "Zero"), track("/1", EVIL)];
    });

    // Clients turn URLs into links
    let link = r#"play <a href="https://good/a?b=1&amp;c=2">https://good/a?b=1&amp;c=2</a>"#;
    let added = format!("https://good/a?b=1&c=2={EVIL}");
    assert_eq!(
        bot.run(link).await,
        [format!("say Queued: {EVIL_ESCAPED}"), format!("enqueue {added}")]
    );
    assert_eq!(
        bot.run("playnow https://good/a?b=1&amp;c=2").await,
        [format!("now {added}")]
    );
    for command in ["playnext", "addnext"] {
        let events = bot.run_private(&format!("{command} https://good/a?b=1&amp;c=2")).await;
        assert_eq!(
            events,
            [format!("next {added}"), format!("tell user Added: {EVIL_ESCAPED}")]
        );
    }

    assert_eq!(
        bot.run_private("add 0").await,
        ["tell user Queued: Zero", "enqueue /0=Zero"]
    );
    assert_eq!(bot.run("playnow 1").await, [format!("now /1={EVIL}")]);
    assert_eq!(
        bot.run("playnow some  song").await,
        [format!("now https://good/some_song={EVIL}")]
    );

    bot.fake.with(|state| state.radio = true);
    assert_eq!(
        bot.run("play 0").await,
        ["say Queued: Zero", "say Disabled Radio Mode.", "enqueue /0=Zero"]
    );
}

#[tokio::test(start_paused = true)]
async fn failures_to_add_tracks() {
    let bot = bot();
    for (argument, error) in [
        ("https://evil/", "URL doesn&#x27;t meet whitelist"),
        ("//evil", "URL doesn&#x27;t meet whitelist"),
        ("7", "ID 7 not found"),
        ("-7", "ID -7 not found"),
        ("99999999999999999999999", "ID 99999999999999999999999 not found"),
    ] {
        for command in ["play", "playnow", "playnext"] {
            assert_eq!(
                bot.run(&format!("{command} {argument}")).await,
                [format!("say Not Added: {error}")]
            );
        }
    }
    for command in ["playnow", "playnext"] {
        assert_eq!(bot.run(command).await, ["say Not Added: no ID, URL or search provided"]);
    }
    assert_eq!(
        bot.run_private("rand").await,
        ["tell user Not Added: no local tracks available"]
    );

    // Neither exist, or they can't be played
    bot.fake.with(|state| state.title_error = true);
    assert_eq!(bot.run("playnow a song").await, ["say Not Added: no title"]);
    assert_eq!(bot.run("playnow https://good/").await, ["say Not Added: no title"]);
    assert_eq!(
        bot.run("play https://good/ please").await,
        ["say Not Added: URLs must not contain spaces"]
    );

    bot.fake.with(|state| state.remaining = vec![track("/", "a"); 1000]);
    for command in ["play 1", "playnext 1", "playnow a", "rand"] {
        assert_eq!(
            bot.run(command).await,
            ["say Not Added: the queue is full"],
            "{command}"
        );
    }
    bot.fake.with(|state| state.remaining.clear());

    bot.fail();
    for command in ["play https://good/", "play 1", "play a", "rand"] {
        assert_eq!(
            bot.run(command).await,
            [format!("say Not Added: {EVIL_ESCAPED}")],
            "{command}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn adds_random_tracks() {
    let bot = bot_with("!", 3);
    bot.fake
        .with(|state| state.local = (0..9).map(|i| track(&format!("/{i}"), EVIL)).collect());
    for (argument, expected) in [("", 1), ("2", 2), ("9", 3), ("0", 1), ("-1", 1), ("x", 1)] {
        let events = bot.run(&format!("random {argument}")).await;
        assert_eq!(events.len(), 2);
        assert!(events[0].contains("Randomly Added"));
        assert_eq!(
            events[0].matches(&format!("Added: <b>{EVIL_ESCAPED}</b>")).count(),
            expected,
            "{argument}"
        );
        assert_eq!(events[1].matches('/').count(), expected, "{argument}");
    }
}

#[tokio::test(start_paused = true)]
async fn skips() {
    let bot = bot();
    for (command, skipped, available, amount, reply) in [
        ("skip", 1, 3, 1, None),
        ("next 2", 2, 3, 2, None),
        (
            "skip 5",
            1,
            3,
            5,
            Some("say Only 3 tracks left, so I skipped just one."),
        ),
        ("skip 5", 1, 1, 5, Some("say Only 1 track left, so I skipped just one.")),
        ("skip 5", 0, 0, 5, None),
    ] {
        bot.fake
            .with(|state| state.skipped = Some(Skipped { skipped, available }));
        let mut expected = vec![format!("skip {amount}")];
        expected.extend(reply.map(String::from));
        assert_eq!(bot.run(command).await, expected);
    }
    for command in ["skip 0", "skip -1", "skip x", "skip 99999999999999999999999"] {
        assert_eq!(
            bot.run(command).await,
            ["say Invalid amount of tracks to skip, must be 1 or more."]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn changes_volume() {
    let bot = bot();
    bot.fake.with(|state| state.volume = 0.3);
    assert_eq!(bot.run("vol").await, ["say Current Volume: 30"]);
    for volume in 1..=100 {
        assert_eq!(
            bot.run(&format!("volume {volume}")).await,
            [format!("say Current Volume: {volume}")]
        );
    }
    for volume in ["0", "101", "-1", "300", "x"] {
        assert_eq!(
            bot.run(&format!("vol {volume}")).await,
            ["say Invalid Volume: Valid range <b>[1-100]</b>"]
        );
    }
    assert_eq!(bot.fake.with(|state| state.volume), 1.0);
}

#[tokio::test(start_paused = true)]
async fn toggles_radio() {
    let bot = bot();
    assert_eq!(bot.run("radio").await, ["say Enabled Radio Mode, Shuffling forever."]);
    assert_eq!(bot.run("radio").await, ["say Disabled Radio Mode."]);
    bot.fail();
    assert_eq!(
        bot.run("radio").await,
        [format!("say Can't enable Radio Mode: {EVIL_ESCAPED}")]
    );
}

#[tokio::test(start_paused = true)]
async fn lists_and_pages() {
    let bot = bot_with("!", 2);
    let events = bot.run("list").await;
    assert!(events[0].contains("# Track Name") && events[0].contains("<p>0 Track(s) queued.</p>"));

    bot.fake
        .with(|state| state.remaining = ["a", "b", EVIL].map(|human| track("/", human)).into());
    let events = bot.run("list").await;
    assert_eq!(events.len(), 1);
    for expected in [
        "Playlist",
        "<p>0: a</p>",
        "<p>1: b</p>",
        "There are 1 additional",
        "<p>3 Track(s) queued.</p>",
    ] {
        assert!(events[0].contains(expected), "{expected} missing in {}", events[0]);
    }
    assert!(!events[0].contains("2: "));

    let events = bot.run_private("more").await;
    assert!(events[0].starts_with("tell user ") && events[0].contains("More Results"));
    assert!(events[0].contains(&format!("<p>2: {EVIL_ESCAPED}</p>")));
    assert!(bot.run("more").await[0].contains("<p>Nothing more</p>"));
    assert!(bot.run("less").await[0].contains("<p>0: a</p>"));
    assert!(bot.run("less").await[0].contains("<p>Nothing less</p>"));

    bot.dispatcher.dispatch("stranger", "more", true);
    assert!(bot.events().await[0].contains("Nothing more"));
}

#[tokio::test(start_paused = true)]
async fn searches() {
    let bot = bot();
    assert_eq!(
        bot.run("search").await,
        ["say Nothing to search for, please provide an artist or title."]
    );
    let events = bot.run("find A  b").await;
    assert_eq!(events[0], "find A b");
    assert!(events[1].contains("<p>No local tracks found.</p>"));

    bot.fake.with(|state| {
        state.results = SearchResults {
            rows: vec![EVIL.into()],
            has_more: true,
        }
    });
    let events = bot.run("search x").await;
    assert!(events[1].contains(&format!("<p>0: {EVIL_ESCAPED}</p>")));
    assert!(events[1].contains("Only the first 25 results are available"));

    bot.fail();
    assert_eq!(
        bot.run("search x").await,
        [format!("say Search failed: {EVIL_ESCAPED}")]
    );
}

#[tokio::test(start_paused = true)]
async fn replies_fit_into_a_message() {
    let bot = bot_with("!", 25);
    let long = track("/", &"\"😀".repeat(3000));
    bot.fake.with(|state| {
        state.remaining = vec![long.clone(); 60];
        state.local = vec![long.clone(); 60];
        state.results.rows = vec![long.human.clone(); 25];
        state.title = long.human.clone();
    });
    for command in [
        "list",
        "more",
        "less",
        "search x",
        "rand 25",
        "play https://good/",
        "playnext 1",
    ] {
        let events = bot.run(command).await;
        let reply = events.iter().find(|event| event.starts_with("say ")).unwrap();
        assert!(length(reply) <= 5000, "{command}: {}", length(reply));
        assert!(reply.contains('…'), "{command}");
    }
    bot.fake.with(|state| state.error = Some("\"".repeat(9000)));
    assert!(length(&bot.run("play 1").await[0]) <= 5000);

    // Rows aren't shortened more than necessary
    let bot = bot_with("!", 5);
    bot.fake
        .with(|state| state.remaining = vec![track("/", &"a".repeat(300))]);
    assert!(bot.run("list").await[0].contains(&format!("<p>0: {}…</p>", "a".repeat(199))));
}

// ---------------------------------------------------------------- queues

#[tokio::test(start_paused = true)]
async fn slow_lookups_delay_nothing_else_and_stay_in_order() {
    let bot = bot();
    bot.fake.with(|state| {
        state.delay = Duration::from_secs(10);
        state.skipped = Some(Skipped {
            skipped: 1,
            available: 1,
        });
    });
    bot.dispatcher.dispatch("user", "!playnow https://good/1", false);
    bot.dispatcher.dispatch("user", "!playnow https://good/2", false);
    bot.dispatcher.dispatch("user", "!rand", false);
    bot.dispatcher.dispatch("user", "!skip", false);
    bot.dispatcher.dispatch("user", "!target", false);
    assert_eq!(bot.events().await, ["skip 1", "target user"]);
    sleep(Duration::from_secs(30)).await;
    assert_eq!(
        bot.events().await,
        [
            "now https://good/1=Title",
            "now https://good/2=Title",
            "say Not Added: no local tracks available"
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn refuses_commands_once_full() {
    let bot = bot();
    bot.fake.with(|state| state.delay = Duration::from_secs(10));
    assert!(bot.run("playnow https://good/").await.is_empty()); // no longer waiting in line
    for _ in 0..MAX_WAITING {
        assert!(bot.run("playnow https://good/").await.is_empty());
    }
    assert_eq!(
        bot.run("playnow https://good/").await,
        ["say Too many requests, please try again later."]
    );
    assert_eq!(
        bot.run_private("rand").await,
        ["tell user Too many requests, please try again later."]
    );
    assert_eq!(bot.run("stop").await, ["stop"]);
    sleep(Duration::from_secs(300)).await;
    assert_eq!(bot.events().await.len(), MAX_WAITING + 1);

    // The other queue, whose worker has no opportunity to run in between
    for _ in 0..=MAX_WAITING {
        bot.dispatcher.dispatch("user", "stop", true);
    }
    let events = bot.events().await;
    assert_eq!(events[0], "tell user Too many requests, please try again later.");
    assert_eq!(events[1..], ["stop"; MAX_WAITING]);
}

#[tokio::test(start_paused = true)]
async fn survives_panics() {
    let bot = bot();
    assert_eq!(bot.run("skip").await, ["skip 1"]); // panics as there is no result
    assert_eq!(bot.run("stop").await, ["stop"]);
}

#[tokio::test(start_paused = true)]
async fn stops_when_dropped() {
    let Bot { fake, dispatcher } = bot();
    fake.with(|state| state.delay = Duration::from_secs(10));
    dispatcher.dispatch("user", "playnow https://good/", true);
    sleep(Duration::from_secs(1)).await;
    drop(dispatcher);
    sleep(Duration::from_secs(60)).await;
    assert!(fake.with(|state| state.events.is_empty()));
    assert_eq!(Arc::strong_count(&fake), 1);
}

// ---------------------------------------------------------------- now playing

/// Compresses badly
fn noise(width: u32, height: u32) -> DynamicImage {
    let mut seed = 1u32;
    RgbImage::from_fn(width, height, |_, _| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [red, green, blue, _] = seed.to_be_bytes();
        Rgb([red, green, blue])
    })
    .into()
}

fn plain(width: u32, height: u32) -> DynamicImage {
    RgbImage::from_pixel(width, height, Rgb([200, 40, 40])).into()
}

fn playing(path: &str, human: &str) -> NowPlaying {
    NowPlaying {
        track: track(path, human),
        radio: false,
        queued: 3,
    }
}

/// Renders the message, checks what applies to all of them and returns it with its decoded artwork
async fn render(fake: &Fake, now_playing: &NowPlaying, max_length: usize) -> (String, Option<RgbImage>) {
    let html = render_now_playing(fake, now_playing, max_length).await;
    assert!(length(&html) <= max_length, "{} > {max_length}", length(&html));
    assert_well_formed(&html);
    let artwork = html
        .split_once("<img src=\"data:image/jpeg;base64,")
        .map(|(before, after)| {
            assert_eq!(before, "<h2><u>Now Playing</u></h2><table><tr><td>");
            let jpeg = STANDARD.decode(after.split_once("\" /></td><td>").unwrap().0).unwrap();
            image::load_from_memory_with_format(&jpeg, ImageFormat::Jpeg)
                .unwrap()
                .to_rgb8()
        });
    (html, artwork)
}

async fn render_file(path: &Path) -> Option<RgbImage> {
    render(&Fake::default(), &playing(path.to_str().unwrap(), "Song"), 5000)
        .await
        .1
}

#[tokio::test]
async fn now_playing_text() {
    let fake = Fake::default();
    let (html, _) = render(&fake, &playing("https://good/?a=\"&b='<", EVIL), 5000).await;
    let link = format!("<a href=\"https://good/?a=&quot;&amp;b=&#x27;&lt;\">{EVIL_ESCAPED}</a>");
    assert_eq!(
        html,
        format!(
            "<h2><u>Now Playing</u></h2><table><tr><td></td><td><table><tr><td>{link}</td></tr>\
             <tr><td><b>3</b> songs queued</td></tr></table></td></tr></table>"
        )
    );

    let mut now_playing = playing("/nowhere/x.mp3", "Ä & b\u{0}\u{1b}");
    now_playing.radio = true;
    let (html, _) = render(&fake, &now_playing, 5000).await;
    assert!(
        html.contains("<a href=\"https://youtube.com/search?q=%C3%84+%26+b%00%1B\">Ä &amp; b</a>"),
        "{html}"
    );
    assert!(html.contains("<tr><td><b>Radio</b> Mode: <b>Enabled</b></td></tr>"));
    assert!(!html.contains("queued"));
}

#[tokio::test]
async fn now_playing_shortens_text() {
    let fake = Fake::default();
    for title in ["a".repeat(10_000), "\"😀".repeat(5000)] {
        for path in ["/nowhere", "https://good/"] {
            let (html, _) = render(&fake, &playing(path, &title), 5000).await;
            assert!(html.contains("…</a>"));
            assert!(length(&html) > 4900, "{}", length(&html));
        }
    }
    // Just as long as allowed, although an ellipsis would take more space
    let expected = render(&fake, &playing("/nowhere", "abcdef"), 5000).await.0;
    assert_eq!(
        render(&fake, &playing("/nowhere", "abcdef"), length(&expected)).await.0,
        expected
    );

    let url = format!("https://good/{}", "&".repeat(2000));
    let (html, _) = render(&fake, &playing(&url, "Title"), 5000).await;
    assert!(html.contains("<td>Title</td>"));

    for max_length in 0..400 {
        render(&fake, &playing("/nowhere", "Some title"), max_length).await;
    }
}

#[tokio::test]
async fn thumbnails() {
    let fake = Fake::default();
    let now_playing = playing("https://good/", "Song");
    for (image, expected) in [
        (plain(1280, 720), Some((178, 100))),
        (plain(4000, 100), Some((400, 10))),
        (plain(60_000, 1), Some((400, 1))),
        (plain(1, 60_000), Some((1, 100))),
        (plain(20, 10), Some((20, 10))),
        (DynamicImage::ImageLuma16(plain(20, 10).to_luma16()), Some((20, 10))),
        (DynamicImage::new_rgb8(0, 0), None),
        (noise(1000, 250), Some((200, 50))), // only fits at half of the size
    ] {
        fake.with(|state| state.thumbnail = Some(image));
        let (_, artwork) = render(&fake, &now_playing, 5000).await;
        assert_eq!(artwork.map(|image| image.dimensions()), expected);
    }

    // Uses the space that's available
    fake.with(|state| state.thumbnail = Some(noise(400, 100)));
    let (small, _) = render(&fake, &now_playing, 50_000).await;
    let (large, artwork) = render(&fake, &now_playing, 131_072).await;
    assert_eq!(artwork.unwrap().dimensions(), (400, 100));
    assert!(
        large.len() > small.len() && small.len() > 25_000,
        "{} {}",
        large.len(),
        small.len()
    );
    assert!(render(&fake, &now_playing, 500).await.1.is_none());
}

#[tokio::test]
async fn transparent_images_become_white() {
    let fake = Fake::default();
    fake.with(|state| state.thumbnail = Some(RgbaImage::from_pixel(50, 50, Rgba([0, 0, 0, 0])).into()));
    let (_, artwork) = render(&fake, &playing("https://good/", "Song"), 5000).await;
    assert!(
        artwork
            .unwrap()
            .pixels()
            .all(|pixel| pixel.0.iter().all(|&color| color > 250))
    );
}

#[tokio::test(start_paused = true)]
async fn slow_thumbnails_are_left_out() {
    let fake = Fake::default();
    fake.with(|state| {
        state.thumbnail = Some(plain(10, 10));
        state.delay = Duration::from_secs(600);
    });
    let start = Instant::now();
    let (html, artwork) = render(&fake, &playing("https://good/", "Song"), 5000).await;
    assert!(artwork.is_none() && html.contains("Song"));
    assert!(start.elapsed() < Duration::from_secs(46));
}

#[tokio::test]
async fn images_next_to_the_track() {
    let directory = tempfile::tempdir().unwrap();
    let song = directory.path().join("song.mp3");
    assert!(render_file(&song).await.is_none());
    std::fs::write(&song, "not actually a song").unwrap();
    assert!(render_file(&song).await.is_none());

    // The width tells which of them was used
    let save = |name: &str, width, format| {
        plain(width, 10)
            .save_with_format(directory.path().join(name), format)
            .unwrap();
    };
    save("back.png", 11, ImageFormat::Png);
    save("zzz.jpeg", 12, ImageFormat::Jpeg);
    std::fs::write(directory.path().join("cover.txt"), "").unwrap();
    std::fs::create_dir(directory.path().join("a cover.png")).unwrap();
    assert_eq!(render_file(&song).await.unwrap().width(), 11);
    save("Folder.JPG", 13, ImageFormat::Jpeg);
    assert_eq!(render_file(&song).await.unwrap().width(), 13);
    save("Cover.JPG", 14, ImageFormat::WebP); // with the wrong extension
    assert_eq!(render_file(&song).await.unwrap().width(), 14);

    std::fs::write(directory.path().join("Cover.JPG"), "corrupt").unwrap();
    assert!(render_file(&song).await.is_none());
    save("Cover.JPG", 15, ImageFormat::Jpeg);
    let jpeg = std::fs::read(directory.path().join("Cover.JPG")).unwrap();
    std::fs::write(directory.path().join("Cover.JPG"), &jpeg[..100]).unwrap();
    assert!(render_file(&song).await.is_none());
}

#[tokio::test]
async fn oversized_images_are_not_decoded() {
    let directory = tempfile::tempdir().unwrap();
    let (song, cover) = (directory.path().join("song.mp3"), directory.path().join("cover.png"));
    image::GrayImage::new(6001, 6000).save(&cover).unwrap();
    assert!(render_file(&song).await.is_none());

    plain(10, 10).save(&cover).unwrap();
    assert!(render_file(&song).await.is_some());
    // Trailing data wouldn't matter to the decoder
    std::fs::OpenOptions::new()
        .write(true)
        .open(&cover)
        .unwrap()
        .set_len(20 * 1024 * 1024 + 1)
        .unwrap();
    assert!(render_file(&song).await.is_none());
}

#[tokio::test]
async fn embedded_artwork() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    plain(31, 10).save(path("a-picture.png")).unwrap();
    plain(32, 10).save(path("cover.png")).unwrap();

    for name in ["song.mp3", "song.flac", "song.m4a"] {
        let status = Process::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "sine=duration=0.2", "-i"])
            .arg(path("a-picture.png"))
            .args([
                "-map",
                "0",
                "-map",
                "1",
                "-c:v",
                "copy",
                "-disposition:v",
                "attached_pic",
            ])
            .arg(path(name))
            .status();
        let Ok(status) = status else {
            eprintln!("skipped, as ffmpeg isn't available");
            return;
        };
        assert!(status.success(), "{name}");
        assert_eq!(render_file(&path(name)).await.unwrap().width(), 31, "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn stop_also_applies_to_lookups() {
    let bot = bot();
    bot.fake.with(|state| state.delay = Duration::from_secs(1));
    for command in ["play https://good/", "playnow https://good/"] {
        assert!(bot.run(command).await.is_empty());
        assert_eq!(bot.run("stop").await, ["stop"]);
        sleep(Duration::from_secs(2)).await;
        assert_eq!(
            bot.events().await,
            ["say Not Added: playback was stopped in the meantime"],
            "{command}"
        );
    }
    bot.dispatcher.dispatch("user", "!play https://good/", false);
    sleep(Duration::from_secs(2)).await;
    assert!(!bot.events().await.iter().any(|event| event.contains("Not Added")));
}

#[test]
fn stations_are_escaped() {
    let station = Station {
        name: EVIL.into(),
        genre: EVIL.into(),
        ..Station::default()
    };
    let html = render_station(&station, Some(EVIL));
    assert_well_formed(&html);
    assert!(!html.contains(EVIL));
    assert!(!render_station(&station, None).is_empty());
}
