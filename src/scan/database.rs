//! Changes a copy of the database and replaces the original with it.
//!
//! The original is never written to, with one exception: if another program crashed while writing to it, or left it in
//! WAL mode, SQLite first gets to finish that. The leftover `-journal` or `-wal` would otherwise be applied to the new
//! database and destroy it, and there is no way to replace two files atomically.

use std::collections::HashSet;
use std::fs::{self, File, Metadata, OpenOptions, Permissions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, chown};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags, params};

use super::tags::{Details, Tags};
use super::with_suffix;
use crate::library::schema;

const SIBLINGS: [&str; 3] = ["-journal", "-wal", "-shm"];
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Where the database is, after following symlinks
pub struct Location {
    directory: PathBuf,
    path: PathBuf,
    temporary: PathBuf,
    /// Copy of the temporary database which replaces the original
    snapshot: PathBuf,
    lock: PathBuf,
}

impl Location {
    pub fn new(db: &Path) -> anyhow::Result<Self> {
        let target = resolve(db)?;
        let name = target
            .file_name()
            .with_context(|| format!("{} is not a file name", db.display()))?;
        let directory = match target.parent() {
            Some(parent) if parent != Path::new("") => parent.to_owned(),
            _ => PathBuf::from("."),
        };
        if !directory.is_dir() {
            bail!("the directory {} for the database doesn't exist", directory.display());
        }
        let path = directory.join(name);
        let mut hidden = std::ffi::OsString::from(".");
        hidden.push(name);
        Ok(Self {
            temporary: with_suffix(&directory.join(&hidden), ".rumzic-scan"),
            snapshot: with_suffix(&directory.join(&hidden), ".rumzic-new"),
            lock: with_suffix(&path, ".lock"),
            directory,
            path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Follows symlinks of the file itself, also if the last target doesn't exist yet
fn resolve(path: &Path) -> anyhow::Result<PathBuf> {
    let mut path = path.to_owned();
    for _ in 0..40 {
        match fs::read_link(&path) {
            Ok(target) => path = path.parent().unwrap_or(Path::new("")).join(target),
            // Not a symlink, or missing. Other problems are reported once it is used.
            Err(_) => return Ok(path),
        }
    }
    bail!("too many symlinks at {}", path.display());
}

/// Prevents two scans of the same database at once. The system releases it if the process dies.
pub struct Lock(File);

impl Lock {
    pub fn acquire(location: &Location) -> anyhow::Result<Self> {
        let path = &location.lock;
        let file = match OpenOptions::new().write(true).create(true).truncate(false).open(path) {
            // Left by a scan of another user
            Err(error) if error.kind() == ErrorKind::PermissionDenied => File::open(path).map_err(|_| error),
            result => result,
        }
        .with_context(|| format!("cannot open the lock file {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Self(file)),
            Err(TryLockError::WouldBlock) => {
                bail!("another scan is already updating {}", location.path.display())
            }
            Err(TryLockError::Error(error)) => {
                Err(error).with_context(|| format!("cannot lock the file {}", path.display()))
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing isn't enough if a child process is being started at the moment and has a copy of the descriptor
        let _ = self.0.unlock();
    }
}

pub struct Row {
    pub id: i64,
    /// genMusicSQLiteDB may have stored paths which aren't valid UTF-8
    pub path: Vec<u8>,
}

/// Changes whenever a file is written to or replaced
#[derive(Debug, PartialEq, Eq)]
struct Version {
    file: (u64, u64),
    size: u64,
    modified: (i64, i64),
}

impl Version {
    fn new(metadata: &Metadata) -> Self {
        Self {
            file: (metadata.dev(), metadata.ino()),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        }
    }
}

/// A temporary copy of the database, or a new one
pub struct Working {
    connection: Option<Connection>,
    path: PathBuf,
    /// What it was copied from or last published as, None if there is no database yet
    original: Option<Version>,
    had_index: bool,
}

impl Working {
    pub fn create(location: &Location) -> anyhow::Result<Self> {
        let path = location.temporary.clone();
        // Left by a scan which was killed. Nobody else uses it, as we have the lock.
        remove_with_siblings(&path)?;
        remove_with_siblings(&location.snapshot)?;

        let original = match fs::metadata(&location.path) {
            Ok(metadata) if metadata.is_file() => Some(Version::new(&metadata)),
            Ok(_) => bail!("the database {} is not a file", location.path.display()),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("cannot open the database {}", location.path.display()));
            }
        };

        create(&path)?;
        // From here on, dropping it removes the file
        let mut working = Self {
            connection: None,
            path,
            original,
            had_index: false,
        };

        let mut connection = open(&working.path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        if working.original.is_none() {
            connection.execute_batch(schema::CREATE)?;
        } else {
            copy(&location.path, &mut connection)
                .with_context(|| format!("cannot use the database {}", location.path.display()))?;
            // Copying may have finished what a crashed program was writing
            working.original = Some(Version::new(&fs::metadata(&location.path)?));
        }
        connection.execute_batch(schema::CREATE_DETAILS)?;
        // It doesn't matter if this file is damaged by a crash, and is synced before it's used
        connection.execute_batch("PRAGMA journal_mode = MEMORY; PRAGMA synchronous = OFF;")?;
        working.had_index = connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'path'",
            [],
            |row| row.get::<_, i64>(0),
        )? > 0;
        working.connection = Some(connection);
        Ok(working)
    }

    /// All tracks, ordered by ID
    pub fn rows(&self) -> anyhow::Result<Vec<Row>> {
        let mut statement = self
            .connection()?
            .prepare("SELECT rowid, path FROM music ORDER BY rowid")?;
        let rows = statement.query_map([], |row| {
            Ok(Row {
                id: row.get(0)?,
                path: row.get_ref(1)?.as_bytes_or_null()?.unwrap_or_default().to_vec(),
            })
        })?;
        rows.collect::<Result<_, _>>()
            .context("cannot read the tracks in the database")
    }

    /// Paths of the tracks whose details were read
    pub fn detailed(&self) -> anyhow::Result<HashSet<String>> {
        let mut statement = self.connection()?.prepare("SELECT path FROM details")?;
        let paths = statement.query_map([], |row| row.get(0))?;
        paths.collect::<Result<_, _>>().context("cannot read the details")
    }

    /// Must come before the first change
    pub fn begin(&self) -> anyhow::Result<()> {
        Ok(self.connection()?.execute_batch("BEGIN")?)
    }

    pub fn add(&self, tags: &Tags, path: &str) -> anyhow::Result<()> {
        self.connection()?
            .prepare_cached("INSERT INTO music (artist, album, title, path) VALUES (?, ?, ?, ?)")?
            .execute([&tags.artist, &tags.album, &tags.title, path])
            .with_context(|| format!("cannot add {path} to the database"))?;
        self.set_details(&tags.details, path)
    }

    pub fn set_details(&self, details: &Details, path: &str) -> anyhow::Result<()> {
        let duration = details.duration.map(|duration| duration.as_millis() as i64);
        self.connection()?
            .prepare_cached(
                "INSERT OR REPLACE INTO details (path, album_artist, disc, track, duration) VALUES (?, ?, ?, ?, ?)",
            )?
            .execute(params![
                path,
                details.album_artist,
                details.disc,
                details.track,
                duration
            ])
            .with_context(|| format!("cannot add details of {path} to the database"))?;
        Ok(())
    }

    pub fn remove(&self, id: i64) -> anyhow::Result<()> {
        self.connection()?
            .prepare_cached("DELETE FROM music WHERE rowid = ?")?
            .execute([id])?;
        Ok(())
    }

    /// Publishes what was changed so far, after which there may be more changes
    pub fn save(&mut self, location: &Location) -> anyhow::Result<()> {
        self.connection()?.execute_batch("COMMIT")?;
        self.publish(location)?;
        self.begin()
    }

    /// Ends the changes and returns the number of tracks
    pub fn finish(&self) -> anyhow::Result<usize> {
        let connection = self.connection()?;
        // Adds the index if it was missing, which is possible now that duplicates are removed
        connection.execute_batch(schema::CREATE)?;
        connection.execute("DELETE FROM details WHERE path NOT IN (SELECT path FROM music)", [])?;
        let total: i64 = connection.query_row("SELECT COUNT(*) FROM music", [], |row| row.get(0))?;
        connection.execute_batch("COMMIT")?;
        Ok(total.try_into()?)
    }

    /// Whether the database is worth publishing even if no track was added or removed
    pub fn schema_changed(&self) -> bool {
        self.original.is_none() || !self.had_index
    }

    /// Puts a copy in place of the original
    pub fn publish(&mut self, location: &Location) -> anyhow::Result<()> {
        let result = self.replace(location);
        if result.is_err() {
            // Otherwise the next scan does it
            let _ = remove_with_siblings(&location.snapshot);
        }
        result
    }

    fn replace(&mut self, location: &Location) -> anyhow::Result<()> {
        let path = &location.snapshot;
        let file = create(path)?;
        let mut snapshot = open(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        snapshot.execute_batch("PRAGMA synchronous = OFF")?;
        match Backup::new(self.connection()?, &mut snapshot)?.step(-1)? {
            StepResult::Done => {}
            _ => bail!("cannot copy the new database"),
        }
        snapshot.close().map_err(|(_, error)| error)?;
        verify(path).context("the new database is damaged, so the old one was kept")?;

        let original = match fs::metadata(&location.path) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let permissions = match &original {
            Some(original) => {
                // Only root may give files away, but then it's needed: the bot may be the only one allowed to read it
                let _ = chown(path, Some(original.uid()), Some(original.gid()));
                original.permissions()
            }
            None => Permissions::from_mode(0o644),
        };
        file.set_permissions(permissions)?;
        file.sync_all().context("cannot write the new database to disk")?;
        let published = Version::new(&file.metadata()?);

        if original.is_none() {
            // SQLite would apply the journal of a deleted database to the new one
            remove_siblings(&location.path)?;
        }
        ensure!(
            !has_siblings(&location.path) && original.as_ref().map(Version::new) == self.original,
            "another program has changed {}, so it was left as it is. Please scan again",
            location.path.display()
        );
        fs::rename(path, &location.path).with_context(|| format!("cannot replace {}", location.path.display()))?;
        self.original = Some(published);
        // The new database is in use by now. Some network file systems can't sync directories.
        if let Err(error) = File::open(&location.directory).and_then(|directory| directory.sync_all()) {
            tracing::warn!("cannot sync {}: {error}", location.directory.display());
        }
        Ok(())
    }

    fn connection(&self) -> anyhow::Result<&Connection> {
        self.connection.as_ref().context("the database is closed")
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        self.connection = None;
        // Otherwise the next scan does it
        let _ = remove_with_siblings(&self.path);
    }
}

/// Fails if it exists already. Only its owner may read it until it's published.
fn create(path: &Path) -> anyhow::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("cannot create the file {}", path.display()))
}

fn verify(path: &Path) -> anyhow::Result<()> {
    let connection = open(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let result: String = connection.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    ensure!(result == "ok", "{result}");
    let mode = journal_mode(&connection)?;
    ensure!(mode == "delete", "unexpected journal mode {mode}");
    connection.close().map_err(|(_, error)| error)?;
    ensure!(!has_siblings(path), "it has a journal");
    Ok(())
}

/// Copies a database page by page, which keeps ROWIDs, while others may read it
fn copy(from: &Path, to: &mut Connection) -> anyhow::Result<()> {
    if has_siblings(from) {
        settle(from)?;
    }
    let mut source = open(from, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // Errors, like for something which isn't a database, are found and explained by the check below
    if journal_mode(&source).is_ok_and(|mode| mode == "wal") {
        drop(source);
        settle(from)?;
        source = open(from, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    }
    check_schema(&source)?;
    match Backup::new(&source, to)?.step(-1)? {
        StepResult::Done => {}
        _ => bail!("another program is writing to it"),
    }
    check_schema(to)
}

/// Lets SQLite recover from a crash of another writer, and leaves WAL mode
fn settle(path: &Path) -> anyhow::Result<()> {
    let connection = open(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    // Reading is what triggers the recovery
    check_schema(&connection)?;
    // Switching from PERSIST to DELETE also removes a journal which was already finished
    for mode in ["PERSIST", "DELETE"] {
        connection
            .query_row(&format!("PRAGMA journal_mode = {mode}"), [], |_| Ok(()))
            .context("another program is using it, stop that and try again")?;
    }
    connection.close().map_err(|(_, error)| error)?;
    ensure!(
        !has_siblings(path),
        "another program is using it, stop that and try again"
    );
    Ok(())
}

fn check_schema(connection: &Connection) -> anyhow::Result<()> {
    let tables: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'music'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| match error.sqlite_error_code() {
            Some(rusqlite::ErrorCode::NotADatabase) => anyhow::anyhow!("it is not a music database"),
            _ => error.into(),
        })?;
    ensure!(tables == 1, "it is not a music database");
    connection
        .prepare("SELECT rowid, music.artist, music.album, music.title, music.path FROM music")
        .context("it is not a music database")?;
    Ok(())
}

fn journal_mode(connection: &Connection) -> rusqlite::Result<String> {
    connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))
}

fn open(path: &Path, access: OpenFlags) -> rusqlite::Result<Connection> {
    // Without the default flag for URIs, as a file could be called "file:..."
    let connection = Connection::open_with_flags(path, access | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    Ok(connection)
}

fn has_siblings(path: &Path) -> bool {
    SIBLINGS
        .iter()
        .any(|suffix| with_suffix(path, suffix).symlink_metadata().is_ok())
}

fn remove_siblings(path: &Path) -> anyhow::Result<()> {
    SIBLINGS
        .iter()
        .try_for_each(|suffix| remove(&with_suffix(path, suffix)))
}

fn remove_with_siblings(path: &Path) -> anyhow::Result<()> {
    remove_siblings(path)?;
    remove(path)
}

fn remove(path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(error).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}
