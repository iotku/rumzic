//! Lists the local tracks by folder, album and artist. Only paths stored in the database are used for that, so nothing
//! here can reach files which aren't part of the library.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, Params, Row, ToSql, params, params_from_iter};
use serde::{Deserialize, Serialize};

use super::{Library, duration, schema, text, track};
use crate::types::{MAX_QUEUE, Track, UserError};

/// How many entries are returned at once
pub const PAGE: usize = 500;
/// More words than anybody needs to find something
const MAX_WORDS: usize = 10;

/// An album is limited to a single folder, so several versions of it are never mixed up. The name is empty for files
/// without a tag.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumKey {
    pub folder: String,
    pub album: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Album {
    #[serde(flatten)]
    pub key: AlbumKey,
    /// The name of the folder if there's no tag
    pub name: String,
    pub artist: String,
    pub tracks: u32,
    /// Of the tracks whose length is known
    pub seconds: f64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Artist {
    pub name: String,
    pub albums: u32,
    pub tracks: u32,
}

/// Includes everything below it
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Folder {
    pub path: String,
    pub name: String,
    pub tracks: u32,
    pub seconds: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LocalTrack {
    pub id: i64,
    pub file: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub track: Option<u32>,
    pub seconds: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Listing {
    pub path: String,
    /// None at the top, which is the folder containing everything
    pub parent: Option<String>,
    /// Only on the first page
    pub folders: Vec<Folder>,
    pub tracks: Vec<LocalTrack>,
    pub more: bool,
}

/// Replaces the tables of our copy by one which is suited for browsing.
pub fn prepare(copy: &Connection) -> rusqlite::Result<()> {
    copy.execute_batch(schema::CREATE_DETAILS)?;
    copy.execute_batch(
        "CREATE TABLE tracks (
            id INTEGER PRIMARY KEY, artist, album, title, path, duration, disc, track,
            folder, album_name, main_artist
        );
        BEGIN",
    )?;
    {
        let mut insert = copy.prepare("INSERT INTO tracks VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")?;
        let mut select = copy.prepare(
            "SELECT music.ROWID AS id, artist, album, title, music.path AS path, album_artist, disc, track, duration
            FROM music LEFT JOIN details ON details.path = music.path",
        )?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let (artist, album, path) = (text(row, "artist")?, text(row, "album")?, text(row, "path")?);
            let (folder, _) = split(&path);
            let album_name = match album.trim() {
                "" => split(folder).1,
                name => name,
            };
            let album_artist = text(row, "album_artist")?;
            let main_artist = match album_artist.trim() {
                "" => artist.trim(),
                name => name,
            };
            insert.execute(params![
                row.get::<_, i64>("id")?,
                artist,
                album.trim(),
                text(row, "title")?,
                path,
                duration(row)?.map(|duration| duration.as_millis() as i64),
                number(row, "disc")?,
                number(row, "track")?,
                folder,
                album_name,
                main_artist,
            ])?;
        }
    }
    copy.execute_batch(
        "COMMIT;
        DROP TABLE music;
        DROP TABLE details;
        CREATE INDEX folders ON tracks (folder, album);",
    )
}

fn number(row: &Row, column: &str) -> rusqlite::Result<Option<u32>> {
    let number = row.get_ref(column)?.as_i64_or_null().unwrap_or_default();
    Ok(number.and_then(|number| u32::try_from(number).ok()))
}

/// Folder and name, the folder is empty if there is none.
fn split(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some(("", name)) if !name.is_empty() => ("/", name),
        Some((folder, name)) => (folder, name),
        None => ("", path),
    }
}

/// What the paths of everything inside of a folder begin with, and a string which is sorted after all of them.
fn range(folder: &str) -> (String, String) {
    if folder.is_empty() {
        return (String::new(), char::MAX.to_string());
    }
    let folder = folder.trim_end_matches('/');
    (format!("{folder}/"), format!("{folder}0")) // 0 comes after the slash
}

/// The innermost folder which contains all tracks
fn top(db: &Connection) -> rusqlite::Result<String> {
    let ends = db.query_row("SELECT min(folder), max(folder) FROM tracks", [], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?.unwrap_or_default(),
            row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        ))
    })?;
    let mut folder = ends.0.as_str();
    // Everything else is sorted between these two
    while folder != ends.1 && !ends.1.starts_with(&range(folder).0) {
        folder = match folder {
            "/" => "",
            _ => split(folder).0,
        };
    }
    Ok(folder.to_owned())
}

/// Moves the additional entry, which was only requested to know whether there is one, out of the way.
fn truncate<T>(entries: &mut Vec<T>) -> bool {
    let more = entries.len() > PAGE;
    entries.truncate(PAGE);
    more
}

