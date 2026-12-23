//! Runs whole sessions against a scripted server, on paused time.

use futures_util::{SinkExt, StreamExt};
use mumble_protocol_2x::control::{ControlPacket, RawControlCodec, RawControlPacket, msgs};
use mumble_protocol_2x::voice::{Serverbound, VoicePacket, VoicePacketPayload};
use tokio::io::DuplexStream;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};
use tokio_util::codec::Framed;

use super::state::tests::{channel, moved, path, user};
use super::*;

const TIMEOUT: Duration = Duration::from_secs(10);
const BOT: u32 = 10;
const ALICE: u32 = 11;

fn options(server: &str) -> Options {
    Options {
        server: server.into(),
        username: "bot".into(),
        password: Some("secret".into()),
        certificate: None,
        key: None,
        verification: Verification::Insecure,
    }
}

fn client() -> (Client, mpsc::Receiver<Event>) {
    Client::new(options("localhost")).unwrap()
}

/// The server's end of a connection
struct FakeServer {
    connection: Framed<DuplexStream, RawControlCodec>,
    session: JoinHandle<Disconnect>,
}

impl FakeServer {
    /// Starts a session without responding to it.
    fn start(client: &Client) -> Self {
        let (near, far) = tokio::io::duplex(1 << 20);
        let client = client.clone();
        Self {
            connection: Framed::new(far, RawControlCodec),
            session: tokio::spawn(async move { session::run(&client.shared, async { Ok(near) }, TIMEOUT).await }),
        }
    }

    /// Logs in with the bot and alice in the root channel, next to Music (1) > Rock (2).
    async fn login(client: &Client, events: &mut mpsc::Receiver<Event>) -> Self {
        let mut server = Self::start(client);
        server.send(channel(0, 0, "Root")).await;
        server.send(channel(1, 0, "Music")).await;
        server.send(channel(2, 1, "Rock")).await;
        let mut bot = user(BOT, "bot");
        bot.set_hash("abcdef".into());
        server.send(bot).await;
        server.send(user(ALICE, "alice")).await;
        assert!(!client.is_connected());
        let mut sync = msgs::ServerSync::new();
        sync.set_session(BOT);
        sync.set_max_bandwidth(72000);
        server.send(sync).await;
        assert_eq!(events.recv().await, Some(Event::Connected));
        assert!(client.is_connected());
        assert!(matches!(server.receive().await, ControlPacket::Version(_)));
        assert!(matches!(server.receive().await, ControlPacket::Authenticate(_)));
        server
    }

    async fn send(&mut self, packet: impl Into<RawControlPacket>) {
        self.connection.send(packet.into()).await.unwrap();
    }

    /// The next packet other than pings
    async fn receive(&mut self) -> ControlPacket<Serverbound> {
        self.try_receive().await.expect("connection was closed")
    }

    async fn try_receive(&mut self) -> Option<ControlPacket<Serverbound>> {
        loop {
            match self.connection.next().await?.unwrap().try_into().unwrap() {
                ControlPacket::Ping(_) => {}
                packet => return Some(packet),
            }
        }
    }

    async fn receive_text(&mut self) -> msgs::TextMessage {
        match self.receive().await {
            ControlPacket::TextMessage(message) => *message,
            packet => panic!("unexpected {packet:?}"),
        }
    }

    async fn receive_state(&mut self) -> msgs::UserState {
        match self.receive().await {
            ControlPacket::UserState(change) => *change,
            packet => panic!("unexpected {packet:?}"),
        }
    }

    /// (target, sequence, last)
    async fn receive_voice(&mut self) -> (u8, u64, bool) {
        match self.receive().await {
            ControlPacket::UDPTunnel(voice) => match *voice {
                VoicePacket::Audio {
                    target,
                    seq_num,
                    payload: VoicePacketPayload::Opus(_, last),
                    ..
                } => (target, seq_num, last),
                packet => panic!("unexpected {packet:?}"),
            },
            packet => panic!("unexpected {packet:?}"),
        }
    }

    async fn receive_targets(&mut self) -> msgs::VoiceTarget {
        match self.receive().await {
            ControlPacket::VoiceTarget(targets) => *targets,
            packet => panic!("unexpected {packet:?}"),
        }
    }

    async fn text(&mut self, actor: Option<u32>, message: &str, private: bool) {
        let mut packet = msgs::TextMessage::new();
        packet.actor = actor;
        match private {
            true => packet.session.push(BOT),
            false => packet.channel_id.push(0),
        }
        packet.set_message(message.into());
        self.send(packet).await;
    }

