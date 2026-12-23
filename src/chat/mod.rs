//! Chat commands and the messages sent in response.

mod artwork;
mod commands;
mod html;
mod now_playing;
mod parse;
mod table;
#[cfg(test)]
mod tests;

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, LazyLock};

use futures_util::FutureExt;
use regex::Regex;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tracing::{debug, error};

use crate::types::{Admin, Catalog, Lookup, NowPlaying, Playback, Server};
use commands::{Command, Context, Request};

/// Commands which may wait in line before we refuse any more
const MAX_WAITING: usize = 16;

/// Murmur's default limit for messages without images
const MAX_MESSAGE_LENGTH: usize = 5000;

pub struct Dependencies {
    pub server: Arc<dyn Server>,
    pub playback: Arc<dyn Playback>,
    pub catalog: Arc<dyn Catalog>,
    pub lookup: Arc<dyn Lookup>,
    pub admin: Arc<dyn Admin>,
}

/// Runs the commands sent by users in the order they've been received.
///
/// Commands adding tracks may take several seconds to look them up, so these have their own queue in order to not
/// delay the others.
pub struct Dispatcher {
    context: Arc<Context>,
    prefix: String,
    immediate: mpsc::Sender<Request>,
    lookups: mpsc::Sender<Request>,
    /// Aborts the tasks once dropped
    _workers: JoinSet<()>,
}

impl Dispatcher {
    /// Must be called from within a tokio runtime.
    pub fn new(dependencies: Dependencies, prefix: String, max_lines: usize) -> Dispatcher {
        let context = Arc::new(Context::new(dependencies, max_lines));
        let mut workers = JoinSet::new();
        let mut start_worker = || {
            let (sender, receiver) = mpsc::channel(MAX_WAITING);
            workers.spawn(work(context.clone(), receiver));
            sender
        };
        let immediate = start_worker();
        let lookups = start_worker();
        Dispatcher {
            context,
            prefix,
            immediate,
            lookups,
            _workers: workers,
        }
    }

    /// Runs the command contained in `message` (as received, so it may contain HTML), if there is any. Doesn't wait
    /// for the command to complete.
    pub fn dispatch(&self, sender: &str, message: &str, private: bool) {
        if message.chars().count() > MAX_MESSAGE_LENGTH {
            debug!(sender, "ignoring an overly long message");
            return;
        }
        let text = html::to_plain_text(message);
        let name = self.context.server_name();
        let Some((command, argument)) = parse::parse_command(&text, &name, &self.prefix, private) else {
            return;
        };
        let Some(command) = Command::new(&command, argument) else {
            return;
        };

        debug!(sender, private, ?command, "received command");
        let queue = if command.needs_lookup() {
            &self.lookups
        } else {
            &self.immediate
        };
        let request = Request {
            command,
            sender: sender.to_owned(),
            private,
        };
        if let Err(error) = queue.try_send(request) {
            self.context
                .reply(&error.into_inner(), "Too many requests, please try again later.");
        }
    }
}

async fn work(context: Arc<Context>, mut requests: mpsc::Receiver<Request>) {
    while let Some(request) = requests.recv().await {
        // Keeps a bug in a single command from stopping all of them. The panic hook has already logged the details.
        if AssertUnwindSafe(context.run(&request)).catch_unwind().await.is_err() {
            error!(command = ?request.command, "command panicked");
        }
    }
}

/// Renders the "Now Playing" message with artwork, in at most `max_length` characters. May take several seconds.
pub async fn render_now_playing(lookup: &dyn Lookup, now_playing: &NowPlaying, max_length: usize) -> String {
    now_playing::render(lookup, now_playing, max_length).await
}

/// Whether text looks like a URL of any scheme.
// TODO(integration): use ytdlp::is_url
fn is_url(text: &str) -> bool {
    static URL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([A-Za-z][A-Za-z0-9+.-]*:)?//").expect("valid pattern"));
    URL.is_match(text)
}
