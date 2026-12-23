//! Decides which URLs yt-dlp may be given.
//!
//! yt-dlp gets the text a user wrote, not our interpretation of it. So whatever URL parsers are known to disagree on is
//! refused instead of being normalised.

use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};

use url::Url;

use crate::types::UserError;

pub struct Whitelist {
    path: PathBuf,
    /// Never modified in place, only replaced
    entries: RwLock<Arc<[HttpUrl]>>,
}

impl Whitelist {
    /// Allows nothing until it's loaded.
    pub fn new(path: PathBuf) -> Whitelist {
        Whitelist {
            path,
            entries: RwLock::new(Arc::new([])),
        }
    }

    /// Loads the file, keeping the previous entries if that fails. Returns the number of entries.
    pub fn reload(&self) -> Result<usize, UserError> {
        let content = std::fs::read(&self.path).map_err(|error| {
            tracing::error!("failed to load whitelist {}: {error}", self.path.display());
            UserError::new("the whitelist could not be loaded")
        })?;
        // Comments may be in some other encoding, which shouldn't disable everything
        let text = String::from_utf8_lossy(&content);

        let entries: Arc<[HttpUrl]> = parse_entries(&text).into();
        let count = entries.len();
        *self.entries.write().unwrap_or_else(PoisonError::into_inner) = entries;
        if count == 0 {
            tracing::warn!("whitelist {} is empty, no URLs are allowed", self.path.display());
        } else {
            tracing::info!("loaded {count} whitelist entries from {}", self.path.display());
        }
        Ok(count)
    }

    pub fn allows(&self, url: &str) -> bool {
        let entries = self.entries.read().unwrap_or_else(PoisonError::into_inner).clone();
        HttpUrl::parse(url).is_ok_and(|url| entries.iter().any(|entry| entry.covers(&url)))
    }
}

fn parse_entries(text: &str) -> Vec<HttpUrl> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            HttpUrl::parse(line)
                .inspect_err(|reason| tracing::warn!("ignoring invalid whitelist entry {line:?}: {reason}"))
                .ok()
        })
        .collect()
}

/// An absolute HTTP(S) URL without anything which could disguise its real destination.
#[derive(Debug)]
struct HttpUrl {
    https: bool,
    /// Lowercase, but otherwise as written
    host: String,
    port: u16,
    /// Path and query as written, starting with a slash
    uri: String,
}

impl HttpUrl {
    fn parse(raw: &str) -> Result<HttpUrl, &'static str> {
        if raw.chars().any(|c| c.is_control() || c.is_whitespace() || c == '\\') {
            return Err("must not contain whitespace, control characters or backslashes");
        }
        // yt-dlp passes options for its extractors between them in this form
        if raw.contains("__youtubedl_smuggle") {
            return Err("must not contain yt-dlp options");
        }

        let (scheme, rest) = raw.split_once("://").ok_or("must start with http:// or https://")?;
        let https = scheme.eq_ignore_ascii_case("https");
        if !https && !scheme.eq_ignore_ascii_case("http") {
            return Err("must start with http:// or https://");
        }

        let (authority, uri) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
        if authority.is_empty() {
            return Err("missing host");
        }
        if authority.contains('@') {
            return Err("credentials are not allowed");
        }
        // Parsers would decode or map other characters, for instance full-width letters
        if !authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._:[]".contains(&b))
        {
            return Err("invalid characters in host");
        }
        let host = match authority.rsplit_once(':') {
            Some((_, "")) => return Err("missing port"),
            Some((host, _)) if !authority.ends_with(']') => host,
            _ => authority,
        };

        let (uri, fragment) = uri.split_once('#').unwrap_or((uri, ""));
        // For YouTube yt-dlp takes what follows #/ as the actual address
        if fragment.contains('/') {
            return Err("fragment must not contain slashes");
        }
        check_path(uri.split('?').next().unwrap_or_default())?;

