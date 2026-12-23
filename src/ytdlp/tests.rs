use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use super::*;

const WHITELIST: &str = "https://www.youtube.com/\nhttps://soundcloud.com/\n";
const URL: &str = "https://soundcloud.com/artist/track";

struct Fake {
    dir: tempfile::TempDir,
    ytdlp: Arc<YtDlp>,
}

impl Fake {
    /// Uses a shell script in place of yt-dlp.
    fn new(script: &str) -> Fake {
        Self::with(script, WHITELIST, Duration::from_secs(20))
    }

    fn with(script: &str, whitelist: &str, timeout: Duration) -> Fake {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("yt-dlp");
        // Written by another process, because a child forked by a parallel test could inherit our file descriptor, and
        // Linux doesn't execute files which are open for writing
        let status = std::process::Command::new("sh")
            .args([
                "-c",
                r#"printf '#!/bin/sh\n%s\n' "$1" > "$2" && chmod +x "$2""#,
                "sh",
                script,
            ])
            .arg(&program)
            .status()
            .unwrap();
        assert!(status.success());

        let path = dir.path().join("whitelist.txt");
        std::fs::write(&path, whitelist).unwrap();
        let ytdlp = Arc::new(YtDlp::with(path, program, timeout, Downloader::new(false)));
        Fake { dir, ytdlp }
    }

    /// Whether the script created `$0.<name>`.
    fn exists(&self, name: &str) -> bool {
        self.file(name).exists()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(format!("yt-dlp.{name}"))
    }

    fn args(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.file("args")).unwrap();
        text.lines().map(String::from).collect()
    }
}

async fn wait_for(path: &Path) {
    while !path.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

const SAVE_ARGS: &str = r#"printf '%s\n' "$@" > "$0.args""#;

#[test]
fn recognises_urls() {
    for (text, expected) in [
        ("https://youtu.be/x", true),
        ("HTTP://127.0.0.1/x", true),
        ("//127.0.0.1/x", true),
        ("file:///etc/passwd", true),
        ("a+b.c-1://x", true),
        ("Nirvana: Lithium", false),
        ("Radioactive", false),
        ("AC/DC // live", false),
        ("AC/DC://", false),
        ("1a://x", false),
        ("://x", false),
        ("http status 200", false),
        ("ytsearch50:whatever", false),
        ("", false),
    ] {
        assert_eq!(is_url(text), expected, "{text:?}");
    }
}

#[test]
fn stream_arguments() {
    assert_eq!(
        stream_args(URL).join(" "),
        format!("--no-playlist --playlist-items 1 -f bestaudio/best -q -o - -- {URL}")
    );
}

#[tokio::test]
async fn title() {
    let fake = Fake::new(&format!("{SAVE_ARGS}\nprintf '\\n  A \\001<b>title</b> \\nother\\n'"));
    assert_eq!(fake.ytdlp.track(URL).await.unwrap().human, "A <b>title</b>");
    assert_eq!(
        fake.args().join(" "),
        format!("--no-playlist --playlist-items 1 --socket-timeout 10 --print %(duration)s %(title)s -- {URL}")
    );
}

#[tokio::test]
async fn empty_title_is_url() {
    assert_eq!(Fake::new("echo").ytdlp.track(URL).await.unwrap().human, URL);
}

#[tokio::test]
async fn long_output_is_truncated() {
    // Far more than fits into the pipes, without a line break
    let fake = Fake::new("head -c 1000000 /dev/zero | tr '\\0' x\nhead -c 1000000 /dev/zero >&2");
    assert_eq!(fake.ytdlp.track(URL).await.unwrap().human, "x".repeat(300));
    assert_eq!(clean_title(&"ä".repeat(301)), "ä".repeat(300));
}

#[tokio::test]
async fn failures() {
    let fake = Fake::new("echo output; echo problem >&2; exit 1");
    assert_eq!(
        fake.ytdlp.track(URL).await.unwrap_err().0,
        format!("YDL failed to get title for: {URL}")
    );
    assert_eq!(
        fake.ytdlp.search("a song").await.unwrap_err().0,
        "YouTube search failed for: a song"
    );
    assert!(fake.ytdlp.thumbnail(URL).await.is_err());

    let error = process::first_line(&fake.ytdlp.program, &[], Duration::from_secs(20)).await;
    assert!(error.unwrap_err().to_string().ends_with("problem"));
    let error = process::first_line(Path::new("/nonexistent"), &[], Duration::from_secs(20)).await;
    assert!(error.is_err());
}

#[tokio::test]
async fn timeout_kills_children() {
    let script = r#"(touch "$0.started"; sleep 2; touch "$0.survived") & wait"#;
    let fake = Fake::with(script, WHITELIST, Duration::from_secs(1));
    let start = Instant::now();
    assert!(fake.ytdlp.track(URL).await.is_err());
    assert!(start.elapsed() < Duration::from_millis(1900));
    assert!(fake.exists("started"));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!fake.exists("survived"));
}

