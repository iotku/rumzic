//! What each command does.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use super::Dependencies;
use super::html::{escape, truncate};
use super::table::{Page, Pagers, Table, fit_rows};
use crate::types::{Catalog, MAX_SEARCH_RESULTS, Track, UserError};
use crate::ytdlp::is_url;

/// How many tracks may be queued before we refuse to add more
const MAX_QUEUE: usize = 1000;

const HELP: &str = "https://github.com/iotku/rumzic/blob/main/USAGE.md";

/// Limits the visible length of titles and errors outside of tables, so replies fit into a message once escaped
const MAX_TEXT_LENGTH: usize = 500;

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Add(String),
    PlayNow(String),
    AddNext(String),
    AddRandom(String),
    Resume,
    Stop,
    Skip(String),
    Volume(String),
    List,
    Retarget,
    Target,
    Untarget,
    Help,
    Radio,
    Search(String),
    SaveConfig,
    Reload,
    More,
    Less,
    Summon,
    UserInfo,
}

impl Command {
    /// None if there is no command called `name`, which must be lowercase.
    pub fn new(name: &str, argument: String) -> Option<Command> {
        Some(match name {
            "play" | "add" if argument.is_empty() => Command::Resume,
            "play" | "add" => Command::Add(argument),
            "playnow" => Command::PlayNow(argument),
            "playnext" | "addnext" => Command::AddNext(argument),
            "rand" | "random" => Command::AddRandom(argument),
            "stop" => Command::Stop,
            "skip" | "next" => Command::Skip(argument),
            "vol" | "volume" => Command::Volume(argument),
            "list" => Command::List,
            "retarget" => Command::Retarget,
            "target" => Command::Target,
            "untarget" => Command::Untarget,
            "help" => Command::Help,
            "radio" => Command::Radio,
            "search" | "find" => Command::Search(argument),
            "saveconf" => Command::SaveConfig,
            "reload" => Command::Reload,
            "more" => Command::More,
            "less" => Command::Less,
            "summon" => Command::Summon,
            "uinfo" => Command::UserInfo,
            _ => return None,
        })
    }

    /// Whether this adds tracks, which may take a while to look up.
    pub fn needs_lookup(&self) -> bool {
        matches!(
            self,
            Command::Add(_) | Command::PlayNow(_) | Command::AddNext(_) | Command::AddRandom(_)
        )
    }
}

/// A single command sent by a user
pub struct Request {
    pub command: Command,
    pub sender: String,
    pub private: bool,
    /// Value of `Context::stops` when it was received
    pub stops: u64,
}

/// What commands have access to
pub struct Context {
    dependencies: Dependencies,
    /// How many `stop` commands were received
    pub stops: AtomicU64,
    max_lines: usize,
    pagers: Mutex<Pagers>,
}

impl Context {
    pub fn new(dependencies: Dependencies, max_lines: usize) -> Context {
        Context {
            dependencies,
            stops: AtomicU64::new(0),
            max_lines: max_lines.max(1),
            pagers: Mutex::default(),
        }
    }

    pub fn server_name(&self) -> String {
        self.dependencies.server.own_name()
    }

    /// Answers in the same way the command was received.
    pub fn reply(&self, request: &Request, html: impl Into<String>) {
        if request.private {
            self.dependencies.server.tell(&request.sender, html.into());
        } else {
            self.dependencies.server.say(html.into());
        }
    }

    pub async fn run(&self, request: &Request) {
        let Dependencies {
            server,
            playback,
            admin,
            ..
        } = &self.dependencies;
        let sender = &request.sender;
        match &request.command {
            Command::Add(argument) => self.add(request, argument).await,
            Command::PlayNow(argument) => match self.resolve_to_play(request, argument).await {
                Ok(track) => playback.play_now(track).await,
                Err(error) => self.reply_error(request, "Not Added: ", &error),
            },
            Command::AddNext(argument) => match self.resolve(argument).await {
                Ok(track) => {
                    let reply = format!("Added: {}", text(&track.human));
                    playback.enqueue_next(track).await;
                    self.reply(request, reply);
                }
                Err(error) => self.reply_error(request, "Not Added: ", &error),
            },
            Command::AddRandom(amount) => self.add_random(request, amount).await,
            Command::Resume => playback.resume().await,
            Command::Stop => playback.stop().await,
            Command::Skip(amount) => self.skip(request, amount).await,
            Command::Volume(volume) => self.volume(request, volume).await,
            Command::List => self.list(request).await,
            Command::Retarget => {
                server.refresh_targets();
                self.reply(request, "Updated audio targets.");
            }
            Command::Target => server.add_target(sender),
            Command::Untarget => server.remove_target(sender),
            Command::Help => self.reply(request, HELP),
            Command::Radio => self.toggle_radio(request).await,
            Command::Search(query) => self.search(request, query).await,
            Command::SaveConfig => match admin.save_config().await {
                Ok(()) => self.reply(request, "Saved configuration."),
                Err(error) => self.reply_error(request, "Error: ", &error),
            },
            Command::Reload => match admin.reload().await {
                Ok(message) => self.reply(request, text(&message)),
                Err(error) => self.reply_error(request, "Reload failed: ", &error),
            },
            Command::More => {
                let page = self.pagers(|pagers| pagers.more(sender, self.max_lines));
                self.reply(request, page_table("More Results", page, "Nothing more"));
            }
            Command::Less => {
                let page = self.pagers(|pagers| pagers.less(sender, self.max_lines));
                self.reply(request, page_table("Less Results", page, "Nothing less"));
            }
            Command::Summon => server.follow(sender),
            Command::UserInfo => {
                let hash = server.own_hash();
                let reply = if hash.is_empty() {
                    "I don't have a certificate.".to_owned()
                } else {
                    text(&hash)
                };
                self.reply(request, reply);
            }
        }
    }

