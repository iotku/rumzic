use std::os::unix::fs::PermissionsExt;

use tempfile::TempDir;

use super::*;

const OLD_SCHEMA: &str = "CREATE TABLE config (Hostname TEXT NOT NULL, VolumeLevel REAL NOT NULL,
    LastChannel TEXT NOT NULL, CmdPrefix TEXT NOT NULL, SongDB TEXT NOT NULL);
    INSERT INTO config VALUES ('example.com', 0.5, 'Lobby', '?', './media.db');";

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn track(path: &str, human: &str) -> Track {
    Track::new(path, human)
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// Runs `sql` on the `config.db` in `dir` without going through `ConfigStore`
fn execute(dir: &Path, sql: &str) {
    Connection::open(dir.join("config.db"))
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

#[test]
fn config_round_trip() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path().join("nested/data");
    let store = ConfigStore::open(&dir).unwrap();
    assert_eq!(mode(&dir), 0o700);

    let mut config = store.load("example.com").unwrap();
    assert_eq!(config, Config::new("example.com"));
    assert_eq!((config.volume, config.prefix.as_str(), config.max_lines), (0.3, "!", 5));
    assert_eq!(config.media_db, DEFAULT_MEDIA_DB);
    assert_eq!(config.channel_path(), None);

    config.volume = 0.5;
    config.prefix = "?".to_owned();
    config.max_lines = 7;
    config.set_channel_path(&strings(&["Music", r#"Jazz "&" Blues"#]));
    store.save(&config).unwrap();
    drop(store);

    let store = ConfigStore::open(&dir).unwrap();
    assert_eq!(store.load("example.com").unwrap(), config);
    assert_eq!(config.channel_path().unwrap(), ["Music", r#"Jazz "&" Blues"#]);
    assert_eq!(
        store.load("other.example.com").unwrap(),
        Config::new("other.example.com")
    );
}

#[test]
fn channel_path_formats() {
    let mut config = Config::new("example.com");
    config.channel = "Lobby".to_owned(); // saved by an older version
    assert_eq!(config.channel_path().unwrap(), ["Lobby"]);
    config.channel = "2024".to_owned(); // valid JSON, but not a path
    assert_eq!(config.channel_path().unwrap(), ["2024"]);
    config.channel = r#"["R\u0026B"]"#.to_owned(); // Go escapes HTML
    assert_eq!(config.channel_path().unwrap(), ["R&B"]);
    config.set_channel_path(&[]);
    assert_eq!(config.channel, "[]");
    assert_eq!(config.channel_path(), Some(Vec::new()));
}

// Bind mounting config.db for Docker requires creating an empty file first
#[test]
fn opens_empty_file() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("config.db"), "").unwrap();
    ConfigStore::open(dir.path()).unwrap().load("example.com").unwrap();
}

#[test]
fn rejects_garbage() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("config.db"), "certainly not a sqlite database").unwrap();
    assert!(ConfigStore::open(dir.path()).is_err());
}

#[test]
fn migrates_old_schema() {
    let dir = TempDir::new().unwrap();
    execute(dir.path(), OLD_SCHEMA);
    for _ in 0..2 {
        let config = ConfigStore::open(dir.path()).unwrap().load("example.com").unwrap();
        assert_eq!((config.volume, config.prefix.as_str(), config.max_lines), (0.5, "?", 5));
        assert_eq!(config.channel_path().unwrap(), ["Lobby"]);
    }
}

#[test]
fn tolerates_odd_values() {
    let dir = TempDir::new().unwrap();
    execute(dir.path(), OLD_SCHEMA);
    let store = ConfigStore::open(dir.path()).unwrap();
    for (volume, lines, expected) in [
        ("7", "NULL", (1.0, 5)),
        ("0", "0", (0.01, 1)),
        ("-1.5", "-3", (0.01, 1)),
        ("'loud'", "'many'", (0.3, 5)),
        ("0.25", "12", (0.25, 12)),
    ] {
        execute(
            dir.path(),
            &format!("UPDATE config SET VolumeLevel = {volume}, MaxLines = {lines}"),
        );
        let config = store.load("example.com").unwrap();
        assert_eq!(
            (config.volume, config.max_lines),
            expected,
            "volume {volume}, lines {lines}"
        );
    }

    let config = Config {
        volume: f32::NAN,
        max_lines: 0,
        ..Config::new("example.com")
    };
    store.save(&config).unwrap();
    let config = store.load("example.com").unwrap();
    assert_eq!((config.volume, config.max_lines), (0.3, 1));
}

#[test]
fn save_creates_missing_row() {
    let dir = TempDir::new().unwrap();
    let store = ConfigStore::open(dir.path()).unwrap();
    let mut config = store.load("example.com").unwrap();
    config.volume = 0.75;
    config.media_db = "/music/media.db".to_owned();
    execute(dir.path(), "DELETE FROM config");
    store.save(&config).unwrap();
    assert_eq!(store.load("example.com").unwrap(), config);
}

#[test]
fn store_is_shareable() {
    fn check<T: Send + Sync>() {}
    check::<ConfigStore>();
}

#[test]
fn playlist_round_trip() {
    let dir = TempDir::new().unwrap();
    let tracks = [
        track("/music/a \"b\".flac", "Ä <b>&</b> 🎵"),
        track("https://example.com/?a=1&b=2", "line\nbreak"),
    ];
    for hostname in ["example.com", "host:64738", "[::1]:64738"] {
        assert_eq!(load_playlist(dir.path(), hostname).unwrap(), []);
        save_playlist(dir.path(), hostname, &tracks).unwrap();
        assert_eq!(load_playlist(dir.path(), hostname).unwrap(), tracks);
        assert_eq!(mode(&dir.path().join(PLAYLISTS).join(hostname)), 0o600);
    }
    assert_eq!(mode(&dir.path().join(PLAYLISTS)), 0o700);
    assert_eq!(
        fs::read_dir(dir.path().join(PLAYLISTS)).unwrap().count(),
        3,
        "temporary files are left"
    );

    save_playlist(dir.path(), "example.com", &[]).unwrap();
    assert_eq!(fs::read(dir.path().join("playlists/example.com")).unwrap(), b"[]");
    assert_eq!(load_playlist(dir.path(), "example.com").unwrap(), []);
}

#[test]
fn loads_playlist_written_by_go() {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join(PLAYLISTS)).unwrap();
    fs::write(
        dir.path().join("playlists/example.com"),
        r#"[["/a.mp3","R\u0026B - \u003cA\u003e"]]"#,
    )
    .unwrap();
    assert_eq!(
        load_playlist(dir.path(), "example.com").unwrap(),
        [track("/a.mp3", "R&B - <A>")]
    );
}

#[test]
fn damaged_playlist_is_kept() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("playlists/example.com");
    fs::create_dir(dir.path().join(PLAYLISTS)).unwrap();
    for content in [
        "",
        "[[\"/a.mp3\",",
        "[[\"/a.mp3\"]]",
        "[[\"a\",\"b\",\"1\",\"c\"]]",
        "{}",
    ] {
        fs::write(&path, content).unwrap();
        assert!(load_playlist(dir.path(), "example.com").is_err(), "{content:?}");
        save_playlist(dir.path(), "example.com", &[]).unwrap();
        let kept = dir.path().join("playlists/example.com.damaged");
        assert_eq!(fs::read_to_string(kept).unwrap(), content);
    }
}

#[test]
fn hostname_cannot_escape_directory() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path().join("data");
    let store = ConfigStore::open(&dir).unwrap();
    for hostname in ["", ".", "..", "../evil", "/tmp/evil", "a/b", "a\\b", "a\0b"] {
        assert!(save_playlist(&dir, hostname, &[]).is_err(), "{hostname:?}");
        assert!(load_playlist(&dir, hostname).is_err(), "{hostname:?}");
        assert_eq!(store.load(hostname).unwrap().hostname, hostname);
    }
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[test]
fn playlists_keep_the_length_of_tracks() {
    let dir = tempfile::tempdir().unwrap();
    let timed = Track {
        duration: Some(Duration::from_millis(1500)),
        ..track("/b", "B")
    };
    let tracks = [track("/a", "A"), timed];
    save_playlist(dir.path(), "host", &tracks).unwrap();
    assert_eq!(load_playlist(dir.path(), "host").unwrap(), tracks);
    let content = fs::read_to_string(dir.path().join("playlists/host")).unwrap();
    assert_eq!(content, r#"[["/a","A"],["/b","B","1.5"]]"#);
}
