//! Images a user sends to the model: the reference a message carries, format
//! detection from the bytes, the size caps and the token estimate. The bytes
//! themselves live in the session store as content-addressed blobs.
use super::protocol::Api;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{borrow::Cow, io::Cursor, io::Read, path::Path, sync::Arc};

/// The largest single image.
pub const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
/// The most image bytes one message carries.
pub const MAX_MESSAGE_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
/// The most images one message carries.
pub const MAX_MESSAGE_IMAGES: usize = 20;
/// The most images one request carries, newest first; older ones go as text.
pub const MAX_REQUEST_IMAGES: usize = 20;
/// The most image bytes one request carries.
pub const MAX_REQUEST_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;

/// The long side the models use: Anthropic scales anything larger down to it,
/// and OpenAI's 768 px short side is within it for any ordinary aspect ratio.
const FIT_LONG_SIDE: u32 = 1568;
/// The area the models use, in pixels (Anthropic's server-side resize).
const FIT_AREA: u64 = 1_150_000;
/// The longest side a picture may claim before it is refused undecoded.
const MAX_SIDE: u32 = 16384;
/// The most pixels a picture may claim before it is refused undecoded.
const MAX_PIXELS: u64 = 50_000_000;
/// The JPEG quality a shrunken JPEG is saved at.
const JPEG_QUALITY: u8 = 85;

/// What a picture of unknown size is estimated as: a large one.
const FALLBACK_SIDE: u32 = 1568;

/// A picture on a message: what the journal keeps. The bytes are a blob in
/// the session store, found by `hash`, and are loaded when a request is built.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageRef {
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub media_type: String,
    /// Length in bytes.
    pub bytes: u64,
    /// Lowercase hex SHA-256 of the bytes: the blob's key.
    pub hash: String,
    /// What the user called it, normally the file name.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// The bytes, on a reference just attached and on a message built for a
    /// request. Never serialized: the store keeps them as a blob.
    #[serde(skip)]
    pub data: Option<Arc<Vec<u8>>>,
}

/// Two references are equal when they name the same picture in the same way.
/// The bytes, present only on a message built for a request, are not part of
/// what a reference is.
impl PartialEq for ImageRef {
    fn eq(&self, other: &Self) -> bool {
        (
            &self.hash,
            self.bytes,
            &self.media_type,
            &self.name,
            self.width,
            self.height,
        ) == (
            &other.hash,
            other.bytes,
            &other.media_type,
            &other.name,
            other.width,
            other.height,
        )
    }
}

impl ImageRef {
    /// Check `data` is a supported image within the cap, and say which kind,
    /// without hashing it: the check a picture passes before it is shrunk or
    /// stored.
    pub fn validate(name: &str, data: &[u8]) -> Result<&'static str, String> {
        let media_type = media_type(data).ok_or_else(|| {
            format!("{name} is not a PNG, JPEG, GIF or WebP image (judged by its content)")
        })?;
        check_size(name, data.len() as u64)?;
        Ok(media_type)
    }

    /// Validate `data` as an image and return the reference for a message,
    /// carrying its bytes. A picture the models would shrink anyway is
    /// shrunk ([`fit_for_models`]), so the hash, size and dimensions are the
    /// kept bytes'. Every attachment comes through here, so a bad picture is
    /// refused when it is attached.
    ///
    /// Nothing is stored: the store keeps the bytes, once however many times
    /// the same picture is sent, in the transaction that appends the message
    /// carrying the reference, so a picture attached and never sent leaves
    /// nothing behind.
    pub fn attach(name: &str, data: &[u8]) -> Result<Self, String> {
        Self::validate(name, data)?;
        let data = fit_for_models(data)?;
        let mut image = Self::describe(name, &data)?;
        image.data = Some(Arc::new(data.into_owned()));
        Ok(image)
    }

    /// Check `data` is a supported image within the cap and describe it.
    pub fn describe(name: &str, data: &[u8]) -> Result<Self, String> {
        let media_type = Self::validate(name, data)?;
        let dims = dimensions(data);
        Ok(Self {
            media_type: media_type.into(),
            bytes: data.len() as u64,
            hash: format!("{:x}", Sha256::digest(data)),
            name: name.into(),
            width: dims.map(|d| d.0),
            height: dims.map(|d| d.1),
            data: None,
        })
    }

    /// The text that stands for this image where bytes cannot go.
    pub fn marker(&self) -> String {
        format!(
            "[image omitted: {} — this model does not accept images]",
            self.name
        )
    }

    /// The text that stands for this image when its bytes are missing or no
    /// longer match their hash.
    pub fn unavailable_marker(&self) -> String {
        format!("[image no longer stored: {}]", self.name)
    }

    /// The text that stands for this image when a request carries too many.
    pub fn omitted_marker(&self) -> String {
        format!("[earlier image omitted: {}]", self.name)
    }

    /// Estimated prompt tokens under `api`, from the pixel dimensions.
    pub fn estimated_tokens(&self, api: Api) -> usize {
        match (self.width, self.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => image_tokens(api, w, h),
            _ => image_tokens(api, FALLBACK_SIDE, FALLBACK_SIDE),
        }
    }

    /// `PNG 1024x768, 12 KiB` style summary for the transcript.
    pub fn summary(&self) -> String {
        let size = if self.bytes >= 1024 * 1024 {
            format!("{:.1} MiB", self.bytes as f64 / (1024.0 * 1024.0))
        } else {
            format!("{} KiB", self.bytes.div_ceil(1024))
        };
        match (self.width, self.height) {
            (Some(w), Some(h)) => format!("{}: {size}, {w}x{h}", self.name),
            _ => format!("{}: {size}", self.name),
        }
    }
}

