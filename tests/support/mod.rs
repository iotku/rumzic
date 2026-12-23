//! A minimal Mumble client to observe the bot with. It's deliberately independent of `rumzic::mumble`.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt, stream::SplitSink};
use mumble_protocol_2x::control::{ControlPacket, RawControlCodec, RawControlPacket, msgs};
use mumble_protocol_2x::voice::{Clientbound, Serverbound, VoicePacket, VoicePacketPayload};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_rustls::{TlsConnector, client::TlsStream};
use tokio_util::codec::Framed;

mod insecure {
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, Error, SignatureScheme};

    #[derive(Debug)]
    pub struct AcceptAll;

    impl ServerCertVerifier for AcceptAll {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            rustls::crypto::aws_lc_rs::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }
}

type Sink = SplitSink<Framed<TlsStream<TcpStream>, RawControlCodec>, RawControlPacket>;

/// A voice packet as received from another user.
#[derive(Clone, Debug)]
pub struct Voice {
    pub at: Instant,
    pub sender: u32,
    pub target: u8,
    pub sequence: u64,
    pub opus: Vec<u8>,
    pub last: bool,
}

#[derive(Clone, Debug, Default)]
pub struct User {
    pub name: String,
    pub channel: u32,
    pub comment: String,
    pub comment_hash: Vec<u8>,
}

#[derive(Default)]
pub struct State {
    pub session: u32,
    pub users: HashMap<u32, User>,
    pub channels: HashMap<u32, (u32, String)>,
    /// (sender, message, private)
    pub texts: Vec<(u32, String, bool)>,
    pub voice: Vec<Voice>,
    pub denied: Vec<String>,
    pub synced: bool,
    pub closed: bool,
}

pub struct TestClient {
    pub state: Arc<std::sync::Mutex<State>>,
    sink: Arc<Mutex<Sink>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestClient {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TestClient {
    pub async fn connect(address: &str, name: &str, password: &str) -> TestClient {
        let tls = open(address).await.expect("test server is not running");
        let (sink, mut stream) = Framed::new(tls, RawControlCodec).split();
        let sink = Arc::new(Mutex::new(sink));

        let mut version = msgs::Version::new();
        version.set_version_v1(1 << 16 | 4 << 8 | 287 % 256);
        version.set_release("rumzic test".into());
        let mut auth = msgs::Authenticate::new();
        auth.set_username(name.into());
        auth.set_password(password.into());
        auth.set_opus(true);
        send(&sink, version).await;
        send(&sink, auth).await;

        let state = Arc::new(std::sync::Mutex::new(State::default()));
        let (task_state, task_sink) = (state.clone(), sink.clone());
        let task = tokio::spawn(async move {
            let mut ping = tokio::time::interval(Duration::from_secs(5));
            loop {
                tokio::select! {
                    _ = ping.tick() => send(&task_sink, msgs::Ping::new()).await,
                    packet = stream.next() => match packet {
                        Some(Ok(packet)) => handle(&task_state, packet),
                        _ => break,
                    },
                }
            }
            task_state.lock().unwrap().closed = true;
        });
        let client = TestClient { state, sink, task };
        client.wait("sync", |state| state.synced).await;
        client
    }

    /// Waits until `condition` holds, failing the test after 15 seconds.
    pub async fn wait(&self, what: &str, condition: impl Fn(&State) -> bool) {
        self.wait_for(what, Duration::from_secs(15), condition).await
    }

    pub async fn wait_for(&self, what: &str, timeout: Duration, condition: impl Fn(&State) -> bool) {
        let start = Instant::now();
        while !condition(&self.state.lock().unwrap()) {
            if start.elapsed() > timeout {
                let state = self.state.lock().unwrap();
                panic!(
                    "timed out waiting for {what}; texts: {:?}, users: {:?}, denied: {:?}",
                    state.texts, state.users, state.denied
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub async fn send(&self, message: impl Into<ControlPacket<Serverbound>>) {
        send(&self.sink, message).await
    }

    pub fn session(&self) -> u32 {
        self.state.lock().unwrap().session
    }

    pub fn session_of(&self, name: &str) -> Option<u32> {
        let state = self.state.lock().unwrap();
        state
            .users
            .iter()
            .find(|(_, user)| user.name == name)
            .map(|(id, _)| *id)
    }

    /// Sends a message to the current channel
    pub async fn say(&self, text: &str) {
        let mut message = msgs::TextMessage::new();
        {
            let state = self.state.lock().unwrap();
            message.channel_id.push(state.users[&state.session].channel);
        }
        message.set_message(text.into());
        self.send(message).await
    }

    pub async fn tell(&self, session: u32, text: &str) {
        let mut message = msgs::TextMessage::new();
        message.session.push(session);
        message.set_message(text.into());
        self.send(message).await
    }

    pub async fn send_voice(&self, target: u8, sequence: u64, opus: Vec<u8>, last: bool) {
        let packet: VoicePacket<Serverbound> = VoicePacket::Audio {
            _dst: Default::default(),
            target,
            session_id: (),
            seq_num: sequence,
            payload: VoicePacketPayload::Opus(opus.into(), last),
            position_info: None,
        };
        self.sink.lock().await.send(packet.into()).await.unwrap();
    }

    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap();
        state.texts.clear();
        state.voice.clear();
        state.denied.clear();
    }
}

async fn open(address: &str) -> std::io::Result<TlsStream<TcpStream>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(insecure::AcceptAll))
        .with_no_client_auth();
    let tcp = TcpStream::connect(address).await?;
    tcp.set_nodelay(true)?;
    TlsConnector::from(Arc::new(config))
        .connect("mumble.test".try_into().unwrap(), tcp)
        .await
}

/// Whether there's a server which completes a TLS handshake
pub async fn is_ready(address: &str) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(2), open(address)).await,
        Ok(Ok(_))
    )
}

