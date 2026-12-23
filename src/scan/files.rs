//! Finds music and determines the paths under which it is stored.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use walkdir::WalkDir;

const EXTENSIONS: [&str; 3] = ["flac", "mp3", "opus"];

pub struct File {
    /// Where to read it
    pub path: PathBuf,
    /// What to store in the database
    pub stored: String,
}

#[derive(Default)]
pub struct Found {
    /// In the order of a directory listing
    pub files: Vec<File>,
    stored: HashSet<String>,
    /// Stored paths of files and directories which exist but could not be examined
    unknown: HashSet<String>,
    /// An error could not be attributed to a directory
    all_unknown: bool,
}

impl Found {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Whether a track in the database still exists, or may exist
    pub fn keeps(&self, stored: &str) -> bool {
        self.all_unknown
            || self.stored.contains(stored)
            || self.unknown.contains(stored)
            || stored
                .match_indices('/')
                .any(|(end, _)| self.unknown.contains(&stored[..end]))
    }
}

/// Turns paths of files into those stored in the database
pub struct Mapping {
    /// Replaces the root directory, including the slash after it
    base: String,
}

impl Mapping {
    pub fn new(root: &Path, trim: &str, prefix: &str) -> anyhow::Result<Self> {
        let root = root
            .to_str()
            .with_context(|| format!("the path {} is not valid UTF-8", root.display()))?;
        // Like Go's filepath.Join, so that databases made by genMusicSQLiteDB keep their paths
        let base = if root.is_empty() {
            String::new()
        } else {
            normalize(&format!("{root}/"))
        };
        let trimmed = match base.strip_prefix(trim) {
            Some(rest) => rest,
            // The user may have written both in the same unusual way, like ./music and ./
            None if root.starts_with(trim) => base.strip_prefix(&normalize(trim)).unwrap_or(&base),
            None => bail!("cannot trim \"{trim}\", as the path \"{root}\" doesn't begin with it"),
        };
        Ok(Self {
            base: format!("{prefix}{trimmed}"),
        })
    }

    /// `relative` is relative to the root
    fn stored(&self, relative: &Path) -> Option<String> {
        Some(format!("{}{}", self.base, relative.to_str()?))
    }
}

/// Removes duplicate slashes and `.` components. Keeps `..`, whose meaning depends on symlinks, and a slash at the end.
fn normalize(path: &str) -> String {
    let mut result = String::new();
    for part in path.split_inclusive('/') {
        // In ".//music" the second slash doesn't mean the root directory
        let redundant = part == "/" && !(result.is_empty() && path.starts_with('/'));
        if part != "." && part != "./" && !redundant {
            result.push_str(part);
        }
    }
    result
}

pub fn check_root(root: &Path) -> anyhow::Result<()> {
    let context = || format!("cannot read the music directory {}", root.display());
    if !fs::metadata(root).with_context(context)?.is_dir() {
        bail!("{} is not a directory", root.display());
    }
    fs::read_dir(root).with_context(context)?;
    Ok(())
}

/// Lists all music below the root. Follows symlinks to files, but not to directories.
pub fn find(root: &Path, mapping: &Mapping, on_error: &mut dyn FnMut(&str)) -> anyhow::Result<Found> {
    let mut found = Found::default();
    for entry in WalkDir::new(root).sort_by_file_name() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                if error.path() == Some(root) {
                    return Err(error).context("cannot read the music directory");
                }
                on_error(&error.to_string());
                match error.path() {
                    // Without a stored path there is nothing in the database which must be kept
                    Some(path) => found.unknown.extend(mapping.stored(path.strip_prefix(root)?)),
                    None => found.all_unknown = true,
                }
                continue;
            }
        };
        let path = entry.path();
        if entry.file_type().is_dir() || !is_music(path) {
            continue;
        }
        let Some(stored) = mapping.stored(path.strip_prefix(root)?) else {
            on_error(&format!("the path is not valid UTF-8 {}", path.display()));
            continue;
        };
        if entry.file_type().is_symlink() {
            match fs::metadata(path) {
                Ok(target) if target.is_file() => {}
                Ok(_) => continue,
                Err(error) => {
                    // The target may be on a disk which isn't mounted
                    on_error(&format!("{error} {}", path.display()));
                    found.unknown.insert(stored);
                    continue;
                }
            }
        } else if !entry.file_type().is_file() {
            continue;
        }
        found.stored.insert(stored.clone());
        found.files.push(File {
            path: path.to_owned(),
            stored,
        });
    }
    Ok(found)
}

fn is_music(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| EXTENSIONS.iter().any(|known| extension.eq_ignore_ascii_case(known)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(root: &str, trim: &str, prefix: &str) -> String {
        Mapping::new(Path::new(root), trim, prefix)
            .unwrap()
            .stored(Path::new("a/b.mp3"))
            .unwrap()
    }

    #[test]
    fn maps_paths() {
        for root in ["/mnt/music", "/mnt/music/", "/mnt//music", "/mnt/./music//"] {
            assert_eq!(stored(root, "", ""), "/mnt/music/a/b.mp3", "{root}");
        }
        assert_eq!(stored("/", "", ""), "/a/b.mp3");
        assert_eq!(stored("//", "", ""), "/a/b.mp3");
        assert_eq!(stored(".", "", ""), "a/b.mp3");
        assert_eq!(stored(".//", "", ""), "a/b.mp3");
        assert_eq!(stored("./music", "", ""), "music/a/b.mp3");
        assert_eq!(stored(".//music", "", ""), "music/a/b.mp3");
        assert_eq!(stored("../music", "", ""), "../music/a/b.mp3");
    }

    #[test]
    fn trims_and_prefixes() {
        assert_eq!(stored("/mnt/music", "/mnt", ""), "/music/a/b.mp3");
        assert_eq!(stored("/mnt/music", "/mnt", "/nas"), "/nas/music/a/b.mp3");
        assert_eq!(stored("/mnt/music", "/mnt/music/", ""), "a/b.mp3");
        assert_eq!(stored("/mnt/music/", "/mnt/music", "x"), "x/a/b.mp3");
        assert_eq!(stored("./music", "./", "/nas/"), "/nas/music/a/b.mp3");
        assert_eq!(stored("/mnt//music", "/mnt//", ""), "music/a/b.mp3");
    }

    #[test]
    fn trim_must_match() {
        assert!(Mapping::new(Path::new("/mnt/music"), "/music", "").is_err());
        assert!(Mapping::new(Path::new("/mnt/music"), "/mnt/music/a", "").is_err());
    }

    #[test]
    fn keeps_what_could_not_be_examined() {
        let found = Found {
            unknown: ["/m/a".into()].into(),
            stored: ["/m/c.mp3".into()].into(),
            ..Default::default()
        };
        assert!(found.keeps("/m/c.mp3"));
        assert!(found.keeps("/m/a"));
        assert!(found.keeps("/m/a/b/c.mp3"));
        assert!(!found.keeps("/m/ab/c.mp3"));
        assert!(!found.keeps("/m/d.mp3"));
        assert!(
            Found {
                all_unknown: true,
                ..Default::default()
            }
            .keeps("/m/d.mp3")
        );
    }

    #[test]
    fn recognizes_music() {
        for name in ["a.mp3", "a.MP3", "a.b.Flac", "a.opus"] {
            assert!(is_music(Path::new(name)), "{name}");
        }
        for name in ["a.ogg", "mp3", "a.mp3.part", "a"] {
            assert!(!is_music(Path::new(name)), "{name}");
        }
    }
}