/// `data` as it should be stored: unchanged when it already fits what the
/// models use (long side at most 1568 px and area at most 1,150,000 px), else
/// scaled down to fit, so the store and every request carry the pixels a model
/// reads and no more.
///
/// A picture that is shrunk is decoded and encoded again, which drops its
/// metadata (EXIF, GPS position, colour profile, text chunks) along with the
/// pixels it no longer needs. EXIF orientation is applied first, so a phone
/// photo is not stored sideways. A JPEG stays a JPEG (quality 85); a PNG, GIF
/// (its first frame) or WebP becomes a PNG. If the encoded result is not
/// smaller than `data`, `data` is kept as it is.
///
/// The size is read from the header first, and a picture that claims more than
/// 16384 px on a side or 50 million pixels is refused before anything is
/// decoded; the decoder is also given those limits. A picture whose header
/// cannot be read is kept as it is.
pub fn fit_for_models(data: &[u8]) -> Result<Cow<'_, [u8]>, String> {
    let Some((width, height)) = dimensions(data) else {
        return Ok(Cow::Borrowed(data));
    };
    let pixels = u64::from(width) * u64::from(height);
    if width > MAX_SIDE || height > MAX_SIDE || pixels > MAX_PIXELS {
        return Err(format!(
            "The image is {width}x{height} px; at most {MAX_SIDE} px on a side and {} megapixels are accepted",
            MAX_PIXELS / 1_000_000
        ));
    }
    if width.max(height) <= FIT_LONG_SIDE && pixels <= FIT_AREA {
        return Ok(Cow::Borrowed(data));
    }
    let shrunk = shrink(data).map_err(|e| format!("The image could not be read: {e}"))?;
    Ok(if shrunk.len() < data.len() {
        Cow::Owned(shrunk)
    } else {
        Cow::Borrowed(data)
    })
}

/// The picture turned the right way up, within the decoding limits.
fn decode(data: &[u8]) -> image::ImageResult<(image::DynamicImage, Option<image::ImageFormat>)> {
    use image::{ImageDecoder, ImageReader, Limits};
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(512 * MIB);
    let mut reader = ImageReader::new(Cursor::new(data)).with_guessed_format()?;
    reader.limits(limits);
    let format = reader.format();
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut picture = image::DynamicImage::from_decoder(decoder)?;
    picture.apply_orientation(orientation);
    Ok((picture, format))
}

/// A small copy of a picture, to draw in a terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    /// Four bytes a pixel, row by row.
    pub rgba: Vec<u8>,
}

/// `data` scaled to fit `side` pixels each way, or `None` when it cannot be
/// decoded or is larger than a message accepts.
pub fn thumbnail(data: &[u8], side: u32) -> Option<Thumbnail> {
    let (width, height) = dimensions(data)?;
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return None;
    }
    let (picture, _) = decode(data).ok()?;
    let small = if picture.width().max(picture.height()) > side {
        picture.thumbnail(side, side)
    } else {
        picture
    }
    .into_rgba8();
    Some(Thumbnail {
        width: small.width(),
        height: small.height(),
        rgba: small.into_raw(),
    })
}

fn shrink(data: &[u8]) -> image::ImageResult<Vec<u8>> {
    use image::{ImageFormat, imageops::FilterType};
    let (picture, format) = decode(data)?;
    let (w, h) = (f64::from(picture.width()), f64::from(picture.height()));
    let scale = (f64::from(FIT_LONG_SIDE) / w.max(h))
        .min((FIT_AREA as f64 / (w * h)).sqrt())
        .min(1.0);
    let side = |v: f64| ((v * scale).floor() as u32).max(1);
    let picture = picture.resize_exact(side(w), side(h), FilterType::Lanczos3);
    let mut out = Cursor::new(Vec::new());
    if format == Some(ImageFormat::Jpeg) {
        let rgb = image::DynamicImage::ImageRgb8(picture.to_rgb8());
        rgb.write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
            &mut out,
            JPEG_QUALITY,
        ))?;
    } else {
        use image::codecs::png::{CompressionType, FilterType as Filter, PngEncoder};
        picture.write_with_encoder(PngEncoder::new_with_quality(
            &mut out,
            CompressionType::Default,
            Filter::Adaptive,
        ))?;
    }
    Ok(out.into_inner())
}

