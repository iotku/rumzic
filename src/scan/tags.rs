//! Reads artist, album and title of files, several at a time.

use std::collections::BTreeMap;
use std::panic::{UnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::anyhow;
use lofty::config::{ParseOptions, ParsingMode};
use lofty::file::{AudioFile, FileType, TaggedFile, TaggedFileExt};
use lofty::probe::Probe;
use lofty::tag::ItemKey;

use super::files::File;

/// More don't help much, as reading tags is mostly waiting for a disk
const MAX_THREADS: usize = 8;

#[derive(Debug, PartialEq, Eq)]
pub struct Tags {
    pub artist: String,
    pub album: String,
    pub title: String,
    pub details: Details,
}

/// None if missing
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Details {
    pub album_artist: Option<String>,
    pub disc: Option<u32>,
    pub track: Option<u32>,
    pub duration: Option<Duration>,
}

/// Calls `done` on this thread for each file, in the given order. Stops at its first error.
pub fn read_all(
    files: &[&File],
    mut done: impl FnMut(&File, anyhow::Result<Tags>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let threads = thread::available_parallelism()
        .map_or(1, usize::from)
        .min(MAX_THREADS)
        .min(files.len());
    let next = AtomicUsize::new(0);
    let (sender, receiver) = mpsc::sync_channel(threads * 4);
    thread::scope(|scope| {
        for _ in 0..threads {
            let sender = sender.clone();
            let next = &next;
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(file) = files.get(index) else { break };
                    let tags = without_panic(|| read(&file.path));
                    if sender.send((index, tags)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(sender);
        // Moved in here so that threads stop if `done` fails
        let receiver = receiver;
        let mut waiting = BTreeMap::new();
        let mut index = 0;
        for (finished, tags) in &receiver {
            waiting.insert(finished, tags);
            while let Some(tags) = waiting.remove(&index) {
                done(files[index], tags)?;
                index += 1;
            }
        }
        Ok(())
    })
}

/// A bug in the parser which is triggered by one strange file shouldn't prevent adding the others
fn without_panic<T>(read: impl FnOnce() -> anyhow::Result<T> + UnwindSafe) -> anyhow::Result<T> {
    catch_unwind(read).unwrap_or_else(|_| Err(anyhow!("the tag parser crashed")))
}

fn read(path: &Path) -> anyhow::Result<Tags> {
    let file = match parse(path, true, true).or_else(|error| match parse(path, false, true)? {
        // Without looking for audio, anything is accepted as an MP3 file without tags
        file if file.tags().is_empty() && file.file_type() == FileType::Mpeg => Err(error),
        file => Ok(file),
    }) {
        Ok(file) => file,
        // Strange tags are no reason to leave out a file which can be played. Compressed ones for instance aren't
        // supported, see Cargo.toml.
        Err(error) => {
            let file = parse(path, true, false).map_err(|_| error)?;
            tracing::warn!("ignoring the tags of {}, which can't be read", path.display());
            file
        }
    };
    let get = |key| {
        let tags = file.primary_tag().into_iter().chain(file.tags());
        tags.filter_map(|tag| tag.get_string(key))
            .map(clean)
            .find(|value| !value.is_empty())
            .unwrap_or_default()
    };
    let mut title = get(ItemKey::TrackTitle);
    if title.is_empty() {
        title = clean(&path.file_stem().unwrap_or_default().to_string_lossy());
    }
    // Written as 3, 03 or 3/12
    let number = |key| {
        let text = get(key);
        text.split('/').next()?.trim().parse().ok().filter(|&number| number > 0)
    };
    let duration = file.properties().duration();
    Ok(Tags {
        details: Details {
            album_artist: Some(get(ItemKey::AlbumArtist)).filter(|artist| !artist.is_empty()),
            disc: number(ItemKey::DiscNumber),
            track: number(ItemKey::TrackNumber),
            duration: Some(duration).filter(|duration| !duration.is_zero()),
        },
        artist: get(ItemKey::TrackArtist),
        album: get(ItemKey::AlbumTitle),
        title,
    })
}

fn parse(path: &Path, read_properties: bool, read_tags: bool) -> anyhow::Result<TaggedFile> {
    let options = ParseOptions::new()
        .read_cover_art(false)
        .read_properties(read_properties)
        .read_tags(read_tags)
        .parsing_mode(ParsingMode::Relaxed);
    Ok(Probe::open(path)?.options(options).guess_file_type()?.read()?)
}

fn clean(text: &str) -> String {
    text.replace(char::is_control, "").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_text() {
        assert_eq!(clean(" \0 A\u{1b}[1m B\n\u{85} "), "A[1m B");
        assert_eq!(clean("\0\t "), "");
    }

    #[test]
    fn survives_panics() {
        assert!(without_panic::<()>(|| panic!("intended by the test")).is_err());
        assert_eq!(without_panic(|| Ok(1)).unwrap(), 1);
    }

    #[test]
    fn stops_at_first_error() {
        let files: Vec<_> = (0..200)
            .map(|n| File {
                path: "/nonexistent.mp3".into(),
                stored: n.to_string(),
            })
            .collect();
        let files: Vec<_> = files.iter().collect();
        let mut seen = Vec::new();
        let result = read_all(&files, |file, tags| {
            assert!(tags.is_err());
            seen.push(file.stored.clone());
            if seen.len() == 100 {
                Err(anyhow!("full"))
            } else {
                Ok(())
            }
        });
        assert!(result.is_err());
        assert_eq!(seen, (0..100).map(|n| n.to_string()).collect::<Vec<_>>());
    }
}