    /// Lets the client handle everything sent so far.
    async fn settle(&mut self) {
        sleep(Duration::from_millis(1)).await;
    }

    async fn end(self) -> Disconnect {
        let Self { connection, session } = self;
        drop(connection);
        session.await.unwrap()
    }
}

#[test]
fn addresses() {
    let parse = |server| Address::parse(server).map(|address| (address.host, address.port));
    for (server, host, port) in [
        ("example.com", "example.com", 64738),
        ("example.com:123", "example.com", 123),
        ("1.2.3.4:5", "1.2.3.4", 5),
        ("[::1]:5", "::1", 5),
        ("[::1]", "::1", 64738),
        ("::1", "::1", 64738),
        ("2001:db8::1:5", "2001:db8::1:5", 64738),
    ] {
        assert_eq!(parse(server).unwrap(), (host.into(), port), "{server}");
    }
    for server in [
        "",
        ":123",
        "host:",
        "host:0",
        "host:x",
        "host:65536",
        "a:b:c",
        "[::1",
        "[::1]5",
        "[host]:5",
        "[]:5",
    ] {
        assert!(parse(server).is_err(), "{server}");
    }
}

#[test]
fn debug_output_hides_the_password() {
    let options = format!("{:?}", options("localhost"));
    assert!(options.contains("bot") && !options.contains("secret"), "{options}");
}

#[tokio::test(start_paused = true)]
async fn logs_in() {
    let (client, _events) = client();
    let mut server = FakeServer::start(&client);
    let ControlPacket::Version(version) = server.receive().await else {
        panic!()
    };
    assert_eq!(version.version_v1() >> 8, 0x104);
    let ControlPacket::Authenticate(login) = server.receive().await else {
        panic!()
    };
    assert_eq!(
        (login.username(), login.password(), login.opus()),
        ("bot", "secret", true)
    );
}

#[tokio::test(start_paused = true)]
async fn state_is_available_until_disconnected() {
    let (client, mut events) = client();
    assert_eq!(client.own_name(), "");
    let server = FakeServer::login(&client, &mut events).await;
    assert_eq!(client.own_name(), "bot");
    assert_eq!(client.own_hash(), "abcdef");
    assert_eq!(client.session_of("alice"), Some(ALICE));
    assert_eq!(client.channel_path(), Some(vec![]));
    assert_eq!(client.max_bandwidth(), Some(72000));

    assert!(matches!(server.end().await, Disconnect::Lost(_)));
    assert!(!client.is_connected());
    assert_eq!(client.own_name(), "");
    assert_eq!(client.session_of("alice"), None);
    assert_eq!(client.channel_path(), None);
    assert_eq!(client.max_bandwidth(), None);
    assert!(!client.join(&[]));
}

async fn reject(client: &Client, kind: msgs::reject::RejectType) -> Disconnect {
    let mut server = FakeServer::start(client);
    let mut reject = msgs::Reject::new();
    reject.set_type(kind);
    reject.set_reason("because".into());
    server.send(reject).await;
    server.session.await.unwrap()
}

#[tokio::test(start_paused = true)]
async fn rejections() {
    use msgs::reject::RejectType::*;
    let (client, mut events) = client();
    let rejected = Disconnect::Rejected("because".into());
    let unavailable = Disconnect::Unavailable("because".into());
    for kind in [WrongServerPW, WrongUserPW, InvalidUsername, NoCertificate, WrongVersion] {
        assert_eq!(reject(&client, kind).await, rejected);
    }
    assert_eq!(reject(&client, ServerFull).await, unavailable);
    assert_eq!(reject(&client, UsernameInUse).await, rejected);
    // Could be the session we've just lost
    FakeServer::login(&client, &mut events).await.end().await;
    assert_eq!(reject(&client, UsernameInUse).await, unavailable);
    assert_eq!(reject(&client, WrongServerPW).await, rejected);
}

#[tokio::test(start_paused = true)]
async fn kicks_and_bans() {
    let (client, mut events) = client();
    for (session, ban, reason, expected) in [
        (BOT, false, "bye", Disconnect::Kicked("bye".into())),
        (BOT, true, "bye", Disconnect::Banned("bye".into())),
        (BOT, false, "", Disconnect::Kicked("no reason given".into())),
        (ALICE, true, "bye", Disconnect::Lost("closed by the server".into())),
    ] {
        let mut server = FakeServer::login(&client, &mut events).await;
        let mut remove = msgs::UserRemove::new();
        remove.set_session(session);
        remove.set_ban(ban);
        remove.set_reason(reason.into());
        server.send(remove).await;
        assert_eq!(server.end().await, expected);
    }
}

