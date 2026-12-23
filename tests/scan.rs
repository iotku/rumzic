//! Scans directories with small generated files

use std::fs::{self, File, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rumzic::library::schema;
use rumzic::scan::{Options, Summary, run};
use rusqlite::{Connection, OpenFlags};
use tempfile::TempDir;

/// A directory with `music` and a database next to it
struct Setup {
    directory: TempDir,
    options: Options,
}

type Row = (i64, String, String, String, String);

impl Setup {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("music");
        fs::create_dir(&root).unwrap();
        let options = Options {
            root,
            db: directory.path().join("media.db"),
            ..Default::default()
        };
        Self { directory, options }
    }

    /// With a.mp3, b.opus and sub/c.flac, already scanned
    fn scanned() -> Self {
        let setup = Self::new();
        setup.add("a.mp3", Some("A"));
        setup.add("b.opus", Some("B"));
        setup.add("sub/c.flac", Some("C"));
        assert_eq!(
            setup.scan(),
            Summary {
                added: 3,
                total: 3,
                ..Default::default()
            }
        );
        setup
    }

    fn file(&self, name: &str) -> PathBuf {
        self.options.root.join(name)
    }

    fn add(&self, name: &str, title: Option<&str>) {
        let path = self.file(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut command = Command::new("ffmpeg");
        command.args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=0.1:sample_rate=48000",
            "-map_metadata",
            "-1",
        ]);
        if let Some(title) = title {
            command.args(["-metadata", "artist= Artist ", "-metadata", "album=Album"]);
            command.arg("-metadata").arg(format!("title={title}"));
        }
        assert!(command.arg(path).stdin(Stdio::null()).status().unwrap().success());
    }

    fn try_scan(&self) -> (anyhow::Result<Summary>, Vec<String>) {
        let mut lines = Vec::new();
        let result = run(&self.options, &mut |line| lines.push(line.to_owned()));
        (result, lines)
    }

    fn scan(&self) -> Summary {
        self.try_scan().0.unwrap()
    }

    /// Fails to scan without changing the database or leaving anything behind
    fn fail(&self) -> String {
        let before = fs::read(&self.options.db).ok();
        let error = format!("{:#}", self.try_scan().0.unwrap_err());
        assert_eq!(fs::read(&self.options.db).ok(), before);
        self.assert_clean();
        error
    }

    fn rows(&self) -> Vec<Row> {
        let connection = Connection::open_with_flags(&self.options.db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        rows(&connection)
    }

    fn ids(&self) -> Vec<(i64, String)> {
        self.rows().into_iter().map(|row| (row.0, row.4)).collect()
    }

    fn inode(&self) -> u64 {
        fs::metadata(&self.options.db).unwrap().ino()
    }

    fn assert_clean(&self) {
        for entry in fs::read_dir(self.directory.path()).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            assert!(
                ["music", "media.db", "media.db.lock"].contains(&name.as_str()),
                "{name} was left behind"
            );
        }
    }
}

fn rows(connection: &Connection) -> Vec<Row> {
    let mut statement = connection
        .prepare("SELECT rowid, artist, album, title, path FROM music ORDER BY rowid")
        .unwrap();
    let rows = statement
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().mode() & 0o777
}

#[test]
fn first_scan() {
    let setup = Setup::new();
    setup.add("b/2.opus", Some("Two"));
    setup.add("b/1.mp3", Some("One"));
    setup.add("a.flac", Some("Zero"));
    setup.add("c.MP3", Some("Three"));
    setup.add("untitled.mp3", None);
    setup.add("untitled.opus", None);
    fs::write(setup.file("cover.jpg"), "").unwrap();
    fs::create_dir(setup.file("directory.mp3")).unwrap();

    let (summary, lines) = setup.try_scan();
    assert_eq!(
        summary.unwrap(),
        Summary {
            added: 6,
            total: 6,
            ..Default::default()
        }
    );
    let path = |name| setup.file(name).to_str().unwrap().to_owned();
    let row = |id, title: &str, name| (id, "Artist".into(), "Album".into(), title.into(), path(name));
    let untitled = |id, name| (id, String::new(), String::new(), "untitled".into(), path(name));
    assert_eq!(
        setup.rows(),
        [
            row(1, "Zero", "a.flac"),
            row(2, "One", "b/1.mp3"),
            row(3, "Two", "b/2.opus"),
            row(4, "Three", "c.MP3"),
            untitled(5, "untitled.mp3"),
            untitled(6, "untitled.opus"),
        ]
    );
    assert_eq!(
        lines[1],
        format!("Added: 2 Error: 0 Removed: 0 | Added: {}", path("b/1.mp3"))
    );
    assert_eq!(mode(&setup.options.db), 0o644);
    setup.assert_clean();
}

