//! Inline terminal image rendering supporting Kitty Graphics Protocol APC
//! (`\x1b_Ga=T,f=100,...\x1b\\`), Unicode half-block (`▀`/`▄`) true-color
//! fallback, and plain badge (`[Image: <name> <W>x<H>]`) fallback.

use super::safe;
use super::viewport::{Buffer, CellColor, Rect, Style};
use builder_core::domain::image as core_image;

const KITTY_CHUNK_SIZE: usize = 4096;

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
    png_bytes: Option<Vec<u8>>,
    rgba_pixels: Option<Vec<u8>>,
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

        let mut png_bytes = None;
        let mut rgba_pixels = None;

        if media_type == "image/png" {
            png_bytes = Some(bytes.to_vec());
            if let Ok((w, h, rgba)) = decode_png_rgba(bytes)
                && w == width
                && h == height
            {
                rgba_pixels = Some(rgba);
            }
        }

        Ok(Self {
            name: safe(name),
            width,
            height,
            media_type: media_type.to_owned(),
            protocol: if capabilities.plain {
                ImageProtocol::PlainBadge
            } else {
                capabilities.protocol
            },
            png_bytes,
            rgba_pixels,
        })
    }

    /// Construct a preview from raw RGBA pixel data (useful when a caller or
    /// decoder already decoded pixels).
    pub fn from_rgba(
        name: &str,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        png_bytes: Option<Vec<u8>>,
        capabilities: ImageCapabilities,
    ) -> Result<Self, String> {
        let expected = usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "Image dimensions overflow".to_owned())?;
        if rgba.len() != expected {
            return Err(format!(
                "RGBA length mismatch: expected {expected}, got {}",
                rgba.len()
            ));
        }
        Ok(Self {
            name: safe(name),
            width,
            height,
            media_type: "image/png".to_owned(),
            protocol: if capabilities.plain {
                ImageProtocol::PlainBadge
            } else {
                capabilities.protocol
            },
            png_bytes,
            rgba_pixels: Some(rgba),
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
        if self.rgba_pixels.is_some() {
            let area = Rect::new(0, 0, cols, rows);
            let mut buf = Buffer::empty(area);
            self.paint_halfblocks(area, &mut buf);
            return buf
                .to_ansi_lines(true)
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
        let png = self.png_bytes.as_deref()?;
        let encoded = encode_base64(png);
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

    /// Render the preview into an inline viewport cell-grid [`Buffer`].
    pub fn render_to_buffer(&self, area: Rect, buf: &mut Buffer) {
        let clipped = buf.area.intersection(area);
        if clipped.is_empty() {
            return;
        }
        if self.protocol == ImageProtocol::PlainBadge || clipped.width < 12 || clipped.height < 1 {
            buf.set_string(
                clipped.x,
                clipped.y,
                &self.plain_badge(),
                Style::default().fg(CellColor::Rgb(125, 207, 255)),
            );
            return;
        }

        if self.protocol == ImageProtocol::Kitty && self.png_bytes.is_some() {
            let header = format!(
                "◆ {} ({}x{} · Kitty APC)",
                self.name, self.width, self.height
            );
            buf.set_string(
                clipped.x,
                clipped.y,
                &header,
                Style::default().fg(CellColor::Rgb(125, 207, 255)).bold(),
            );
            if clipped.height > 1 && self.rgba_pixels.is_some() {
                let sub = Rect::new(clipped.x, clipped.y + 1, clipped.width, clipped.height - 1);
                self.paint_halfblocks(sub, buf);
            }
            return;
        }

        if self.rgba_pixels.is_some() {
            self.paint_halfblocks(clipped, buf);
        } else {
            buf.set_string(
                clipped.x,
                clipped.y,
                &self.plain_badge(),
                Style::default().fg(CellColor::Rgb(125, 207, 255)),
            );
        }
    }

    fn paint_halfblocks(&self, area: Rect, buf: &mut Buffer) {
        let Some(rgba) = &self.rgba_pixels else {
            return;
        };
        if self.width == 0 || self.height == 0 || area.is_empty() {
            return;
        }
        let cols = usize::from(area.width);
        let pixel_rows = usize::from(area.height) * 2;
        for row in 0..usize::from(area.height) {
            let py_top = ((row * 2) * self.height as usize) / pixel_rows;
            let py_bot = ((row * 2 + 1) * self.height as usize) / pixel_rows;
            for col in 0..cols {
                let px = (col * self.width as usize) / cols;
                let top = sample_rgb(rgba, self.width as usize, px, py_top);
                let bot = sample_rgb(rgba, self.width as usize, px, py_bot);
                if let Some(cell) = buf.cell_mut(area.x + col as u16, area.y + row as u16) {
                    cell.set_char('▀');
                    cell.style = Style::default()
                        .fg(CellColor::Rgb(top.0, top.1, top.2))
                        .bg(CellColor::Rgb(bot.0, bot.1, bot.2));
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

/// Pure RFC 4648 base64 encoder.
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let triple = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Decode a standard 8-bit non-interlaced PNG into `(width, height, RGBA)`.
fn decode_png_rgba(data: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if !data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err("Not a PNG signature".into());
    }
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut bit_depth = 0u8;
    let mut color_type = 0u8;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut idat = Vec::new();

    while pos + 12 <= data.len() {
        let len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let kind = &data[pos + 4..pos + 8];
        let payload_start = pos + 8;
        let payload_end = payload_start
            .checked_add(len)
            .ok_or_else(|| "PNG chunk overflow".to_owned())?;
        if payload_end + 4 > data.len() {
            return Err("Truncated PNG chunk".into());
        }
        let chunk = &data[payload_start..payload_end];
        match kind {
            b"IHDR" if chunk.len() >= 13 => {
                width = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                height = u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
                bit_depth = chunk[8];
                color_type = chunk[9];
                if chunk[10] != 0 || chunk[11] != 0 || chunk[12] != 0 {
                    return Err("Unsupported PNG compression/filter/interlace".into());
                }
            }
            b"PLTE" => {
                for rgb in chunk.as_chunks::<3>().0 {
                    palette.push([rgb[0], rgb[1], rgb[2]]);
                }
            }
            b"IDAT" => idat.extend_from_slice(chunk),
            b"IEND" => break,
            _ => {}
        }
        pos = payload_end + 4;
    }

    if width == 0 || height == 0 || idat.is_empty() || bit_depth != 8 {
        return Err("Unsupported PNG layout".into());
    }
    let bpp = match color_type {
        0 | 3 => 1usize,
        2 => 3usize,
        4 => 2usize,
        6 => 4usize,
        _ => return Err("Unsupported PNG color type".into()),
    };

    let raw = inflate_zlib(&idat)?;
    let stride = (width as usize)
        .checked_mul(bpp)
        .ok_or_else(|| "PNG stride overflow".to_owned())?;
    let expected_raw = (height as usize)
        .checked_mul(stride + 1)
        .ok_or_else(|| "PNG size overflow".to_owned())?;
    if raw.len() < expected_raw {
        return Err("Truncated PNG scanlines".into());
    }

    let mut prev = vec![0u8; stride];
    let mut curr = vec![0u8; stride];
    let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);

    for row in 0..height as usize {
        let base = row * (stride + 1);
        let filter = raw[base];
        let src = &raw[base + 1..base + 1 + stride];
        for i in 0..stride {
            let a = if i >= bpp { curr[i - bpp] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            let recon = match filter {
                0 => src[i],
                1 => src[i].wrapping_add(a),
                2 => src[i].wrapping_add(b),
                3 => src[i].wrapping_add(((u16::from(a) + u16::from(b)) / 2) as u8),
                4 => src[i].wrapping_add(paeth(a, b, c)),
                _ => return Err("Unknown PNG filter".into()),
            };
            curr[i] = recon;
        }
        match color_type {
            0 => {
                for &g in &curr {
                    rgba.extend_from_slice(&[g, g, g, 255]);
                }
            }
            2 => {
                for rgb in curr.as_chunks::<3>().0 {
                    rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
                }
            }
            3 => {
                for &idx in &curr {
                    let [r, g, b] = palette.get(usize::from(idx)).copied().unwrap_or([0, 0, 0]);
                    rgba.extend_from_slice(&[r, g, b, 255]);
                }
            }
            4 => {
                for ga in curr.as_chunks::<2>().0 {
                    rgba.extend_from_slice(&[ga[0], ga[0], ga[0], ga[1]]);
                }
            }
            6 => rgba.extend_from_slice(&curr),
            _ => unreachable!(),
        }
        prev.copy_from_slice(&curr);
    }

    Ok((width, height, rgba))
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let a = i32::from(a);
    let b = i32::from(b);
    let c = i32::from(c);
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

fn inflate_zlib(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 6 {
        return Err("Truncated zlib stream".into());
    }
    if (data[0] & 0x0F) != 8 {
        return Err("Unsupported zlib compression method".into());
    }
    let fdict = (data[1] & 0x20) != 0;
    let start = if fdict { 6 } else { 2 };
    let mut reader = BitReader::new(&data[start..]);
    let mut out = Vec::new();
    loop {
        let bfinal = reader.read_bits(1)?;
        let btype = reader.read_bits(2)?;
        match btype {
            0 => {
                reader.align_byte();
                let len = reader.read_u16_le()?;
                let _nlen = reader.read_u16_le()?;
                reader.copy_bytes(usize::from(len), &mut out)?;
            }
            1 => {
                let (lit_tree, dist_tree) = fixed_trees();
                decode_huffman_block(&mut reader, &lit_tree, &dist_tree, &mut out)?;
            }
            2 => {
                let (lit_tree, dist_tree) = read_dynamic_trees(&mut reader)?;
                decode_huffman_block(&mut reader, &lit_tree, &dist_tree, &mut out)?;
            }
            _ => return Err("Invalid DEFLATE block type".into()),
        }
        if bfinal == 1 {
            break;
        }
    }
    Ok(out)
}

struct BitReader<'a> {
    bytes: &'a [u8],
    byte_pos: usize,
    bit_buf: u32,
    bit_count: u8,
}

impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            byte_pos: 0,
            bit_buf: 0,
            bit_count: 0,
        }
    }

    fn ensure(&mut self, n: u8) -> Result<(), String> {
        while self.bit_count < n {
            let b = *self
                .bytes
                .get(self.byte_pos)
                .ok_or_else(|| "Unexpected EOF in DEFLATE stream".to_owned())?;
            self.byte_pos += 1;
            self.bit_buf |= u32::from(b) << self.bit_count;
            self.bit_count += 8;
        }
        Ok(())
    }

    fn read_bits(&mut self, n: u8) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        self.ensure(n)?;
        let val = self.bit_buf & ((1u32 << n) - 1);
        self.bit_buf >>= n;
        self.bit_count -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop = self.bit_count % 8;
        self.bit_buf >>= drop;
        self.bit_count -= drop;
    }

    fn read_u16_le(&mut self) -> Result<u16, String> {
        let lo = self.read_bits(8)? as u16;
        let hi = self.read_bits(8)? as u16;
        Ok(lo | (hi << 8))
    }

    fn copy_bytes(&mut self, len: usize, out: &mut Vec<u8>) -> Result<(), String> {
        for _ in 0..len {
            out.push(self.read_bits(8)? as u8);
        }
        Ok(())
    }
}

struct HuffTree {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl HuffTree {
    fn from_lengths(lengths: &[u8]) -> Result<Self, String> {
        let mut counts = [0u16; 16];
        for &len in lengths {
            if len > 0 {
                if usize::from(len) >= counts.len() {
                    return Err("Huffman code length overflow".into());
                }
                counts[usize::from(len)] += 1;
            }
        }
        let mut offsets = [0u16; 16];
        let mut total = 0u16;
        for bits in 1..=15 {
            offsets[bits] = total;
            total += counts[bits];
        }
        let mut symbols = vec![0u16; usize::from(total)];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 0 {
                let idx = usize::from(offsets[usize::from(len)]);
                offsets[usize::from(len)] += 1;
                symbols[idx] = sym as u16;
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16, String> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..=15 {
            code |= reader.read_bits(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                let sym_idx = (index + (code - first)) as usize;
                return self
                    .symbols
                    .get(sym_idx)
                    .copied()
                    .ok_or_else(|| "Invalid Huffman symbol".to_owned());
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err("Invalid Huffman code".into())
    }
}

fn fixed_trees() -> (HuffTree, HuffTree) {
    let mut lit_lengths = vec![0u8; 288];
    lit_lengths[0..144].fill(8);
    lit_lengths[144..256].fill(9);
    lit_lengths[256..280].fill(7);
    lit_lengths[280..288].fill(8);
    let dist_lengths = vec![5u8; 32];
    (
        HuffTree::from_lengths(&lit_lengths).expect("static tree"),
        HuffTree::from_lengths(&dist_lengths).expect("static tree"),
    )
}

fn read_dynamic_trees(reader: &mut BitReader<'_>) -> Result<(HuffTree, HuffTree), String> {
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let hlit = reader.read_bits(5)? as usize + 257;
    let hdist = reader.read_bits(5)? as usize + 1;
    let hclen = reader.read_bits(4)? as usize + 4;

    let mut cl_lengths = [0u8; 19];
    for i in 0..hclen {
        cl_lengths[ORDER[i]] = reader.read_bits(3)? as u8;
    }
    let cl_tree = HuffTree::from_lengths(&cl_lengths)?;

    let total = hlit + hdist;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = cl_tree.decode(reader)?;
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let prev = *lengths
                    .last()
                    .ok_or_else(|| "Invalid repeat code 16".to_owned())?;
                let repeat = reader.read_bits(2)? as usize + 3;
                lengths.resize(lengths.len() + repeat, prev);
            }
            17 => {
                let repeat = reader.read_bits(3)? as usize + 3;
                lengths.resize(lengths.len() + repeat, 0);
            }
            18 => {
                let repeat = reader.read_bits(7)? as usize + 11;
                lengths.resize(lengths.len() + repeat, 0);
            }
            _ => return Err("Invalid code length symbol".into()),
        }
    }
    if lengths.len() != total {
        return Err("Oversized Huffman length table".into());
    }
    Ok((
        HuffTree::from_lengths(&lengths[..hlit])?,
        HuffTree::from_lengths(&lengths[hlit..])?,
    ))
}

fn decode_huffman_block(
    reader: &mut BitReader<'_>,
    lit_tree: &HuffTree,
    dist_tree: &HuffTree,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    const LEN_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];

    loop {
        let sym = lit_tree.decode(reader)?;
        match sym {
            0..=255 => out.push(sym as u8),
            256 => break,
            257..=285 => {
                let idx = usize::from(sym - 257);
                let len = usize::from(LEN_BASE[idx]) + reader.read_bits(LEN_EXTRA[idx])? as usize;
                let dist_sym = usize::from(dist_tree.decode(reader)?);
                if dist_sym >= DIST_BASE.len() {
                    return Err("Invalid distance code".into());
                }
                let dist = usize::from(DIST_BASE[dist_sym])
                    + reader.read_bits(DIST_EXTRA[dist_sym])? as usize;
                if dist == 0 || dist > out.len() {
                    return Err("Invalid back-reference distance".into());
                }
                for _ in 0..len {
                    let b = out[out.len() - dist];
                    out.push(b);
                }
            }
            _ => return Err("Invalid literal/length symbol".into()),
        }
    }
    Ok(())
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
            half.rgba_pixels.is_some(),
            "PNG should decode to RGBA pixels"
        );
        let area = Rect::new(0, 0, 16, 2);
        let mut buf = Buffer::empty(area);
        half.render_to_buffer(area, &mut buf);
        let top_cell = buf.cell(0, 0).unwrap();
        assert_eq!(top_cell.symbol, "▀");
        assert_eq!(top_cell.style.fg, Some(CellColor::Rgb(125, 207, 255)));
        let bot_cell = buf.cell(0, 1).unwrap();
        assert_eq!(bot_cell.symbol, "▀");
        assert_eq!(bot_cell.style.fg, Some(CellColor::Rgb(0, 211, 153)));

        let mut narrow_buf = Buffer::empty(Rect::new(0, 0, 10, 2));
        half.render_to_buffer(Rect::new(0, 0, 10, 2), &mut narrow_buf);
        assert!(narrow_buf.row_text(0).starts_with("[Image:"));

        let plain = ImagePreview::from_bytes("diagram.png", &png, ImageCapabilities::plain_badge())
            .unwrap();
        let mut plain_buf = Buffer::empty(Rect::new(0, 0, 40, 1));
        plain.render_to_buffer(Rect::new(0, 0, 40, 1), &mut plain_buf);
        assert_eq!(plain_buf.row_text(0), "[Image: diagram.png 8x4]");
    }
}
