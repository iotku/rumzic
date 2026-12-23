//! Runs the actual bot against real servers: `cargo test --test e2e -- --ignored`
//!
//! Needs ffmpeg and docker, but not the internet: yt-dlp is replaced by a script. Each test has its own server, as bots
//! which share a channel would all respond to the same commands.

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use mumble_protocol_2x::control::msgs;
use support::{TestClient, decode, tone};

const PASSWORD: &str = "testpass";
const SUPERUSER_PASSWORD: &str = "supertest";

/// A container which is removed in the end
struct Server {
    container: String,
    address: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-f", &self.container]).output();
    }
}

impl Server {
    /// The port is fixed, as it would change when restarting otherwise.
    async fn start(port: u16) -> Server {
        let address = format!("127.0.0.1:{port}");
        let server = Server {
            container: format!("rumzic-e2e-{port}"),
            address: address.clone(),
        };
        // Left behind if the tests were killed
        let _ = Command::new("docker").args(["rm", "-f", &server.container]).output();
        run(Command::new("docker")
            .args(["run", "-d", "--name", &server.container])
            .args(["-p", &format!("{address}:64738/tcp")])
            .args(["-e", &format!("MUMBLE_SUPERUSER_PASSWORD={SUPERUSER_PASSWORD}")])
            .args(["-e", &format!("MUMBLE_CONFIG_SERVERPASSWORD={PASSWORD}")])
            .args(["-e", "MUMBLE_CONFIG_AUTOBANATTEMPTS=0"])
            .arg(std::env::var("MUMBLE_IMAGE").unwrap_or("mumblevoip/mumble-server:latest".into())));
        server.wait().await;
        server
    }

    async fn restart(&self) {
        run(Command::new("docker").args(["restart", "-t", "1", &self.container]));
        self.wait().await;
    }

    /// Docker accepts connections before the server does, so this needs a complete TLS handshake
    async fn wait(&self) {
        let start = Instant::now();
        while !support::is_ready(&self.address).await {
            assert!(start.elapsed() < Duration::from_secs(30), "server didn't start");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn connect(&self, name: &str) -> TestClient {
        TestClient::connect(&self.address, name, PASSWORD).await
    }
}

const BOT: &str = "e2e-bot";

struct Bot {
    process: Child,
    dir: PathBuf,
}

impl Drop for Bot {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        if std::thread::panicking() {
            eprintln!(
                "log of the bot:\n{}",
                std::fs::read_to_string(self.dir.join("log")).unwrap_or_default()
            );
        }
    }
}

impl Bot {
    /// Starts the bot in `dir`, which is prepared by `environment`.
    fn start(server: &Server, dir: &Path, password: &str) -> Bot {
        Self::start_at(&server.address, dir, password)
    }

    fn start_at(address: &str, dir: &Path, password: &str) -> Bot {
        let log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(dir.join("log"))
            .unwrap();
        Self::start_with_log(address, dir, password, log.into())
    }

    fn start_with_log(address: &str, dir: &Path, password: &str, log: Stdio) -> Bot {
        let path = format!("{}:{}", dir.join("bin").display(), std::env::var("PATH").unwrap());
        let process = Command::new(env!("CARGO_BIN_EXE_rumzic"))
            .args(["--server", address, "--username", BOT, "--insecure"])
            .env("MUMZIC_PASSWORD", password)
            .env("PATH", path)
            .env("RUST_LOG", "rumzic=debug")
            .env(
                "MUMZIC_WEB",
                std::fs::read_to_string(dir.join("web")).unwrap_or_default(),
            )
            .current_dir(dir)
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        Bot {
            process,
            dir: dir.into(),
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("log")).unwrap()
    }

    fn signal(&self, signal: &str) {
        let pid = self.process.id().to_string();
        assert!(Command::new("kill").args([signal, &pid]).status().unwrap().success());
    }

    async fn exit(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                return status;
            }
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "bot didn't exit: {}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// ffmpeg and yt-dlp processes started by this bot
    fn children(&self) -> Vec<String> {
        let output = Command::new("ps")
            .args(["-axo", "ppid=,pid=,command="])
            .output()
            .unwrap();
        let parent = self.process.id().to_string();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| line.split_whitespace().next() == Some(&parent))
            .map(str::to_owned)
            .collect()
    }

