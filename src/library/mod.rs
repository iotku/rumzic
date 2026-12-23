//! The local tracks listed in `media.db`, which may be replaced at any time while the bot is running.

mod browse;
pub mod schema;

use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rusqlite::backup::{Backup, StepResult};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, Row};
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;
use tracing::{error, info, warn};

pub use browse::{Album, AlbumKey, Artist, Folder, Listing, LocalTrack, PAGE};

use crate::types::{Catalog, MAX_SEARCH_RESULTS, SearchResults, Track, UserError};

/// How long to wait for another program which is writing to the database
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// In-memory copy of `media.db`. The file itself is only open while loading it.
#[derive(Clone)]
pub struct Library {
    shared: Arc<Shared>,
}

struct Shared {
    path: PathBuf,
    /// Only locked for long enough to get or replace the `Arc`, so loading doesn't block queries
    tracks: Mutex<Option<Arc<Tracks>>>,
    /// Locked during a load, so there's only one at a time
    state: Mutex<LoadState>,
    /// Counts how often a database was loaded
    version: watch::Sender<u64>,
}

/// One version of the database
struct Tracks {
    db: Mutex<Connection>,
    count: usize,
}

#[derive(Default)]
struct LoadState {
    /// What the file looked like before it was loaded successfully
    loaded: Option<Fingerprint>,
    /// What the file looked like at the last failure, or when we last looked at it since then
    failed: Option<Fingerprint>,
    /// Last problem which was logged, so it isn't repeated on each attempt
    problem: Option<String>,
}

/// Changes whenever the file is written to or replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fingerprint {
    main: FileId,
    /// Writes to databases in WAL mode end up in here first
    wal: Option<FileId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileId {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
}

impl FileId {
    fn new(metadata: &Metadata) -> FileId {
        FileId {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        }
    }

    fn is_same_file(&self, other: &FileId) -> bool {
        (self.device, self.inode) == (other.device, other.inode)
    }
}

impl Fingerprint {
    fn read(path: &Path) -> Result<Fingerprint, String> {
        let metadata = fs::metadata(path).map_err(|error| match error.kind() {
            ErrorKind::NotFound => format!("no media database at {}", path.display()),
            _ => format!("can't access {}: {error}", path.display()),
        })?;
        if !metadata.is_file() {
            return Err(format!("{} is not a file", path.display()));
        }
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        // Merely reading the database can create an empty one
        let wal = fs::metadata(wal).ok().filter(|metadata| metadata.len() > 0);
        Ok(Fingerprint {
            main: FileId::new(&metadata),
            wal: wal.as_ref().map(FileId::new),
        })
    }
}

/// No lock here protects anything a panic could leave half finished, so there's no reason to fail from then on.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Library {
    /// Loads the database at `path`. Problems are only logged, as the bot can still play URLs without it.
    pub fn open(path: PathBuf) -> Library {
        let shared = Shared {
            path,
            tracks: Mutex::default(),
            state: Mutex::default(),
            version: watch::Sender::default(),
        };
        let _ = shared.load(&mut lock(&shared.state)); // already logged
        Library {
            shared: Arc::new(shared),
        }
    }

    /// Loads the database again, keeping the previous copy if that fails. Returns the number of tracks. Blocks.
    pub fn reload(&self) -> Result<usize, UserError> {
        self.shared.load(&mut lock(&self.shared.state)).map_err(UserError)
    }

    /// A number which changes whenever the tracks may have.
    pub fn version(&self) -> watch::Receiver<u64> {
        self.shared.version.subscribe()
    }

    /// Number of tracks, 0 without a database.
    pub fn len(&self) -> usize {
        self.shared.tracks().map_or(0, |tracks| tracks.count)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Loads the database whenever the file has changed. Never returns.
    pub async fn watch(&self, interval: Duration) {
        let mut ticks = tokio::time::interval(interval.max(Duration::from_millis(1)));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let shared = self.shared.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || shared.load_if_changed()).await {
                error!("Checking for changes of the media database failed: {error}");
            }
        }
    }
}

impl Shared {
    fn tracks(&self) -> Option<Arc<Tracks>> {
        lock(&self.tracks).clone()
    }

    fn load_if_changed(&self) {
        let mut state = lock(&self.state);
        let current = match Fingerprint::read(&self.path) {
            Ok(current) => current,
            Err(problem) => return self.report(&mut state, &problem),
        };
        if state.loaded == Some(current) {
            state.failed = None;
            state.problem = None;
            return;
        }
        // It's probably still being written, so wait until that's done
        if state.failed.is_some_and(|failed| failed != current) {
            state.failed = Some(current);
            return;
        }
        let _ = self.load(&mut state); // already logged
    }

