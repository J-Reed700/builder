//! Inline terminal image rendering supporting Kitty Graphics Protocol APC
//! (`\x1b_Ga=T,f=100,...\x1b\\`), Unicode half-block (`▀`/`▄`) true-color
//! fallback, and plain badge (`[Image: <name> <W>x<H>]`) fallback.

use super::{fx::buffer_to_ansi_lines, safe};
use base64::Engine as _;
use builder_core::domain::image as core_image;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Style as RStyle};

const KITTY_CHUNK_SIZE: usize = 4096;
/// More pixels than any preview has cells for.
const THUMBNAIL_SIDE: u32 = 256;

/// Active rendering protocol for an inline image preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageProtocol {
    Kitty,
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
        Self {
            protocol: if supports_kitty {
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

/// Decoded image ready for inline Kitty APC, half-block cell, or plain badge
/// rendering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImagePreview {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub media_type: String,
    pub protocol: ImageProtocol,
    /// The file itself, kept only where Kitty graphics can show it.
    png: Option<Vec<u8>>,
    thumbnail: Option<core_image::Thumbnail>,
}

impl ImagePreview {
    /// Validate and decode an image from encoded bytes (PNG/JPEG/GIF/WebP).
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
        let png =
            (protocol == ImageProtocol::Kitty && media_type == "image/png").then(|| bytes.to_vec());
        let thumbnail = (protocol != ImageProtocol::PlainBadge)
            .then(|| core_image::thumbnail(bytes, THUMBNAIL_SIDE))
            .flatten();

        Ok(Self {
            name: safe(name),
            width,
            height,
            media_type: media_type.to_owned(),
            protocol,
            png,
            thumbnail,
        })
    }

    /// Plain-text badge fallback: `[Image: <name> <W>x<H>]`.
    pub fn plain_badge(&self) -> String {
        format!("[Image: {} {}x{}]", self.name, self.width, self.height)
    }

    /// Render a standalone inline preview string suitable for transcript/stderr
    /// emission (Kitty APC `_G` when supported, Unicode half-blocks `▀`, or
    /// `[Image: <name> <W>x<H>]` plain badge fallback).
    pub fn render_inline_preview(&self, cols: u16, rows: u16) -> String {
        if self.protocol == ImageProtocol::PlainBadge || cols < 12 || rows < 1 {
            return format!("  {}", self.plain_badge());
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
    /// Returns `None` if PNG bytes are unavailable.
    pub fn render_kitty_apc(&self, cols: u16, rows: u16) -> Option<String> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(self.png.as_deref()?);
        if encoded.len() <= KITTY_CHUNK_SIZE {
            return Some(format!("\x1b_Ga=T,f=100,c={cols},r={rows};{encoded}\x1b\\"));
        }
        let mut out = String::new();
        let chunks: Vec<&[u8]> = encoded.as_bytes().chunks(KITTY_CHUNK_SIZE).collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            let more = usize::from(idx + 1 < chunks.len());
            let payload = std::str::from_utf8(chunk).unwrap_or("");
            if idx == 0 {
                out.push_str(&format!(
                    "\x1b_Ga=T,f=100,c={cols},r={rows},m={more};{payload}\x1b\\"
                ));
            } else {
                out.push_str(&format!("\x1b_Gm={more};{payload}\x1b\\"));
            }
        }
        Some(out)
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
    use std::io::Cursor;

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
    fn capability_detection_picks_kitty_halfblocks_or_plain_badge() {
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
}