    fn reply_error(&self, request: &Request, prefix: &str, error: &UserError) {
        self.reply(request, format!("{prefix}{}", text(&error.0)));
    }

    fn pagers<T>(&self, action: impl FnOnce(&mut Pagers) -> T) -> T {
        action(&mut self.pagers.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Queries the catalog without blocking the runtime.
    async fn catalog<T: Send + 'static>(&self, query: impl FnOnce(&dyn Catalog) -> T + Send + 'static) -> T {
        let catalog = Arc::clone(&self.dependencies.catalog);
        match tokio::task::spawn_blocking(move || query(&*catalog)).await {
            Ok(result) => result,
            // Only happens if it panicked, as it's never aborted
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        }
    }

    /// Finds the track for a filesystem ID, whitelisted URL or YouTube search. This may take several seconds.
    async fn resolve(&self, argument: &str) -> Result<Track, UserError> {
        let lookup = &self.dependencies.lookup;
        if argument.is_empty() {
            return Err(UserError::new("no ID, URL or search provided"));
        }
        self.check_queue().await?;

        if is_url(argument) {
            if argument.contains(char::is_whitespace) {
                return Err(UserError::new("URLs must not contain spaces"));
            }
            if !lookup.is_allowed(argument) {
                return Err(UserError::new("URL doesn't meet whitelist"));
            }
            let human = lookup.title(argument).await?;
            return Ok(Track {
                path: argument.to_owned(),
                human,
            });
        }

        if is_integer(argument) {
            let track = match argument.parse() {
                Ok(id) => self.catalog(move |catalog| catalog.by_id(id)).await?,
                Err(_) => None, // out of range
            };
            return track.ok_or_else(|| UserError::new(format!("ID {argument} not found")));
        }

        let path = lookup.search(argument).await?;
        // Fails if the video isn't available
        let human = lookup.title(&path).await?;
        Ok(Track { path, human })
    }

    /// Like `resolve`, but for commands which start playback. That would be a surprise after `stop`, which doesn't have
    /// to wait for lookups.
    async fn resolve_to_play(&self, request: &Request, argument: &str) -> Result<Track, UserError> {
        let track = self.resolve(argument).await?;
        self.check_stopped(request)?;
        Ok(track)
    }

    fn check_stopped(&self, request: &Request) -> Result<(), UserError> {
        if self.stops.load(Ordering::Relaxed) != request.stops {
            return Err(UserError::new("playback was stopped in the meantime"));
        }
        Ok(())
    }

    /// Not exact when several commands run at once, but it's only meant to limit how much memory can be used.
    async fn check_queue(&self) -> Result<(), UserError> {
        if self.dependencies.playback.remaining().await.len() >= MAX_QUEUE {
            return Err(UserError::new("the queue is full"));
        }
        Ok(())
    }

    async fn add(&self, request: &Request, argument: &str) {
        let track = match self.resolve_to_play(request, argument).await {
            Ok(track) => track,
            Err(error) => return self.reply_error(request, "Not Added: ", &error),
        };
        self.reply(request, format!("Queued: {}", text(&track.human)));
        if self.dependencies.playback.disable_radio().await {
            self.reply(request, "Disabled Radio Mode.");
        }
        self.dependencies.playback.enqueue(vec![track]).await;
    }

    async fn add_random(&self, request: &Request, amount: &str) {
        let amount = amount
            .parse::<i64>()
            .map_or(1, |amount| usize::try_from(amount).unwrap_or(1));
        let amount = amount.clamp(1, self.max_lines);
        if let Err(error) = self.check_queue().await {
            return self.reply_error(request, "Not Added: ", &error);
        }
        let tracks = match self.catalog(move |catalog| catalog.random(amount)).await {
            Ok(tracks) if tracks.is_empty() => Err(UserError::new("no local tracks available")),
            result => result.and_then(|tracks| self.check_stopped(request).map(|()| tracks)),
        };
        let tracks = match tracks {
            Ok(tracks) => tracks,
            Err(error) => return self.reply_error(request, "Not Added: ", &error),
        };

        let reply = fit_rows(|limit| {
            let mut table = Table::new("Randomly Added", &[]);
            for track in &tracks {
                table.add_row(&format!("Added: <b>{}</b>", escape(&truncate(&track.human, limit))));
            }
            table.finish()
        });
        self.reply(request, reply);
        self.dependencies.playback.enqueue(tracks).await;
    }

    async fn skip(&self, request: &Request, amount: &str) {
        let amount = if amount.is_empty() {
            Ok(1)
        } else {
            amount.parse::<usize>()
        };
        let Some(amount) = amount.ok().filter(|&amount| amount > 0) else {
            return self.reply(request, "Invalid amount of tracks to skip, must be 1 or more.");
        };

        let result = self.dependencies.playback.skip(amount).await;
        if result.skipped == 1 && amount > result.available && result.available > 0 {
            self.reply(request, too_many_skipped(result.available));
        }
    }

    async fn toggle_radio(&self, request: &Request) {
        let playback = &self.dependencies.playback;
        if playback.disable_radio().await {
            return self.reply(request, "Disabled Radio Mode.");
        }
        match playback.enable_radio().await {
            Ok(()) => self.reply(request, "Enabled Radio Mode, Shuffling forever."),
            Err(error) => self.reply_error(request, "Can't enable Radio Mode: ", &error),
        }
    }

    async fn volume(&self, request: &Request, volume: &str) {
        let playback = &self.dependencies.playback;
        if !volume.is_empty() {
            match volume.parse::<u8>() {
                Ok(volume @ 1..=100) => playback.set_volume(0.01 * f32::from(volume)).await,
                _ => return self.reply(request, "Invalid Volume: Valid range <b>[1-100]</b>"),
            }
        }
        let volume = playback.volume().await;
        self.reply(
            request,
            format!("Current Volume: {}", (f64::from(volume) * 100.0).round()),
        );
    }

    async fn list(&self, request: &Request) {
        let tracks = self.dependencies.playback.remaining().await;
        let rows: Vec<_> = tracks.into_iter().map(|item| item.track.human).collect();
        let queued = format!("{} Track(s) queued.", rows.len());
        self.reply_first_page(request, "Playlist", &["# Track Name"], rows, &["---", &queued]);
    }

    async fn search(&self, request: &Request, query: &str) {
        if query.is_empty() {
            return self.reply(request, "Nothing to search for, please provide an artist or title.");
        }
        let query = query.to_owned();
        let results = match self.catalog(move |catalog| catalog.search(&query)).await {
            Ok(results) => results,
            Err(error) => return self.reply_error(request, "Search failed: ", &error),
        };

        let has_more =
            format!("Only the first {MAX_SEARCH_RESULTS} results are available, try a more specific search.");
        let footer: &[&str] = if results.rows.is_empty() {
            &["No local tracks found."]
        } else if results.has_more {
            &[&has_more]
        } else {
            &[]
        };
        self.reply_first_page(request, "Search Results", &[], results.rows, footer);
    }

    /// Replies with as many rows as allowed, and saves all of them for use with `more` and `less`.
    fn reply_first_page(&self, request: &Request, header: &str, columns: &[&str], rows: Vec<String>, footer: &[&str]) {
        let total = rows.len();
        let page = self.pagers(|pagers| pagers.save(&request.sender, rows, self.max_lines));
        let extra = total - page.len();
        let reply = fit_rows(|limit| {
            let mut table = Table::new(header, columns);
            add_page(&mut table, &page, limit);
            if extra != 0 {
                table.add_row("---");
                table.add_row(&format!("There are {extra} additional results."));
                table.add_row("Use <b>more</b> and <b>less</b> to see them.");
            }
            for row in footer {
                table.add_row(row);
            }
            table.finish()
        });
        self.reply(request, reply);
    }
}

fn text(plain: &str) -> String {
    escape(&truncate(plain, MAX_TEXT_LENGTH))
}

/// Whether text is an integer, even if it's too large for any of our types.
fn is_integer(text: &str) -> bool {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn add_page(table: &mut Table, page: &Page, limit: usize) {
    for (number, row) in page {
        table.add_row(&format!("{number}: {}", escape(&truncate(row, limit))));
    }
}

fn page_table(header: &str, page: Option<Page>, otherwise: &str) -> String {
    fit_rows(|limit| {
        let mut table = Table::new(header, &[]);
        match &page {
            Some(page) => add_page(&mut table, page, limit),
            None => table.add_row(otherwise),
        }
        table.finish()
    })
}

fn too_many_skipped(available: usize) -> String {
    if available == 1 {
        return "Only 1 track left, so I skipped just one.".to_owned();
    }
    format!("Only {available} tracks left, so I skipped just one.")
}
