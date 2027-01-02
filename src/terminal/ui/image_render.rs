//! Inline terminal image rendering supporting:
//! - Kitty Graphics Protocol APC (`\x1b_Ga=T,f=100,...\x1b\\`) with automatic
//!   non-PNG (JPEG/GIF/WebP) transcoding to PNG,
//! - Kitty Unicode Placeholders (`U=1`, `U+10EEEE` + row/column diacritics) for
//!   scrolling Ratatui buffers & multiplexers,
//! - Unicode half-block (`▀`/`▄`) true-color fallback, and
//! - Plain badge (`[Image: <name> <W>x<H>]`) fallback.

use super::{fx::buffer_to_ansi_lines, safe};
use base64::Engine as _;
use builder_core::domain::image as core_image;
use image::ImageEncoder as _;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Style as RStyle};
use std::io::Cursor;
use std::sync::atomic::{AtomicU32, Ordering};

const KITTY_CHUNK_SIZE: usize = 4096;
/// More pixels than any preview has cells for.
const THUMBNAIL_SIDE: u32 = 256;
/// Kitty Graphics Protocol Unicode Placeholder sentinel character.
pub const KITTY_PLACEHOLDER: char = '\u{10EEEE}';

/// First 64 official Kitty Unicode Placeholder row/column combining diacritics
/// from the Kitty Graphics Protocol specification.
const KITTY_DIACRITICS: [char; 64] = [
    '\u{0305}', '\u{030D}', '\u{030E}', '\u{0310}', '\u{0312}', '\u{033D}', '\u{033E}', '\u{033F}',
    '\u{0346}', '\u{034A}', '\u{034B}', '\u{034C}', '\u{0350}', '\u{0351}', '\u{0352}', '\u{0357}',
    '\u{035B}', '\u{0363}', '\u{0364}', '\u{0365}', '\u{0366}', '\u{0367}', '\u{0368}', '\u{0369}',
    '\u{036A}', '\u{036B}', '\u{036C}', '\u{036D}', '\u{036E}', '\u{036F}', '\u{0483}', '\u{0484}',
    '\u{0485}', '\u{0486}', '\u{0487}', '\u{0592}', '\u{0593}', '\u{0594}', '\u{0595}', '\u{0597}',
    '\u{0598}', '\u{0599}', '\u{059C}', '\u{059D}', '\u{059E}', '\u{059F}', '\u{05A0}', '\u{05A1}',
    '\u{05A8}', '\u{05A9}', '\u{05AB}', '\u{05AC}', '\u{05AF}', '\u{05C4}', '\u{0610}', '\u{0611}',
    '\u{0612}', '\u{0613}', '\u{0614}', '\u{0615}', '\u{0616}', '\u{0617}', '\u{0657}', '\u{0658}',
];

static NEXT_IMAGE_ID: AtomicU32 = AtomicU32::new(1);

fn alloc_kitty_image_id() -> u32 {
    // Keep within 24-bit RGB range (1..=0x00FF_FFFF) so IDs encode cleanly in fg RGB.
    loop {
        let cur = NEXT_IMAGE_ID.fetch_add(1, Ordering::Relaxed);
        let id = (cur & 0x00FF_FFFF).max(1);
        if id != 0 {
            return id;
        }
    }
}

/// Active rendering protocol for an inline image preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageProtocol {
    Kitty,
    KittyUnicode,
    Halfblocks,
    PlainBadge,
}

/// Terminal image capability configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageCapabilities {
    pub protocol: ImageProtocol,
    pub plain: bool,
}

impl ImageCapabilities {
    pub fn detect(is_terminal: bool, plain: bool) -> Self {
        Self::detect_from_env(is_terminal, plain, |key| std::env::var(key).ok())
    }

    pub fn detect_from_env(
        is_terminal: bool,
        plain: bool,
        get: impl Fn(&str) -> Option<String>,
    ) -> Self {
        if plain
            || !is_terminal
            || get("TERM").is_some_and(|t| t == "dumb")
            || get("NO_COLOR").is_some()
        {
            return Self {
                protocol: ImageProtocol::PlainBadge,
                plain: true,
            };
        }
        let supports_kitty = get("KITTY_WINDOW_ID").is_some()
            || get("GHOSTTY_RESOURCES_DIR").is_some()
            || get("WEZTERM_EXECUTABLE").is_some()
            || get("TERM_PROGRAM")
                .is_some_and(|p| matches!(p.as_str(), "ghostty" | "WezTerm" | "kitty"));
        let in_mux = get("TMUX").is_some();
        Self {
            protocol: if supports_kitty && in_mux {
                ImageProtocol::KittyUnicode
            } else if supports_kitty {
                ImageProtocol::Kitty
            } else {
                ImageProtocol::Halfblocks
            },
            plain: false,
        }
    }