/// What a `width` x `height` picture costs in prompt tokens under `api`.
/// Anthropic scales the long side to 1568 px and the area to about 1.15
/// megapixels, then charges `w*h/750` (1600 tokens at most). OpenAI, chat and
/// Responses alike, fit it into 2048 px and the short side to 768, and charge
/// 85 plus 170 per 512 px tile (high detail). Gemini charges 258 for a picture
/// up to 384 px on both sides and 258 per 768 px tile beyond that.
pub fn image_tokens(api: Api, width: u32, height: u32) -> usize {
    let (w, h) = (f64::from(width), f64::from(height));
    let shrink = |w: f64, h: f64, scale: f64| (w * scale.min(1.0), h * scale.min(1.0));
    let tokens = match api {
        Api::OpenAi | Api::OpenAiResponses => {
            let (w, h) = shrink(w, h, 2048.0 / w.max(h));
            let (w, h) = shrink(w, h, 768.0 / w.min(h));
            let tiles = (w / 512.0).ceil().max(1.0) * (h / 512.0).ceil().max(1.0);
            85.0 + 170.0 * tiles
        }
        Api::Gemini if w <= 384.0 && h <= 384.0 => 258.0,
        Api::Gemini => 258.0 * (w / 768.0).ceil() * (h / 768.0).ceil(),
        Api::Anthropic => {
            let (w, h) = shrink(w, h, 1568.0 / w.max(h));
            let (w, h) = shrink(w, h, (1_150_000.0 / (w * h)).sqrt());
            (w * h / 750.0).ceil()
        }
    };
    tokens as usize
}

/// An image's size against the per-image cap.
pub fn check_size(name: &str, bytes: u64) -> Result<(), String> {
    if bytes > MAX_IMAGE_BYTES {
        return Err(format!(
            "{name} is {} MiB; an image is limited to {} MiB",
            bytes.div_ceil(MIB),
            MAX_IMAGE_BYTES / MIB
        ));
    }
    Ok(())
}

/// The sizes of the images one message carries, against the message caps.
pub fn check_total(sizes: impl IntoIterator<Item = u64>) -> Result<(), String> {
    let (mut count, mut total) = (0usize, 0u64);
    for size in sizes {
        count += 1;
        total = total.saturating_add(size);
    }
    if count > MAX_MESSAGE_IMAGES {
        return Err(format!(
            "{count} images; a message is limited to {MAX_MESSAGE_IMAGES}"
        ));
    }
    if total > MAX_MESSAGE_IMAGE_BYTES {
        return Err(format!(
            "The images total {} MiB; a message is limited to {} MiB",
            total.div_ceil(MIB),
            MAX_MESSAGE_IMAGE_BYTES / MIB
        ));
    }
    Ok(())
}

/// Whether a file name ends in a supported image extension.
pub fn has_image_extension(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["png", "jpg", "jpeg", "gif", "webp"].contains(&e.to_ascii_lowercase().as_str())
    })
}

/// Read at most one image from `reader` (never more than the cap plus one
/// byte leaves it) and check it, by content, is one. `prefix` is what the
/// caller already read from it.
pub fn read_image(name: &str, prefix: &[u8], reader: impl Read) -> Result<Vec<u8>, String> {
    let mut data = prefix.to_vec();
    let room = (MAX_IMAGE_BYTES + 1).saturating_sub(data.len() as u64);
    reader
        .take(room)
        .read_to_end(&mut data)
        .map_err(|e| format!("Cannot read {name}: {e}"))?;
    ImageRef::validate(name, &data)?;
    Ok(data)
}

/// How many images, and how many bytes of them, a request may still carry.
/// Spend it newest first: `fits` says whether the next (older) one would, and
/// `spend` takes its share once it is really sent.
#[derive(Debug, Clone, Copy)]
pub struct RequestBudget {
    images: usize,
    bytes: u64,
}

impl Default for RequestBudget {
    fn default() -> Self {
        Self {
            images: MAX_REQUEST_IMAGES,
            bytes: MAX_REQUEST_IMAGE_BYTES,
        }
    }
}

impl RequestBudget {
    pub fn fits(&self, image: &ImageRef) -> bool {
        self.images > 0 && image.bytes <= self.bytes
    }

    pub fn spend(&mut self, image: &ImageRef) {
        self.images = self.images.saturating_sub(1);
        self.bytes = self.bytes.saturating_sub(image.bytes);
    }
}