        let url = Url::parse(raw).map_err(|_| "invalid URL")?;
        Ok(HttpUrl {
            https,
            host: host.to_ascii_lowercase(),
            port: url.port_or_known_default().ok_or("missing port")?,
            uri: if uri.starts_with('/') {
                uri.to_owned()
            } else {
                format!("/{uri}")
            },
        })
    }

    /// Whether `target` has the same scheme and host, and is at or below this path.
    fn covers(&self, target: &HttpUrl) -> bool {
        self.https == target.https
            && self.host == target.host
            && self.port == target.port
            && has_uri_prefix(&target.uri, &self.uri)
            && !(self.is_specific_path() && selects_video(&target.uri))
    }

    /// Whether this is about a channel or similar, rather than the whole site or its videos in general.
    fn is_specific_path(&self) -> bool {
        !matches!(self.uri.as_str(), "/" | "/watch" | "/playlist") && !self.uri.contains('?')
    }
}

/// Whether the query has parameters which let yt-dlp play some YouTube video, no matter what the path is.
fn selects_video(uri: &str) -> bool {
    let query = uri.split_once('?').map_or("", |(_, query)| query);
    query.split(['&', ';']).any(|parameter| {
        let name = parameter.split('=').next().unwrap_or_default();
        matches!(percent_decode(name.as_bytes()).as_slice(), b"v" | b"list")
    })
}

/// Refuses paths which could lead out of the directory they seem to be in.
fn check_path(path: &str) -> Result<(), &'static str> {
    let mut path = path.as_bytes().to_vec();
    // Some servers and proxies decode twice
    for _ in 0..3 {
        if path
            .split(|b| matches!(b, b'/' | b'\\'))
            .any(|segment| segment == b"..")
        {
            return Err("path must not contain ..");
        }
        path = percent_decode(&path);
    }
    Ok(())
}

fn percent_decode(text: &[u8]) -> Vec<u8> {
    let hex = |b: Option<&u8>| b.and_then(|b| char::from(*b).to_digit(16));
    let mut decoded = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        match (text[i], hex(text.get(i + 1)), hex(text.get(i + 2))) {
            (b'%', Some(high), Some(low)) => {
                decoded.push((high * 16 + low) as u8);
                i += 3;
            }
            (byte, ..) => {
                decoded.push(byte);
                i += 1;
            }
        }
    }
    decoded
}

