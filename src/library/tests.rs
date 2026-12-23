use std::collections::HashSet;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Instant;

use tempfile::TempDir;

use super::*;

const TICK: Duration = Duration::from_millis(20);

/// Schema without constraints, so tests can add invalid tracks
const LOOSE: &str = "CREATE TABLE music (artist, album, title, path);";

struct Media {
    dir: TempDir,
    path: PathBuf,
}

impl Media {
    /// There is no file yet
    fn missing() -> Media {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("media.db");
        Media { dir, path }
    }

    fn new(titles: &[&str]) -> Media {
        let media = Media::missing();
        create(&media.path, titles);
        media
    }

    fn db(&self) -> Connection {
        Connection::open(&self.path).unwrap()
    }

    fn library(&self) -> Library {
        Library::open(self.path.clone())
    }

    /// Replaces the file by renaming a new one
    fn replace(&self, titles: &[&str]) {
        let new = self.dir.path().join("new.db");
        create(&new, titles);
        fs::rename(new, &self.path).unwrap();
    }
}

fn create(path: &Path, titles: &[&str]) {
    let mut db = Connection::open(path).unwrap();
    let transaction = db.transaction().unwrap();
    transaction.execute_batch(schema::CREATE).unwrap();
    for title in titles {
        add(&transaction, "Artist", title);
    }
    transaction.commit().unwrap();
}

fn add(db: &Connection, artist: &str, title: &str) {
    db.execute(
        "INSERT INTO music VALUES (?1, 'Album', ?2, '/music/' || ?2)",
        [artist, title],
    )
    .unwrap();
}

fn titles(library: &Library) -> Vec<String> {
    let mut titles: Vec<_> = library
        .random(1000)
        .unwrap()
        .into_iter()
        .map(|track| track.human)
        .collect();
    titles.sort();
    titles
}

/// Watches the library in the background until dropped
struct Watcher(tokio::task::JoinHandle<()>);

