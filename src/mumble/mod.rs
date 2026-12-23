//! Connection to a Mumble server.

mod outbox;
mod session;
mod state;
#[cfg(test)]
mod tests;
mod tls;
mod voice;

use std::fmt;
use std::net::Ipv6Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::timeout;
use tracing::{debug, info, warn};

use self::outbox::{Message, Outbox};
use self::state::{ChannelId, State};
use self::tls::Tls;
use self::voice::VoiceQueue;
use crate::types::{AudioSink, Server, SessionId};

const DEFAULT_PORT: u16 = 64738;

/// Text messages which haven't been handled by the app yet. More than that are dropped.
const EVENT_QUEUE_SIZE: usize = 64;

#[derive(Clone, Debug, Default)]
pub enum Verification {
    /// Certificate must be valid according to the system's roots
    #[default]
    System,
    /// Certificate must have this SHA-256 fingerprint, nothing else is checked
    Pinned([u8; 32]),
    /// Accept anything
    Insecure,
}

#[derive(Clone)]
pub struct Options {
    /// `host`, `host:port`, `1.2.3.4:port`, `[::1]:port` or `::1`. The port defaults to 64738.
    pub server: String,
    pub username: String,
    pub password: Option<String>,
    /// PEM files with the client certificate and its key. The key may be in the same file.
    pub certificate: Option<PathBuf>,
    pub key: Option<PathBuf>,
    pub verification: Verification,
}

impl fmt::Debug for Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Options")
            .field("server", &self.server)
            .field("username", &self.username)
            // Must not end up in logs
            .field("password", &self.password.as_ref().map(|_| "[hidden]"))
            .field("certificate", &self.certificate)
            .field("key", &self.key)
            .field("verification", &self.verification)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Users and channels are known, everything may be used now.
    Connected,
    Text {
        sender: String,
        /// As received, so it may contain HTML
        message: String,
        /// Sent to the bot itself, rather than to a channel or a tree of channels
        private: bool,
    },
}

/// Why a session has ended.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Disconnect {
    /// The server refused us and will do so again (wrong password, name in use, banned...)
    #[error("rejected by server: {0}")]
    Rejected(String),
    /// Refused for now, trying again may help (server full)
    #[error("server is not available: {0}")]
    Unavailable(String),
    #[error("kicked: {0}")]
    Kicked(String),
    #[error("banned: {0}")]
    Banned(String),
    /// Could not connect, or lost the connection
    #[error("connection failed: {0}")]
    Lost(String),
    /// `Client::disconnect` was called
    #[error("disconnected")]
    Closed,
}

/// Limits announced by the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Longest text message in characters
    pub message_length: usize,
    /// Longest text message including embedded images. 0 means unlimited.
    pub image_message_length: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            message_length: 5000,
            image_message_length: 131_072,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Address {
    host: String,
    port: u16,
}

impl Address {
    fn parse(server: &str) -> anyhow::Result<Self> {
        let server = server.trim();
        // Would otherwise be mistaken for a host and port
        if server.parse::<Ipv6Addr>().is_ok() {
            return Ok(Self {
                host: server.into(),
                port: DEFAULT_PORT,
            });
        }
        let (host, port) = if let Some(rest) = server.strip_prefix('[') {
            let (host, port) = rest.split_once(']').context("missing ] in server address")?;
            host.parse::<Ipv6Addr>()
                .with_context(|| format!("invalid IPv6 address {host:?}"))?;
            match port {
                "" => (host, None),
                port => (host, Some(port.strip_prefix(':').context("expected a port after ]")?)),
            }
        } else {
            match server.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (server, None),
            }
        };
        if host.is_empty() {
            bail!("the server address has no host name");
        }
        let port = match port {
            Some(port) => match port.parse() {
                Ok(port) if port != 0 => port,
                _ => bail!("invalid port {port:?} in server address"),
            },
            None => DEFAULT_PORT,
        };
        Ok(Self {
            host: host.into(),
            port,
        })
    }
}

struct Shared {
    options: Options,
    address: Address,
    tls: Tls,
    events: mpsc::Sender<Event>,
    /// Only ever locked for a moment
    inner: Mutex<Inner>,
    /// Tells the session that there may be something to send
    wake: Notify,
}

/// Why `last_channel_path` isn't the channel we're in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    /// We're in the server's default channel, and the app hasn't asked to go back yet
    Reconnected,
    /// We've asked to be moved
    Moving,
}

#[derive(Default)]
struct Inner {
    /// Ends the current session. None if there is none, not even one which is still connecting.
    stop: Option<watch::Sender<bool>>,
    /// Whether we've ever been connected
    had_session: bool,
    state: State,
    outbox: Outbox,
    voice: VoiceQueue,
    move_to: Option<ChannelId>,
    /// Outdated while connected, unless there is a `hold`
    last_path: Option<Vec<String>>,
    hold: Option<Hold>,
}

impl Inner {
    /// Forgets everything which belongs to a session.
    fn reset(&mut self) {
        self.last_path = self.last_channel_path();
        self.hold = None;
        self.stop = None;
        self.state = State::default();
        self.outbox.clear();
        self.voice.clear();
        self.move_to = None;
    }

    fn is_connected(&self) -> bool {
        self.state.own_session().is_some()
    }

    fn last_channel_path(&self) -> Option<Vec<String>> {
        match self.hold {
            Some(_) => self.last_path.clone(),
            None => self.state.channel_path().or_else(|| self.last_path.clone()),
        }
    }