    fn load(&self, state: &mut LoadState) -> Result<usize, String> {
        // Must happen before reading the file, so changes made in the meantime are noticed later on
        let result = Fingerprint::read(&self.path).and_then(|current| {
            read_tracks(&self.path)
                .inspect_err(|_| state.failed = Some(current))
                .map(|tracks| (current, tracks))
        });
        match result {
            Ok((current, tracks)) => {
                let count = tracks.count;
                let previous = lock(&self.tracks).replace(Arc::new(tracks));
                drop(previous); // may take a while, so not while holding the lock
                self.version.send_modify(|version| *version += 1);
                *state = LoadState {
                    loaded: Some(current),
                    ..LoadState::default()
                };
                info!("Loaded {count} local tracks from {}", self.path.display());
                Ok(count)
            }
            Err(problem) => {
                self.report(state, &problem);
                Err(problem)
            }
        }
    }

    fn report(&self, state: &mut LoadState, problem: &str) {
        if state.problem.as_deref() == Some(problem) {
            return;
        }
        state.problem = Some(problem.to_owned());
        match self.tracks() {
            Some(tracks) => warn!("Keeping the {} local tracks loaded before: {problem}", tracks.count),
            None => warn!("No local tracks available: {problem}"),
        }
    }
}

/// Copies the database into memory. Errors are short enough to be shown to users.
fn read_tracks(path: &Path) -> Result<Tracks, String> {
    let copy = copy_database(path)?;
    check_table(&copy).map_err(|error| describe(path, &error))?;

    let verdict: String = copy
        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
        .map_err(|error| describe(path, &error))?;
    if verdict != "ok" {
        return Err(format!("{} is damaged: {verdict}", path.display()));
    }

    let removed = remove_unplayable(&copy).map_err(|error| describe(path, &error))?;
    if removed > 0 {
        warn!("Ignoring {removed} local tracks whose path is empty or not valid UTF-8");
    }
    browse::prepare(&copy).map_err(|error| describe(path, &error))?;
    let count = copy
        .query_row("SELECT COUNT(*) FROM tracks", [], |row| row.get::<_, i64>(0))
        .map_err(|error| describe(path, &error))?;
    Ok(Tracks {
        db: Mutex::new(copy),
        count: usize::try_from(count).unwrap_or(0),
    })
}

fn copy_database(path: &Path) -> Result<Connection, String> {
    let describe = |error| describe(path, &error);

    let source = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(describe)?;
    source.busy_timeout(BUSY_TIMEOUT).map_err(describe)?;

    // Reading within a transaction keeps others from committing changes until we're done
    source.execute_batch("BEGIN").map_err(describe)?;
    check_table(&source).map_err(describe)?;

    let before = Fingerprint::read(path)?;
    let mut copy = Connection::open_in_memory().map_err(describe)?;
    let step = Backup::new(&source, &mut copy)
        .and_then(|backup| backup.step(-1))
        .map_err(describe)?;
    if step != StepResult::Done {
        return Err(in_use(path));
    }
    // Programs other than SQLite, such as cp, don't care about locks. Replacing the file is fine, as we still have the
    // previous one open.
    let after = Fingerprint::read(path).unwrap_or(before);
    if after.main.is_same_file(&before.main) && after.main != before.main {
        return Err(in_use(path));
    }
    Ok(copy)
}

/// Fails unless there is a table with everything we need. Within a transaction, this also locks the database.
fn check_table(db: &Connection) -> rusqlite::Result<()> {
    db.query_row(
        "SELECT ROWID, artist, album, title, path FROM music LIMIT 1",
        [],
        |_| Ok(()),
    )
    .optional()?;
    Ok(())
}

/// Removes tracks which can't be represented as a `Track` from our copy, so they aren't found in the first place.
fn remove_unplayable(copy: &Connection) -> rusqlite::Result<usize> {
    let mut unplayable = Vec::new();
    let mut statement = copy.prepare("SELECT ROWID, path FROM music")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let is_playable = match row.get_ref(1)? {
            ValueRef::Text(path) | ValueRef::Blob(path) => !path.is_empty() && str::from_utf8(path).is_ok(),
            _ => false,
        };
        if !is_playable {
            unplayable.push(row.get::<_, i64>(0)?);
        }
    }
    let mut delete = copy.prepare("DELETE FROM music WHERE ROWID = ?")?;
    for id in &unplayable {
        delete.execute([id])?;
    }
    Ok(unplayable.len())
}