async fn send(sink: &Mutex<Sink>, message: impl Into<ControlPacket<Serverbound>>) {
    // The server may have closed the connection already, which tests notice in another way
    let _ = sink.lock().await.send(message.into().into()).await;
}

fn handle(state: &std::sync::Mutex<State>, packet: RawControlPacket) {
    let packet: ControlPacket<Clientbound> = packet.try_into().unwrap();
    let mut state = state.lock().unwrap();
    match packet {
        ControlPacket::ServerSync(sync) => {
            state.session = sync.session();
            state.synced = true;
        }
        ControlPacket::ChannelState(channel) => {
            let entry = state.channels.entry(channel.channel_id()).or_default();
            if channel.has_parent() {
                entry.0 = channel.parent();
            }
            if channel.has_name() {
                entry.1 = channel.name().into();
            }
        }
        ControlPacket::ChannelRemove(channel) => {
            state.channels.remove(&channel.channel_id());
        }
        ControlPacket::UserState(change) => {
            let user = state.users.entry(change.session()).or_default();
            if change.has_name() {
                user.name = change.name().into();
            }
            if change.has_channel_id() {
                user.channel = change.channel_id();
            }
            if change.has_comment() {
                user.comment = change.comment().into();
            }
            if change.has_comment_hash() {
                user.comment_hash = change.comment_hash().into();
            }
        }
        ControlPacket::UserRemove(user) => {
            state.users.remove(&user.session());
        }
        ControlPacket::TextMessage(message) => {
            let private = message.channel_id.is_empty() && message.tree_id.is_empty();
            state.texts.push((message.actor(), message.message().into(), private));
        }
        ControlPacket::PermissionDenied(denied) => state.denied.push(format!("{denied:?}")),
        ControlPacket::Reject(reject) => panic!("test client was rejected: {reject:?}"),
        ControlPacket::UDPTunnel(voice) => {
            if let VoicePacket::Audio {
                target,
                session_id,
                seq_num,
                payload: VoicePacketPayload::Opus(opus, last),
                ..
            } = *voice
            {
                state.voice.push(Voice {
                    at: Instant::now(),
                    sender: session_id,
                    target,
                    sequence: seq_num,
                    opus: opus.to_vec(),
                    last,
                });
            }
        }
        _ => {}
    }
}

/// Decodes to interleaved 48kHz stereo.
pub fn decode<'a>(packets: impl IntoIterator<Item = &'a Voice>) -> Vec<i16> {
    let mut decoder = opus::Decoder::new(48000, opus::Channels::Stereo).unwrap();
    let mut pcm = Vec::new();
    let mut buffer = vec![0; 5760 * 2];
    for packet in packets {
        let samples = decoder.decode(&packet.opus, &mut buffer, false).unwrap();
        pcm.extend_from_slice(&buffer[..samples * 2]);
    }
    pcm
}

/// Relative strength of `frequency` in one channel (0 = left, 1 = right), about 1.0 for a full scale sine.
pub fn tone(pcm: &[i16], channel: usize, frequency: f64) -> f64 {
    let (mut re, mut im, mut n) = (0.0, 0.0, 0.0);
    for (i, frame) in pcm.chunks_exact(2).enumerate() {
        let angle = std::f64::consts::TAU * frequency * i as f64 / 48000.0;
        let sample = f64::from(frame[channel]) / 32768.0;
        re += sample * angle.cos();
        im += sample * angle.sin();
        n += 1.0;
    }
    2.0 * (re * re + im * im).sqrt() / n
}

/// Address and password of the server used for tests, see `tests/server.sh`.
pub fn server() -> (String, String) {
    let var = |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
    (
        var("RUMZIC_TEST_SERVER", "127.0.0.1:64799"),
        var("RUMZIC_TEST_PASSWORD", "testpass"),
    )
}
