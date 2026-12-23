//! Writes audio to ffmpeg's standard input which doesn't come directly from another program.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::CONTENT_TYPE;
use reqwest::{Client, Response, Url};
use tokio::io::AsyncWriteExt;
use tokio::process::ChildStdin;
use tokio::sync::watch;
use tokio::time::sleep;

use super::process::Process;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a station may go without sending anything
const READ_TIMEOUT: Duration = Duration::from_secs(20);
/// Playlists refer to a station, but may do so by way of another one
const MAX_PLAYLISTS: usize = 3;
const MAX_PLAYLIST_BYTES: usize = 64 * 1024;
const MAX_TITLE_CHARS: usize = 300;
const POLL_INTERVAL: Duration = Duration::from_millis(100);

pub enum Feed {
    /// A file which is still being written to, until the first process has ended
    Download(File),
    Station(Station),
}

pub struct Station {
    pub client: Client,
    pub url: String,
    pub title: watch::Sender<Option<String>>,
}

pub fn client() -> reqwest::Result<Client> {
    Client::builder()
        .user_agent(concat!("rumzic/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .referer(false)
        .build()
}

impl Feed {
    /// Ends once there's no more audio, or ffmpeg doesn't want any more.
    pub async fn run(self, stdin: ChildStdin, writer: Option<&mut Process>) -> Result<(), String> {
        match self {
            Feed::Download(file) => copy_growing(file, stdin, writer).await,
            Feed::Station(station) => station.stream(stdin).await,
        }
    }
}

async fn copy_growing(file: File, mut stdin: ChildStdin, mut writer: Option<&mut Process>) -> Result<(), String> {
    let file = Arc::new(file);
    let mut offset = 0;
    loop {
        // Must be checked before reading, as there may be more in between
        let is_complete = writer.as_mut().is_none_or(|writer| writer.exit().is_some());
        let reader = file.clone();
        let read = move || {
            let mut buffer = vec![0; 64 * 1024];
            // Unlike `read`, this doesn't affect the position of the program writing to it
            let length = reader.read_at(&mut buffer, offset)?;
            buffer.truncate(length);
            std::io::Result::Ok(buffer)
        };
        let data = tokio::task::spawn_blocking(read)
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| format!("Couldn't read the download: {err}"))?;
        if data.is_empty() {
            if is_complete {
                return Ok(());
            }
            sleep(POLL_INTERVAL).await;
            continue;
        }
        offset += data.len() as u64;
        if stdin.write_all(&data).await.is_err() {
            return Ok(()); // ffmpeg has ended, and says why
        }
    }
}

impl Station {
    async fn stream(self, mut stdin: ChildStdin) -> Result<(), String> {
        let mut response = self.connect().await?;
        let interval = response
            .headers()
            .get("icy-metaint")
            .and_then(|value| value.to_str().ok()?.trim().parse().ok())
            .unwrap_or(0);
        let mut splitter = Splitter::new(interval);
        let mut audio = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|err| describe(&err))? {
            audio.clear();
            if let Some(title) = splitter.push(&chunk, &mut audio) {
                self.title.send_if_modified(|current| {
                    let title = Some(title).filter(|title| !title.is_empty());
                    let is_new = *current != title;
                    *current = title;
                    is_new
                });
            }
            if stdin.write_all(&audio).await.is_err() {
                return Ok(());
            }
        }
        Ok(())
    }

    async fn connect(&self) -> Result<Response, String> {
        let mut url = Url::parse(&self.url).map_err(|err| err.to_string())?;
        for _ in 0..MAX_PLAYLISTS {
            let request = self.client.get(url.clone()).header("Icy-MetaData", "1");
            let mut response = request.send().await.map_err(|err| describe(&err))?;
            if !response.status().is_success() {
                return Err(format!("The station returned {}", response.status()));
            }
            if !is_playlist(&response) {
                return Ok(response);
            }
            let mut playlist = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|err| describe(&err))? {
                playlist.extend_from_slice(&chunk);
                if playlist.len() > MAX_PLAYLIST_BYTES {
                    return Err("The playlist of the station is too large".into());
                }
            }
            url = first_entry(&String::from_utf8_lossy(&playlist), response.url())?;
        }
        Err("The playlist of the station only leads to other playlists".into())
    }
}

/// Includes the cause, which reqwest leaves out
fn describe(error: &reqwest::Error) -> String {
    let mut message = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(error) = source {
        message = format!("{message}: {error}");
        source = error.source();
    }
    message
}

fn is_playlist(response: &Response) -> bool {
    let content_type = response.headers().get(CONTENT_TYPE);
    let content_type = content_type.and_then(|value| value.to_str().ok()).unwrap_or_default();
    let content_type = content_type.to_ascii_lowercase();
    content_type.contains("mpegurl") || content_type.contains("scpls")
}