impl Watcher {
    fn new(library: &Library) -> Watcher {
        let library = library.clone();
        Watcher(tokio::spawn(async move { library.watch(TICK).await }))
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn wait_for(library: &Library, expected: &[&str]) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while titles(library) != expected {
        assert!(
            Instant::now() < deadline,
            "got {:?}, want {expected:?}",
            titles(library)
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[test]
fn no_local_tracks() {
    let empty = Media::new(&[]);
    for library in [Media::missing().library(), empty.library()] {
        assert_eq!(library.len(), 0);
        assert!(library.is_empty());
        assert_eq!(library.random(1).unwrap(), []);
        assert_eq!(library.by_id(1).unwrap(), None);
        assert_eq!(library.search("a").unwrap(), SearchResults::default());
    }
}

#[test]
fn unusable_files() {
    let media = Media::missing();
    let library = media.library();
    let path = media.path.display();
    assert_eq!(library.reload().unwrap_err().0, format!("no media database at {path}"));
    assert!(!media.path.exists(), "the file was created");

    fs::write(&media.path, "").unwrap();
    assert!(library.reload().unwrap_err().0.contains("no such table: music"));
    fs::write(&media.path, "certainly not a sqlite database".repeat(100)).unwrap();
    assert_eq!(
        library.reload().unwrap_err().0,
        format!("{path} is damaged or not a database")
    );

    fs::remove_file(&media.path).unwrap();
    media
        .db()
        .execute_batch("CREATE TABLE music (artist, title, path)")
        .unwrap();
    assert!(library.reload().unwrap_err().0.contains("no such column: album"));

    let library = Library::open(media.dir.path().to_owned());
    assert!(library.reload().unwrap_err().0.ends_with("is not a file"));
}

#[test]
fn search_matches_artist_and_title() {
    let media = Media::new(&[]);
    let db = media.db();
    add(&db, "Simon & Garfunkel", "100% Pure");
    add(&db, "Other", "100 Bottles Pure");
    let library = media.library();

    for (query, expected) in [
        ("100% pure", 1),
        ("simon & garfunkel 100", 1),
        ("pure", 2),
        ("_", 0),
        ("\\", 0),
        ("", 2),
        ("' OR 1", 0),
    ] {
        let results = library.search(query).unwrap();
        assert_eq!((results.rows.len(), results.has_more), (expected, false), "{query:?}");
    }
    let expected = [
        "#2 | Other - 100 Bottles Pure (Album)",
        "#1 | Simon & Garfunkel - 100% Pure (Album)",
    ];
    assert_eq!(library.search("pure").unwrap().rows, expected);

    for i in 0..MAX_SEARCH_RESULTS {
        add(&db, "Many", &format!("Song {i}"));
    }
    library.reload().unwrap();
    let results = library.search("many").unwrap();
    assert_eq!((results.rows.len(), results.has_more), (MAX_SEARCH_RESULTS, false));
    add(&db, "Many", "One more");
    library.reload().unwrap();
    let results = library.search("many").unwrap();
    assert_eq!((results.rows.len(), results.has_more), (MAX_SEARCH_RESULTS, true));
}

#[test]
fn random_tracks_are_distinct() {
    let library = Media::new(&["a", "b", "c", "d", "e"]).library();
    for (amount, expected) in [(0, 0), (3, 3), (5, 5), (usize::MAX, 5)] {
        let tracks = library.random(amount).unwrap();
        let paths: HashSet<_> = tracks.iter().map(|track| &track.path).collect();
        assert_eq!((tracks.len(), paths.len()), (expected, expected));
    }
}

#[test]
fn incomplete_tracks() {
    let media = Media::missing();
    media
        .db()
        .execute_batch(&format!(
            "{LOOSE} INSERT INTO music VALUES
            ('Artist', 'Album', 'Title', '/1.mp3'), (NULL, NULL, 'Title', '/2.mp3'), ('', '', NULL, '/dir/3.mp3'),
            ('Artist', NULL, '', '/dir/4.mp3'), (CAST(x'ff41' AS TEXT), 5, 1999, '/5.mp3'),
            ('Artist', 'Album', 'No path', NULL), ('Artist', 'Album', 'No path', ''),
            ('Artist', 'Album', 'Invalid path', CAST(x'2fff' AS TEXT))"
        ))
        .unwrap();
    let library = media.library();
    assert_eq!(library.len(), 5);
    assert_eq!(library.random(10).unwrap().len(), 5);
    let human = |id| library.by_id(id).unwrap().map(|track| track.human);
    assert_eq!(human(1).unwrap(), "Artist - Title");
    assert_eq!(human(2).unwrap(), "Title");
    assert_eq!(human(3).unwrap(), "3.mp3");
    assert_eq!(human(4).unwrap(), "Artist - 4.mp3");
    assert_eq!(human(5).unwrap(), "\u{fffd}A - 1999");
    assert_eq!([human(6), human(7), human(8)], [None, None, None]);
    assert_eq!(
        library.search("title").unwrap().rows,
        ["#2 | Title ()", "#1 | Artist - Title (Album)"]
    );
}

#[test]
fn ids_survive_gaps() {
    let media = Media::new(&["a", "b", "c", "d"]);
    media
        .db()
        .execute_batch("DELETE FROM music WHERE ROWID IN (1, 3); UPDATE music SET ROWID = 900 WHERE ROWID = 4")
        .unwrap();
    let library = media.library();
    let path = |id| library.by_id(id).unwrap().map(|track| track.path);
    assert_eq!(path(2).unwrap(), "/music/b");
    assert_eq!(path(900).unwrap(), "/music/d");
    assert_eq!([path(1), path(3), path(4), path(-1)], [None, None, None, None]);
}

#[test]
fn file_is_only_open_while_loading() {
    let media = Media::new(&["a"]);
    let library = media.library();
    media
        .db()
        .execute_batch("BEGIN EXCLUSIVE; DROP TABLE music; COMMIT")
        .unwrap();
    assert_eq!(titles(&library), ["Artist - a"]);
    assert!(library.reload().is_err());
    assert_eq!(titles(&library), ["Artist - a"]);
}

#[test]
fn survives_poisoned_locks() {
    let media = Media::new(&["a"]);
    let library = media.library();
    let other = library.clone();
    let tracks = library.shared.tracks().unwrap();
    let result = thread::spawn(move || {
        let _guards = (lock(&tracks.db), lock(&other.shared.tracks), lock(&other.shared.state));
        panic!("on purpose");
    })
    .join();
    assert!(result.is_err());
    assert_eq!(titles(&library), ["Artist - a"]);
    assert_eq!(library.reload(), Ok(1));
}

/// Makes a directory and its database read-only until dropped, so it can be deleted
struct ReadOnly<'a>(&'a Media);

impl<'a> ReadOnly<'a> {
    fn new(media: &'a Media) -> ReadOnly<'a> {
        fs::set_permissions(&media.path, Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(media.dir.path(), Permissions::from_mode(0o555)).unwrap();
        ReadOnly(media)
    }

    /// Permissions don't apply to root
    fn is_effective(&self) -> bool {
        fs::write(self.0.dir.path().join("test"), "").is_err()
    }
}

impl Drop for ReadOnly<'_> {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.0.dir.path(), Permissions::from_mode(0o755));
    }
}

#[test]
fn read_only_directory() {
    let media = Media::new(&["a", "b"]);
    let _guard = ReadOnly::new(&media);
    let library = media.library();
    assert_eq!(library.reload(), Ok(2));
    assert_eq!(library.random(5).unwrap().len(), 2);
}

#[test]
fn wal_mode() {
    let media = Media::new(&["a"]);
    let db = media.db();
    db.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(())).unwrap();
    add(&db, "Artist", "b");
    let library = media.library();
    assert_eq!(titles(&library), ["Artist - a", "Artist - b"]);

    // Only changes the -wal file
    add(&db, "Artist", "c");
    library.shared.load_if_changed();
    assert_eq!(library.len(), 3);

    drop(db); // removes the -wal file
    assert_eq!(library.reload(), Ok(3));
    let _ = fs::remove_file(media.dir.path().join("media.db-wal"));
    let _ = fs::remove_file(media.dir.path().join("media.db-shm"));
    let guard = ReadOnly::new(&media);
    if guard.is_effective() {
        let error = library.reload().unwrap_err().0;
        assert!(error.contains("WAL mode"), "{error}");
        assert_eq!(library.len(), 3);
    }
}

#[test]
fn unusual_page_size() {
    let media = Media::missing();
    media
        .db()
        .execute_batch(&format!("PRAGMA page_size=512; {LOOSE}"))
        .unwrap();
    add(&media.db(), "Artist", "a");
    assert_eq!(titles(&media.library()), ["Artist - a"]);
}

#[tokio::test]
async fn watch_notices_changes() {
    let media = Media::missing();
    let library = media.library();
    let _watcher = Watcher::new(&library);
    tokio::time::sleep(TICK * 2).await;
    media.replace(&["a"]);
    wait_for(&library, &["Artist - a"]).await;
    media.replace(&["b", "c"]);
    wait_for(&library, &["Artist - b", "Artist - c"]).await;
    // Same size and inode
    media
        .db()
        .execute_batch("UPDATE music SET title = 'd' WHERE title = 'b'")
        .unwrap();
    wait_for(&library, &["Artist - c", "Artist - d"]).await;

    fs::remove_file(&media.path).unwrap();
    tokio::time::sleep(TICK * 3).await;
    assert_eq!(library.len(), 2);
    media.replace(&["e"]);
    wait_for(&library, &["Artist - e"]).await;
}

#[tokio::test]
async fn watch_only_loads_changed_files() {
    let media = Media::new(&["a"]);
    let library = media.library();
    let before = library.shared.tracks().unwrap();
    let _watcher = Watcher::new(&library);
    tokio::time::sleep(TICK * 4).await;
    assert!(Arc::ptr_eq(&before, &library.shared.tracks().unwrap()));
}

#[tokio::test]
async fn locked_database_is_loaded_later() {
    let media = Media::new(&["a"]);
    let library = media.library();
    // As the old scanner does
    let db = media.db();
    db.query_row("PRAGMA journal_mode=OFF", [], |_| Ok(())).unwrap();
    db.execute_batch("BEGIN EXCLUSIVE").unwrap();
    add(&db, "Artist", "b");
    db.cache_flush().unwrap(); // writes uncommitted changes to the file

    let _watcher = Watcher::new(&library);
    let start = Instant::now();
    while start.elapsed() < BUSY_TIMEOUT + TICK * 5 {
        let query = Instant::now();
        assert_eq!(titles(&library), ["Artist - a"]);
        assert!(query.elapsed() < BUSY_TIMEOUT / 2, "queries are blocked while loading");
        tokio::time::sleep(TICK).await;
    }
    db.execute_batch("COMMIT").unwrap();
    wait_for(&library, &["Artist - a", "Artist - b"]).await;
}

#[test]
fn locked_database_reports_error() {
    let media = Media::new(&["a"]);
    let library = media.library();
    let db = media.db();
    db.execute_batch("BEGIN EXCLUSIVE").unwrap();
    assert!(
        library
            .reload()
            .unwrap_err()
            .0
            .ends_with("is being used by another program")
    );
    assert_eq!(library.len(), 1);
    db.execute_batch("COMMIT").unwrap();
    assert_eq!(library.reload(), Ok(1));
}

#[tokio::test]
async fn damaged_file_keeps_previous_tracks() {
    let media = Media::new(&["a"]);
    let library = media.library();
    let _watcher = Watcher::new(&library);

    let new = Media::missing();
    let many: Vec<_> = (0..500).map(|i| format!("Song {i:03}")).collect();
    create(&new.path, &many.iter().map(String::as_str).collect::<Vec<_>>());
    let content = fs::read(&new.path).unwrap();

    let mut overwritten = content.clone();
    overwritten[4096..12288].fill(0x55);
    for damaged in [&content[..content.len() / 2], &content[..50], b"", &overwritten] {
        fs::write(&media.path, damaged).unwrap();
        assert!(library.reload().is_err());
        tokio::time::sleep(TICK * 3).await;
        assert_eq!(titles(&library), ["Artist - a"]);
    }

    // Like cp, which writes to the existing file without locking it
    fs::write(&media.path, &content).unwrap();
    let expected: Vec<_> = many.iter().map(|title| format!("Artist - {title}")).collect();
    wait_for(&library, &expected.iter().map(String::as_str).collect::<Vec<_>>()).await;
}

/// Number of tracks in the nth version of the database
fn size_of(version: usize) -> usize {
    20 + version % 13
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_never_see_a_mix_of_versions() {
    let media = Media::missing();
    let replace = |version: usize| {
        let titles: Vec<_> = (0..size_of(version)).map(|i| format!("{version}/{i}")).collect();
        media.replace(&titles.iter().map(String::as_str).collect::<Vec<_>>());
    };
    replace(0);
    let library = media.library();
    let _watcher = Watcher::new(&library);
    let done = AtomicBool::new(false);

    thread::scope(|scope| {
        let queries: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let mut seen = HashSet::new();
                    while !done.load(Ordering::Relaxed) {
                        let tracks = library.random(1000).unwrap();
                        let versions: HashSet<usize> = tracks
                            .iter()
                            .map(|track| {
                                track.path["/music/".len()..]
                                    .split('/')
                                    .next()
                                    .unwrap()
                                    .parse()
                                    .unwrap()
                            })
                            .collect();
                        assert_eq!(versions.len(), 1, "mix of versions");
                        let version = versions.into_iter().next().unwrap();
                        assert_eq!(tracks.len(), size_of(version));
                        seen.insert(version);
                        assert!(library.by_id(1).unwrap().is_some());
                        assert_eq!(library.search("artist").unwrap().rows.len().min(20), 20);
                    }
                    seen.len()
                })
            })
            .collect();
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                // May fail if the file is replaced at just the wrong time
                let _ = library.reload();
                thread::sleep(Duration::from_millis(1));
            }
        });

        let start = Instant::now();
        let mut version = 0;
        while start.elapsed() < Duration::from_millis(1500) {
            version += 1;
            replace(version);
        }
        done.store(true, Ordering::Relaxed);
        for query in queries {
            assert!(query.join().unwrap() > 1, "new versions weren't picked up");
        }
        library.reload().unwrap();
        assert_eq!(library.len(), size_of(version));
    });
}

