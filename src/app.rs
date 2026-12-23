//! Connects all modules, and keeps the bot connected.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::bail;
use async_trait::async_trait;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::mpsc;

use crate::audio::Streams;
use crate::chat::{self, Dispatcher};
use crate::library::Library;
use crate::mumble::{self, Client, Disconnect, Event};
use crate::player::{self, Player};
use crate::stations::Stations;
use crate::store::{self, Config, ConfigStore};
use crate::types::{Admin, Announcer, NowPlaying, Playback, Server, Station, UserError};
use crate::web;
use crate::ytdlp::YtDlp;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Sessions shorter than this don't reset the backoff
const STABLE_SESSION: Duration = Duration::from_secs(30);
const LIBRARY_POLL_INTERVAL: Duration = Duration::from_secs(10);
/// In characters, as embedded images are large
const MAX_LOGGED_MESSAGE: usize = 500;
const AUTOSAVE_INTERVAL: Duration = Duration::from_secs(30);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
/// Artwork doesn't get any better beyond this
const MAX_ANNOUNCEMENT: usize = 30_000;

pub struct Options {
    pub connection: mumble::Options,
    pub data_dir: PathBuf,
    /// Overrides the path in the configuration database
    pub media_db: Option<PathBuf>,
    pub whitelist: PathBuf,
    /// None to disable the web interface
    pub web: Option<web::Options>,
}

/// Runs the bot until it's told to stop, kicked or banned. Anything else is an error.
pub async fn run(mut options: Options) -> anyhow::Result<()> {
    let mut signals = Signals::new()?;
    let web = options.web.take();
    let (mut bot, mut events) = tokio::task::spawn_blocking({
        let runtime = tokio::runtime::Handle::current();
        move || {
            let _guard = runtime.enter();
            Bot::new(options)
        }
    })
    .await??;

    let library = bot.library.clone();
    let watcher = tokio::spawn(async move { library.watch(LIBRARY_POLL_INTERVAL).await });
    let autosave = tokio::spawn(autosave(
        bot.player.clone(),
        bot.client.clone(),
        bot.data_dir.clone(),
        bot.hostname.clone(),
    ));
    let web = web.map(|options| tokio::spawn(web::serve(options, bot.web.clone())));
    let result = bot.stay_connected(&mut events, &mut signals).await;
    watcher.abort();
    if let Some(web) = web {
        web.abort();
    }
    autosave.abort();
    // Must not write any older state once we've saved the final one
    let _ = autosave.await;
    tokio::select! {
        () = bot.shutdown() => {}
        () = tokio::time::sleep(SHUTDOWN_TIMEOUT) => tracing::error!("Shutdown: timed out"),
        () = signals.recv() => tracing::warn!("Shutdown: interrupted"),
    }
    result
}

/// Saves the queue regularly, so it isn't lost when the bot is killed.
async fn autosave(player: Player, client: Client, data_dir: PathBuf, hostname: String) {
    let mut saved = None;
    loop {
        tokio::time::sleep(AUTOSAVE_INTERVAL).await;
        if client.last_channel_path().is_none() {
            continue;
        }
        let tracks: Vec<_> = player.remaining().await.into_iter().map(|item| item.track).collect();
        if saved.as_ref() == Some(&tracks) {
            continue;
        }
        // Unlike `spawn_blocking` this can't continue after the task has ended
        match tokio::task::block_in_place(|| store::save_playlist(&data_dir, &hostname, &tracks)) {
            Ok(()) => saved = Some(tracks),
            Err(error) => tracing::error!("{error:#}"),
        }
    }
}

struct Signals {
    interrupt: Signal,
    terminate: Signal,
    /// The terminal was closed
    hangup: Signal,
}

impl Signals {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
            _ = self.hangup.recv() => {}
        }
        tracing::info!("Received shutdown signal");
    }
}

struct Bot {
    client: Client,
    player: Player,
    dispatcher: Dispatcher,
    library: Library,
    settings: Arc<Settings>,
    web: web::Dependencies,
    data_dir: PathBuf,
    hostname: String,
}