/// How much of the start of a file `sniff` reads before it decides: enough
/// for the signature and the size header of every format but JPEG.
const SNIFF_BYTES: u64 = 64 * 1024;

/// The start of a file, enough to tell whether it is an image. PNG, GIF and
/// WebP give their size within their first bytes. A JPEG gives its size in
/// the frame header, which follows its EXIF, ICC and XMP segments and can be
/// any distance in, so a JPEG whose header has not appeared yet is read on,
/// up to the most an image may hold. Anything else stops at `SNIFF_BYTES`.
pub fn sniff(reader: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut head = Vec::new();
    reader.by_ref().take(SNIFF_BYTES).read_to_end(&mut head)?;
    while head.starts_with(&[0xFF, 0xD8, 0xFF])
        && (head.len() as u64) < MAX_IMAGE_BYTES
        && dimensions(&head).is_none()
    {
        let before = head.len();
        reader.by_ref().take(SNIFF_BYTES).read_to_end(&mut head)?;
        if head.len() == before {
            break;
        }
    }
    Ok(head)
}

/// The media type of an image, from its magic bytes and a header that gives
/// its size. Text that only begins `GIF89a` is not an image.
pub fn media_type(data: &[u8]) -> Option<&'static str> {
    let kind = signature(data)?;
    dimensions(data).map(|_| kind)
}

/// The media type `data`'s first bytes claim.
fn signature(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Whether `data` begins like a supported image.
pub fn looks_like_image(data: &[u8]) -> bool {
    media_type(data).is_some()
}

/// Pixel width and height read from the header, when it parses.
pub fn dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let be32 = |at: usize| Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?));
    let le16 = |at: usize| {
        Some(u32::from(u16::from_le_bytes(
            data.get(at..at + 2)?.try_into().ok()?,
        )))
    };
    let le24 = |at: usize| {
        let b = data.get(at..at + 3)?;
        Some(u32::from(b[0]) | u32::from(b[1]) << 8 | u32::from(b[2]) << 16)
    };
    let dims = match signature(data)? {
        "image/png" => {
            (data.get(12..16)? == b"IHDR").then_some(())?;
            (be32(16)?, be32(20)?)
        }
        "image/gif" => {
            // The screen descriptor, its colour table if it has one, and then
            // a block that starts an extension or an image, or ends the file:
            // the six letters alone can begin a text.
            let packed = *data.get(10)?;
            let table = if packed & 0x80 != 0 {
                3 << ((packed & 7) + 1)
            } else {
                0
            };
            matches!(data.get(13 + table)?, 0x21 | 0x2C | 0x3B).then_some(())?;
            (le16(6)?, le16(8)?)
        }
        "image/webp" => match data.get(12..16)? {
            b"VP8 " => (le16(26)? & 0x3fff, le16(28)? & 0x3fff),
            b"VP8L" => {
                let b = data.get(21..25)?;
                let (b0, b1, b2, b3) = (
                    u32::from(b[0]),
                    u32::from(b[1]),
                    u32::from(b[2]),
                    u32::from(b[3]),
                );
                (
                    1 + (b0 | (b1 & 0x3f) << 8),
                    1 + ((b1 >> 6) | b2 << 2 | (b3 & 0xf) << 10),
                )
            }
            b"VP8X" => (le24(24)? + 1, le24(27)? + 1),
            _ => return None,
        },
        _ => jpeg_dimensions(data)?,
    };
    (dims.0 > 0 && dims.1 > 0).then_some(dims)
}

fn jpeg_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2;
    loop {
        // Skip to the next marker.
        while *data.get(at)? != 0xFF {
            at += 1;
        }
        while *data.get(at)? == 0xFF {
            at += 1;
        }
        let marker = *data.get(at)?;
        at += 1;
        match marker {
            // Standalone markers carry no length.
            0x01 | 0xD0..=0xD8 => continue,
            0xD9 | 0xDA => return None,
            _ => {}
        }
        let length = usize::from(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?));
        if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let height = u16::from_be_bytes(data.get(at + 3..at + 5)?.try_into().ok()?);
            let width = u16::from_be_bytes(data.get(at + 5..at + 7)?.try_into().ok()?);
            return Some((u32::from(width), u32::from(height)));
        }
        at += length.max(2);
    }
}

