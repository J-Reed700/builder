//! Images a user sends to the model: the reference a message carries, format
//! detection from the bytes, the size caps and the token estimate. The bytes
//! themselves live in the session store as content-addressed blobs.
use crate::config::Api;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{io::Read, path::Path, sync::Arc};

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
    /// The bytes, present only on a message built for a request. Never saved.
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
        format!("[image unavailable: {}]", self.name)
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
        self.images -= 1;
        self.bytes -= image.bytes;
    }
}

/// How much of the start of a file is enough to tell whether it is an image:
/// the size a JPEG gives follows its metadata blocks.
pub const SNIFF_BYTES: u64 = 64 * 1024;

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

#[cfg(test)]
mod tests {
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
}