/// A condition which is true if `text` contains all words, and its parameters.
fn contains(text: &str, query: &str) -> (String, Vec<String>) {
    let words: Vec<_> = query
        .split_whitespace()
        .take(MAX_WORDS)
        .map(|word| {
            let word = word.replace('\\', r"\\").replace('%', r"\%").replace('_', r"\_");
            format!("%{word}%")
        })
        .collect();
    let conditions = vec![format!(r"({text}) LIKE ? ESCAPE '\'"); words.len()];
    let condition = if words.is_empty() {
        "TRUE".into()
    } else {
        conditions.join(" AND ")
    };
    (condition, words)
}

const COLUMNS: &str = "id, artist, album, title, path, duration, track";
/// The order of an album. Files without a number come last.
const ORDER: &str = "coalesce(disc, 1), coalesce(track, 100000), path COLLATE NOCASE, path";

fn local_track(row: &Row) -> rusqlite::Result<LocalTrack> {
    let path: String = row.get("path")?;
    let file = split(&path).1.to_owned();
    let title: String = row.get("title")?;
    Ok(LocalTrack {
        id: row.get("id")?,
        title: if title.trim().is_empty() { file.clone() } else { title },
        file,
        artist: row.get("artist")?,
        album: row.get("album")?,
        track: row.get("track")?,
        seconds: duration(row)?.map(|duration| duration.as_secs_f64()),
    })
}

fn select<T>(
    db: &Connection,
    sql: &str,
    params: impl Params,
    map: fn(&Row) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    db.prepare_cached(sql)?.query_map(params, map)?.collect()
}

fn folder(db: &Connection, path: Option<&str>, offset: usize) -> rusqlite::Result<Listing> {
    let top = top(db)?;
    // Folders may vanish when the library is updated
    let exists = |path: &str| {
        let (start, end) = range(path);
        db.prepare_cached("SELECT 1 FROM tracks WHERE folder = ?1 OR (folder >= ?2 AND folder < ?3) LIMIT 1")?
            .query_row([path, &start, &end], |_| Ok(()))
            .optional()
    };
    let path = match path {
        Some(path) if path.starts_with(&range(&top).0) && exists(path)?.is_some() => path,
        _ => &top,
    };
    let mut tracks = select(
        db,
        &format!(
            "SELECT {COLUMNS} FROM tracks WHERE folder = ? ORDER BY path COLLATE NOCASE, path LIMIT {} OFFSET ?",
            PAGE + 1
        ),
        params![path, offset as i64],
        local_track,
    )?;
    let more = truncate(&mut tracks);
    Ok(Listing {
        parent: (path != top).then(|| split(path).0.to_owned()),
        folders: if offset == 0 { subfolders(db, path)? } else { Vec::new() },
        path: path.to_owned(),
        tracks,
        more,
    })
}

fn subfolders(db: &Connection, path: &str) -> rusqlite::Result<Vec<Folder>> {
    let (start, end) = range(path);
    let mut folders = BTreeMap::<String, (u32, f64)>::new();
    let mut statement = db.prepare_cached(
        "SELECT folder, count(*), total(duration) FROM tracks
        WHERE folder >= ?1 AND folder < ?2 AND folder != ?3 GROUP BY folder",
    )?;
    let mut rows = statement.query([&start, &end, path])?;
    while let Some(row) = rows.next()? {
        let folder: String = row.get(0)?;
        let name = folder[start.len()..].split('/').next().unwrap_or_default();
        let sums = folders.entry(name.to_owned()).or_default();
        sums.0 += row.get::<_, u32>(1)?;
        sums.1 += row.get::<_, f64>(2)? / 1000.0;
    }
    let mut folders: Vec<_> = folders
        .into_iter()
        .map(|(name, (tracks, seconds))| Folder {
            // An empty name is the root directory, in case there are both absolute and relative paths
            path: if name.is_empty() {
                "/".into()
            } else {
                format!("{start}{name}")
            },
            name: if name.is_empty() { "/".into() } else { name },
            tracks,
            seconds,
        })
        .collect();
    folders.sort_by_cached_key(|folder| folder.name.to_lowercase());
    Ok(folders)
}