/// Loads a copy of an existing database: `RUMZIC_MEDIA_DB=/tmp/copy.db cargo test existing_database -- --ignored`
#[test]
#[ignore = "needs a database"]
fn existing_database() {
    let library = Library::open(std::env::var_os("RUMZIC_MEDIA_DB").unwrap().into());
    println!("{} tracks", library.len());
    assert_eq!(library.random(usize::MAX).unwrap().len(), library.len());
}

/// Tracks as (path, artist, album, title), and the details of some
fn tagged() -> Media {
    let media = Media::missing();
    let db = media.db();
    db.execute_batch(schema::CREATE).unwrap();
    db.execute_batch(schema::CREATE_DETAILS).unwrap();
    for (path, artist, album, title, album_artist, track, duration) in [
        ("/m/A/One/b.mp3", "A", "One", "Second", "", 2, 2000),
        ("/m/A/One/a.mp3", "A", "One", "Tenth", "", 10, 1000),
        ("/m/A/One/c.mp3", "A", "One", "First", "", 1, 1000),
        ("/m/A/One (flac)/a.flac", "A", "One", "First", "", 1, 1000),
        ("/m/Mix/1.mp3", "B", "Mix", "x", "", 1, 1000),
        ("/m/Mix/2.mp3", "C", "Mix", "y_z", "", 2, 1000),
        ("/m/Duo/1.mp3", "A feat. B", "Duo", "z", "a", 1, 1000),
        ("/m/Loose/song.mp3", "", "", "", "", 0, 0),
        ("/m/top.mp3", "D", "", "Top", "", 0, 0),
    ] {
        db.execute("INSERT INTO music VALUES (?, ?, ?, ?)", [artist, album, title, path])
            .unwrap();
        if duration > 0 {
            db.execute(
                "INSERT INTO details VALUES (?, nullif(?, ''), NULL, ?, ?)",
                rusqlite::params![path, album_artist, track, duration],
            )
            .unwrap();
        }
    }
    media
}

