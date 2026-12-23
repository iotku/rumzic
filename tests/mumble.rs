//! Tests `rumzic::mumble` with a real server: `tests/server.sh start`, then `cargo test --test mumble -- --ignored`

#[allow(clippy::precedence, clippy::chunks_exact_to_as_chunks)]
mod support;

use std::path::Path;
use std::time::Duration;

use mumble_protocol_2x::control::msgs;
use rumzic::mumble::{Client, Disconnect, Event, Options, Verification};
use rumzic::types::{AudioSink, Server};
use sha1::{Digest, Sha1};
use support::{TestClient, server};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

const TIMEOUT: Duration = Duration::from_secs(15);

struct Bot {
    client: Client,
    events: mpsc::Receiver<Event>,
    session: JoinHandle<Disconnect>,
}

fn options(name: &str) -> Options {
    let (server, password) = server();
    Options {
        server,
        username: name.into(),
        password: Some(password),
        certificate: None,
        key: None,
        verification: Verification::Insecure,
    }
}

async fn connect(options: Options) -> Bot {
    let (client, events) = Client::new(options).unwrap();
    let session = run(&client);
    let mut bot = Bot {
        client,
        events,
        session,
    };
    assert_eq!(bot.event().await, Event::Connected);
    bot
}

fn run(client: &Client) -> JoinHandle<Disconnect> {
    let client = client.clone();
    tokio::spawn(async move { client.run(TIMEOUT).await })
}

impl Bot {
    /// Runs another session.
    fn start(&mut self) {
        self.session = run(&self.client);
    }

    async fn event(&mut self) -> Event {
        tokio::select! {
            biased;
            event = self.events.recv() => event.unwrap(),
            reason = &mut self.session => panic!("session has ended: {reason:?}"),
            () = sleep(TIMEOUT) => panic!("timed out waiting for an event"),
        }
    }