#[test]
fn unchanged_database_is_not_replaced() {
    let setup = Setup::scanned();
    let inode = setup.inode();
    let (summary, lines) = setup.try_scan();
    assert_eq!(
        summary.unwrap(),
        Summary {
            total: 3,
            ..Default::default()
        }
    );
    assert!(lines.is_empty());
    assert_eq!(setup.inode(), inode);
    setup.assert_clean();
}

#[test]
fn adds_and_removes_with_stable_ids() {
    let mut setup = Setup::scanned();
    fs::set_permissions(&setup.options.db, Permissions::from_mode(0o640)).unwrap();
    // The last one, whose ID SQLite would use again
    fs::remove_file(setup.file("sub/c.flac")).unwrap();
    setup.add("0.mp3", Some("New"));
    // Must not make a difference
    setup.options.root.push("");

    let (summary, lines) = setup.try_scan();
    assert_eq!(
        summary.unwrap(),
        Summary {
            added: 1,
            removed: 1,
            total: 3,
            errors: 0,
            completed: 0,
        }
    );
    let path = |name| setup.file(name).to_str().unwrap().to_owned();
    assert_eq!(
        setup.ids(),
        [(1, path("a.mp3")), (2, path("b.opus")), (4, path("0.mp3"))]
    );
    assert_eq!(
        lines[1],
        format!("Added: 1 Error: 0 Removed: 1 | Removed: {}", path("sub/c.flac"))
    );
    assert_eq!(mode(&setup.options.db), 0o640);
}

#[test]
fn trims_and_prefixes_also_later_additions() {
    let mut setup = Setup::new();
    setup.options.trim = setup.directory.path().to_str().unwrap().into();
    setup.options.prefix = "/nas".into();
    setup.add("a.mp3", Some("A"));
    setup.scan();
    setup.add("b.mp3", Some("B"));
    assert_eq!(setup.scan().added, 1);
    assert_eq!(
        setup.ids(),
        [(1, "/nas/music/a.mp3".into()), (2, "/nas/music/b.mp3".into())]
    );
    assert_eq!(
        setup.scan(),
        Summary {
            total: 2,
            ..Default::default()
        }
    );

    setup.options.trim = "/elsewhere".into();
    assert!(setup.fail().contains("cannot trim"));
}

#[test]
fn corrupt_files_are_reported() {
    let setup = Setup::scanned();
    for name in ["x.mp3", "x.flac", "x.opus"] {
        fs::write(setup.file(name), "This is not music. ".repeat(500)).unwrap();
    }
    fs::write(setup.file("empty.mp3"), "").unwrap();
    // Already known, so it's kept
    fs::write(setup.file("a.mp3"), "broken").unwrap();
    symlink("/nonexistent/file.mp3", setup.file("link.mp3")).unwrap();
    setup.add("z.mp3", Some("Z"));

    let (summary, lines) = setup.try_scan();
    assert_eq!(
        summary.unwrap(),
        Summary {
            added: 1,
            errors: 5,
            removed: 0,
            total: 4,
            completed: 0,
        },
        "{lines:#?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("| Error: ") && line.ends_with("x.flac")),
        "{lines:#?}"
    );
}

