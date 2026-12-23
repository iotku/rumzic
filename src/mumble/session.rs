//! A single connection from beginning to end.

use std::io;
use std::pin::pin;
use std::time::Duration;

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use mumble_protocol_2x::control::{ControlPacket, RawControlCodec, RawControlPacket, msgs};
use mumble_protocol_2x::voice::Clientbound;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, lookup_host};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_rustls::client::TlsStream;
use tokio_util::codec::Framed;
use tracing::{debug, info, warn};

use super::outbox::Throttle;
use super::state::State;
use super::{Disconnect, Event, Hold, Shared, voice};

const PING_INTERVAL: Duration = Duration::from_secs(1);
/// The server replies to pings. Playback goes on until then, but no one can hear it.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(20);
/// Audio isn't sent while a ping has been unanswered for this long. Otherwise the system would keep many seconds of it
/// while the connection is stuck, and send everything at once afterwards.
const STALL_TIMEOUT: Duration = Duration::from_secs(1);
/// How long `Client::disconnect` waits for queued messages
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// How long to wait for the other side when the connection is ending anyway
const CLOSE_TIMEOUT: Duration = Duration::from_millis(500);

/// Marks the client as running, and forgets everything about the session when dropped.
struct Running<'a> {
    shared: &'a Shared,
    /// `Client::disconnect` waits until all receivers are gone, so this must be dropped after `Shared` was reset
    stop: watch::Receiver<bool>,
}

impl<'a> Running<'a> {
    fn start(shared: &'a Shared) -> Option<Self> {
        let mut inner = shared.lock();
        if inner.stop.is_some() {
            return None;
        }
        let (sender, stop) = watch::channel(false);
        inner.stop = Some(sender);
        Some(Self { shared, stop })
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.shared.lock().reset();
    }
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    // An error means that there's no one left who could stop us, which can't happen while running
    let _ = stop.wait_for(|stop| *stop).await;
}

fn lost(error: impl ToString) -> Disconnect {
    Disconnect::Lost(error.to_string())
}

/// Opens an encrypted connection.
pub(super) async fn connect(shared: &Shared, limit: Duration) -> Result<TlsStream<TcpStream>, Disconnect> {
    let (host, port) = (shared.address.host.as_str(), shared.address.port);
    let deadline = Instant::now() + limit;
    let addresses: Vec<_> = lookup_host((host, port))
        .await
        .map_err(|error| lost(format!("can't resolve {host}: {error}")))?
        .collect();

    let mut failure = lost(format!("{host} has no addresses"));
    for (index, address) in addresses.iter().enumerate() {
        // Leave some time for the others if this one doesn't respond. The last one may use all of it.
        let left = (addresses.len() - index) as u32;
        let budget = deadline.saturating_duration_since(Instant::now()) / left;
        debug!("connecting to {address}");
        match timeout(budget, TcpStream::connect(address)).await {
            Ok(Ok(stream)) => {
                stream.set_nodelay(true).map_err(lost)?;
                return shared.tls.connect(stream).await.map_err(lost);
            }
            Ok(Err(error)) => failure = lost(format!("{address}: {error}")),
            Err(_) => failure = lost(format!("{address}: timed out")),
        }
    }
    Err(failure)
}

/// Runs a session on whatever `connect` returns.
pub(super) async fn run<S>(
    shared: &Shared,
    connect: impl Future<Output = Result<S, Disconnect>>,
    connect_timeout: Duration,
) -> Disconnect
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Some(running) = Running::start(shared) else {
        return lost("there already is a connection");
    };
    let mut stop = running.stop.clone();

    let connection = tokio::select! {
        biased;
        () = stopped(&mut stop) => return Disconnect::Closed,
        result = timeout(connect_timeout, async { handshake(shared, connect.await?).await }) => match result {
            Ok(Ok(connection)) => connection,
            Ok(Err(reason)) => return reason,
            Err(_) => return lost("timed out"),
        },
    };

    let (sink, stream) = connection.split();
    let mut reader = pin!(read(shared, stream));
    let mut writer = pin!(write(shared, sink, stop.clone()));
    // In case the writer is stuck
    let mut stop_timeout = stop.clone();
    let stuck = async {
        stopped(&mut stop_timeout).await;
        sleep(DRAIN_TIMEOUT + CLOSE_TIMEOUT).await;
    };
    let reason = tokio::select! {
        reason = &mut reader => reason,
        result = &mut writer => {
            // If writing failed, the server may have told us why. If it's us who closed the connection, dropping it
            // before the server has done the same could discard our last messages.
            let reason = timeout(CLOSE_TIMEOUT, &mut reader).await;
            match result {
                Ok(()) => Disconnect::Closed,
                Err(error) => reason.unwrap_or_else(|_| lost(error)),
            }
        }
        () = stuck => Disconnect::Closed,
    };
    if *stop.borrow() { Disconnect::Closed } else { reason }
}