/// The stored bytes of pictures, kept once each by content hash. The bytes
/// are stored with the message that first carries them; the journal holds
/// only the reference.
pub trait ImageRepository {
    /// The bytes behind a reference, checked against its length and SHA-256.
    /// `None` when the blob is missing (expired, or never stored) or does not
    /// match: the caller sends the image's text marker instead, so one lost
    /// blob never fails a request. A blob that is sent and was last used over
    /// a day ago is marked used now.
    fn image_data(&self, image: &ImageRef) -> anyhow::Result<Option<Vec<u8>>>;
    /// How many distinct images the store holds.
    fn image_count(&self) -> anyhow::Result<usize>;
    /// The number of stored images and the bytes they take.
    fn image_usage(&self) -> anyhow::Result<(usize, u64)>;
    /// Delete the images not used for `days` days and return how many went;
    /// 0 days keeps everything. Time since last use is the only rule: no
    /// message is read. When anything went, the freed space is given back so
    /// the bytes leave the store's files. Called once per process start by the
    /// code that knows the user's setting.
    fn expire_images(&mut self, days: u32) -> anyhow::Result<usize>;
    /// Delete the images last used before the Unix time `cutoff`, then give
    /// their space back as [`Self::expire_images`] does.
    fn expire_images_unused_since(&mut self, cutoff: i64) -> anyhow::Result<usize>;
}

/// Pictures for tests, here and in the store's: behind `test-support` so a
/// test elsewhere can draw the same screenshot-like image.
#[cfg(any(test, feature = "test-support"))]
pub mod fixtures {
    use std::io::Cursor;