    /// Returns false if there is no such channel.
    fn request_move(&mut self, channel: Option<ChannelId>) -> bool {
        let Some(channel) = channel else {
            // There's nothing to go back to
            self.hold = self.hold.filter(|hold| *hold == Hold::Moving);
            return false;
        };
        if self.hold != Some(Hold::Moving) && self.state.own_channel() == Some(channel) {
            self.hold = None;
            return true;
        }
        self.last_path = Some(self.state.path_to(channel));
        self.hold = Some(Hold::Moving);
        self.move_to = Some(channel);
        true
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, message: Message) {
        let mut inner = self.lock();
        if !inner.is_connected() {
            debug!("dropping a message, there is no connection");
            return;
        }
        inner.outbox.push(message);
        self.wake.notify_one();
    }
}

/// Handle for the connection. It stays valid across reconnects, everything sent while disconnected is dropped.
#[derive(Clone)]
pub struct Client {
    shared: Arc<Shared>,
}

impl Client {
    /// Reads the certificates, but doesn't connect yet. Must be called from within a tokio runtime.
    pub fn new(options: Options) -> anyhow::Result<(Client, mpsc::Receiver<Event>)> {
        let address = Address::parse(&options.server)?;
        let tls = Tls::new(&options, &address.host)?;
        let (events, receiver) = mpsc::channel(EVENT_QUEUE_SIZE);
        let shared = Arc::new(Shared {
            options,
            address,
            tls,
            events,
            inner: Mutex::default(),
            wake: Notify::new(),
        });
        Ok((Client { shared }, receiver))
    }

    /// Runs a single session: connects, sends `Event::Connected` and returns once disconnected.
    /// `connect_timeout` applies to everything before `Event::Connected`.
    pub async fn run(&self, connect_timeout: Duration) -> Disconnect {
        let shared = &self.shared;
        info!("connecting to {}", shared.options.server);
        session::run(shared, session::connect(shared, connect_timeout), connect_timeout).await
    }

    /// Ends the current session after giving messages already being sent a moment to go out. Returns once `run` has
    /// done so, which therefore has to be polled at the same time.
    pub async fn disconnect(&self) {
        let stop = self.shared.lock().stop.clone();
        if let Some(stop) = stop {
            stop.send_replace(true);
            if timeout(Duration::from_secs(3), stop.closed()).await.is_err() {
                warn!("timed out while disconnecting");
            }
        }
    }

    pub fn is_connected(&self) -> bool {
        self.shared.lock().is_connected()
    }

    pub fn limits(&self) -> Limits {
        self.shared.lock().state.limits
    }

    /// Sets the bot's own comment to HTML. Queued and rate limited like messages.
    pub fn set_comment(&self, html: String) {
        self.shared.send(Message::Comment(html));
    }

    /// Names of the channels leading from (but excluding) the root to the one the bot is in. None if disconnected.
    pub fn channel_path(&self) -> Option<Vec<String>> {
        self.shared.lock().state.channel_path()
    }

    /// Where the bot belongs: like `channel_path`, but it survives losing the connection. None if there never was one.
    ///
    /// A new session starts in the server's default channel, so after reconnecting this is still the path from before,
    /// until `join` is called or the bot is moved by someone. While a move requested by `join` or `follow` is pending
    /// it's the destination. If the move is denied, or `join` finds no such channel, it's the current channel again.
    pub fn last_channel_path(&self) -> Option<Vec<String>> {
        self.shared.lock().last_channel_path()
    }

    /// Like `channel_path`, but remembers the last one after losing the connection. None if never connected.
    pub fn last_channel_path(&self) -> Option<Vec<String>> {
        todo!()
    }

    /// Asks to be moved to the channel with this path. Returns false if there is none.
    pub fn join(&self, path: &[String]) -> bool {
        let mut inner = self.shared.lock();
        let channel = inner.state.find_channel(path);
        self.shared.wake.notify_one();
        inner.request_move(channel)
    }

    pub fn session_of(&self, username: &str) -> Option<SessionId> {
        self.shared.lock().state.session_of(username)
    }
}

impl AudioSink for Client {
    fn send_audio(&self, opus: Vec<u8>, duration: Duration, last: bool) {
        let mut inner = self.shared.lock();
        if inner.is_connected() {
            inner.voice.push(opus, duration, last);
            self.shared.wake.notify_one();
        } else {
            inner.voice.skip(duration);
        }
    }

    fn max_bandwidth(&self) -> Option<u32> {
        self.shared.lock().state.max_bandwidth
    }
}

impl Server for Client {
    fn own_name(&self) -> String {
        self.shared.lock().state.own_name().unwrap_or_default().into()
    }

    fn own_hash(&self) -> String {
        self.shared.lock().state.own_hash().unwrap_or_default().into()
    }

    fn say(&self, html: String) {
        self.shared.send(Message::Say(html));
    }

    fn tell(&self, username: &str, html: String) {
        let username = username.into();
        self.shared.send(Message::Tell { username, html });
    }

    fn follow(&self, username: &str) {
        let mut inner = self.shared.lock();
        // Unlike in `join`, failing says nothing about where we belong
        if let Some(channel) = inner.state.channel_of(username) {
            inner.request_move(Some(channel));
            self.shared.wake.notify_one();
        }
    }

    fn add_target(&self, username: &str) {
        let mut inner = self.shared.lock();
        if let Some(session) = inner.state.session_of(username) {
            inner.state.add_target(session);
            self.shared.wake.notify_one();
        }
    }

    fn remove_target(&self, username: &str) {
        let mut inner = self.shared.lock();
        if let Some(session) = inner.state.session_of(username) {
            inner.state.remove_target(session);
            self.shared.wake.notify_one();
        }
    }

    fn refresh_targets(&self) {
        self.shared.lock().state.refresh_targets();
        self.shared.wake.notify_one();
    }
}