#[tokio::test(start_paused = true)]
async fn silent_servers_are_given_up() {
    let (client, mut events) = client();
    let start = Instant::now();
    let server = FakeServer::start(&client);
    assert!(matches!(server.session.await.unwrap(), Disconnect::Lost(_)));
    assert_eq!(start.elapsed(), TIMEOUT);

    let mut server = FakeServer::login(&client, &mut events).await;
    let start = Instant::now();
    assert!(matches!((&mut server.session).await.unwrap(), Disconnect::Lost(_)));
    assert_eq!(start.elapsed().as_secs(), 20);
    let mut pings = 0;
    while let Some(Ok(packet)) = server.connection.next().await {
        pings += u32::from(packet.id == msgs::id::Ping);
    }
    assert!(pings >= 3);
}

#[tokio::test(start_paused = true)]
async fn malformed_packets_are_ignored() {
    let (client, mut events) = client();
    let mut server = FakeServer::login(&client, &mut events).await;
    // Voice, a known message, and an unknown one
    for id in [msgs::id::UDPTunnel, msgs::id::UserState, 999] {
        let bytes = vec![0xff; 5].into();
        server.send(RawControlPacket { id, bytes }).await;
    }
    server
        .send(RawControlPacket {
            id: 1,
            bytes: Default::default(),
        })
        .await;
    server.text(Some(ALICE), "still there?", false).await;
    assert!(matches!(events.recv().await, Some(Event::Text { .. })));
    assert!(client.is_connected());
}

#[tokio::test(start_paused = true)]
async fn incoming_messages() {
    let (client, mut events) = client();
    let mut server = FakeServer::login(&client, &mut events).await;
    server.text(None, "from the server itself", true).await;
    server.text(Some(99), "from nobody", true).await;
    for private in [true, false] {
        server.text(Some(ALICE), "<b>hi</b>", private).await;
        let expected = Event::Text {
            sender: "alice".into(),
            message: "<b>hi</b>".into(),
            private,
        };
        assert_eq!(events.recv().await, Some(expected));
    }
}

#[tokio::test(start_paused = true)]
async fn unhandled_messages_do_not_block_the_connection() {
    let (client, mut events) = client();
    let mut server = FakeServer::login(&client, &mut events).await;
    for _ in 0..1000 {
        server.text(Some(ALICE), "spam", false).await;
    }
    server.settle().await;
    server.send(moved(BOT, 1)).await;
    server.settle().await;
    assert_eq!(client.channel_path(), Some(path(&["Music"])));
}

#[tokio::test(start_paused = true)]
async fn recipients_are_resolved_when_sending() {
    let (client, mut events) = client();
    let mut server = FakeServer::login(&client, &mut events).await;
    for _ in 0..4 {
        client.say("hi".into());
        assert_eq!(server.receive_text().await.channel_id, [0]);
    }
    // These have to wait
    client.say("channel".into());
    client.tell("alice", "gone".into());
    client.tell("bob", "private".into());
    client.set_comment("comment".into());
    let mut remove = msgs::UserRemove::new();
    remove.set_session(ALICE);
    server.send(remove).await;
    server.send(user(12, "bob")).await;
    server.send(moved(BOT, 2)).await;

    let message = server.receive_text().await;
    assert_eq!((message.message(), &message.channel_id[..]), ("channel", &[2][..]));
    let message = server.receive_text().await;
    assert_eq!((message.message(), &message.session[..]), ("private", &[12][..]));
    assert!(message.channel_id.is_empty());
    let change = server.receive_state().await;
    assert_eq!((change.session(), change.comment()), (BOT, "comment"));
}

#[tokio::test(start_paused = true)]
async fn messages_are_rate_limited_but_not_audio() {
    let (client, mut events) = client();
    let mut server = FakeServer::login(&client, &mut events).await;
    let start = Instant::now();
    for i in 0..6 {
        client.say(i.to_string());
    }
    for _ in 0..4 {
        server.receive_text().await;
    }
    assert!(start.elapsed() < Duration::from_millis(10));
    client.send_audio(vec![1], Duration::from_millis(20), true);
    server.receive_voice().await;
    assert!(start.elapsed() < Duration::from_millis(10));
    assert_eq!(server.receive_text().await.message(), "4");
    assert_eq!(server.receive_text().await.message(), "5");
    assert!(start.elapsed() >= Duration::from_millis(2240));
}