fn files(tracks: &[LocalTrack]) -> String {
    tracks
        .iter()
        .map(|track| track.file.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn browsing_folders() {
    let library = tagged().library();
    let top = library.folder(None, 0).unwrap();
    assert_eq!((top.path.as_str(), top.parent, top.more), ("/m", None, false));
    let folders: Vec<_> = top
        .folders
        .iter()
        .map(|folder| (folder.name.as_str(), folder.tracks))
        .collect();
    assert_eq!(folders, [("A", 4), ("Duo", 1), ("Loose", 1), ("Mix", 2)]);
    assert_eq!((top.folders[0].path.as_str(), top.folders[0].seconds), ("/m/A", 5.0));
    assert_eq!(files(&top.tracks), "top.mp3");

    let one = library.folder(Some("/m/A/One"), 0).unwrap();
    assert_eq!((one.parent.as_deref(), one.folders.len()), (Some("/m/A"), 0));
    assert_eq!(files(&one.tracks), "a.mp3 b.mp3 c.mp3");
    for elsewhere in ["/m/A/O", "/etc", "/", "", "/m/../etc", "/m2"] {
        assert_eq!(library.folder(Some(elsewhere), 0).unwrap().path, "/m", "{elsewhere}");
    }

    let paths = |folder| {
        let tracks = library.folder_tracks(folder).unwrap();
        tracks.into_iter().map(|track| track.path).collect::<Vec<_>>()
    };
    assert_eq!(
        paths("/m/A/One"),
        ["/m/A/One/c.mp3", "/m/A/One/b.mp3", "/m/A/One/a.mp3"]
    );
    assert_eq!(paths("/m/A").len(), 4);
    assert_eq!(paths("/m/A/O").len(), 0);
}

#[test]
fn top_folder() {
    for (paths, top, folders) in [
        (&["/a/x", "/b/x"][..], "/", "a b"),
        (&["/a/b/x", "/a/b/c/x"], "/a/b", "c"),
        (&["/a/bc/x", "/a/b/x"], "/a", "b bc"),
        (&["x", "a/x"], "", "a"),
        (&["/a/x", "b/x"], "", "/ b"),
        (&["/x"], "/", ""),
    ] {
        let media = Media::missing();
        media.db().execute_batch(LOOSE).unwrap();
        for path in paths {
            media
                .db()
                .execute("INSERT INTO music (path) VALUES (?)", [path])
                .unwrap();
        }
        let listing = media.library().folder(None, 0).unwrap();
        let names: Vec<_> = listing.folders.into_iter().map(|folder| folder.name).collect();
        assert_eq!(
            (listing.path.as_str(), names.join(" ").as_str()),
            (top, folders),
            "{paths:?}"
        );
    }
}

#[test]
fn browsing_albums() {
    let library = tagged().library();
    let names = |query: &str, artist| {
        let (albums, more) = library.albums(query, artist, 0).unwrap();
        assert!(!more);
        let names = albums
            .iter()
            .map(|album| format!("{}:{}:{}", album.name, album.artist, album.tracks));
        names.collect::<Vec<_>>().join(" ")
    };
    // Versions in different folders aren't mixed up
    assert_eq!(
        names("", None),
        "Duo:a:1 Loose::1 m:D:1 Mix:Various Artists:2 One:A:3 One:A:1"
    );
    assert_eq!(names("ONE a", None), "One:A:3 One:A:1");
    assert_eq!(names("c mix", None), "Mix:Various Artists:2");
    assert_eq!(names("", Some("A")), "Duo:a:1 One:A:3 One:A:1");
    assert_eq!(names("%", None), "");

    let (albums, _) = library.albums("one", None, 0).unwrap();
    let tracks = library.album(&albums[0].key).unwrap();
    assert_eq!(files(&tracks), "c.mp3 b.mp3 a.mp3");
    let queued = library.album_tracks(&albums[0].key).unwrap();
    assert_eq!(queued[1].human, "A - Second");
    assert_eq!(queued[1].duration, Some(Duration::from_secs(2)));

    let (artists, _) = library.artists("", 0).unwrap();
    let artists: Vec<_> = artists
        .iter()
        .map(|artist| (artist.name.as_str(), artist.albums))
        .collect();
    assert_eq!(artists, [("", 1), ("A", 3), ("B", 1), ("C", 1), ("D", 1)]);
}

#[test]
fn finding_tracks() {
    let library = tagged().library();
    let find = |query: &str| files(&library.find(query, 0).unwrap().0);
    assert_eq!(find("first one"), "c.mp3 a.flac");
    assert_eq!(find("y_"), "2.mp3");
    assert_eq!(find("loose"), "song.mp3");
    assert_eq!(library.find("loose", 0).unwrap().0[0].title, "song.mp3");
    assert_eq!(
        library.by_id(1).unwrap().unwrap().duration,
        Some(Duration::from_secs(2))
    );
}

#[test]
fn large_listings_have_pages() {
    let media = Media::missing();
    let titles: Vec<_> = (0..PAGE + 5).map(|number| format!("{number:04}")).collect();
    create(&media.path, &titles.iter().map(String::as_str).collect::<Vec<_>>());
    let library = media.library();
    let first = library.folder(None, 0).unwrap();
    assert_eq!((first.tracks.len(), first.more), (PAGE, true));
    let second = library.folder(None, PAGE).unwrap();
    assert_eq!((second.tracks.len(), second.more), (5, false));
    assert_eq!(library.find("", PAGE).unwrap().0.len(), 5);
    assert_eq!(Media::missing().library().folder(None, 0).unwrap(), Listing::default());
}