impl Bot {
    fn new(options: Options) -> anyhow::Result<(Bot, mpsc::Receiver<Event>)> {
        let hostname = options.connection.server.clone();
        let (client, events) = Client::new(options.connection)?;

        let store = ConfigStore::open(&options.data_dir)?;
        let config = store.load(&hostname)?;
        let tracks = store::load_playlist(&options.data_dir, &hostname).unwrap_or_else(|error| {
            tracing::error!("Previous playlist: {error:#}");
            Vec::new()
        });

        let library = Library::open(options.media_db.unwrap_or_else(|| config.media_db.clone().into()));
        let lookup = Arc::new(YtDlp::new(options.whitelist));
        let player = Player::spawn(
            player::Dependencies {
                streams: Arc::new(Streams::new(Arc::new(client.clone()), lookup.clone())),
                catalog: Arc::new(library.clone()),
                announcer: Arc::new(Channel {
                    client: client.clone(),
                    lookup: lookup.clone(),
                }),
            },
            config.volume,
            tracks,
        );
        let (prefix, max_lines) = (config.prefix.clone(), config.max_lines);
        let settings = Arc::new(Settings {
            client: client.clone(),
            player: player.clone(),
            library: library.clone(),
            lookup: lookup.clone(),
            store: Arc::new(store),
            config: Mutex::new(config),
        });
        let dispatcher = Dispatcher::new(
            chat::Dependencies {
                server: Arc::new(client.clone()),
                playback: Arc::new(player.clone()),
                catalog: Arc::new(library.clone()),
                lookup,
                admin: settings.clone(),
            },
            prefix,
            max_lines,
        );
        let web = web::Dependencies {
            player: player.clone(),
            library: library.clone(),
            lookup: settings.lookup.clone(),
            stations: Arc::new(Stations::open(&options.data_dir)?),
        };
        let bot = Bot {
            client,
            player,
            dispatcher,
            library,
            settings,
            web,
            data_dir: options.data_dir,
            hostname,
        };
        Ok((bot, events))
    }