#[tokio::test(start_paused = true)]
async fn too_long_messages_do_not_stop_others() {
    let (client, mut events) = client();
    let mut server = FakeServer::login(&client, &mut events).await;
    let mut config = msgs::ServerConfig::new();
    config.set_message_length(10);
    config.set_image_message_length(20);
    server.send(config).await;
    server.settle().await;
    assert_eq!(client.limits().message_length, 10);
    client.say("a".repeat(11));
    client.set_comment("<img>".repeat(5));
    client.say("fine".into());
    assert_eq!(server.receive_text().await.message(), "fine");
}

#[tokio::test(start_paused = true)]
async fn nothing_is_kept_for_the_next_session() {
    let (client, mut events) = client();
    client.say("too early".into());
    let mut server = FakeServer::login(&client, &mut events).await;
    client.add_target("alice");
    server.receive_targets().await;
    for _ in 0..20 {
        client.say("old".into());
    }
    server.end().await;
    client.say("disconnected".into());
    client.send_audio(vec![1], Duration::from_millis(20), false);

    let mut server = FakeServer::login(&client, &mut events).await;
    client.say("new".into());
    assert_eq!(server.receive_text().await.message(), "new");
    client.send_audio(vec![1], Duration::from_millis(20), false);
    assert_eq!(
        server.receive_voice().await,
        (0, 2, false),
        "no target, but the sequence continues"
    );
}

#[tokio::test(start_paused = true)]
async fn targets_are_announced_before_audio_uses_them() {
    let (client, mut events) = client();
    let mut server = FakeServer::login(&client, &mut events).await;
    let send = || client.send_audio(vec![1], Duration::from_millis(20), false);
    let list = |message: msgs::VoiceTarget| {
        let targets = message.targets.iter().map(|t| (t.channel_id, t.session.clone()));
        (message.id(), targets.collect::<Vec<_>>())
    };

    send();
    client.add_target("nobody");
    assert_eq!(server.receive_voice().await.0, 0);
    send();
    client.add_target("alice");
    assert_eq!(
        list(server.receive_targets().await),
        (2, vec![(Some(0), vec![]), (None, vec![ALICE])])
    );
    assert_eq!(server.receive_voice().await.0, 2);

    server.send(moved(BOT, 1)).await;
    assert_eq!(
        list(server.receive_targets().await),
        (2, vec![(Some(1), vec![]), (None, vec![ALICE])])
    );

    client.remove_target("alice");
    send();
    assert_eq!(server.receive_voice().await.0, 0);

    client.add_target("alice");
    server.receive_targets().await;
    let mut remove = msgs::UserRemove::new();
    remove.set_session(ALICE);
    server.send(remove).await;
    server.settle().await;
    send();
    assert_eq!(server.receive_voice().await.0, 0);
}

#[tokio::test(start_paused = true)]
async fn moving() {
    let (client, mut events) = client();
    let mut server = FakeServer::login(&client, &mut events).await;
    assert!(!client.join(&path(&["Rock"])));
    assert!(client.join(&path(&["Music", "Rock"])));
    let change = server.receive_state().await;
    assert_eq!((change.session(), change.channel_id), (BOT, Some(2)));

    server.send(moved(ALICE, 1)).await;
    server.settle().await;
    client.follow("nobody");
    client.follow("alice");
    assert_eq!(server.receive_state().await.channel_id, Some(1));
}

#[tokio::test(start_paused = true)]
async fn moves_are_rate_limited_but_come_before_messages() {
    let (client, mut events) = client();
    let mut server = FakeServer::login(&client, &mut events).await;
    for i in 0..6 {
        client.say(i.to_string());
    }
    for _ in 0..4 {
        server.receive_text().await;
    }
    let start = Instant::now();
    client.join(&path(&["Music"]));
    client.join(&path(&["Music", "Rock"]));
    assert_eq!(
        server.receive_state().await.channel_id,
        Some(2),
        "only the latest counts"
    );
    assert!(start.elapsed() > Duration::from_secs(1));
    assert_eq!(server.receive_text().await.message(), "4");
}