    /// Blocks, thin lines and a dithered gradient, like a screenshot of an
    /// app: sharp edges and a little noise, so shrinking it really saves bytes.
    pub fn screenshot(width: u32, height: u32) -> image::RgbImage {
        image::RgbImage::from_fn(width, height, |x, y| {
            let block = ((x / 40) + (y / 30)) % 5;
            let line = y % 16 == 0 && x % 200 < 150;
            let noise = (x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503)).rotate_left(7) % 4;
            let v = if line { 20 } else { 120 + block as u8 * 10 };
            let slope = ((x + y) / 24 % 64) as u8;
            image::Rgb([v + slope, v / 2 + noise as u8 * 2, 200 - slope])
        })
    }

    pub fn encode(picture: &image::RgbImage, format: image::ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        picture.write_to(&mut out, format).unwrap();
        out.into_inner()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::fixtures::{encode, screenshot};
    use super::*;

    /// A 1x1... header-only PNG of the given size (the pixel data is absent).
    pub(crate) fn png(width: u32, height: u32) -> Vec<u8> {
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        data.extend(width.to_be_bytes());
        data.extend(height.to_be_bytes());
        data.extend([8, 6, 0, 0, 0]);
        data
    }

    #[test]
    fn a_reference_is_equal_to_itself_with_or_without_its_loaded_bytes() {
        let data = png(4, 3);
        let saved = ImageRef::describe("a.png", &data).unwrap();
        let loaded = ImageRef {
            data: Some(Arc::new(data)),
            ..saved.clone()
        };
        assert_eq!(saved, loaded);
        let other = ImageRef::describe("a.png", &png(4, 5)).unwrap();
        assert_ne!(saved, other);
        assert_ne!(loaded, other);
        assert_ne!(
            saved,
            ImageRef {
                name: "b.png".into(),
                ..saved.clone()
            }
        );
    }

    #[test]
    fn a_thumbnail_is_small_and_an_unreadable_or_huge_picture_has_none() {
        let jpeg = encode(&screenshot(600, 300), image::ImageFormat::Jpeg);
        let small = thumbnail(&jpeg, 64).unwrap();
        assert_eq!((small.width, small.height), (64, 32));
        assert_eq!(small.rgba.len(), 64 * 32 * 4);
        assert_eq!(thumbnail(&png(4, 3), 64), None, "no pixels");
        assert_eq!(thumbnail(&png(16_000, 16_000), 64), None, "too large");
    }

    fn gif(width: u16, height: u16) -> Vec<u8> {
        let mut data = b"GIF89a".to_vec();
        data.extend(width.to_le_bytes());
        data.extend(height.to_le_bytes());
        // No colour table, then the trailer.
        data.extend([0, 0, 0, 0x3B]);
        data
    }

    #[test]
    fn only_a_header_that_gives_a_size_makes_an_image() {
        let jpeg = [
            0xFF, 0xD8, 0xFF, 0xC0, 0, 11, 8, 0, 20, 0, 30, 3, 1, 0x11, 0,
        ];
        let webp = |chunk: &[u8; 4], body: &[u8]| {
            let mut data = b"RIFF\0\0\0\0WEBP".to_vec();
            data.extend(chunk);
            data.extend([0; 4]);
            data.extend(body);
            data
        };
        let mut vp8x = vec![0; 4];
        vp8x.extend([9, 0, 0, 19, 0, 0]);
        for (data, kind) in [
            (png(4, 3), "image/png"),
            (gif(4, 3), "image/gif"),
            (jpeg.to_vec(), "image/jpeg"),
            (webp(b"VP8X", &vp8x), "image/webp"),
        ] {
            assert_eq!(media_type(&data), Some(kind), "{kind}");
            assert!(looks_like_image(&data), "{kind}");
        }
        // Text that begins like a format is text, and so is a file cut short
        // before its size or one that claims none.
        for (data, what) in [
            (b"GIF89a is a graphics format".to_vec(), "text"),
            (b"GIF87a".to_vec(), "gif cut short"),
            (gif(0, 0), "gif with no size"),
            (png(4, 3)[..20].to_vec(), "png cut short"),
            (
                {
                    let mut d = png(4, 3);
                    d[12..16].copy_from_slice(b"IDAT");
                    d
                },
                "png without a header chunk",
            ),
            (
                {
                    let mut d = gif(4, 3);
                    d[13] = b'x';
                    d
                },
                "gif without a block",
            ),
            (png(0, 3), "png with no width"),
            (
                vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0],
                "jpeg with no frame header",
            ),
            (b"RIFF\0\0\0\0WEBP".to_vec(), "webp with no chunk"),
            (webp(b"VP8 ", &[0; 4]), "webp cut short"),
        ] {
            assert_eq!(media_type(&data), None, "{what}");
            assert!(!looks_like_image(&data), "{what}");
            assert!(ImageRef::describe("x", &data).is_err(), "{what}");
        }
    }

    #[test]
    fn a_jpeg_whose_size_follows_a_large_metadata_block_is_still_an_image() {
        // An APP1 segment (EXIF, XMP) of 60000 bytes, then the frame header.
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        jpeg.extend(60_000u16.to_be_bytes());
        jpeg.resize(4 + 60_000, 0);
        jpeg.extend([0xFF, 0xC0, 0, 11, 8, 0, 20, 0, 30, 3, 1, 0x11, 0]);
        let sniffed = sniff(&mut &jpeg[..]).unwrap();
        assert_eq!(media_type(&sniffed), Some("image/jpeg"));
        // Several of them put it beyond the first 64 KiB.
        let mut padded = vec![0xFF, 0xD8];
        for _ in 0..3 {
            padded.extend([0xFF, 0xE1]);
            padded.extend(60_000u16.to_be_bytes());
            padded.resize(padded.len() + 60_000 - 2, 0);
        }
        padded.extend(&jpeg[jpeg.len() - 13..]);
        assert!(padded.len() > 64 * 1024);
        let sniffed = sniff(&mut &padded[..]).unwrap();
        assert_eq!(dimensions(&sniffed), Some((30, 20)));
        assert_eq!(media_type(&sniffed), Some("image/jpeg"));
    }

    /// A reader that counts the bytes it hands out.
    struct Counting<R>(R, usize);

    impl<R: Read> Read for Counting<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.read(buf)?;
            self.1 += n;
            Ok(n)
        }
    }

    #[test]
    fn only_a_jpeg_still_looking_for_its_size_is_read_past_the_first_64_kib() {
        for (what, data, read) in [
            ("text", vec![b'a'; 1 << 20], 64 * 1024),
            (
                "png",
                png(4, 3).into_iter().chain(vec![0; 1 << 20]).collect(),
                64 * 1024,
            ),
            // A JPEG whose header never comes stops at what an image may hold.
            (
                "jpeg without a frame header",
                [vec![0xFF, 0xD8, 0xFF, 0xE1], vec![0; 8 << 20]].concat(),
                MAX_IMAGE_BYTES as usize,
            ),
        ] {
            let mut reader = Counting(&data[..], 0);
            let head = sniff(&mut reader).unwrap();
            assert_eq!((reader.1, head.len()), (read, read), "{what}");
        }
    }

    #[test]
    fn validate_judges_a_picture_as_describe_does() {
        let mut too_big = png(1, 1);
        too_big.resize(MAX_IMAGE_BYTES as usize + 1, 0);
        for data in [png(4, 3), gif(4, 3), b"hello".to_vec(), too_big] {
            let described = ImageRef::describe("x", &data);
            let validated = ImageRef::validate("x", &data);
            assert_eq!(
                described.as_ref().map(|i| i.media_type.as_str()),
                validated.as_ref().map(|t| *t)
            );
            assert_eq!(described.err(), validated.err());
        }
    }

    #[test]
    fn png_dimensions_and_estimate() {
        let image = ImageRef::describe("shot.png", &png(1000, 1000)).unwrap();
        assert_eq!(image.media_type, "image/png");
        assert_eq!((image.width, image.height), (Some(1000), Some(1000)));
        // 1000*1000/750, rounded up.
        assert_eq!(image.estimated_tokens(Api::Anthropic), 1334);
    }

    #[test]
    fn each_protocol_counts_a_picture_its_own_way() {
        // Anthropic: long side to 1568, area to ~1.15 MP: about 1600 at most.
        assert_eq!(image_tokens(Api::Anthropic, 1568, 1568), 1534);
        assert_eq!(image_tokens(Api::Anthropic, 8000, 8000), 1534);
        assert_eq!(image_tokens(Api::Anthropic, 200, 100), 27);
        // OpenAI: 2048 fit, short side 768, then 85 + 170 per 512 tile.
        assert_eq!(image_tokens(Api::OpenAi, 1024, 1024), 85 + 170 * 4);
        assert_eq!(image_tokens(Api::OpenAiResponses, 4096, 2048), 85 + 170 * 6);
        assert_eq!(image_tokens(Api::OpenAi, 512, 512), 85 + 170);
        // Gemini: 258 up to 384 px, 258 per 768 tile beyond.
        assert_eq!(image_tokens(Api::Gemini, 300, 384), 258);
        assert_eq!(image_tokens(Api::Gemini, 385, 100), 258);
        assert_eq!(image_tokens(Api::Gemini, 1536, 768), 258 * 2);
    }

    #[test]
    fn the_caps_live_here() {
        assert!(check_total([MAX_MESSAGE_IMAGE_BYTES]).is_ok());
        assert!(
            check_total([MAX_MESSAGE_IMAGE_BYTES, 1])
                .unwrap_err()
                .contains("limited to 20 MiB")
        );
        assert!(
            check_total(vec![1; MAX_MESSAGE_IMAGES + 1])
                .unwrap_err()
                .contains("limited to 20")
        );
        let image = |bytes| ImageRef {
            bytes,
            ..ImageRef::describe("a.png", &png(1, 1)).unwrap()
        };
        let mut budget = RequestBudget::default();
        let admit = |budget: &mut RequestBudget, image: &ImageRef| {
            let fits = budget.fits(image);
            if fits {
                budget.spend(image);
            }
            fits
        };
        assert!((0..MAX_REQUEST_IMAGES).all(|_| admit(&mut budget, &image(1))));
        assert!(!admit(&mut budget, &image(1)), "the twenty-first");
        let mut budget = RequestBudget::default();
        assert!(admit(&mut budget, &image(MAX_REQUEST_IMAGE_BYTES - 1)));
        assert!(!admit(&mut budget, &image(2)), "over the bytes");
        assert!(admit(&mut budget, &image(1)));
        let budget = RequestBudget::default();
        assert!(
            budget.fits(&image(1)) && budget.fits(&image(1)),
            "fits spends nothing"
        );
        assert!(has_image_extension(Path::new("x/A.JPeG")));
        assert!(!has_image_extension(Path::new("x/a.txt")));
        assert!(read_image("a.png", &[], &b"text"[..]).is_err());

        // `spend` saturates instead of underflowing even if called past the budget.
        let mut budget = RequestBudget::default();
        budget.spend(&image(MAX_REQUEST_IMAGE_BYTES + 1024));
        assert!(!budget.fits(&image(1)));
        for _ in 0..=MAX_REQUEST_IMAGES {
            budget.spend(&image(1));
        }
        assert!(!budget.fits(&image(0)));
    }

    #[test]
    fn unknown_dimensions_use_the_fallback() {
        let image = ImageRef {
            width: None,
            height: None,
            ..ImageRef::describe("x.gif", &gif(1, 1)).unwrap()
        };
        assert_eq!(
            image.estimated_tokens(Api::Anthropic),
            image_tokens(Api::Anthropic, FALLBACK_SIDE, FALLBACK_SIDE)
        );
    }

    #[test]
    fn format_comes_from_the_bytes() {
        assert!(ImageRef::describe("a.png", b"hello world").is_err());
        let jpeg = [
            0xFF, 0xD8, 0xFF, 0xC0, 0, 11, 8, 0, 20, 0, 30, 3, 1, 0x11, 0,
        ];
        assert_eq!(dimensions(&jpeg), Some((30, 20)));
        let big = vec![0u8; MAX_IMAGE_BYTES as usize + 1];
        let mut png_big = png(1, 1);
        png_big.extend(big);
        assert!(
            ImageRef::describe("a.png", &png_big)
                .unwrap_err()
                .contains("limited")
        );
    }

    fn size_of(data: &[u8]) -> (u32, u32) {
        let picture = image::load_from_memory(data).unwrap();
        (picture.width(), picture.height())
    }

    fn fits(width: u32, height: u32) -> bool {
        width.max(height) <= 1568 && u64::from(width) * u64::from(height) <= 1_150_000
    }

    #[test]
    fn a_picture_within_the_limits_is_stored_unchanged() {
        for data in [
            encode(&screenshot(1000, 1000), image::ImageFormat::Png),
            encode(&screenshot(1568, 700), image::ImageFormat::Jpeg),
            png(1568, 733),
        ] {
            assert!(matches!(fit_for_models(&data).unwrap(), Cow::Borrowed(_)));
        }
        // Unreadable header: kept as it is, not guessed at.
        let mut data = b"GIF89a".to_vec();
        data.extend([0; 4]);
        assert!(matches!(fit_for_models(&data).unwrap(), Cow::Borrowed(_)));
    }

    #[test]
    fn a_large_png_comes_out_within_both_limits_as_a_png_in_proportion() {
        let original = encode(&screenshot(3000, 2000), image::ImageFormat::Png);
        let fitted = fit_for_models(&original).unwrap();
        assert_eq!(media_type(&fitted), Some("image/png"));
        let (w, h) = size_of(&fitted);
        assert!(fits(w, h), "{w}x{h}");
        // 3:2 survives to within a pixel of rounding.
        assert!((f64::from(w) / f64::from(h) - 1.5).abs() < 0.01, "{w}x{h}");
        assert!(fitted.len() < original.len());
        eprintln!(
            "screenshot-like 3000x2000 PNG: {} bytes -> {} bytes ({w}x{h})",
            original.len(),
            fitted.len()
        );
    }

    #[test]
    fn a_tall_picture_is_held_to_the_area_limit_too() {
        // Long side 1500 fits, but 1500x1000 is 1.5 MP.
        let fitted = fit_for_models(&encode(&screenshot(1500, 1000), image::ImageFormat::Png))
            .unwrap()
            .into_owned();
        let (w, h) = size_of(&fitted);
        assert!(fits(w, h), "{w}x{h}");
    }

    #[test]
    fn a_large_jpeg_stays_a_jpeg_and_a_shrunk_gif_becomes_a_png() {
        let jpeg = encode(&screenshot(2000, 1200), image::ImageFormat::Jpeg);
        let fitted = fit_for_models(&jpeg).unwrap();
        assert_eq!(media_type(&fitted), Some("image/jpeg"));
        let (w, h) = size_of(&fitted);
        assert!(fits(w, h), "{w}x{h}");
        // A palette GIF is often smaller than any PNG of it, and then it is
        // kept; when it is shrunk, the first frame comes out as a PNG.
        let gif = encode(&screenshot(1700, 900), image::ImageFormat::Gif);
        let shrunk = shrink(&gif).unwrap();
        assert_eq!(media_type(&shrunk), Some("image/png"));
        let (w, h) = size_of(&shrunk);
        assert!(fits(w, h), "{w}x{h}");
    }

    /// `jpeg` with an EXIF block that says "orientation = `orientation`".
    fn with_orientation(jpeg: &[u8], orientation: u8) -> Vec<u8> {
        let mut exif = b"Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01".to_vec();
        exif.extend([0, orientation, 0, 0, 0, 0, 0, 0]);
        let mut out = jpeg[..2].to_vec();
        out.extend([0xFF, 0xE1]);
        out.extend((exif.len() as u16 + 2).to_be_bytes());
        out.extend(exif);
        out.extend(&jpeg[2..]);
        out
    }

    #[test]
    fn exif_orientation_is_applied_when_a_photo_is_shrunk() {
        let jpeg = encode(&screenshot(2000, 1000), image::ImageFormat::Jpeg);
        let upright = fit_for_models(&jpeg).unwrap();
        let (w, h) = size_of(&upright);
        assert!(w > h, "{w}x{h}");
        let turned = fit_for_models(&with_orientation(&jpeg, 6))
            .unwrap()
            .into_owned();
        let (tw, th) = size_of(&turned);
        assert!(th > tw, "{tw}x{th}");
        assert_eq!((tw, th), (h, w));
        assert!(fits(tw, th));
    }

    #[test]
    fn a_header_that_claims_an_absurd_size_is_refused_undecoded() {
        let error = fit_for_models(&png(100_000, 100_000)).unwrap_err();
        assert!(error.contains("100000x100000"), "{error}");
        // Within a side limit, but over 50 megapixels.
        assert!(fit_for_models(&png(10_000, 6_000)).is_err());
        assert!(fit_for_models(&png(16_385, 10)).is_err());
        // Over the shrink threshold with a truncated body: decoding fails
        // with a message instead of panicking.
        let error = fit_for_models(&png(4000, 3000)).unwrap_err();
        assert!(error.contains("could not be read"), "{error}");
    }

    #[test]
    fn the_token_estimate_follows_the_stored_dimensions() {
        let original = encode(&screenshot(3000, 2000), image::ImageFormat::Png);
        let fitted = fit_for_models(&original).unwrap();
        let (w, h) = size_of(&fitted);
        let image = ImageRef::describe("shot.png", &fitted).unwrap();
        assert_eq!((image.width, image.height), (Some(w), Some(h)));
        assert_eq!(
            image.estimated_tokens(Api::Anthropic),
            image_tokens(Api::Anthropic, w, h)
        );
        assert!(image.estimated_tokens(Api::OpenAi) <= image_tokens(Api::OpenAi, 3000, 2000));
    }
}