fn albums(db: &Connection, query: &str, artist: Option<&str>, offset: usize) -> rusqlite::Result<(Vec<Album>, bool)> {
    let (condition, words) = contains("album_name || ' ' || artist || ' ' || main_artist", query);
    let mut params: Vec<&dyn ToSql> = Vec::new();
    let by_artist = match &artist {
        Some(artist) => {
            params.push(artist);
            "main_artist = ? COLLATE NOCASE"
        }
        None => "TRUE",
    };
    params.extend(words.iter().map(|word| word as &dyn ToSql));
    let offset = offset as i64;
    params.push(&offset);
    let sql = format!(
        "SELECT folder, album, min(album_name), count(*), total(duration), min(main_artist), max(main_artist)
        FROM tracks GROUP BY folder, album HAVING max({by_artist}) AND max({condition})
        ORDER BY min(album_name) COLLATE NOCASE, folder LIMIT {} OFFSET ?",
        PAGE + 1
    );
    let mut albums = select(db, &sql, params.as_slice(), |row| {
        let (first, last): (String, String) = (row.get(5)?, row.get(6)?);
        Ok(Album {
            key: AlbumKey {
                folder: row.get(0)?,
                album: row.get(1)?,
            },
            name: row.get(2)?,
            artist: if first.to_lowercase() == last.to_lowercase() {
                first
            } else {
                "Various Artists".into()
            },
            tracks: row.get(3)?,
            seconds: row.get::<_, f64>(4)? / 1000.0,
        })
    })?;
    let more = truncate(&mut albums);
    Ok((albums, more))
}

fn artists(db: &Connection, query: &str, offset: usize) -> rusqlite::Result<(Vec<Artist>, bool)> {
    let (condition, words) = contains("main_artist", query);
    let sql = format!(
        "SELECT min(main_artist), count(DISTINCT folder || char(0) || album), count(*) FROM tracks
        WHERE {condition} GROUP BY main_artist COLLATE NOCASE ORDER BY main_artist COLLATE NOCASE
        LIMIT {} OFFSET {offset}",
        PAGE + 1
    );
    let mut artists = select(db, &sql, params_from_iter(words), |row| {
        Ok(Artist {
            name: row.get(0)?,
            albums: row.get(1)?,
            tracks: row.get(2)?,
        })
    })?;
    let more = truncate(&mut artists);
    Ok((artists, more))
}

fn find(db: &Connection, query: &str, offset: usize) -> rusqlite::Result<(Vec<LocalTrack>, bool)> {
    let (condition, words) = contains(
        "artist || ' ' || main_artist || ' ' || title || ' ' || album || ' ' || path",
        query,
    );
    let sql = format!(
        "SELECT {COLUMNS} FROM tracks WHERE {condition}
        ORDER BY main_artist COLLATE NOCASE, album_name COLLATE NOCASE, folder, {ORDER} LIMIT {} OFFSET {offset}",
        PAGE + 1
    );
    let mut tracks = select(db, &sql, params_from_iter(words), local_track)?;
    let more = truncate(&mut tracks);
    Ok((tracks, more))
}

/// None of these fail if there's no database, the results are just empty. The additional `bool` is whether there are
/// more entries after `offset` than those returned.
impl Library {
    /// The contents of a folder, or the one at the top if it doesn't exist.
    pub fn folder(&self, path: Option<&str>, offset: usize) -> Result<Listing, UserError> {
        self.query(|db| folder(db, path, offset))
    }

    /// Albums whose name and artists contain all words of `query`, optionally only those of an artist.
    pub fn albums(&self, query: &str, artist: Option<&str>, offset: usize) -> Result<(Vec<Album>, bool), UserError> {
        self.query(|db| albums(db, query, artist, offset))
    }

    pub fn artists(&self, query: &str, offset: usize) -> Result<(Vec<Artist>, bool), UserError> {
        self.query(|db| artists(db, query, offset))
    }

    /// Tracks whose tags and path contain all words of `query`.
    pub fn find(&self, query: &str, offset: usize) -> Result<(Vec<LocalTrack>, bool), UserError> {
        self.query(|db| find(db, query, offset))
    }

    pub fn album(&self, key: &AlbumKey) -> Result<Vec<LocalTrack>, UserError> {
        let sql = format!("SELECT {COLUMNS} FROM tracks WHERE folder = ? AND album = ? ORDER BY {ORDER}");
        self.query(|db| select(db, &sql, [&key.folder, &key.album], local_track))
    }

    /// Everything to be queued for an album. At most `MAX_QUEUE`, as with the next one.
    pub fn album_tracks(&self, key: &AlbumKey) -> Result<Vec<Track>, UserError> {
        let sql =
            format!("SELECT {COLUMNS} FROM tracks WHERE folder = ? AND album = ? ORDER BY {ORDER} LIMIT {MAX_QUEUE}");
        self.query(|db| select(db, &sql, [&key.folder, &key.album], track))
    }

    /// The tracks in a folder and everything below it.
    pub fn folder_tracks(&self, path: &str) -> Result<Vec<Track>, UserError> {
        let (start, end) = range(path);
        let sql = format!(
            "SELECT {COLUMNS} FROM tracks WHERE folder = ? OR (folder >= ? AND folder < ?)
            ORDER BY folder COLLATE NOCASE, folder, {ORDER} LIMIT {MAX_QUEUE}"
        );
        self.query(|db| select(db, &sql, [path, &start, &end], track))
    }
}
