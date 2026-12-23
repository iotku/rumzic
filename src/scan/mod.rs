//! `rumzic scan`: creates and updates `media.db` from a directory of music.

mod database;
mod files;
mod tags;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::bail;

use database::{Location, Lock, Working};

/// Often enough to watch the library grow. The bot loads the whole database each time.
pub const SAVE_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Directory to search for music
    pub root: PathBuf,
    /// Database to create or update
    pub db: PathBuf,
    /// Removed from the beginning of paths before storing them
    pub trim: String,
    /// Added to the beginning of paths (after trimming) before storing them
    pub prefix: String,
    /// How often to publish what was found so far, None to only do so at the end
    pub save_interval: Option<Duration>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub added: usize,
    /// Tracks added by genMusicSQLiteDB or an older version, whose length and track number were read now
    pub completed: usize,
    pub errors: usize,
    pub removed: usize,
    /// Tracks in the database afterwards
    pub total: usize,
}

/// Updates the database, replacing it atomically so a running bot is never affected. `progress` receives a line for
/// each file which was added, removed or could not be read.
///
/// With `save_interval` that happens several times. Tracks are only removed at the end, so until then the database has
/// everything it had before, and an interrupted scan can be continued by another one.
///
/// Tracks which are already in the database keep their ID and aren't read again, so changed tags aren't noticed. Only
/// details which older versions didn't store are added.
///
/// A database describes a single root: tracks from any other root, or stored with another `trim` or `prefix`, count as
/// removed. So do those below a subdirectory which is an empty mount point; only a root without any music is recognized
/// as a missing disk and refused.
pub fn run(options: &Options, progress: &mut dyn FnMut(&str)) -> anyhow::Result<Summary> {
    let mapping = files::Mapping::new(&options.root, &options.trim, &options.prefix)?;
    files::check_root(&options.root)?;

    let location = Location::new(&options.db)?;
    // Declared before the temporary database, so that it's released after that is cleaned up
    let _lock = Lock::acquire(&location)?;
    let mut working = Working::create(&location)?;
    let mut report = Report {
        summary: Summary::default(),
        progress,
    };

    let found = files::find(&options.root, &mapping, &mut |error| report.error(error))?;
    let rows = working.rows()?;
    if found.is_empty() && !rows.is_empty() {
        bail!(
            "found no music in {}, but the database has {} tracks. Is the disk mounted? Nothing was changed; delete {} \
             if you really want to start over",
            options.root.display(),
            rows.len(),
            location.path().display()
        );
    }

    let mut known = HashSet::new();
    let mut gone = Vec::new();
    for row in &rows {
        // A database without the unique index may have duplicates, of which the first is kept
        let duplicate = !known.insert(row.path.as_slice());
        if duplicate || !std::str::from_utf8(&row.path).is_ok_and(|path| found.keeps(path)) {
            gone.push(row);
        }
    }
    let detailed = working.detailed()?;
    let incomplete: Vec<_> = found
        .files
        .iter()
        .filter(|file| known.contains(file.stored.as_bytes()) && !detailed.contains(&file.stored))
        .collect();
    let new: Vec<_> = found
        .files
        .iter()
        .filter(|file| !known.contains(file.stored.as_bytes()))
        .collect();

    let mut saves = Saves::new(options.save_interval);
    working.begin()?;
    // Additions come first, as SQLite would otherwise give the ID of a removed track to a new one
    tags::read_all(&new, |file, tags| {
        match tags {
            Ok(tags) => {
                working.add(&tags, &file.stored)?;
                report.added(&file.stored);
                saves.changed(&mut working, &location)?;
            }
            Err(error) => report.error(&format!("{error:#} {}", file.path.display())),
        }
        Ok(())
    })?;
    tags::read_all(&incomplete, |file, tags| {
        // It may still be playable, and there's another chance next time
        if let Ok(tags) = tags {
            working.set_details(&tags.details, &file.stored)?;
            report.completed(&file.stored);
            saves.changed(&mut working, &location)?;
        }
        Ok(())
    })?;
    for row in gone {
        working.remove(row.id)?;
        report.removed(&String::from_utf8_lossy(&row.path));
    }
    let total = working.finish()?;

    let mut summary = report.summary;
    summary.total = total;
    if total == 0 && !rows.is_empty() {
        bail!("none of the files could be read, so all tracks would have been removed. The database was not changed");
    }
    if saves.is_due_at_end || summary.removed > 0 || working.schema_changed() {
        working.publish(&location)?;
    }
    Ok(summary)
}

/// Decides when to publish what was found so far
struct Saves {
    interval: Option<Duration>,
    last: Instant,
    /// Whether something was changed since then
    is_due_at_end: bool,
}

impl Saves {
    fn new(interval: Option<Duration>) -> Self {
        Self {
            interval,
            last: Instant::now(),
            is_due_at_end: false,
        }
    }

    fn changed(&mut self, working: &mut Working, location: &Location) -> anyhow::Result<()> {
        self.is_due_at_end = true;
        if self.interval.is_some_and(|interval| self.last.elapsed() >= interval) {
            working.save(location)?;
            self.is_due_at_end = false;
            self.last = Instant::now();
        }
        Ok(())
    }
}

/// Counts what happened and describes it like genMusicSQLiteDB does
struct Report<'a> {
    summary: Summary,
    progress: &'a mut dyn FnMut(&str),
}

impl Report<'_> {
    fn added(&mut self, path: &str) {
        self.summary.added += 1;
        self.line("Added", path);
    }

    fn completed(&mut self, path: &str) {
        self.summary.completed += 1;
        self.line("Completed", path);
    }

    fn removed(&mut self, path: &str) {
        self.summary.removed += 1;
        self.line("Removed", path);
    }

    fn error(&mut self, message: &str) {
        self.summary.errors += 1;
        self.line("Error", message);
    }

    fn line(&mut self, action: &str, text: &str) {
        let Summary {
            added, errors, removed, ..
        } = self.summary;
        // File names may contain line breaks and escape sequences for terminals
        let text = text.replace(char::is_control, "\u{fffd}");
        (self.progress)(&format!(
            "Added: {added} Error: {errors} Removed: {removed} | {action}: {text}"
        ));
    }
}

/// Appends to the file name of a path
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}