    async fn wait(&self, what: &str, condition: impl Fn(&Client) -> bool) {
        for _ in 0..500 {
            if condition(&self.client) {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for {what}");
    }
}

/// There can only be one SuperUser at a time, and other tests may need it as well.
async fn super_user() -> TestClient {
    let (address, _) = server();
    for _ in 0..20 {
        let address = address.clone();
        let attempt = tokio::spawn(async move { TestClient::connect(&address, "SuperUser", "supertest").await });
        if let Ok(client) = attempt.await {
            return client;
        }
        sleep(Duration::from_millis(500)).await;
    }
    panic!("SuperUser is in use");
}

/// Creates a channel inside of the root.
async fn create_channel(admin: &TestClient, name: &str) -> u32 {
    let mut channel = msgs::ChannelState::new();
    channel.set_parent(0);
    channel.set_name(name.into());
    admin.send(channel).await;
    let find = |state: &support::State| state.channels.iter().find(|(_, c)| c.1 == name).map(|(id, _)| *id);
    admin.wait("channel", |state| find(state).is_some()).await;
    find(&admin.state.lock().unwrap()).unwrap()
}

async fn remove_channel(admin: &TestClient, id: u32) {
    let mut channel = msgs::ChannelRemove::new();
    channel.set_channel_id(id);
    admin.send(channel).await;
    admin.wait("removal", |state| !state.channels.contains_key(&id)).await;
}

/// Returns it in DER format.
fn write_certificate(path: &Path) -> Vec<u8> {
    let cert = rcgen::generate_simple_self_signed(["bot".into()]).unwrap();
    std::fs::write(path, cert.cert.pem() + &cert.signing_key.serialize_pem()).unwrap();
    cert.cert.der().to_vec()
}

#[tokio::test]
#[ignore = "needs a Mumble server"]
async fn certificates_and_refusals() {
    // The server's certificate is self-signed, so the error has to say how to trust it
    let system = Options {
        verification: Verification::System,
        ..options("mb-cert-bot")
    };
    let Disconnect::Lost(error) = Client::new(system).unwrap().0.run(TIMEOUT).await else {
        panic!()
    };
    let (_, fingerprint) = error.split_once("--cert-sha256 ").expect(&error);
    let fingerprint: Vec<u8> = (0..32)
        .map(|i| u8::from_str_radix(&fingerprint[i * 2..i * 2 + 2], 16).unwrap())
        .collect();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bot.pem");
    let certificate = write_certificate(&path);
    let bot = connect(Options {
        certificate: Some(path),
        verification: Verification::Pinned(fingerprint.try_into().unwrap()),
        ..options("mb-cert-bot")
    })
    .await;
    let hash: String = Sha1::digest(&certificate).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(bot.client.own_hash(), hash);

    let wrong_password = Options {
        password: Some("wrong".into()),
        ..options("mb-wrong")
    };
    let (client, _events) = Client::new(wrong_password).unwrap();
    let reason = timeout(TIMEOUT, client.run(TIMEOUT)).await.unwrap();
    assert!(matches!(reason, Disconnect::Rejected(_)), "{reason:?}");

    // The server takes this for the same user, who has lost the connection
    let _replacement = connect(options("mb-cert-bot")).await;
    let reason = timeout(TIMEOUT, bot.session).await.unwrap().unwrap();
    assert!(matches!(reason, Disconnect::Kicked(_)), "{reason:?}");
}

/// This is a single test because servers ban addresses which connect more than 10 times within two minutes.
#[tokio::test]
#[ignore = "needs a Mumble server"]
async fn session() {
    let (address, password) = server();
    let near = TestClient::connect(&address, "mb-near", &password).await;
    let far = TestClient::connect(&address, "mb-far", &password).await;
    let mut bot = connect(options("mb-bot")).await;
    near.wait("bot", |state| state.users.values().any(|u| u.name == "mb-bot"))
        .await;
    assert_eq!(bot.client.own_name(), "mb-bot");
    assert_eq!(bot.client.session_of("mb-bot"), near.session_of("mb-bot"));
    bot.wait("bandwidth", |client| client.max_bandwidth().is_some()).await;

    messages(&mut bot, &near).await;

    let admin = super_user().await;
    let suffix = std::process::id();
    let (open, locked) = (format!("mb-open-{suffix}"), format!("mb-locked-{suffix}"));
    let open_id = create_channel(&admin, &open).await;
    let locked_id = create_channel(&admin, &locked).await;
    lock_channel(&admin, locked_id).await;

    moves(&bot, std::slice::from_ref(&open), &[locked]).await;
    whispers(&bot, &near, &far, open_id).await;

    let mut kick = msgs::UserRemove::new();
    kick.set_session(bot.client.session_of("mb-bot").unwrap());
    kick.set_reason("mb-reason".into());
    admin.send(kick).await;
    let reason = timeout(TIMEOUT, &mut bot.session).await.unwrap().unwrap();
    assert_eq!(reason, Disconnect::Kicked("mb-reason".into()));

    // Reconnect, and go back
    bot.start();
    while bot.event().await != Event::Connected {}
    assert_eq!(bot.client.channel_path(), Some(vec![]));
    let path = bot.client.last_channel_path().unwrap();
    assert_eq!(path, [open]);
    assert!(bot.client.join(&path));
    bot.wait("move", |client| client.channel_path().as_ref() == Some(&path))
        .await;
    bot.client.follow("mb-far");
    bot.wait("following", |client| client.channel_path() == Some(vec![]))
        .await;

    remove_channel(&admin, open_id).await;
    remove_channel(&admin, locked_id).await;

    let id = bot.client.session_of("mb-bot").unwrap();
    bot.client.tell("mb-near", "mb-bye".into());
    bot.client.disconnect().await;
    assert_eq!(bot.session.await.unwrap(), Disconnect::Closed);
    near.wait("last message", |state| {
        state.texts.contains(&(id, "mb-bye".into(), true))
    })
    .await;
    near.wait("leaving", |state| !state.users.contains_key(&id)).await;
}

async fn messages(bot: &mut Bot, user: &TestClient) {
    let session = user.session_of("mb-bot").unwrap();
    user.tell(session, "psst").await;
    user.say("mb-hello").await;
    // Others may be talking in the root channel as well
    let mut received = Vec::new();
    while received.len() < 2 {
        if let Event::Text {
            sender,
            message,
            private,
        } = bot.event().await
            && sender == "mb-near"
        {
            received.push((message, private));
        }
    }
    assert_eq!(received, [("psst".into(), true), ("mb-hello".into(), false)]);

    bot.client.say("<b>mb-channel</b>".into());
    bot.client.set_comment("mb-comment".into());
    // Together this is more than the server accepts at once
    for i in 0..6 {
        bot.client.tell("mb-near", format!("mb-{i}"));
    }
    let count = |state: &support::State| state.texts.iter().filter(|text| text.0 == session).count();
    user.wait("messages", |state| count(state) == 7).await;
    let state = user.state.lock().unwrap();
    let texts: Vec<_> = state.texts.iter().filter(|text| text.0 == session).collect();
    assert_eq!(*texts[0], (session, "<b>mb-channel</b>".into(), false));
    for (i, text) in texts[1..].iter().enumerate() {
        assert_eq!(**text, (session, format!("mb-{i}"), true));
    }
    assert_eq!(state.users[&session].comment, "mb-comment");
}

async fn lock_channel(admin: &TestClient, id: u32) {
    let mut entry = msgs::acl::ChanACL::new();
    entry.set_group("all".into());
    entry.set_deny(0x4); // Enter
    let mut acl = msgs::ACL::new();
    acl.set_channel_id(id);
    acl.acls.push(entry);
    admin.send(acl).await;
    // There is no response, but the server handles everything in order
    let mut marker = msgs::UserState::new();
    marker.set_session(admin.session());
    marker.set_comment(format!("mb-locked-{id}"));
    admin.send(marker).await;
    let session = admin.session();
    admin
        .wait("lock", |state| {
            state.users[&session].comment == format!("mb-locked-{id}")
        })
        .await;
}

async fn moves(bot: &Bot, open: &[String], locked: &[String]) {
    bot.wait("channel", |client| client.join(open)).await;
    assert_eq!(bot.client.last_channel_path().as_deref(), Some(open));
    bot.wait("move", |client| client.channel_path().as_deref() == Some(open))
        .await;

    bot.wait("locked channel", |client| client.join(locked)).await;
    assert_eq!(bot.client.last_channel_path().as_deref(), Some(locked));
    bot.wait("denial", |client| client.last_channel_path().as_deref() == Some(open))
        .await;
    assert_eq!(bot.client.channel_path().as_deref(), Some(open));
}

/// The bot is in `channel`, and `far` isn't.
async fn whispers(bot: &Bot, near: &TestClient, far: &TestClient, channel: u32) {
    let session = bot.client.session_of("mb-bot").unwrap();
    let mut change = msgs::UserState::new();
    change.set_session(near.session());
    change.set_channel_id(channel);
    near.send(change).await;
    let near_session = near.session();
    near.wait("move", |state| state.users[&near_session].channel == channel)
        .await;

    let mut encoder = opus::Encoder::new(48000, opus::Channels::Mono, opus::Application::Audio).unwrap();
    let packet = encoder.encode_vec(&[0; 960], 1000).unwrap();
    let ended = |state: &support::State| state.voice.iter().any(|v| v.sender == session && v.last);

    bot.client.add_target("mb-far");
    for i in 0..10 {
        bot.client.send_audio(packet.clone(), Duration::from_millis(20), i == 9);
        sleep(Duration::from_millis(20)).await;
    }
    for client in [near, far] {
        client.wait("end of stream", ended).await;
        let state = client.state.lock().unwrap();
        let voice: Vec<_> = state.voice.iter().filter(|v| v.sender == session).collect();
        assert_eq!(voice.len(), 10);
        assert!(voice.windows(2).all(|w| w[1].sequence == w[0].sequence + 2));
        assert_eq!(voice.iter().filter(|v| v.last).count(), 1);
        assert!(voice[9].last && voice[0].opus == packet);
    }

    near.clear();
    far.clear();
    bot.client.remove_target("mb-far");
    // Too large, but the end must arrive nevertheless
    bot.client.send_audio(vec![0xfc; 2000], Duration::from_millis(20), true);
    near.wait("end of stream", ended).await;
    assert!(!ended(&far.state.lock().unwrap()));
}
