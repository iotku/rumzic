//! Downloads thumbnails.
//!
//! Their addresses come from the pages of whitelisted sites rather than the whitelist. So they can be anywhere on the
//! internet, but must not reach into the local network.

use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{Client, redirect};
use url::{Host, Url};

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REDIRECTS: usize = 5;
const MAX_BYTES: usize = 5 * 1024 * 1024;
const MAX_PIXELS: u64 = 4096 * 4096;
/// Enough for the largest image with 16 bits per channel
const MAX_DECODER_MEMORY: u64 = MAX_PIXELS * 8;

pub struct Downloader {
    /// None if there's no usable TLS setup, which shouldn't prevent the bot from playing music
    client: Option<Client>,
    allow_local: bool,
}

impl Downloader {
    /// `allow_local` permits addresses which aren't on the internet, and is meant for tests.
    pub fn new(allow_local: bool) -> Downloader {
        let client = build_client(allow_local)
            .inspect_err(|error| tracing::error!("thumbnails are unavailable: {error:?}"))
            .ok();
        Downloader { client, allow_local }
    }

    pub async fn fetch(&self, address: &str) -> anyhow::Result<DynamicImage> {
        let client = self.client.as_ref().context("no HTTP client")?;
        let url = Url::parse(address).context("invalid URL")?;
        check_url(&url, self.allow_local)?;

        let mut response = client.get(url).send().await?;
        ensure!(response.status().is_success(), "server returned {}", response.status());
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(data.len() + chunk.len() <= MAX_BYTES, "larger than {MAX_BYTES} bytes");
            data.extend_from_slice(&chunk);
        }

        tokio::task::spawn_blocking(move || decode(&data)).await?
    }
}

fn build_client(allow_local: bool) -> reqwest::Result<Client> {
    let redirects = redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        match check_url(attempt.url(), allow_local) {
            Ok(()) => attempt.follow(),
            Err(error) => attempt.error(error),
        }
    });
    Client::builder()
        .user_agent(concat!("rumzic/", env!("CARGO_PKG_VERSION")))
        .timeout(TIMEOUT)
        .redirect(redirects)
        .referer(false)
        // A proxy would resolve names itself, bypassing the checks
        .no_proxy()
        .dns_resolver(Arc::new(Resolver { allow_local }))
        .build()
}

/// Checks everything but names, whose addresses are checked by `Resolver`.
fn check_url(url: &Url, allow_local: bool) -> anyhow::Result<()> {
    ensure!(matches!(url.scheme(), "http" | "https"), "not an HTTP URL");
    let ip = match url.host() {
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
        Some(Host::Domain(_)) => return Ok(()),
        None => bail!("missing host"),
    };
    ensure!(allow_local || is_public(ip), "{ip} is not a public address");
    Ok(())
}

struct Resolver {
    allow_local: bool,
}

impl Resolve for Resolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_local = self.allow_local;
        Box::pin(async move {
            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|address| allow_local || is_public(address.ip()))
                .collect();
            if addresses.is_empty() {
                return Err(format!("{} has no public address", name.as_str()).into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a >= 224 // multicast, reserved and broadcast
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_documentation()
        || (a == 100 && b & 0xc0 == 64) // carrier-grade NAT
        || (a, b, c) == (192, 0, 0)
        || (a == 198 && b & 0xfe == 18)) // benchmarks
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    let embedded = |high: u16, low: u16| {
        let ([a, b], [c, d]) = (high.to_be_bytes(), low.to_be_bytes());
        is_public_v4(Ipv4Addr::new(a, b, c, d))
    };
    match segments {
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] => embedded(high, low), // NAT64
        [0x2002, high, low, ..] => embedded(high, low),               // 6to4
        // IPv4-mapped addresses connect to the IPv4 address
        [0, 0, 0, 0, 0, 0xffff, high, low] => embedded(high, low),
        // Teredo, documentation
        [0x2001, 0 | 0xdb8, ..] => false,
        // Everything else which has been assigned for global use
        [first, ..] => first & 0xe000 == 0x2000,
    }
}