/// Logs in and waits until users and channels are known.
async fn handshake<S>(shared: &Shared, stream: S) -> Result<Framed<S, RawControlCodec>, Disconnect>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // `ControlCodec` would parse voice packets as well, and fail for good when some user sends a malformed one
    let mut connection = Framed::new(stream, RawControlCodec);
    let mut login = msgs::Authenticate::new();
    login.set_username(shared.options.username.clone());
    if let Some(password) = &shared.options.password {
        login.set_password(password.clone());
    }
    login.set_opus(true);
    connection.feed(voice::version().into()).await.map_err(lost)?;
    connection.send(login.into()).await.map_err(lost)?;

    loop {
        match shared.handle(receive(&mut connection).await?) {
            Step::Synchronized => break,
            Step::End(reason) => return Err(reason),
            Step::Continue | Step::Event(_) => {}
        }
    }
    // Fails if no one is interested in events, which is fine
    let _ = shared.events.send(Event::Connected).await;
    Ok(connection)
}

async fn receive(
    stream: &mut (impl Stream<Item = io::Result<RawControlPacket>> + Unpin),
) -> Result<RawControlPacket, Disconnect> {
    match timeout(SILENCE_TIMEOUT, stream.next()).await {
        Ok(Some(Ok(packet))) => Ok(packet),
        Ok(Some(Err(error))) => Err(lost(error)),
        Ok(None) => Err(lost("closed by the server")),
        Err(_) => Err(lost("the server doesn't respond")),
    }
}

async fn read(shared: &Shared, mut stream: impl Stream<Item = io::Result<RawControlPacket>> + Unpin) -> Disconnect {
    loop {
        let packet = match receive(&mut stream).await {
            Ok(packet) => packet,
            Err(reason) => return reason,
        };
        match shared.handle(packet) {
            Step::Continue | Step::Synchronized => {}
            Step::Event(event) => {
                // Waiting here would end up in a timeout
                if shared.events.try_send(event).is_err() {
                    warn!("too many incoming messages, dropping one");
                }
            }
            Step::End(reason) => return reason,
        }
    }
}

/// Sends everything there is to send, the most urgent first. Returns after closing the connection.
async fn write(
    shared: &Shared,
    mut sink: impl Sink<RawControlPacket, Error = io::Error> + Unpin,
    mut stop: watch::Receiver<bool>,
) -> io::Result<()> {
    let mut next_ping = Instant::now();
    let mut throttle = Throttle::new();
    // When to send the next message (or move), if there is one
    let mut next_message = None;
    // Set once we've been told to stop
    let mut deadline = None;
    loop {
        let now = Instant::now();
        if deadline.is_some_and(|deadline| now >= deadline) {
            return sink.close().await;
        }
        if now >= next_ping {
            next_ping = now + PING_INTERVAL;
            shared.lock().unanswered_ping.get_or_insert(now);
            sink.send(msgs::Ping::new().into()).await?;
            continue;
        }
        if let Some(packet) = shared.next_urgent() {
            sink.send(packet).await?;
            continue;
        }
        if next_message.is_none() && shared.has_limited() {
            next_message = Some(throttle.next());
        }
        if next_message.is_some_and(|at| now >= at) {
            next_message = None;
            if let Some(packet) = shared.next_limited() {
                sink.send(packet).await?;
                throttle.sent();
            }
            continue;
        }
        if deadline.is_some() && next_message.is_none() {
            return sink.close().await;
        }

        let wake_at = [next_message, deadline]
            .into_iter()
            .flatten()
            .fold(next_ping, Instant::min);
        tokio::select! {
            () = shared.wake.notified() => {}
            () = sleep_until(wake_at) => {}
            () = stopped(&mut stop), if deadline.is_none() => deadline = Some(Instant::now() + DRAIN_TIMEOUT),
        }
    }
}

/// What to do about a packet
enum Step {
    Continue,
    Synchronized,
    Event(Event),
    End(Disconnect),
}

impl Shared {
    /// Audio, and what's needed for it
    fn next_urgent(&self) -> Option<RawControlPacket> {
        let mut inner = self.lock();
        // Must happen before sending audio, which refers to it
        if let Some(targets) = inner.state.take_target_change() {
            return Some(targets.into());
        }
        if inner.unanswered_ping.is_some_and(|sent| sent.elapsed() > STALL_TIMEOUT) {
            return None;
        }
        let target = inner.state.target_id();
        loop {
            if let Some(packet) = inner.voice.pop()?.frame(target) {
                return Some(packet);
            }
        }
    }