    async fn stay_connected(&self, events: &mut mpsc::Receiver<Event>, signals: &mut Signals) -> anyhow::Result<()> {
        let mut backoff = Backoff::default();
        let mut was_connected = false;
        loop {
            let mut connected_at = None;
            // Once connected, this would be the server's default channel
            let channel = self.settings.channel_path();
            let client = self.client.clone();
            let mut session = tokio::spawn(async move { client.run(CONNECT_TIMEOUT).await });
            let reason = loop {
                tokio::select! {
                    // Events come first, so none are left once the session has ended
                    biased;
                    _ = signals.recv() => {
                        // Also updates the comment
                        let _ = tokio::time::timeout(Duration::from_secs(3), self.player.stop()).await;
                        self.client.disconnect().await;
                        let _ = tokio::time::timeout(Duration::from_secs(3), &mut session).await;
                        return Ok(());
                    }
                    Some(event) = events.recv() => {
                        if event == Event::Connected {
                            connected_at = Some(Instant::now());
                        }
                        self.handle(event, channel.as_deref()).await;
                    }
                    reason = &mut session => break reason?,
                }
            };
            self.player.disconnected().await;

            match reason {
                Disconnect::Closed => return Ok(()),
                // Coming back uninvited would be rude
                Disconnect::Kicked(_) | Disconnect::Banned(_) => {
                    tracing::warn!("Disconnected: {reason}");
                    return Ok(());
                }
                Disconnect::Rejected(_) => bail!("{reason}"),
                Disconnect::Unavailable(_) | Disconnect::Lost(_) => {}
            }
            was_connected |= connected_at.is_some();
            if !was_connected {
                bail!("{reason}"); // more likely a wrong address than a temporary problem
            }

            let delay = backoff.next(connected_at.map(|at| at.elapsed()));
            tracing::warn!("Disconnected: {reason}. Reconnecting in {} seconds", delay.as_secs());
            tokio::select! {
                _ = signals.recv() => return Ok(()),
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }

    async fn handle(&self, event: Event, channel: Option<&[String]>) {
        match event {
            Event::Connected => {
                tracing::info!("Connected to {}", self.hostname);
                if let Some(path) = channel
                    && !self.client.join(path)
                {
                    tracing::warn!("The previous channel is gone: {}", path.join("/"));
                }
                self.player.reconnected().await;
            }
            Event::Text {
                sender,
                message,
                private,
            } => {
                let kind = if private { "DMSG" } else { "CMSG" };
                let start: String = message.chars().take(MAX_LOGGED_MESSAGE).collect();
                tracing::debug!("{kind} {sender:?}: {start:?}");
                self.dispatcher.dispatch(&sender, &message, private);
            }
        }
    }

    /// Stops playback and writes everything needed to continue after a restart to disk.
    async fn shutdown(&mut self) {
        self.dispatcher.shutdown().await;
        let tracks = self.player.shutdown().await;
        // Nothing has changed if we've never been connected, and the address may just have been wrong
        if self.client.last_channel_path().is_none() {
            return;
        }
        if let Err(error) = store::save_playlist(&self.data_dir, &self.hostname, &tracks) {
            tracing::error!("Shutdown: {error:#}");
        }
        if let Err(error) = self.settings.save_config().await {
            tracing::error!("Shutdown: {error}");
        }
    }
}

#[derive(Default)]
struct Backoff(Option<Duration>);

impl Backoff {
    /// How long to wait after a session which lasted for `session`, None if it was never established.
    fn next(&mut self, session: Option<Duration>) -> Duration {
        let is_stable = session.is_some_and(|length| length >= STABLE_SESSION);
        let delay = match self.0 {
            Some(previous) if !is_stable => (previous * 2).min(MAX_BACKOFF),
            _ => Duration::from_secs(1),
        };
        self.0 = Some(delay);
        delay
    }
}

/// Announces what's playing in the current channel.
struct Channel {
    client: Client,
    lookup: Arc<YtDlp>,
}

#[async_trait]
impl Announcer for Channel {
    fn say(&self, html: String) {
        self.client.say(html);
    }

    fn set_comment(&self, html: String) {
        self.client.set_comment(html);
    }

    async fn render(&self, now_playing: &NowPlaying) -> String {
        // Embedded images only count towards the larger of both limits
        let max_length = match self.client.limits().image_message_length {
            0 => MAX_ANNOUNCEMENT,
            limit => limit.min(MAX_ANNOUNCEMENT),
        };
        chat::render_now_playing(self.lookup.as_ref(), now_playing, max_length).await
    }

    fn render_station(&self, station: &Station, title: Option<&str>) -> String {
        chat::render_station(station, title)
    }
}

/// The parts of the configuration which may change while the bot is running.
struct Settings {
    client: Client,
    player: Player,
    library: Library,
    lookup: Arc<YtDlp>,
    store: Arc<ConfigStore>,
    config: Mutex<Config>,
}

impl Settings {
    /// Where to go after connecting: the channel from before losing the connection, or else before the last shutdown.
    fn channel_path(&self) -> Option<Vec<String>> {
        self.client
            .last_channel_path()
            .or_else(|| self.config.lock().unwrap().channel_path())
    }
}

#[async_trait]
impl Admin for Settings {
    async fn save_config(&self) -> Result<(), UserError> {
        let volume = self.player.volume().await;
        let config = {
            let mut config = self.config.lock().unwrap();
            config.volume = volume;
            if let Some(path) = self.client.last_channel_path() {
                config.set_channel_path(&path);
            }
            config.clone()
        };
        let store = self.store.clone();
        let result = tokio::task::spawn_blocking(move || store.save(&config)).await;
        result.map_err(Into::into).flatten().map_err(|error| {
            tracing::error!("Saving configuration: {error:#}");
            UserError::new("the configuration could not be saved")
        })
    }

    async fn reload(&self) -> Result<String, UserError> {
        let whitelist = match self.lookup.reload() {
            Ok(_) => "Reloaded whitelist.".into(),
            Err(error) => format!("Keeping the previous whitelist: {error}."),
        };
        let library = self.library.clone();
        let tracks = tokio::task::spawn_blocking(move || library.reload())
            .await
            .map_err(|_| UserError::new("could not load the local tracks"))?;
        Ok(match tracks {
            Ok(count) => format!("{whitelist} Loaded {count} local tracks."),
            Err(error) => {
                // Contains paths, which are of no concern to users
                tracing::error!("Reloading local tracks: {error}");
                format!("{whitelist} Local tracks could not be loaded and are unchanged.")
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_until_a_session_was_stable() {
        let mut backoff = Backoff::default();
        let mut next = |session| backoff.next(session).as_secs();
        assert_eq!([next(None), next(None), next(None)], [1, 2, 4]);
        assert_eq!(next(Some(Duration::from_secs(2))), 8);
        for _ in 0..5 {
            next(None);
        }
        assert_eq!(next(None), 60);
        assert_eq!(next(Some(Duration::from_secs(3600))), 1);
    }
}