#[test]
fn follows_symlinks_to_files_only() {
    let setup = Setup::scanned();
    symlink(setup.file("a.mp3"), setup.file("link.mp3")).unwrap();
    symlink(setup.file("sub"), setup.file("sub2")).unwrap();
    symlink(setup.file("sub"), setup.file("sub3.mp3")).unwrap();
    assert_eq!(
        setup.scan(),
        Summary {
            added: 1,
            total: 4,
            ..Default::default()
        }
    );
}

#[test]
fn missing_music_does_not_empty_the_database() {
    let mut setup = Setup::scanned();
    let root = setup.options.root.clone();
    fs::remove_dir_all(&root).unwrap();
    assert!(setup.fail().contains("cannot read the music directory"));
    fs::create_dir(&root).unwrap();
    assert!(setup.fail().contains("Is the disk mounted?"));
    fs::write(root.join("broken.mp3"), "broken").unwrap();
    assert!(setup.fail().contains("none of the files could be read"));
    setup.options.root = root.join("broken.mp3");
    assert!(setup.fail().contains("is not a directory"));
}

#[test]
fn unreadable_directories_keep_their_tracks() {
    let setup = Setup::scanned();
    let sub = setup.file("sub");
    fs::remove_file(setup.file("a.mp3")).unwrap();
    fs::set_permissions(&sub, Permissions::from_mode(0o000)).unwrap();
    let is_root = fs::read_dir(&sub).is_ok();
    let summary = setup.scan();
    fs::set_permissions(&sub, Permissions::from_mode(0o755)).unwrap();
    // Permissions don't apply to root
    if !is_root {
        assert_eq!(
            summary,
            Summary {
                errors: 1,
                removed: 1,
                total: 2,
                ..Default::default()
            }
        );
    }
    assert_eq!(setup.scan().total, 2);
}

#[test]
fn concurrent_scan_is_refused() {
    let setup = Setup::new();
    setup.add("a.mp3", None);
    let mut second = None;
    run(&setup.options, &mut |_| second = Some(setup.try_scan().0)).unwrap();
    assert!(second.unwrap().unwrap_err().to_string().contains("another scan"));
    setup.scan();
}

#[test]
fn symlinked_database() {
    let mut setup = Setup::scanned();
    let target = setup.options.db.clone();
    let elsewhere = tempfile::tempdir().unwrap();
    let link = elsewhere.path().join("link.db");
    // Relative to the directory of the link
    let relative = Path::new("..")
        .join(setup.directory.path().file_name().unwrap())
        .join("media.db");
    symlink(relative, &link).unwrap();
    setup.options.db = link.clone();
    setup.add("d.mp3", Some("D"));
    let inode = setup.inode();
    assert_eq!(setup.scan().total, 4);
    assert_ne!(setup.inode(), inode);
    assert!(link.is_symlink() && !target.is_symlink());
    assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 1);

    // To a file which doesn't exist yet
    fs::remove_file(&target).unwrap();
    assert_eq!(setup.scan().added, 4);
    assert!(link.is_symlink() && target.is_file());
}

#[test]
fn readers_are_not_disturbed() {
    let setup = Setup::scanned();
    let reader = Connection::open_with_flags(&setup.options.db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let before = rows(&reader);

    fs::remove_file(setup.file("a.mp3")).unwrap();
    setup.add("d.mp3", Some("D"));
    let start = Instant::now();
    assert_eq!(
        setup.scan(),
        Summary {
            added: 1,
            removed: 1,
            total: 3,
            errors: 0,
            completed: 0,
        }
    );
    assert!(start.elapsed() < Duration::from_secs(4), "waited for the reader");

    assert_eq!(rows(&reader), before);
    reader.execute_batch("COMMIT").unwrap();
    assert_eq!(rows(&reader), before);
    assert_ne!(setup.rows(), before);
}

/// Not a test itself: the process killed by the next one
#[test]
#[ignore = "helper of killed_scan_leaves_database_intact"]
fn helper_which_hangs_during_a_scan() {
    let Some(directory) = std::env::var_os("SCAN_TEST_DIRECTORY").map(PathBuf::from) else {
        return;
    };
    let options = Options {
        root: directory.join("music"),
        db: directory.join("media.db"),
        ..Default::default()
    };
    run(&options, &mut |line| {
        if line.contains("Removed: 1") {
            File::create(directory.join("ready")).unwrap();
            std::thread::sleep(Duration::from_secs(60));
        }
    })
    .unwrap();
}

#[test]
fn killed_scan_leaves_database_intact() {
    let setup = Setup::scanned();
    let before = fs::read(&setup.options.db).unwrap();
    fs::remove_file(setup.file("a.mp3")).unwrap();
    setup.add("d.mp3", Some("D"));

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "helper_which_hangs_during_a_scan"])
        .env("SCAN_TEST_DIRECTORY", setup.directory.path())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let ready = setup.directory.path().join("ready");
    let start = Instant::now();
    while !ready.exists() && start.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let was_ready = ready.exists();
    // SIGKILL
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(was_ready);
    fs::remove_file(ready).unwrap();

    assert_eq!(fs::read(&setup.options.db).unwrap(), before);
    assert!(setup.directory.path().join(".media.db.rumzic-scan").exists());
    assert_eq!(
        setup.scan(),
        Summary {
            added: 1,
            removed: 1,
            total: 3,
            errors: 0,
            completed: 0,
        }
    );
    setup.assert_clean();
}