    async fn wait_without_children(&self) {
        let start = Instant::now();
        while !self.children().is_empty() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "left behind: {:?}",
                self.children()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

fn run(command: &mut Command) {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

/// A stereo file with 440 Hz on the left and 1000 Hz on the right
fn make_track(path: &Path, title: &str, seconds: u32) {
    run(Command::new("ffmpeg")
        .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!(
            "aevalsrc=0.5*sin(2*PI*440*t)|0.5*sin(2*PI*1000*t):s=48000:d={seconds}"
        ))
        .args(["-metadata", "artist=Tester", "-metadata", &format!("title={title}")])
        .arg(path));
}

/// A directory with music, media.db, whitelist and a fake yt-dlp
fn environment() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("music")).unwrap();
    std::fs::create_dir_all(root.join("bin")).unwrap();
    make_track(&root.join("music/a.flac"), "Short", 2);
    make_track(&root.join("music/b.flac"), "Long <b>&", 60);
    std::fs::write(root.join("whitelist.txt"), "https://www.youtube.com/\n").unwrap();
    let script = root.join("bin/yt-dlp");
    let music = root.join("music/a.flac");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
for last; do :; done
echo "$*" >> calls
case " $* " in
*slowsearch*) exec sleep 54321 ;;
*" %(duration)s %(title)s "*) echo "2 Title of $last" ;;
*" --get-id "*|*" --print "*|*" id "*) echo dQw4w9WgXcQ ;;
*" --get-thumbnail "*) exit 1 ;;
*) cat '{}' ;;
esac
"#,
            music.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    scan(root);
    dir
}

fn scan(root: &Path) {
    run(Command::new(env!("CARGO_BIN_EXE_rumzic"))
        .current_dir(root)
        .args(["scan", "--db", "media.db"])
        .arg(root.join("music")));
}

/// Connects a user and waits for the bot to be there too
async fn meet(server: &Server) -> (TestClient, u32) {
    let user = server.connect("e2e-user").await;
    user.wait("bot", |state| state.users.values().any(|user| user.name == BOT))
        .await;
    let session = user.session_of(BOT).unwrap();
    (user, session)
}

async fn expect_text(user: &TestClient, text: &str) {
    user.wait(text, |state| {
        state.texts.iter().any(|(_, message, _)| message.contains(text))
    })
    .await;
}