fn decode(data: &[u8]) -> anyhow::Result<DynamicImage> {
    let open = || ImageReader::new(Cursor::new(data)).with_guessed_format();

    let reader = open()?;
    let format = reader.format();
    ensure!(
        matches!(format, Some(ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP)),
        "unsupported image format {format:?}"
    );
    let (width, height) = reader.into_dimensions()?;
    ensure!(
        u64::from(width) * u64::from(height) <= MAX_PIXELS,
        "image is too large: {width}x{height}"
    );

    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODER_MEMORY);
    let mut reader = open()?;
    reader.limits(limits);
    Ok(reader.decode()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn encoded(format: ImageFormat) -> Vec<u8> {
        let mut data = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(20, 10).write_to(&mut data, format).unwrap();
        data.into_inner()
    }

    /// A PNG which claims to have other dimensions, with a valid checksum.
    fn png_with_dimensions(width: u32, height: u32) -> Vec<u8> {
        let mut data = encoded(ImageFormat::Png);
        data[16..20].copy_from_slice(&width.to_be_bytes());
        data[20..24].copy_from_slice(&height.to_be_bytes());
        let mut crc = u32::MAX;
        for byte in &data[12..29] {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 * (crc & 1));
            }
        }
        data[29..33].copy_from_slice(&(!crc).to_be_bytes());
        data
    }

    fn respond(path: &str) -> (String, Vec<u8>) {
        let ok = |body: Vec<u8>| ("200 OK\r\n".to_owned(), body);
        let redirect = |to: &str| (format!("302 Found\r\nLocation: {to}\r\n"), Vec::new());
        match path {
            "/jpeg" => ok(encoded(ImageFormat::Jpeg)),
            "/png" => ok(encoded(ImageFormat::Png)),
            "/webp" => ok(encoded(ImageFormat::WebP)),
            "/huge" => ok(vec![0; MAX_BYTES + 1]),
            "/dimensions" => ok(png_with_dimensions(4097, 4096)),
            "/text" => ok(b"<html>".to_vec()),
            "/redirect" => redirect("/jpeg"),
            "/loop" => redirect("/loop"),
            "/file" => redirect("file:///etc/passwd"),
            _ => ("404 Not Found\r\n".to_owned(), encoded(ImageFormat::Jpeg)),
        }
    }

    /// Returns the server's port.
    async fn serve() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(stream.read_u8().await.unwrap());
                    }
                    let request = String::from_utf8(request).unwrap();
                    let (head, body) = respond(request.split(' ').nth(1).unwrap());
                    // No Content-Length, so only counting bytes can reveal the size
                    let head = format!("HTTP/1.1 {head}Connection: close\r\n\r\n");
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn downloads() {
        let port = serve().await;
        let downloader = Downloader::new(true);
        for path in ["jpeg", "png", "webp", "redirect"] {
            for host in ["127.0.0.1", "localhost"] {
                let image = downloader.fetch(&format!("http://{host}:{port}/{path}")).await;
                let image = image.unwrap_or_else(|error| panic!("{host} {path}: {error:?}"));
                assert_eq!((image.width(), image.height()), (20, 10), "{path}");
            }
        }
        for (path, expected) in [
            ("huge", "larger than"),
            ("dimensions", "too large: 4097x4096"),
            ("text", "unsupported image format"),
            ("missing", "404"),
            ("loop", "too many redirects"),
            ("file", "302"), // not even followed by reqwest
        ] {
            let error = downloader.fetch(&format!("http://127.0.0.1:{port}/{path}")).await;
            let error = format!("{:?}", error.unwrap_err());
            assert!(error.contains(expected), "{path}: {error}");
        }
    }

    #[tokio::test]
    async fn refuses_local_addresses() {
        let port = serve().await;
        let downloader = Downloader::new(false);
        for host in ["127.0.0.1", "localhost", "2130706433", "[::ffff:127.0.0.1]"] {
            let error = downloader.fetch(&format!("http://{host}:{port}/jpeg")).await;
            let error = format!("{:?}", error.unwrap_err());
            assert!(error.contains("public address"), "{host}: {error}");
        }
        assert!(downloader.fetch("file:///etc/passwd").await.is_err());
        assert!(downloader.fetch("NA").await.is_err());
    }

    /// The redirect policy uses `check_url` too, but can't be reached without a public server.
    #[test]
    fn public_addresses() {
        for ip in [
            "1.1.1.1",
            "142.250.1.1",
            "2606:4700::1111",
            "64:ff9b::101:101",
            "::ffff:1.1.1.1",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.1.1",
            "198.19.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2002:7f00:1::",
            "fc00::1",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn client_works_without_default_crypto_provider() {
        const NAME: &str = "ytdlp::thumbnail::tests::client_works_without_default_crypto_provider";
        const ALONE: &str = "RUMZIC_TEST_ALONE";

        // Other tests may install a provider for the whole process, so this needs one of its own
        if std::env::var_os(ALONE).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME])
                .env(ALONE, "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && text.contains("1 passed"), "{text}");
            return;
        }

        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
        build_client(false).unwrap();
    }
}