    fn has_limited(&self) -> bool {
        let inner = self.lock();
        inner.move_to.is_some() || !inner.outbox.is_empty()
    }

    /// What is subject to the server's rate limit. That includes moves, which don't have to wait for messages though.
    fn next_limited(&self) -> Option<RawControlPacket> {
        let mut inner = self.lock();
        if let Some(channel) = inner.move_to.take() {
            let mut change = msgs::UserState::new();
            change.set_session(inner.state.own_session()?);
            change.set_channel_id(channel);
            return Some(change.into());
        }
        let message = inner.outbox.pop()?;
        message.resolve(&inner.state)
    }

    fn handle(&self, packet: RawControlPacket) -> Step {
        // Voice of others is of no interest, and there may be a lot of it
        if packet.id == msgs::id::UDPTunnel {
            return Step::Continue;
        }
        let id = packet.id;
        let packet: ControlPacket<Clientbound> = match packet.try_into() {
            Ok(packet) => packet,
            Err(error) => {
                warn!("ignoring a malformed packet of type {id}: {error}");
                return Step::Continue;
            }
        };

        let mut inner = self.lock();
        let inner = &mut *inner;
        let state = &mut inner.state;
        match packet {
            ControlPacket::ChannelState(change) => state.update_channel(&change),
            ControlPacket::ChannelRemove(channel) => state.remove_channel(channel.channel_id()),
            ControlPacket::UserState(change) => {
                if state.update_user(&change) {
                    inner.hold = None;
                }
                warn_if_silenced(state);
                self.wake.notify_one();
            }
            ControlPacket::UserRemove(user) if state.own_session() == Some(user.session()) => {
                let reason = match user.reason() {
                    "" => "no reason given".into(),
                    reason => reason.into(),
                };
                return Step::End(match user.ban() {
                    true => Disconnect::Banned(reason),
                    false => Disconnect::Kicked(reason),
                });
            }
            ControlPacket::UserRemove(user) => {
                state.remove_user(user.session());
                self.wake.notify_one();
            }
            ControlPacket::Ping(_) => {
                inner.unanswered_ping = None;
                self.wake.notify_one();
            }
            ControlPacket::ServerConfig(config) => state.update_config(&config),
            ControlPacket::ServerSync(sync) => {
                state.synchronized(&sync);
                info!("connected as {:?}", state.own_name().unwrap_or_default());
                warn_if_silenced(state);
                inner.had_session = true;
                inner.hold = inner.last_path.is_some().then_some(Hold::Reconnected);
                return Step::Synchronized;
            }
            ControlPacket::Reject(reject) => return Step::End(rejected(&reject, inner.had_session)),
            ControlPacket::TextMessage(message) => {
                // The server itself has no session, and isn't anyone we could reply to
                let Some(sender) = message.actor.and_then(|actor| state.name_of(actor)) else {
                    debug!("ignoring a message from an unknown user");
                    return Step::Continue;
                };
                return Step::Event(Event::Text {
                    sender: sender.into(),
                    private: message.channel_id.is_empty() && message.tree_id.is_empty(),
                    message: message.message().into(),
                });
            }
            ControlPacket::PermissionDenied(denied) => {
                warn!(
                    "the server denied a request: {:?} {:#x} {}",
                    denied.type_(),
                    denied.permission(),
                    denied.reason()
                );
                if inner.hold == Some(Hold::Moving) && denies_move(&denied) {
                    inner.hold = None;
                }
            }
            _ => {}
        }
        Step::Continue
    }
}

fn warn_if_silenced(state: &mut State) {
    if state.newly_silenced() {
        warn!("no one can hear the bot, as it's muted or not allowed to speak in this channel");
    }
}

fn denies_move(denied: &msgs::PermissionDenied) -> bool {
    use msgs::permission_denied::DenyType;
    const ENTER: u32 = 0x4;
    const MOVE: u32 = 0x20;
    match denied.type_() {
        DenyType::ChannelFull => true,
        DenyType::Permission => denied.permission() & (ENTER | MOVE) != 0,
        _ => false,
    }
}

fn rejected(reject: &msgs::Reject, had_session: bool) -> Disconnect {
    use msgs::reject::RejectType;
    let kind = reject.type_();
    let reason = match reject.reason() {
        "" => format!("{kind:?}"),
        reason => reason.into(),
    };
    match kind {
        RejectType::ServerFull => Disconnect::Unavailable(reason),
        // After losing the connection the server takes a while to notice, and until then it's us who uses the name
        RejectType::UsernameInUse if had_session => Disconnect::Unavailable(reason),
        _ => Disconnect::Rejected(reason),
    }
}