#[test]
fn stale_temporary_files_are_removed() {
    let setup = Setup::scanned();
    for name in ["scan", "new"] {
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let path = setup.directory.path().join(format!(".media.db.rumzic-{name}{suffix}"));
            fs::write(path, "stale").unwrap();
        }
    }
    setup.scan();
    setup.assert_clean();
}

#[test]
fn database_without_index() {
    let setup = Setup::scanned();
    let connection = Connection::open(&setup.options.db).unwrap();
    connection
        .execute_batch("DROP INDEX path; INSERT INTO music SELECT artist, album, 'Duplicate', path FROM music LIMIT 1")
        .unwrap();
    drop(connection);
    assert_eq!(
        setup.scan(),
        Summary {
            removed: 1,
            total: 3,
            ..Default::default()
        }
    );
    assert_eq!(setup.rows()[0].3, "A");
    let connection = Connection::open(&setup.options.db).unwrap();
    assert!(connection.execute("INSERT INTO music SELECT * FROM music", []).is_err());
    // Without any other change
    connection.execute_batch("DROP INDEX path").unwrap();
    drop(connection);
    assert_eq!(
        setup.scan(),
        Summary {
            total: 3,
            ..Default::default()
        }
    );
    let connection = Connection::open(&setup.options.db).unwrap();
    assert!(connection.execute("INSERT INTO music SELECT * FROM music", []).is_err());
}

#[test]
fn other_files_are_not_overwritten() {
    let mut setup = Setup::new();
    setup.add("a.mp3", None);
    fs::write(&setup.options.db, "These are my notes. ".repeat(100)).unwrap();
    assert!(setup.fail().contains("not a music database"));
    fs::write(&setup.options.db, "").unwrap();
    assert!(setup.fail().contains("not a music database"));
    fs::remove_file(&setup.options.db).unwrap();
    // In WAL mode, which must not be changed either
    let connection = Connection::open(&setup.options.db).unwrap();
    connection
        .execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE music (name TEXT)")
        .unwrap();
    drop(connection);
    assert!(setup.fail().contains("not a music database"));

    setup.options.db = setup.directory.path().to_owned();
    assert!(setup.try_scan().0.unwrap_err().to_string().contains("is not a file"));
    setup.options.db = setup.directory.path().join("missing/media.db");
    assert!(setup.fail().contains("doesn't exist"));
}