async fn expect_silence(user: &TestClient, session: u32) {
    user.wait("silence", |state| {
        let last = state.voice.iter().rfind(|voice| voice.sender == session);
        last.is_none_or(|voice| voice.at.elapsed() > Duration::from_millis(600))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn plays_local_files() {
    let server = Server::start(64790).await;
    let dir = environment();
    let bot = Bot::start(&server, dir.path(), PASSWORD);
    let (user, session) = meet(&server).await;

    user.say("!search short").await;
    expect_text(&user, "#1 | Tester - Short").await;
    user.say("!volume 100").await;
    expect_text(&user, "Current Volume: 100").await;
    user.clear();
    user.say("!play 1").await;
    expect_text(&user, "Queued: Tester - Short").await;
    expect_text(&user, "Now Playing").await;
    user.wait("end of track", |state| state.voice.iter().any(|voice| voice.last))
        .await;

    let voice = user.state.lock().unwrap().voice.clone();
    assert!(voice.iter().all(|voice| voice.sender == session));
    assert_eq!(voice.iter().filter(|voice| voice.last).count(), 1);
    let pcm = decode(&voice);
    let seconds = pcm.len() as f64 / 96_000.0;
    assert!((1.95..2.2).contains(&seconds), "{seconds} seconds");
    let took = voice.last().unwrap().at.duration_since(voice[0].at).as_secs_f64();
    assert!((1.7..2.5).contains(&took), "took {took} seconds");
    let middle = &pcm[19_200..pcm.len() - 19_200];
    assert!(tone(middle, 0, 440.0) > 0.4 && tone(middle, 1, 1000.0) > 0.4);
    assert!(tone(middle, 0, 1000.0) < 0.02 && tone(middle, 1, 440.0) < 0.02);
    user.wait("comment", |state| {
        state.users[&session].comment.contains("Not Playing.")
    })
    .await;

    // Titles are escaped, skipping and stopping cleans up
    user.clear();
    user.say("!play 2").await;
    expect_text(&user, "Queued: Tester - Long &lt;b&gt;&amp;").await;
    user.wait("audio", |state| state.voice.len() > 20).await;
    assert_eq!(bot.children().len(), 1, "{:?}", bot.children());
    user.say("!stop").await;
    expect_silence(&user, session).await;
    assert!(user.state.lock().unwrap().voice.last().unwrap().last, "no terminator");
    bot.wait_without_children().await;
    user.say("!play").await;
    user.clear();
    user.wait("audio after resuming", |state| state.voice.len() > 20).await;
    user.say("!skip").await;
    expect_silence(&user, session).await;
    bot.wait_without_children().await;
    assert!(!bot.log().contains("panicked"), "{}", bot.log());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn plays_urls_and_searches() {
    let server = Server::start(64791).await;
    let dir = environment();
    let bot = Bot::start(&server, dir.path(), PASSWORD);
    let (user, session) = meet(&server).await;

    user.tell(
        session,
        r#"play <a href="https://example.com/x">https://example.com/x</a>"#,
    )
    .await;
    user.wait("private refusal", |state| {
        state
            .texts
            .iter()
            .any(|(_, text, private)| *private && text.contains("meet whitelist"))
    })
    .await;
    let url = "https://www.youtube.com/watch?v=abcdefghijk";
    user.tell(session, &format!(r#"play <a href="{url}">{url}</a>"#)).await;
    expect_text(&user, "Title of https://www.youtube.com/watch?v=abcdefghijk").await;
    user.wait("audio", |state| state.voice.iter().any(|voice| voice.last))
        .await;
    user.clear();
    user.say("e2e-bot: play some song").await;
    expect_text(&user, "Title of https://www.youtube.com/watch?v=dQw4w9WgXcQ").await;
    user.wait("audio", |state| state.voice.len() > 10).await;
    user.say("!stop").await;
    expect_silence(&user, session).await;
    bot.wait_without_children().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn library_updates_while_playing() {
    let server = Server::start(64792).await;
    let dir = environment();
    let _bot = Bot::start(&server, dir.path(), PASSWORD);
    let (user, session) = meet(&server).await;
    user.say("!play 2").await;
    user.wait("audio", |state| state.voice.len() > 20).await;

    make_track(&dir.path().join("music/c.flac"), "Fresh", 1);
    scan(dir.path());
    user.say("!reload").await;
    expect_text(&user, "3 local tracks").await;
    user.say("!search fresh").await;
    expect_text(&user, "#3 | Tester - Fresh").await;

    // Without telling the bot
    std::fs::remove_file(dir.path().join("music/c.flac")).unwrap();
    make_track(&dir.path().join("music/d.flac"), "Unannounced", 1);
    scan(dir.path());
    tokio::time::sleep(Duration::from_secs(11)).await;
    user.say("!search unannounced").await;
    expect_text(&user, "Tester - Unannounced").await;

    let state = user.state.lock().unwrap();
    let voice: Vec<_> = state.voice.iter().filter(|voice| voice.sender == session).collect();
    assert!(voice.iter().all(|voice| !voice.last), "playback was interrupted");
    let gap = voice.windows(2).map(|w| w[1].at - w[0].at).max().unwrap();
    assert!(gap < Duration::from_millis(300), "gap of {gap:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn remembers_everything_and_respects_kicks() {
    let server = Server::start(64793).await;
    let dir = environment();
    let admin = TestClient::connect(&server.address, "SuperUser", SUPERUSER_PASSWORD).await;
    let mut channel = msgs::ChannelState::new();
    channel.set_parent(0);
    channel.set_name("e2e room".into());
    channel.set_temporary(false);
    admin.send(channel).await;
    admin
        .wait("channel", |state| {
            state.channels.values().any(|(_, name)| name == "e2e room")
        })
        .await;
    let room = {
        let state = admin.state.lock().unwrap();
        *state
            .channels
            .iter()
            .find(|(_, (_, name))| name == "e2e room")
            .unwrap()
            .0
    };

    let mut bot = Bot::start(&server, dir.path(), PASSWORD);
    let (user, session) = meet(&server).await;
    let mut movement = msgs::UserState::new();
    movement.set_session(user.session());
    movement.set_channel_id(room);
    user.send(movement).await;
    user.wait("own move", |state| state.users[&state.session].channel == room)
        .await;
    user.tell(session, "summon").await;
    user.wait("bot to follow", |state| state.users[&session].channel == room)
        .await;
    user.say("!volume 42").await;
    user.say("!play 2").await;
    user.wait("audio", |state| state.voice.len() > 20).await;
    // The server drops messages after a burst of them
    tokio::time::sleep(Duration::from_secs(3)).await;
    user.say("!addnext 1").await;
    expect_text(&user, "Added: Tester - Short").await;

    bot.signal("-TERM");
    assert!(bot.exit().await.success(), "{}", bot.log());
    user.wait("bot to leave", |state| {
        state.users.values().all(|user| user.name != BOT)
    })
    .await;
    user.clear();

    let mut bot = Bot::start(&server, dir.path(), PASSWORD);
    user.wait("return to the channel", |state| {
        state
            .users
            .values()
            .any(|user| user.name == BOT && user.channel == room)
    })
    .await;
    user.say("!volume").await;
    expect_text(&user, "Current Volume: 42").await;
    user.say("!list").await;
    expect_text(&user, "2 Track(s) queued.").await;
    assert!(
        user.state.lock().unwrap().voice.is_empty(),
        "playback must wait for a command"
    );

    let mut kick = msgs::UserRemove::new();
    kick.set_session(user.session_of(BOT).unwrap());
    kick.set_reason("enough".into());
    admin.send(kick).await;
    assert!(bot.exit().await.success(), "{}", bot.log());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn wrong_password_is_an_error() {
    let server = Server::start(64794).await;
    let dir = environment();
    let mut bot = Bot::start(&server, dir.path(), "nope");
    assert_eq!(bot.exit().await.code(), Some(1));
    assert!(!bot.log().contains("nope"), "password was logged");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn reconnects() {
    let server = Server::start(64795).await;
    let dir = environment();
    let bot = Bot::start(&server, dir.path(), PASSWORD);
    let (user, _) = meet(&server).await;
    user.say("!play 2").await;
    user.wait("audio", |state| state.voice.len() > 20).await;

    server.restart().await;
    let user = server.connect("e2e-user").await;
    user.wait_for("audio after reconnecting", Duration::from_secs(40), |state| {
        state.voice.len() > 50
    })
    .await;
    assert_eq!(bot.children().len(), 1, "{:?}", bot.children());
}

fn saved_tracks(dir: &Path, address: &str) -> usize {
    let content = std::fs::read_to_string(dir.join("playlists").join(address)).unwrap();
    serde_json::from_str::<Vec<serde_json::Value>>(&content).unwrap().len()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn closing_the_terminal_saves_and_cleans_up() {
    let server = Server::start(64796).await;
    let dir = environment();
    let (reader, writer) = std::io::pipe().unwrap();
    let mut bot = Bot::start_with_log(&server.address, dir.path(), PASSWORD, writer.into());
    let (user, session) = meet(&server).await;
    drop(reader); // so logging fails from now on
    user.tell(session, "playnext 1").await;
    expect_text(&user, "Added: Tester - Short").await;
    user.tell(session, "playnext 2").await;
    expect_text(&user, "Added: Tester - Long").await;

    user.tell(session, "play slowsearch").await;
    let lookup = || {
        let output = Command::new("pgrep").args(["-f", "sleep 54321"]).output().unwrap();
        !output.stdout.is_empty()
    };
    let start = Instant::now();
    while !lookup() {
        assert!(start.elapsed() < Duration::from_secs(5), "lookup didn't start");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bot.signal("-HUP");
    assert!(bot.exit().await.success());
    assert!(!lookup(), "yt-dlp was left behind");
    assert_eq!(saved_tracks(dir.path(), &server.address), 2);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn queue_survives_being_killed() {
    let server = Server::start(64797).await;
    let dir = environment();
    let mut bot = Bot::start(&server, dir.path(), PASSWORD);
    let (user, _) = meet(&server).await;
    user.say("!playnext 1").await;
    expect_text(&user, "Added: Tester - Short").await;
    tokio::time::sleep(Duration::from_secs(32)).await;
    bot.signal("-KILL");
    bot.exit().await;
    assert_eq!(saved_tracks(dir.path(), &server.address), 1);
}

/// Forwards connections, and can be frozen
async fn proxy(target: String, frozen: tokio::sync::watch::Receiver<bool>) -> String {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(8).unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let server = tokio::net::TcpStream::connect(&target).await.unwrap();
            let (client, server) = (client.into_split(), server.into_split());
            tokio::spawn(forward(client.0, server.1, frozen.clone()));
            tokio::spawn(forward(server.0, client.1, frozen.clone()));
        }
    });
    address
}

async fn forward(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    mut frozen: tokio::sync::watch::Receiver<bool>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buffer = [0; 4096];
    loop {
        if frozen.wait_for(|frozen| !frozen).await.is_err() {
            return;
        }
        match from.read(&mut buffer).await {
            Ok(length) if length > 0 && to.write_all(&buffer[..length]).await.is_ok() => {}
            _ => return,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn no_flood_of_old_audio_after_a_stall() {
    let server = Server::start(64798).await;
    let dir = environment();
    let (freeze, frozen) = tokio::sync::watch::channel(false);
    let address = proxy(server.address.clone(), frozen).await;
    let _bot = Bot::start_at(&address, dir.path(), PASSWORD);
    let (user, _) = meet(&server).await;
    user.say("!play 2").await;
    user.wait("audio", |state| state.voice.len() > 100).await;

    freeze.send(true).unwrap();
    tokio::time::sleep(Duration::from_secs(8)).await;
    user.clear();
    freeze.send(false).unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;

    let voice = user.state.lock().unwrap().voice.clone();
    let start = voice[0].at;
    let within = |seconds| voice.iter().filter(|voice| voice.at - start < seconds).count();
    // One second of packets is 50. It takes up to two to notice, half of one is queued, and new ones arrive too.
    let burst = within(Duration::from_millis(500));
    assert!(burst < 170, "{burst} packets at once");
    let gap = voice.windows(2).map(|w| w[1].at - w[0].at).max().unwrap();
    println!("burst: {burst}, gap: {gap:?}");
    assert!(gap < Duration::from_secs(1), "gap of {gap:?}");
}

/// The next track is only downloaded once this one was playing for a while, and then isn't downloaded again.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs docker"]
async fn web_interface_and_preloading() {
    let server = Server::start(64789).await;
    let dir = environment();
    std::fs::write(dir.path().join("web"), "127.0.0.1:64780").unwrap();
    let bot = Bot::start(&server, dir.path(), PASSWORD);
    let (user, session) = meet(&server).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let post = async |path: &str, body: serde_json::Value| {
        let request = client.post(format!("http://127.0.0.1:64780/api/{path}"));
        let request = request
            .header("Content-Type", "application/json")
            .body(body.to_string());
        let response = request.send().await.unwrap();
        assert!(response.status().is_success(), "{}", response.text().await.unwrap());
    };
    let downloads = || {
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap_or_default();
        calls.lines().filter(|line| line.contains("-f best")).count()
    };

    let url = "https://www.youtube.com/watch?v=abcdefghijk";
    let items = serde_json::json!([{"track": 2}, {"link": {"url": url, "title": "Linked", "seconds": 2}}]);
    post("queue/add", serde_json::json!({"position": "end", "items": items})).await;
    let started = Instant::now();
    user.wait("audio", |state| state.voice.len() > 20).await;
    while downloads() == 0 {
        assert!(started.elapsed() < Duration::from_secs(45), "nothing was preloaded");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(started.elapsed() > Duration::from_secs(29), "{:?}", started.elapsed());
    tokio::time::sleep(Duration::from_secs(1)).await;
    user.clear();
    post("skip", serde_json::json!({})).await;
    expect_text(&user, "Linked").await;
    user.wait("end of queue", |state| {
        state.users[&session].comment.contains("Not Playing.") && state.voice.iter().any(|voice| voice.last)
    })
    .await;
    assert_eq!(downloads(), 1, "downloaded again");

    // A station with what's playing in between, as fast as it's read
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let station = format!("http://{}/live", listener.local_addr().unwrap());
    let audio = std::fs::read(dir.path().join("music/b.flac")).unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut connection, _) = listener.accept().await.unwrap();
        // Clients don't accept a response to a request they haven't sent yet
        let mut request = [0; 4096];
        assert!(connection.read(&mut request).await.unwrap() > 0);
        connection
            .write_all(b"HTTP/1.1 200 OK\r\nicy-metaint: 8000\r\n\r\n")
            .await
            .unwrap();
        for chunk in audio.as_chunks::<8000>().0 {
            let title = format!("{:\0<32}", "StreamTitle='On <air>';");
            let mut data = chunk.to_vec();
            data.push(2);
            data.extend_from_slice(title.as_bytes());
            if connection.write_all(&data).await.is_err() {
                return;
            }
        }
        // Stations don't end
        let _ = connection.read(&mut request).await;
    });
    user.clear();
    let new = serde_json::json!({"name": "Local", "url": station});
    post("stations", new).await;
    post("stations/play", serde_json::json!({"id": "local"})).await;
    expect_text(&user, "On &lt;air&gt;").await;
    user.wait("audio", |state| state.voice.len() > 20).await;
    post("stop", serde_json::json!({})).await;
    expect_silence(&user, session).await;
    bot.wait_without_children().await;
    assert!(!bot.log().contains("panicked"), "{}", bot.log());
}