#[tokio::test]
async fn dropping_kills_children() {
    let fake = Fake::new(r#"(touch "$0.started"; sleep 1; touch "$0.survived") & wait"#);
    let started = fake.file("started");
    tokio::select! {
        _ = fake.ytdlp.track(URL) => panic!("finished"),
        () = wait_for(&started) => {}
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!fake.exists("survived"));
}

#[tokio::test]
async fn children_do_not_delay_result() {
    let fake = Fake::new("sleep 15 & echo title");
    let start = Instant::now();
    assert_eq!(fake.ytdlp.track(URL).await.unwrap().human, "title");
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn limits_concurrent_lookups() {
    let fake = Fake::new(r#"echo >> "$0.running"; while [ ! -e "$0.continue" ]; do sleep 0.05; done; echo title"#);
    let lookups: Vec<_> = (0..5)
        .map(|_| {
            let ytdlp = fake.ytdlp.clone();
            tokio::spawn(async move { ytdlp.track(URL).await })
        })
        .collect();
    let running = || std::fs::read(fake.file("running")).map_or(0, |lines| lines.len());
    while running() < MAX_LOOKUPS {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(running(), MAX_LOOKUPS);

    std::fs::write(fake.file("continue"), "").unwrap();
    for lookup in lookups {
        assert_eq!(lookup.await.unwrap().unwrap().human, "title");
    }
    assert_eq!(running(), 5);
}

/// yt-dlp fetches any URL it is handed, so queries must always reach it as an explicit search.
#[tokio::test]
async fn search_never_passes_url() {
    let fake = Fake::new(&format!("{SAVE_ARGS}\necho dQw4w9WgXcQ"));
    for query in [
        "some song",
        "HTTP://127.0.0.1/x",
        "//127.0.0.1/x",
        "scsearch1:test",
        "--exec",
    ] {
        assert_eq!(
            fake.ytdlp.search(query).await.unwrap(),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
        let args = fake.args();
        assert_eq!(args[args.len() - 2..], ["--".to_owned(), format!("ytsearch1:{query}")]);
    }
}

#[tokio::test]
async fn search_without_result() {
    for output in ["", "dQw4w9WgXc", "dQw4w9WgXcQQ", "dQw4w9WgX&Q", "dQw4w9WgXé"] {
        let error = Fake::new(&format!("echo '{output}'")).ytdlp.search("x").await;
        assert_eq!(error.unwrap_err().0, "YouTube search found no results", "{output}");
    }
}

#[tokio::test]
async fn search_requires_whitelisted_youtube() {
    let fake = Fake::with(SAVE_ARGS, "https://soundcloud.com/", Duration::from_secs(20));
    let error = fake.ytdlp.search("x").await.unwrap_err();
    assert_eq!(error.0, "YouTube is not whitelisted");
    assert!(!fake.exists("args"));
}

#[tokio::test]
async fn thumbnail_must_not_be_local() {
    let fake = Fake::new(&format!("{SAVE_ARGS}\necho http://127.0.0.1:1/x.jpg"));
    let error = fake.ytdlp.thumbnail(URL).await.unwrap_err();
    assert_eq!(error.0, format!("Failed to download thumbnail for: {URL}"));
    assert!(fake.args().contains(&"--get-thumbnail".to_owned()));
}

#[tokio::test]
#[ignore = "needs yt-dlp and YouTube"]
async fn live() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("whitelist.txt");
    std::fs::write(&path, WHITELIST).unwrap();
    let ytdlp = YtDlp::new(path);

    let url = ytdlp.search("rick astley never gonna give you up").await.unwrap();
    println!("search: {url}");
    assert!(ytdlp.is_allowed(&url));
    let title = ytdlp.track(&url).await.unwrap().human;
    println!("title: {title}");
    assert!(title.to_lowercase().contains("never gonna"));
    let image = ytdlp.thumbnail(&url).await.unwrap();
    let results = ytdlp.list("rick astley").await.unwrap();
    println!("results: {:?}", results.entries.first());
    assert!(results.entries.len() > 5 && results.entries.iter().any(|entry| entry.seconds.is_some()));
    println!("thumbnail: {}x{}", image.width(), image.height());
}

#[tokio::test]
async fn durations() {
    for (output, seconds, title) in [
        ("213 A title", Some(213.0), "A title"),
        ("12.5 1 2", Some(12.5), "1 2"),
        ("NA Live", None, "Live"),
        ("-5 x", None, "x"),
        ("inf x", None, "x"),
    ] {
        let track = Fake::new(&format!("echo '{output}'")).ytdlp.track(URL).await.unwrap();
        assert_eq!(
            track.duration.map(|duration| duration.as_secs_f64()),
            seconds,
            "{output}"
        );
        assert_eq!(track.human, title);
    }
}

#[tokio::test]
async fn lists_playlists() {
    let lines = [
        r#"{"id":"dQw4w9WgXcQ","ie_key":"Youtube","url":"x","title":"A","duration":10,"channel":"C","playlist_title":"P"}"#,
        r#"{"id":"dQw4w9WgXcQ","ie_key":"Youtube","title":"[Private video]"}"#,
        "not json",
        r#"{"id":"UC1","ie_key":"YoutubeTab","url":"https://www.youtube.com/channel/UC1","title":"Channel"}"#,
        r#"{"id":"1","webpage_url":"https://soundcloud.com/a/b","url":"https://cdn.example/x","uploader":"U"}"#,
        r#"{"id":"2","url":"https://elsewhere.example/","title":"Not allowed"}"#,
    ];
    let fake = Fake::new(&format!("{SAVE_ARGS}\ncat <<'END'\n{}\nEND\nexit 1", lines.join("\n")));
    let entry = |url: &str, title: &str, channel: &str, seconds| Entry {
        url: url.into(),
        title: title.into(),
        channel: channel.into(),
        seconds,
    };
    let expected = [
        entry("https://www.youtube.com/watch?v=dQw4w9WgXcQ", "A", "C", Some(10.0)),
        entry("https://soundcloud.com/a/b", "https://soundcloud.com/a/b", "U", None),
    ];
    let playlist = fake.ytdlp.list(URL).await.unwrap();
    assert_eq!(
        (playlist.title.as_str(), playlist.entries.as_slice()),
        ("P", &expected[..])
    );
    assert_eq!(fake.args().last().unwrap(), URL);

    let results = fake.ytdlp.list(" some --song ").await.unwrap();
    assert_eq!((results.title.as_str(), results.entries.len()), ("", 2));
    assert_eq!(fake.args()[fake.args().len() - 2..], ["--", "ytsearch30:some --song"]);
}

#[tokio::test]
async fn lists_only_what_is_allowed() {
    let fake = Fake::new(SAVE_ARGS);
    for (input, error) in [
        ("https://example.com/", "URL doesn't meet whitelist"),
        ("file:///etc/passwd", "URL doesn't meet whitelist"),
        (" ", "nothing to search for"),
    ] {
        assert_eq!(fake.ytdlp.list(input).await.unwrap_err().0, error);
    }
    assert!(!fake.exists("args"));
    assert_eq!(fake.ytdlp.list(URL).await.unwrap_err().0, "nothing found");
}

#[tokio::test]
async fn thumbnails_are_only_looked_up_once() {
    let fake = Fake::new(r#"echo >> "$0.count"; exit 1"#);
    let (a, b) = tokio::join!(fake.ytdlp.thumbnail(URL), fake.ytdlp.thumbnail(URL));
    assert!(a.is_err() && b.is_err());
    assert_eq!(std::fs::read_to_string(fake.file("count")).unwrap().lines().count(), 1);
}