#[test]
fn journals_are_honoured() {
    let setup = Setup::scanned();
    let db = &setup.options.db;
    let before = setup.rows();
    let sibling = |suffix: &str| PathBuf::from(format!("{}{suffix}", db.display()));

    // As left by another program which crashed while writing: some pages are changed, the journal has the old ones
    let copy = setup.directory.path().join("copy");
    let writer = Connection::open(db).unwrap();
    writer
        .execute_batch(
            "PRAGMA cache_size = 1; PRAGMA cache_spill = 1; BEGIN; UPDATE music SET title = 'uncommitted';
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000)
             INSERT INTO music SELECT 'x', 'x', 'x', i FROM n;",
        )
        .unwrap();
    fs::copy(db, &copy).unwrap();
    let journal = fs::read(sibling("-journal")).unwrap();
    drop(writer);
    fs::rename(&copy, db).unwrap();
    fs::write(sibling("-journal"), journal).unwrap();
    setup.add("d.mp3", Some("D"));
    assert_eq!(
        setup.scan(),
        Summary {
            added: 1,
            total: 4,
            ..Default::default()
        }
    );
    assert_eq!(setup.rows()[..3], before);
    setup.assert_clean();

    // WAL mode, while in use and afterwards
    let writer = Connection::open(db).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode = WAL; UPDATE music SET title = 'committed'")
        .unwrap();
    assert!(format!("{:#}", setup.try_scan().0.unwrap_err()).contains("another program is using it"));
    drop(writer);
    setup.add("e.mp3", Some("E"));
    assert_eq!(setup.scan().total, 5);
    assert_eq!(setup.rows()[0].3, "committed");
    setup.assert_clean();

    // The journal of a deleted database doesn't belong to a new one
    fs::remove_file(db).unwrap();
    fs::write(sibling("-journal"), "old").unwrap();
    assert_eq!(setup.scan().added, 5);
    setup.assert_clean();
}

#[test]
fn paths_which_are_not_utf8_are_removed_from_the_database() {
    let setup = Setup::scanned();
    let connection = Connection::open(&setup.options.db).unwrap();
    connection.execute_batch(schema::CREATE).unwrap();
    connection
        .execute(
            "INSERT INTO music VALUES ('', '', '', CAST(x'2fff2e6d7033' AS TEXT))",
            [],
        )
        .unwrap();
    drop(connection);
    assert_eq!(
        setup.scan(),
        Summary {
            removed: 1,
            total: 3,
            ..Default::default()
        }
    );
}

/// Other systems may refuse to create such files
#[cfg(target_os = "linux")]
#[test]
fn file_names_which_are_not_utf8_are_reported() {
    use std::os::unix::ffi::OsStrExt;
    let setup = Setup::scanned();
    let name = std::ffi::OsStr::from_bytes(b"\xff.mp3");
    fs::copy(setup.file("a.mp3"), setup.options.root.join(name)).unwrap();
    assert_eq!(
        setup.scan(),
        Summary {
            errors: 1,
            total: 3,
            ..Default::default()
        }
    );
}

#[test]
fn changes_by_others_are_not_overwritten() {
    let setup = Setup::scanned();
    setup.add("d.mp3", Some("D"));
    let mut changed = false;
    let error = run(&setup.options, &mut |_| {
        if !std::mem::replace(&mut changed, true) {
            let other = Connection::open(&setup.options.db).unwrap();
            other
                .execute("UPDATE music SET title = 'Edited' WHERE rowid = 1", [])
                .unwrap();
        }
    })
    .unwrap_err();
    assert!(changed);
    assert!(
        format!("{error:#}").contains("another program has changed"),
        "{error:#}"
    );
    let db = Connection::open(&setup.options.db).unwrap();
    let title: String = db
        .query_row("SELECT title FROM music WHERE rowid = 1", [], |row| row.get(0))
        .unwrap();
    assert_eq!(title, "Edited");
}

