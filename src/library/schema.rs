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