#[tokio::test(start_paused = true)]
async fn last_channel_survives_reconnecting() {
    let (client, mut events) = client();
    let (root, music, rock) = (Some(vec![]), Some(path(&["Music"])), Some(path(&["Music", "Rock"])));
    assert_eq!(client.last_channel_path(), None);
    let mut server = FakeServer::login(&client, &mut events).await;
    assert_eq!(client.last_channel_path(), root);
    server.send(moved(BOT, 2)).await;
    server.settle().await;
    assert_eq!(client.last_channel_path(), rock);
    server.end().await;
    assert_eq!(client.last_channel_path(), rock);
    // Attempts which fail don't matter
    FakeServer::start(&client).end().await;

    // Connection is lost before we've asked to go back, and before the server has done so
    let server = FakeServer::login(&client, &mut events).await;
    assert_eq!(
        (client.channel_path(), client.last_channel_path()),
        (root.clone(), rock.clone())
    );
    server.end().await;
    let server = FakeServer::login(&client, &mut events).await;
    assert!(client.join(&client.last_channel_path().unwrap()));
    assert_eq!(
        (client.channel_path(), client.last_channel_path()),
        (root.clone(), rock.clone())
    );
    server.end().await;
    assert_eq!(client.last_channel_path(), rock);

    // Someone else moves us
    let mut server = FakeServer::login(&client, &mut events).await;
    server.send(moved(BOT, 1)).await;
    server.settle().await;
    assert_eq!(client.last_channel_path(), music);
    server.end().await;

    // The channel is gone
    let _server = FakeServer::login(&client, &mut events).await;
    assert!(!client.join(&path(&["Gone"])));
    assert_eq!(client.last_channel_path(), root);
}

#[tokio::test(start_paused = true)]
async fn denied_moves_are_forgotten() {
    let (client, mut events) = client();
    let mut server = FakeServer::login(&client, &mut events).await;
    assert!(client.join(&path(&["Music"])));
    // Something unrelated: text message
    let mut denied = msgs::PermissionDenied::new();
    denied.set_type(msgs::permission_denied::DenyType::Permission);
    denied.set_permission(0x200);
    server.send(denied.clone()).await;
    server.settle().await;
    assert_eq!(client.last_channel_path(), Some(path(&["Music"])));
    denied.set_permission(0x4);
    server.send(denied).await;
    server.settle().await;
    assert_eq!(client.last_channel_path(), Some(vec![]));
}

#[tokio::test(start_paused = true)]
async fn disconnecting_sends_what_is_queued() {
    let (client, mut events) = client();
    client.disconnect().await;
    let mut server = FakeServer::login(&client, &mut events).await;
    for i in 0..10 {
        client.say(i.to_string());
    }
    client.send_audio(vec![1], Duration::from_millis(20), true);
    let start = Instant::now();
    let serve = async {
        let mut received = Vec::new();
        while let Some(packet) = server.try_receive().await {
            received.push(packet);
        }
        (received, server.end().await)
    };
    let ((received, reason), ()) = tokio::join!(serve, client.disconnect());
    assert_eq!(reason, Disconnect::Closed);
    assert_eq!(received.len(), 5, "audio and as many messages as the rate limit allows");
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(!client.is_connected());

    // Doesn't affect the next one
    client.disconnect().await;
    FakeServer::login(&client, &mut events).await;
}

#[tokio::test(start_paused = true)]
async fn disconnecting_while_connecting_or_stuck() {
    let (client, mut events) = client();
    let server = FakeServer::start(&client);
    sleep(Duration::from_secs(1)).await;
    let start = Instant::now();
    client.disconnect().await;
    assert_eq!(server.session.await.unwrap(), Disconnect::Closed);
    assert_eq!(start.elapsed(), Duration::ZERO);

    // The server doesn't read any longer
    let server = FakeServer::login(&client, &mut events).await;
    for _ in 0..30 {
        client.say(format!("<img {}>", "a".repeat(100_000)));
    }
    let start = Instant::now();
    client.disconnect().await;
    assert!(start.elapsed() <= Duration::from_secs(3));
    assert_eq!(server.session.await.unwrap(), Disconnect::Closed);
}

#[tokio::test]
async fn aborted_sessions_leave_nothing_behind() {
    let (client, mut events) = client();
    let server = FakeServer::login(&client, &mut events).await;
    server.session.abort();
    let _ = server.session.await;
    assert!(!client.is_connected());
    timeout(TIMEOUT, FakeServer::login(&client, &mut events)).await.unwrap();
}

#[tokio::test]
async fn refused_connections() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    drop(listener);
    let (client, _events) = Client::new(options(&address)).unwrap();
    assert!(matches!(client.run(TIMEOUT).await, Disconnect::Lost(_)));
}