/// The first address in a PLS or M3U playlist.
fn first_entry(playlist: &str, base: &Url) -> Result<Url, String> {
    if playlist.contains("#EXT-X-") {
        return Err("This is a HLS stream, whose address has to end with .m3u8".into());
    }
    let is_pls = playlist.trim_start().to_ascii_lowercase().starts_with("[playlist]");
    let entry = playlist.lines().map(str::trim).find_map(|line| {
        if is_pls {
            let (key, value) = line.split_once('=')?;
            return key.to_ascii_lowercase().starts_with("file").then(|| value.trim());
        }
        (!line.is_empty() && !line.starts_with('#')).then_some(line)
    });
    entry
        .and_then(|entry| base.join(entry).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .ok_or_else(|| "The playlist of the station is empty".into())
}

/// Separates audio from the titles in between, which come after every `interval` bytes. They consist of a byte with
/// their length divided by 16, and text padded with zeros.
struct Splitter {
    interval: usize,
    /// Until the next title
    audio_left: usize,
    /// None if its length wasn't received yet, only used once there's no audio left
    title_left: Option<usize>,
    title: Vec<u8>,
}

impl Splitter {
    /// `interval` is 0 if there are no titles.
    fn new(interval: usize) -> Self {
        Self {
            interval,
            audio_left: interval,
            title_left: None,
            title: Vec::new(),
        }
    }

    /// Appends the audio, and returns the last title if there was any.
    fn push(&mut self, mut data: &[u8], audio: &mut Vec<u8>) -> Option<String> {
        if self.interval == 0 {
            audio.extend_from_slice(data);
            return None;
        }
        let mut title = None;
        while let Some(&first) = data.first() {
            if self.audio_left > 0 {
                let (part, rest) = data.split_at(self.audio_left.min(data.len()));
                audio.extend_from_slice(part);
                self.audio_left -= part.len();
                data = rest;
                continue;
            }
            let Some(left) = self.title_left else {
                data = &data[1..];
                self.title_left = Some(usize::from(first) * 16);
                self.finish_title(&mut title);
                continue;
            };
            let (part, rest) = data.split_at(left.min(data.len()));
            self.title.extend_from_slice(part);
            self.title_left = Some(left - part.len());
            data = rest;
            self.finish_title(&mut title);
        }
        title
    }

    fn finish_title(&mut self, title: &mut Option<String>) {
        if self.title_left != Some(0) {
            return;
        }
        // An empty one means that nothing has changed
        if let Some(new) = parse_title(&self.title) {
            *title = Some(new);
        }
        self.title.clear();
        self.title_left = None;
        self.audio_left = self.interval;
    }
}

/// Finds the title in something like `StreamTitle='Artist - Title';StreamUrl='';`.
fn parse_title(metadata: &[u8]) -> Option<String> {
    let text = match str::from_utf8(metadata) {
        Ok(text) => text.to_owned(),
        Err(_) => metadata.iter().map(|&byte| char::from(byte)).collect(), // Latin-1
    };
    let (_, rest) = text.split_once("StreamTitle='")?;
    // Titles may contain quotes, which aren't escaped
    let title = match rest.split_once("';") {
        Some((title, _)) => title,
        None => rest.trim_end_matches(['\0', ' ']).trim_end_matches('\''),
    };
    let title: String = title.chars().filter(|c| !c.is_control()).collect();
    Some(title.trim().chars().take(MAX_TITLE_CHARS).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(text: &str) -> Vec<u8> {
        let mut block = vec![text.len().div_ceil(16) as u8];
        block.extend_from_slice(text.as_bytes());
        block.resize(1 + text.len().div_ceil(16) * 16, 0);
        block
    }

    #[test]
    fn separates_titles_from_audio() {
        let mut stream = Vec::new();
        for title in [
            "StreamTitle='A';",
            "",
            "StreamTitle='It's B';StreamUrl='';",
            "StreamTitle='';",
        ] {
            stream.extend_from_slice(b"12345");
            stream.extend(block(title));
        }
        stream.extend_from_slice(b"123");
        // However it's divided
        for size in 1..stream.len() {
            let mut splitter = Splitter::new(5);
            let mut audio = Vec::new();
            let mut titles = Vec::new();
            for chunk in stream.chunks(size) {
                titles.extend(splitter.push(chunk, &mut audio));
            }
            assert_eq!(audio, b"12345123451234512345123", "chunks of {size}");
            assert_eq!(titles.last().unwrap(), "");
            if size < 10 {
                assert_eq!(titles, ["A", "It's B", ""], "chunks of {size}");
            }
        }
        let mut audio = Vec::new();
        assert_eq!(Splitter::new(0).push(&stream, &mut audio), None);
        assert_eq!(audio, stream);
    }

    #[test]
    fn titles() {
        assert_eq!(parse_title(b"StreamTitle='caf\xe9';").unwrap(), "café");
        assert_eq!(parse_title("StreamTitle='café'\0\0".as_bytes()).unwrap(), "café");
        assert_eq!(parse_title(b"StreamTitle='a\x1b[1m\nb';").unwrap(), "a[1mb");
        assert_eq!(parse_title(b"StreamUrl='x';"), None);
    }

    #[test]
    fn playlists() {
        let base = Url::parse("http://radio.example/listen.pls").unwrap();
        let entry = |text| first_entry(text, &base).map(String::from);
        let pls = "[playlist]\nNumberOfEntries=1\nTitle1=x\nFile1=http://a.example/live\n";
        assert_eq!(entry(pls).unwrap(), "http://a.example/live");
        assert_eq!(
            entry("#EXTM3U\r\n#EXTINF:-1,x\r\nlive.mp3\r\n").unwrap(),
            "http://radio.example/live.mp3"
        );
        assert!(
            entry("#EXTM3U\n#EXT-X-TARGETDURATION:6\nsegment.ts")
                .unwrap_err()
                .contains("HLS")
        );
        for unusable in ["", "[playlist]\n", "file:///etc/passwd"] {
            assert!(entry(unusable).is_err(), "{unusable}");
        }
    }
}