    pub const fn kitty() -> Self {
        Self {
            protocol: ImageProtocol::Kitty,
            plain: false,
        }
    }

    pub const fn kitty_unicode() -> Self {
        Self {
            protocol: ImageProtocol::KittyUnicode,
            plain: false,
        }
    }

    pub const fn halfblocks() -> Self {
        Self {
            protocol: ImageProtocol::Halfblocks,
            plain: false,
        }
    }

    pub const fn plain_badge() -> Self {
        Self {
            protocol: ImageProtocol::PlainBadge,
            plain: true,
        }
    }
}

/// Decoded image ready for inline Kitty APC, Kitty `U=1` Unicode placeholder,
/// half-block cell, or plain badge rendering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImagePreview {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub media_type: String,
    pub protocol: ImageProtocol,
    pub kitty_image_id: u32,
    /// PNG bytes (original when PNG, or transcoded from JPEG/GIF/WebP thumbnail)
    /// kept only when a Kitty Graphics protocol is active.
    png: Option<Vec<u8>>,
    thumbnail: Option<core_image::Thumbnail>,
}

impl ImagePreview {
    /// Validate and decode an image from encoded bytes (PNG/JPEG/GIF/WebP).
    /// Non-PNG images are automatically transcoded to PNG when Kitty Graphics
    /// is selected so `f=100` APC transmission works across all formats.
    pub fn from_bytes(
        name: &str,
        bytes: &[u8],
        capabilities: ImageCapabilities,
    ) -> Result<Self, String> {
        let media_type = core_image::ImageRef::validate(name, bytes)?;
        let (width, height) = core_image::dimensions(bytes)
            .ok_or_else(|| format!("Could not read dimensions of {}", safe(name)))?;

        let protocol = if capabilities.plain {
            ImageProtocol::PlainBadge
        } else {
            capabilities.protocol
        };
        let thumbnail = (protocol != ImageProtocol::PlainBadge)
            .then(|| core_image::thumbnail(bytes, THUMBNAIL_SIDE))
            .flatten();

        let wants_kitty = matches!(protocol, ImageProtocol::Kitty | ImageProtocol::KittyUnicode);
        let png = if wants_kitty {
            if media_type == "image/png" {
                Some(bytes.to_vec())
            } else {
                thumbnail.as_ref().and_then(transcode_thumbnail_to_png)
            }
        } else {
            None
        };

        Ok(Self {
            name: safe(name),
            width,
            height,
            media_type: media_type.to_owned(),
            protocol,
            kitty_image_id: alloc_kitty_image_id(),
            png,
            thumbnail,
        })
    }

    /// Plain-text badge fallback: `[Image: <name> <W>x<H>]`.
    pub fn plain_badge(&self) -> String {
        format!("[Image: {} {}x{}]", self.name, self.width, self.height)
    }

    /// Render a standalone inline preview string suitable for transcript/stderr
    /// emission (Kitty APC `_G`, Kitty `U=1` Unicode placeholder, Unicode
    /// half-blocks `▀`, or `[Image: <name> <W>x<H>]` plain badge fallback).
    pub fn render_inline_preview(&self, cols: u16, rows: u16) -> String {
        if self.protocol == ImageProtocol::PlainBadge || cols < 12 || rows < 1 {
            return format!("  {}", self.plain_badge());
        }
        if self.protocol == ImageProtocol::KittyUnicode
            && let Some((transmit, grid)) = self.render_kitty_unicode_placeholder(cols, rows)
        {
            return format!(
                "  ◆ {} ({}x{})\n{transmit}{grid}",
                self.name, self.width, self.height
            );
        }
        if self.protocol == ImageProtocol::Kitty
            && let Some(apc) = self.render_kitty_apc(cols, rows)
        {
            return format!("  ◆ {} ({}x{})\n{apc}", self.name, self.width, self.height);
        }
        if self.thumbnail.is_some() {
            let area = Rect::new(0, 0, cols, rows);
            let mut buf = Buffer::empty(area);
            self.paint_halfblocks(area, &mut buf);
            return buffer_to_ansi_lines(&buf, true)
                .into_iter()
                .map(|line| format!("  {line}"))
                .collect::<Vec<_>>()
                .join("\n");
        }
        format!("  {}", self.plain_badge())
    }

