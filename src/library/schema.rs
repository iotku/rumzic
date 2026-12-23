//! Schema of `media.db`, shared with `scan`. Tracks are identified by ROWID, so never use VACUUM.

pub const CREATE: &str = r#"
CREATE TABLE IF NOT EXISTS "music" (
    "artist" TEXT NOT NULL,
    "album" TEXT NOT NULL,
    "title" TEXT NOT NULL,
    "path" TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS "path" ON "music" ("path");
"#;

/// What genMusicSQLiteDB doesn't know. This is a separate table so that it can still update the database, and uses paths
/// as that might give the ID of a removed track to another one.
///
/// Every track which was looked at has a row, with NULL for whatever it lacks. Durations are in milliseconds.
pub const CREATE_DETAILS: &str = r#"
CREATE TABLE IF NOT EXISTS "details" (
    "path" TEXT PRIMARY KEY NOT NULL,
    "album_artist" TEXT,
    "disc" INTEGER,
    "track" INTEGER,
    "duration" INTEGER
) WITHOUT ROWID;
"#;