#[test]
fn saves_during_the_scan() {
    let mut setup = Setup::new();
    setup.options.save_interval = Some(Duration::ZERO);
    for name in ["a", "b", "c"] {
        setup.add(&format!("{name}.mp3"), Some(name));
    }
    let mut seen = Vec::new();
    let summary = run(&setup.options, &mut |_| {
        seen.push(setup.options.db.exists().then(|| setup.rows().len()));
    })
    .unwrap();
    assert_eq!(seen, [None, Some(1), Some(2)]);
    assert_eq!((summary.added, summary.total), (3, 3));
    assert_eq!(mode(&setup.options.db), 0o644);
    setup.assert_clean();

    // Tracks are only removed at the end, and their IDs aren't used again
    let before = setup.ids();
    fs::remove_file(setup.file("c.mp3")).unwrap();
    setup.add("d.mp3", Some("d"));
    setup.add("e.mp3", Some("e"));
    let mut seen = Vec::new();
    run(&setup.options, &mut |_| seen.push(setup.ids())).unwrap();
    assert_eq!(seen[0], before);
    assert_eq!(seen[1][..3], before);
    assert_eq!(seen[2].len(), 5);
    let ids: Vec<_> = setup.ids().into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, [1, 2, 4, 5]);

    let inode = setup.inode();
    setup.scan();
    assert_eq!(setup.inode(), inode);
}

#[test]
fn interrupted_scan_is_continued() {
    let mut setup = Setup::new();
    setup.options.save_interval = Some(Duration::ZERO);
    for name in ["a", "b", "c"] {
        setup.add(&format!("{name}.mp3"), Some(name));
    }
    let interrupted = std::panic::catch_unwind(|| {
        let mut lines = 0;
        run(&setup.options, &mut |_| {
            lines += 1;
            assert!(lines < 3, "intended by the test");
        })
    });
    assert!(interrupted.is_err());
    setup.assert_clean();
    assert_eq!(setup.rows().len(), 2);
    let summary = setup.scan();
    assert_eq!((summary.added, summary.total), (1, 3));
}

#[test]
fn saves_with_duplicates_and_without_index() {
    let mut setup = Setup::scanned();
    setup.options.save_interval = Some(Duration::ZERO);
    let connection = Connection::open(&setup.options.db).unwrap();
    connection
        .execute_batch("DROP INDEX path; INSERT INTO music SELECT artist, album, 'Duplicate', path FROM music LIMIT 1")
        .unwrap();
    drop(connection);
    setup.add("d.mp3", Some("D"));
    let summary = setup.scan();
    assert_eq!((summary.added, summary.removed, summary.total), (1, 1, 4));
    let connection = Connection::open(&setup.options.db).unwrap();
    assert!(connection.execute("INSERT INTO music SELECT * FROM music", []).is_err());
}

#[test]
fn unsupported_tags_are_ignored() {
    let setup = Setup::new();
    setup.add("a.mp3", None);
    let audio = fs::read(setup.file("a.mp3")).unwrap();
    // A compressed (and invalid) frame
    let mut file = b"ID3\x04\0\0\0\0\0\x12PRIV\0\0\0\x08\0\x09\0\0\0\x04zlib".to_vec();
    file.extend(audio);
    fs::write(setup.file("a.mp3"), file).unwrap();
    let summary = setup.scan();
    assert_eq!((summary.added, summary.errors), (1, 0));
    assert_eq!(setup.rows()[0].3, "a");
}

#[test]
fn details_are_added_to_older_databases() {
    let setup = Setup::new();
    setup.add("a.flac", Some("A"));
    setup.add("b.mp3", Some("B"));
    assert_eq!(setup.scan().completed, 0);
    let details = || {
        let connection = Connection::open(&setup.options.db).unwrap();
        let mut statement = connection
            .prepare("SELECT duration FROM details ORDER BY path")
            .unwrap();
        let durations = statement.query_map([], |row| row.get::<_, i64>(0)).unwrap();
        durations.map(Result::unwrap).collect::<Vec<_>>()
    };
    let durations = details();
    assert!(
        durations.len() == 2 && durations.iter().all(|duration| (90..200).contains(duration)),
        "{durations:?}"
    );

    // As genMusicSQLiteDB would leave it
    let before = setup.rows();
    Connection::open(&setup.options.db)
        .unwrap()
        .execute_batch("DROP TABLE details")
        .unwrap();
    let summary = setup.scan();
    assert_eq!((summary.added, summary.completed, summary.total), (0, 2, 2));
    assert_eq!((details(), setup.rows()), (durations, before));

    fs::remove_file(setup.options.root.join("a.flac")).unwrap();
    assert_eq!(setup.scan().completed, 0);
    assert_eq!(details().len(), 1);
}