    /// Encode Kitty Graphics Protocol APC payload (`\x1b_Ga=T,f=100,...\x1b\\`).
    /// Supports PNG natively and transcoded JPEG/GIF/WebP via PNG encoding.
    pub fn render_kitty_apc(&self, cols: u16, rows: u16) -> Option<String> {
        let png = self.png.as_deref()?;
        Some(encode_kitty_chunks(
            png,
            &format!("a=T,f=100,c={cols},r={rows}"),
        ))
    }

    /// Encode a Kitty Graphics Protocol Unicode Placeholder (`U=1`) pair:
    /// `(transmit_apc, placeholder_grid_ansi)`.
    ///
    /// Transmits the PNG image once with `a=T,f=100,U=1,q=2,i=<id>,c=<cols>,r=<rows>`
    /// and emits a `rows × cols` grid of `U+10EEEE` cells carrying row/column
    /// combining diacritics with the 24-bit `image_id` encoded in foreground RGB.
    pub fn render_kitty_unicode_placeholder(
        &self,
        cols: u16,
        rows: u16,
    ) -> Option<(String, String)> {
        let png = self.png.as_deref()?;
        let cols = cols.min(KITTY_DIACRITICS.len() as u16).max(1);
        let rows = rows.min(KITTY_DIACRITICS.len() as u16).max(1);
        let id = self.kitty_image_id;
        let transmit =
            encode_kitty_chunks(png, &format!("a=T,f=100,U=1,q=2,i={id},c={cols},r={rows}"));
        let area = Rect::new(0, 0, cols, rows);
        let mut buf = Buffer::empty(area);
        self.paint_kitty_unicode_placeholders(area, &mut buf);
        let grid = buffer_to_ansi_lines(&buf, true)
            .into_iter()
            .map(|line| format!("  {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        Some((transmit, grid))
    }

    /// Paint Kitty Unicode Placeholder (`U+10EEEE` + row/col diacritics) cells
    /// into a Ratatui [`Buffer`] with 24-bit `image_id` encoded in foreground RGB.
    pub fn paint_kitty_unicode_placeholders(&self, area: Rect, buf: &mut Buffer) {
        let clipped = buf.area().intersection(area);
        if clipped.is_empty() {
            return;
        }
        let id = self.kitty_image_id;
        let fg = RColor::Rgb(
            ((id >> 16) & 0xFF) as u8,
            ((id >> 8) & 0xFF) as u8,
            (id & 0xFF) as u8,
        );
        let style = RStyle::default().fg(fg);
        let max_rows = usize::from(clipped.height).min(KITTY_DIACRITICS.len());
        let max_cols = usize::from(clipped.width).min(KITTY_DIACRITICS.len());
        for (row, &row_mark) in KITTY_DIACRITICS.iter().enumerate().take(max_rows) {
            for (col, &col_mark) in KITTY_DIACRITICS.iter().enumerate().take(max_cols) {
                if let Some(cell) = buf.cell_mut((clipped.x + col as u16, clipped.y + row as u16)) {
                    let mut sym = String::with_capacity(12);
                    sym.push(KITTY_PLACEHOLDER);
                    sym.push(row_mark);
                    if col == 0 {
                        sym.push(col_mark);
                    }
                    cell.set_symbol(&sym);
                    cell.set_style(style);
                }
            }
        }
    }

    /// Render the preview into a Ratatui [`Buffer`].
    pub fn render_to_buffer(&self, area: Rect, buf: &mut Buffer) {
        let clipped = buf.area().intersection(area);
        if clipped.is_empty() {
            return;
        }
        let badge_style = RStyle::default().fg(RColor::Rgb(125, 207, 255));
        if self.protocol == ImageProtocol::PlainBadge || clipped.width < 12 || clipped.height < 1 {
            buf.set_stringn(
                clipped.x,
                clipped.y,
                self.plain_badge(),
                usize::from(clipped.width),
                badge_style,
            );
            return;
        }

        if self.protocol == ImageProtocol::KittyUnicode && self.png.is_some() {
            self.paint_kitty_unicode_placeholders(clipped, buf);
            return;
        }

        if self.thumbnail.is_some() {
            self.paint_halfblocks(clipped, buf);
        } else {
            buf.set_stringn(
                clipped.x,
                clipped.y,
                self.plain_badge(),
                usize::from(clipped.width),
                badge_style,
            );
        }
    }

    fn paint_halfblocks(&self, area: Rect, buf: &mut Buffer) {
        let Some(picture) = &self.thumbnail else {
            return;
        };
        if area.is_empty() {
            return;
        }
        let (width, height) = (picture.width as usize, picture.height as usize);
        let cols = usize::from(area.width);
        let pixel_rows = usize::from(area.height) * 2;
        for row in 0..usize::from(area.height) {
            let py_top = (row * 2 * height) / pixel_rows;
            let py_bot = ((row * 2 + 1) * height) / pixel_rows;
            for col in 0..cols {
                let px = (col * width) / cols;
                let top = sample_rgb(&picture.rgba, width, px, py_top);
                let bot = sample_rgb(&picture.rgba, width, px, py_bot);
                if let Some(cell) = buf.cell_mut((area.x + col as u16, area.y + row as u16)) {
                    cell.set_char('▀');
                    cell.set_style(
                        RStyle::default()
                            .fg(RColor::Rgb(top.0, top.1, top.2))
                            .bg(RColor::Rgb(bot.0, bot.1, bot.2)),
                    );
                }
            }
        }
    }
}

fn encode_kitty_chunks(png: &[u8], first_header: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(png);
    if encoded.len() <= KITTY_CHUNK_SIZE {
        return format!("\x1b_G{first_header};{encoded}\x1b\\");
    }
    let mut out = String::new();
    let chunks: Vec<&[u8]> = encoded.as_bytes().chunks(KITTY_CHUNK_SIZE).collect();
    for (idx, chunk) in chunks.iter().enumerate() {
        let more = usize::from(idx + 1 < chunks.len());
        let payload = std::str::from_utf8(chunk).unwrap_or("");
        if idx == 0 {
            out.push_str(&format!("\x1b_G{first_header},m={more};{payload}\x1b\\"));
        } else {
            out.push_str(&format!("\x1b_Gm={more};{payload}\x1b\\"));
        }
    }
    out
}

/// Transcode a decoded RGBA [`core_image::Thumbnail`] (from JPEG/GIF/WebP) into
/// PNG bytes using the safe pure-Rust `image` PNG encoder so Kitty APC `f=100`
/// works uniformly across all supported formats.
fn transcode_thumbnail_to_png(thumb: &core_image::Thumbnail) -> Option<Vec<u8>> {
    if thumb.width == 0 || thumb.height == 0 {
        return None;
    }
    let expected = (thumb.width as usize)
        .checked_mul(thumb.height as usize)?
        .checked_mul(4)?;
    if thumb.rgba.len() != expected {
        return None;
    }
    let mut cursor = Cursor::new(Vec::new());
    let encoder = image::codecs::png::PngEncoder::new(&mut cursor);
    encoder
        .write_image(
            &thumb.rgba,
            thumb.width,
            thumb.height,
            image::ExtendedColorType::Rgba8,
        )
        .ok()?;
    Some(cursor.into_inner())
}

fn sample_rgb(rgba: &[u8], width: usize, x: usize, y: usize) -> (u8, u8, u8) {
    let idx = (y * width + x) * 4;
    if idx + 3 >= rgba.len() {
        return (11, 13, 18);
    }
    let a = u16::from(rgba[idx + 3]);
    if a == 255 {
        return (rgba[idx], rgba[idx + 1], rgba[idx + 2]);
    }
    // Composite over Obsidian background (#0b0d12).
    let bg = (11u16, 13u16, 18u16);
    let blend = |fg: u8, bgc: u16| -> u8 { ((u16::from(fg) * a + bgc * (255 - a)) / 255) as u8 };
    (
        blend(rgba[idx], bg.0),
        blend(rgba[idx + 1], bg.1),
        blend(rgba[idx + 2], bg.2),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_png_bytes(width: u32, height: u32) -> Vec<u8> {
        let img = image::RgbImage::from_fn(width, height, |x, y| {
            if y < height / 2 {
                image::Rgb([125, 207, 255]) // #7dcfff top half
            } else {
                image::Rgb([(x * 16) as u8, 211, 153]) // #xxd399 bottom half
            }
        });
        let mut cursor = Cursor::new(Vec::new());
        img.write_to(&mut cursor, image::ImageFormat::Png).unwrap();
        cursor.into_inner()
    }

    #[test]
    fn capability_detection_picks_kitty_unicode_halfblocks_or_plain_badge() {
        let env = |pairs: &[(&str, &str)]| {
            let owned: Vec<(String, String)> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            move |key: &str| owned.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
        };
        assert_eq!(
            ImageCapabilities::detect_from_env(true, false, env(&[("KITTY_WINDOW_ID", "1")]))
                .protocol,
            ImageProtocol::Kitty
        );
        assert_eq!(
            ImageCapabilities::detect_from_env(
                true,
                false,
                env(&[("KITTY_WINDOW_ID", "1"), ("TMUX", "/tmp/tmux-1000/default")])
            )
            .protocol,
            ImageProtocol::KittyUnicode
        );
        assert_eq!(
            ImageCapabilities::detect_from_env(
                true,
                false,
                env(&[("TERM_PROGRAM", "Apple_Terminal")])
            )
            .protocol,
            ImageProtocol::Halfblocks
        );
        assert_eq!(
            ImageCapabilities::detect_from_env(true, true, env(&[("KITTY_WINDOW_ID", "1")]))
                .protocol,
            ImageProtocol::PlainBadge
        );
        assert_eq!(
            ImageCapabilities::detect_from_env(false, false, env(&[("KITTY_WINDOW_ID", "1")]))
                .protocol,
            ImageProtocol::PlainBadge
        );
    }

    #[test]
    fn decodes_real_png_and_renders_kitty_apc_and_halfblock_and_plain_badge() {
        let png = sample_png_bytes(8, 4);

        let kitty =
            ImagePreview::from_bytes("diagram.png", &png, ImageCapabilities::kitty()).unwrap();
        assert_eq!((kitty.width, kitty.height), (8, 4));
        let apc = kitty.render_kitty_apc(24, 4).unwrap();
        assert!(apc.starts_with("\x1b_Ga=T,f=100,c=24,r=4;"), "{apc}");
        assert!(apc.ends_with("\x1b\\"), "{apc}");

        // Kitty Unicode placeholder (U=1) transmits with U=1,q=2,i=<id> and emits U+10EEEE grid.
        let unicode =
            ImagePreview::from_bytes("diagram.png", &png, ImageCapabilities::kitty_unicode())
                .unwrap();
        let (tx, grid) = unicode.render_kitty_unicode_placeholder(16, 2).unwrap();
        assert!(tx.contains("a=T,f=100,U=1,q=2,i="), "{tx}");
        assert!(grid.contains(KITTY_PLACEHOLDER), "{grid:?}");

        let half =
            ImagePreview::from_bytes("diagram.png", &png, ImageCapabilities::halfblocks()).unwrap();
        assert!(
            half.thumbnail.is_some() && half.png.is_none(),
            "only the small copy is kept"
        );
        let row_text = |buf: &Buffer, y: u16| -> String {
            let mut out = String::new();
            for x in buf.area().left()..buf.area().right() {
                if let Some(cell) = buf.cell((x, y)) {
                    out.push_str(cell.symbol());
                }
            }
            out.trim_end().to_owned()
        };

        let area = Rect::new(0, 0, 16, 2);
        let mut buf = Buffer::empty(area);
        half.render_to_buffer(area, &mut buf);
        let top_cell = buf.cell((0, 0)).unwrap();
        assert_eq!(top_cell.symbol(), "▀");
        assert_eq!(top_cell.style().fg, Some(RColor::Rgb(125, 207, 255)));
        let bot_cell = buf.cell((0, 1)).unwrap();
        assert_eq!(bot_cell.symbol(), "▀");
        assert_eq!(bot_cell.style().fg, Some(RColor::Rgb(0, 211, 153)));

        let mut narrow_buf = Buffer::empty(Rect::new(0, 0, 10, 2));
        half.render_to_buffer(Rect::new(0, 0, 10, 2), &mut narrow_buf);
        assert!(row_text(&narrow_buf, 0).starts_with("[Image:"));

        let plain = ImagePreview::from_bytes("diagram.png", &png, ImageCapabilities::plain_badge())
            .unwrap();
        let mut plain_buf = Buffer::empty(Rect::new(0, 0, 40, 1));
        plain.render_to_buffer(Rect::new(0, 0, 40, 1), &mut plain_buf);
        assert_eq!(row_text(&plain_buf, 0), "[Image: diagram.png 8x4]");
    }

    #[test]
    fn transcodes_non_png_thumbnail_to_png_for_kitty_apc() {
        let thumb = core_image::Thumbnail {
            width: 4,
            height: 2,
            rgba: vec![200u8; 4 * 2 * 4],
        };
        let png = transcode_thumbnail_to_png(&thumb).expect("transcoded PNG");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(core_image::dimensions(&png), Some((4, 2)));
    }
}
