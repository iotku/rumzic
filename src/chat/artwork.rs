//! Finds and shrinks cover art. All of this blocks.

use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::{self, FilterType};
use image::{DynamicImage, ImageReader, Rgb, RgbImage};
use lofty::config::ParseOptions;
use lofty::file::TaggedFileExt;
use lofty::picture::PictureType;
use lofty::probe::Probe;
use tracing::debug;

const MAX_WIDTH: u32 = 400;
const MAX_HEIGHT: u32 = 100;
const WEB_SIZE: u32 = 300;
const MIN_QUALITY: u8 = 30;
const MAX_QUALITY: u8 = 80;

const MAX_FILE_SIZE: u64 = 20 * 1024 * 1024;
const MAX_PIXELS: u64 = 6000 * 6000;

const IMG_START: &str = "<img src=\"data:image/jpeg;base64,";
const IMG_END: &str = "\" />";

/// The artwork embedded in a file, or else of an image next to it.
pub fn find_local(path: &Path) -> Result<DynamicImage> {
    match embedded(path) {
        Ok(image) => Ok(image),
        Err(error) => {
            debug!(path = %path.display(), error = format!("{error:#}"), "no embedded artwork");
            let cover = find_cover(path).context("no image next to the track")?;
            decode_file(&cover).with_context(|| format!("decoding {}", cover.display()))
        }
    }
}

fn embedded(path: &Path) -> Result<DynamicImage> {
    ensure!(path.is_file(), "not a file");
    let options = ParseOptions::new().read_properties(false);
    let file = Probe::open(path)?.options(options).guess_file_type()?.read()?;

    let mut pictures: Vec<_> = file.tags().iter().flat_map(|tag| tag.pictures()).collect();
    pictures.sort_by_key(|picture| picture.pic_type() != PictureType::CoverFront);
    let picture = pictures.first().context("no picture in tags")?;
    decode(picture.data())
}

/// Returns the path of an image next to `path`, preferring those named cover or folder.
fn find_cover(path: &Path) -> Option<PathBuf> {
    let directory = path.parent()?;
    let directory = if directory.as_os_str().is_empty() {
        Path::new(".")
    } else {
        directory
    };
    let mut names: Vec<_> = fs::read_dir(directory)
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.file_name()))
        .collect();
    names.sort();

    let mut first_image = None;
    for name in names {
        let lowercase = name.to_string_lossy().to_lowercase();
        if ![".jpg", ".jpeg", ".png"]
            .iter()
            .any(|extension| lowercase.ends_with(extension))
        {
            continue;
        }
        let image = directory.join(&name);
        if !image.is_file() {
            continue;
        }
        if lowercase.contains("cover") || lowercase.contains("folder") {
            return Some(image);
        }
        first_image.get_or_insert(image);
    }
    first_image
}

fn decode_file(path: &Path) -> Result<DynamicImage> {
    let mut data = Vec::new();
    File::open(path)?.take(MAX_FILE_SIZE + 1).read_to_end(&mut data)?;
    decode(&data)
}

fn decode(data: &[u8]) -> Result<DynamicImage> {
    ensure!(data.len() as u64 <= MAX_FILE_SIZE, "file is too large");
    let reader = || ImageReader::new(Cursor::new(data)).with_guessed_format();
    let (width, height) = reader()?.into_dimensions()?;
    ensure!(
        u64::from(width) * u64::from(height) <= MAX_PIXELS,
        "{width}x{height} pixels are too many"
    );
    Ok(reader()?.decode()?)
}

/// A JPEG for the web interface.
pub fn to_jpeg(image: &DynamicImage) -> Result<Vec<u8>> {
    ensure!(image.width() > 0 && image.height() > 0, "image is empty");
    let image = shrink(&flatten(image), WEB_SIZE, WEB_SIZE);
    best_jpeg(&image, usize::MAX)?.context("encoding failed")
}

/// Creates an `<img>` of at most `max_length` characters, in the best quality possible.
pub fn to_html(image: &DynamicImage, max_length: usize) -> Result<String> {
    ensure!(image.width() > 0 && image.height() > 0, "image is empty");
    let max_base64 = max_length.saturating_sub(IMG_START.len() + IMG_END.len());
    let max_bytes = max_base64 / 4 * 3;

    let image = flatten(image);
    for (max_width, max_height) in [(MAX_WIDTH, MAX_HEIGHT), (MAX_WIDTH / 2, MAX_HEIGHT / 2)] {
        if let Some(jpeg) = best_jpeg(&shrink(&image, max_width, max_height), max_bytes)? {
            return Ok(format!("{IMG_START}{}{IMG_END}", STANDARD.encode(jpeg)));
        }
    }
    bail!("image doesn't fit into {max_length} characters")
}

/// Puts transparent images on a white background, as JPEG doesn't support transparency.
fn flatten(image: &DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.to_rgb8();
    }
    let image = image.to_rgba8();
    RgbImage::from_fn(image.width(), image.height(), |x, y| {
        let [red, green, blue, alpha] = image.get_pixel(x, y).0;
        let alpha = u32::from(alpha);
        let blend = |color: u8| ((u32::from(color) * alpha + 255 * (255 - alpha)) / 255) as u8;
        Rgb([red, green, blue].map(blend))
    })
}

/// Makes an image fit while keeping its aspect ratio. Never enlarges it.
fn shrink(image: &RgbImage, max_width: u32, max_height: u32) -> RgbImage {
    let (width, height) = image.dimensions();
    let scale = (f64::from(max_width) / f64::from(width)).min(f64::from(max_height) / f64::from(height));
    if scale >= 1.0 {
        return image.clone();
    }
    let scaled = |size: u32| ((f64::from(size) * scale).round() as u32).max(1);
    imageops::resize(image, scaled(width), scaled(height), FilterType::CatmullRom)
}

/// Encodes an image with the highest quality which results in at most `max_bytes`, None if there is none.
fn best_jpeg(image: &RgbImage, max_bytes: usize) -> Result<Option<Vec<u8>>> {
    let mut best = None;
    let (mut low, mut high) = (MIN_QUALITY, MAX_QUALITY);
    while low <= high {
        let quality = low.midpoint(high);
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, quality).encode_image(image)?;
        if jpeg.len() <= max_bytes {
            best = Some(jpeg);
            low = quality + 1;
        } else {
            high = quality - 1;
        }
    }
    Ok(best)
}