fn in_use(path: &Path) -> String {
    format!("{} is being used by another program", path.display())
}

fn describe(path: &Path, error: &rusqlite::Error) -> String {
    let name = path.display();
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => in_use(path),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => format!("{name} is damaged or not a database"),
        Some(ErrorCode::CannotOpen | ErrorCode::ReadOnly) if is_wal(path) => {
            format!("{name} uses WAL mode, which needs a writable directory. Use PRAGMA journal_mode=DELETE instead")
        }
        _ => format!("{name} is not usable: {error}"),
    }
}

/// Whether the header says that a write-ahead log is necessary for reading
fn is_wal(path: &Path) -> bool {
    use std::io::Read;
    let mut header = [0; 20];
    fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok()
        && header[19] == 2
}

/// Tags may be missing, or in whatever encoding the file used.
fn text(row: &Row, column: &str) -> rusqlite::Result<String> {
    Ok(match row.get_ref(column)? {
        ValueRef::Null => String::new(),
        ValueRef::Integer(number) => number.to_string(),
        ValueRef::Real(number) => number.to_string(),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => String::from_utf8_lossy(bytes).into_owned(),
    })
}

fn track(row: &Row) -> rusqlite::Result<Track> {
    let (artist, title, path) = (text(row, "artist")?, text(row, "title")?, text(row, "path")?);
    let title = match title.trim() {
        "" => Path::new(&path)
            .file_name()
            .map_or(path.as_str().into(), |name| name.to_string_lossy())
            .into_owned(),
        _ => title,
    };
    let human = if artist.trim().is_empty() {
        title
    } else {
        format!("{artist} - {title}")
    };
    Ok(Track {
        duration: duration(row)?,
        ..Track::new(path, human)
    })
}

/// Null if unknown
fn duration(row: &Row) -> rusqlite::Result<Option<Duration>> {
    let milliseconds = row.get_ref("duration")?.as_i64_or_null().unwrap_or_default();
    Ok(milliseconds
        .and_then(|milliseconds| u64::try_from(milliseconds).ok())
        .filter(|&milliseconds| milliseconds > 0)
        .map(Duration::from_millis))
}

fn failure(error: rusqlite::Error) -> UserError {
    UserError(format!("media database: {error}"))
}

fn random(db: &Connection, amount: usize) -> rusqlite::Result<Vec<Track>> {
    db.prepare_cached("SELECT artist, title, path, duration FROM tracks ORDER BY random() LIMIT ?")?
        .query_map([i64::try_from(amount).unwrap_or(i64::MAX)], track)?
        .collect()
}

fn by_id(db: &Connection, id: i64) -> rusqlite::Result<Option<Track>> {
    db.prepare_cached("SELECT artist, title, path, duration FROM tracks WHERE id = ?")?
        .query_row([id], track)
        .optional()
}

fn search(db: &Connection, query: &str) -> rusqlite::Result<SearchResults> {
    let query = query.replace('\\', r"\\").replace('%', r"\%").replace('_', r"\_");
    let mut rows = db
        .prepare_cached(
            r"SELECT id, artist, title, album, path, duration FROM tracks
            WHERE (coalesce(artist, '') || ' ' || coalesce(title, '')) LIKE ? ESCAPE '\'
            ORDER BY artist, album, id LIMIT ?",
        )?
        .query_map((format!("%{query}%"), MAX_SEARCH_RESULTS as i64 + 1), |row| {
            Ok(format!(
                "#{} | {} ({})",
                row.get::<_, i64>("id")?,
                track(row)?.human,
                text(row, "album")?
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let has_more = rows.len() > MAX_SEARCH_RESULTS;
    rows.truncate(MAX_SEARCH_RESULTS);
    Ok(SearchResults { rows, has_more })
}

impl Catalog for Library {
    fn random(&self, amount: usize) -> Result<Vec<Track>, UserError> {
        self.query(|db| random(db, amount))
    }

    fn by_id(&self, id: i64) -> Result<Option<Track>, UserError> {
        self.query(|db| by_id(db, id))
    }

    fn search(&self, query: &str) -> Result<SearchResults, UserError> {
        self.query(|db| search(db, query))
    }
}

impl Library {
    /// The result is empty without a database.
    fn query<T: Default>(&self, run: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, UserError> {
        match self.shared.tracks() {
            Some(tracks) => run(&lock(&tracks.db)).map_err(failure),
            None => Ok(T::default()),
        }
    }
}

#[cfg(test)]
mod tests;