/// A prefix match which doesn't stop midway through a path segment, so /artist won't match /artist2. Prefixes containing
/// a query (/watch?v=) match as is.
fn has_uri_prefix(uri: &str, prefix: &str) -> bool {
    uri.strip_prefix(prefix).is_some_and(|rest| {
        rest.is_empty() || prefix.ends_with('/') || prefix.contains('?') || rest.starts_with(['/', '?'])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = "https://www.youtube.com/\nhttps://youtu.be/\nhttps://soundcloud.com/\n";
    const CUSTOM: &str = "# comment
https://youtube.com

  https://soundcloud.com/artist\t
https://www.youtube.com/watch?v=
https://Example.com:8443/
https://user@evil.com/
ftp://evil.com/
evil.com
https://
https:/evil.com/
https://good.com/../ # comment
";

    fn load(text: &str) -> (tempfile::TempDir, Whitelist) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("whitelist.txt");
        std::fs::write(&path, text).unwrap();
        let whitelist = Whitelist::new(path);
        whitelist.reload().unwrap();
        (dir, whitelist)
    }

    #[track_caller]
    fn check(whitelist: &str, cases: &[(&str, bool)]) {
        let (_dir, whitelist) = load(whitelist);
        for (url, expected) in cases {
            assert_eq!(whitelist.allows(url), *expected, "{url:?}");
        }
    }

    #[test]
    fn example_whitelist() {
        check(
            EXAMPLE,
            &[
                ("https://www.youtube.com/watch?v=dQw4w9WgXcQ", true),
                ("https://youtu.be/dQw4w9WgXcQ", true),
                ("https://WWW.YouTube.com/watch?v=dQw4w9WgXcQ", true),
                ("HTTPS://www.youtube.com/watch?v=dQw4w9WgXcQ", true),
                ("https://www.youtube.com:443/watch?v=dQw4w9WgXcQ", true),
                ("https://www.youtube.com/@channel/videos", true),
                ("https://www.youtube.com/watch?v=dQw4w9WgXcQ#t=10", true),
                ("https://soundcloud.com/a/b..c", true),
                ("https://soundcloud.com/ä/100%", true),
                ("https://notyoutube.com/watch?v=qwqwdqwd", false),
                ("http://www.youtube.com/watch?v=dQw4w9WgXcQ", false),
                ("http://www.youtube.com:443/", false),
                ("https://www.youtube.com:8443/", false),
                ("HTTP://127.0.0.1/", false),
                ("//www.youtube.com/", false),
                ("", false),
            ],
        );
        check("", &[("https://www.youtube.com/", false)]);
    }

    #[test]
    fn custom_whitelist() {
        check(
            CUSTOM,
            &[
                ("https://youtube.com/watch?v=dQw4w9WgXcQ", true),
                ("https://youtube.com", true),
                ("https://youtube.com?v=1", true),
                ("https://youtube.com.evil.com/", false),
                ("https://youtube.com@evil.com/", false),
                ("https://soundcloud.com/artist", true),
                ("https://soundcloud.com/artist/track", true),
                ("https://soundcloud.com/artist?x=1", true),
                ("https://soundcloud.com/artist2/track", false),
                ("https://soundcloud.com/Artist", false),
                ("https://www.youtube.com/watch?v=dQw4w9WgXcQ", true),
                ("https://www.youtube.com/playlist?list=x", false),
                ("https://example.com:8443/x", true),
                ("https://example.com/x", false),
                ("https://evil.com/", false),
                ("https://good.com/", false),
            ],
        );
    }

    #[test]
    fn bypass_attempts() {
        let refused = [
            // Credentials
            "https://www.youtube.com@evil.com/",
            "https://evil.com@www.youtube.com/",
            "https://www.youtube.com:443@evil.com/",
            "https://@www.youtube.com/",
            "https://www.youtube.com%40evil.com/",
            // Characters which parsers strip or treat like others
            r"https://www.youtube.com\@evil.com/",
            r"https://www.youtube.com\.evil.com/",
            r"https:\\www.youtube.com/",
            r"https://www.youtube.com/\evil.com",
            "https://www.youtube.com\t/",
            "https://www.you\ntube.com/",
            "ht\ttps://www.youtube.com/",
            "https://www.youtube.com/a b",
            "https://www.youtube.com/\u{a0}",
            "https://www.youtube.com/\0",
            " https://www.youtube.com/",
            "https://www.youtube.com/\n",
            // Slashes
            "https:/www.youtube.com/",
            "https:www.youtube.com/",
            "https:///www.youtube.com/",
            "https:////www.youtube.com/",
            "file://www.youtube.com/",
            "x:https://www.youtube.com/",
            // Hosts
            "https://www.youtube.com./",
            "https://www.youtube.com:/",
            "https://www.youtube.com:99999/",
            "https://www.youtube.com:443:443/",
            "https://www%2eyoutube.com/",
            "https://www.youtube\u{3002}com/", // ideographic full stop
            "https://www.you\u{ff54}ube.com/", // full-width
            "https://www.y\u{43e}utube.com/",  // Cyrillic
            "https://www.youtu\u{ad}be.com/",
            "https://[www.youtube.com]/",
            "https://evil.com#www.youtube.com/",
            "https://evil.com?https://www.youtube.com/",
            "https://evil.com/https://www.youtube.com/",
            // yt-dlp internals
            "https://www.youtube.com/#__youtubedl_smuggle=%7B%7D",
        ];
        check(EXAMPLE, &refused.map(|url| (url, false)));
    }

    #[test]
    fn restricted_entries_do_not_allow_other_videos() {
        check(
            "https://www.youtube.com/@allowed\nhttps://www.youtube.com/watch?v=ALLOWEDvid1\nhttps://youtube.com/watch",
            &[
                ("https://www.youtube.com/@allowed", true),
                ("https://www.youtube.com/@allowed/videos?si=x", true),
                ("https://www.youtube.com/@allowed#/watch?v=OTHERvideo1", false),
                (
                    "https://www.youtube.com/@allowed?v=OTHERvideo1&list=PLaaaaaaaaaaaaaa",
                    false,
                ),
                ("https://www.youtube.com/@allowed/videos?x&%76=OTHERvideo1", false),
                ("https://www.youtube.com/watch?v=ALLOWEDvid1#t=10", true),
                (
                    "https://www.youtube.com/watch?v=ALLOWEDvid1#/watch?v=OTHERvideo1",
                    false,
                ),
                ("https://youtube.com/watch?v=dQw4w9WgXcQ", true),
            ],
        );
    }

    #[test]
    fn traversal() {
        let refused = [
            "https://soundcloud.com/artist/../other",
            "https://soundcloud.com/artist/..",
            "https://soundcloud.com/artist/%2e%2e/other",
            "https://soundcloud.com/artist/.%2E/other",
            "https://soundcloud.com/artist/%2E./other",
            "https://soundcloud.com/artist/x%2f..%2fother",
            "https://soundcloud.com/artist/x%5c..%5cother",
            "https://soundcloud.com/artist/%252e%252e/other",
            "https://soundcloud.com/artist/..?x",
            "https://soundcloud.com/artist/..#x",
        ];
        check(CUSTOM, &refused.map(|url| (url, false)));
    }

    #[test]
    fn local_entries() {
        check(
            "http://127.0.0.1/\nhttp://[::1]:8000/",
            &[
                ("http://127.0.0.1/x", true),
                ("http://127.0.0.1:80/x", true),
                ("http://[::1]:8000/x", true),
                ("http://[::1]/x", false),
                // Only what's written counts
                ("http://2130706433/x", false),
                ("http://127.1/x", false),
            ],
        );
    }

    #[test]
    fn reload_counts_valid_entries() {
        let (_dir, whitelist) = load(CUSTOM);
        assert_eq!(whitelist.reload(), Ok(4));
    }

    #[test]
    fn other_encodings_only_affect_their_line() {
        let (_dir, whitelist) = load("");
        std::fs::write(
            &whitelist.path,
            b"# f\xfcr Musik\nhttps://youtu.be/\nhttps://example.com/\xfc/\n",
        )
        .unwrap();
        whitelist.reload().unwrap();
        assert!(whitelist.allows("https://youtu.be/dQw4w9WgXcQ"));
    }

    #[test]
    fn failed_reload_keeps_entries() {
        let (_dir, whitelist) = load(EXAMPLE);
        std::fs::remove_file(&whitelist.path).unwrap();
        assert!(whitelist.reload().is_err());
        assert!(whitelist.allows("https://youtu.be/x"));
        assert!(!whitelist.allows("https://evil.com/"));
    }

    #[test]
    fn missing_file_allows_nothing() {
        let whitelist = Whitelist::new("/nonexistent/whitelist.txt".into());
        assert!(whitelist.reload().is_err());
        assert!(!whitelist.allows("https://www.youtube.com/"));
    }

    #[test]
    fn valid_urls_are_never_refused_during_reload() {
        let (_dir, whitelist) = load(EXAMPLE);
        std::thread::scope(|scope| {
            let reloads = scope.spawn(|| (0..50).for_each(|_| assert_eq!(whitelist.reload(), Ok(3))));
            while !reloads.is_finished() {
                assert!(whitelist.allows("https://youtu.be/x"));
            }
        });
    }
}
