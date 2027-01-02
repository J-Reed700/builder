//! Build script embedding every static asset under `../../remote/web` with
//! deterministic content ETags and pre-compressed RFC 1952 gzip payloads for
//! compressible text assets. Uses only the Rust standard library so no extra
//! dependencies are required.

use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

const MIN_GZIP_BYTES: usize = 256;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let web_dir = manifest_dir.join("../../remote/web");
    println!("cargo:rerun-if-changed={}", web_dir.display());

    let mut entries = Vec::new();
    collect_files(&web_dir, "/", &mut entries);
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let generated = out_dir.join("web_assets.rs");
    let mut out = fs::File::create(&generated).expect("create generated web_assets.rs");

    writeln!(
        out,
        "/// All static web client assets embedded from `remote/web/`."
    )
    .unwrap();
    writeln!(out, "pub const WEB_ASSETS: &[WebAsset] = &[").unwrap();

    let mut text_entries = Vec::new();

    for (index, (route, file_path)) in entries.iter().enumerate() {
        let raw = fs::read(file_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", file_path.display()));
        let content_type = content_type_for(route);
        let immutable = is_immutable_path(route);
        let etag = format!("\"{}\"", fnv1a_128_hex(&raw));

        let gzip_expr = if should_gzip(route) && raw.len() >= MIN_GZIP_BYTES {
            let compressed = gzip_compress(&raw);
            if compressed.len() < raw.len() {
                let gz_name = format!("asset_{index}.gz");
                let gz_path = out_dir.join(&gz_name);
                fs::write(&gz_path, &compressed).expect("write compressed asset");
                format!("Some(include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{gz_name}\")))")
            } else {
                "None".to_owned()
            }
        } else {
            "None".to_owned()
        };

        let rel_path = file_path
            .strip_prefix(&web_dir)
            .expect("asset inside remote/web")
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let include_target =
            format!("concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../../remote/web/{rel_path}\")");
        writeln!(out, "    WebAsset {{").unwrap();
        writeln!(out, "        path: {route:?},").unwrap();
        writeln!(out, "        content_type: {content_type:?},").unwrap();
        writeln!(out, "        body: include_bytes!({include_target}),").unwrap();
        writeln!(out, "        gzip: {gzip_expr},").unwrap();
        writeln!(out, "        etag: {etag:?},").unwrap();
        writeln!(out, "        immutable: {immutable},").unwrap();
        writeln!(out, "    }},").unwrap();

        if content_type.starts_with("text/") && std::str::from_utf8(&raw).is_ok() {
            text_entries.push((route.clone(), content_type, include_target));
        }
    }
    writeln!(out, "];\n").unwrap();

    writeln!(
        out,
        "/// UTF-8 text files of the web client, retained for backwards compatibility."
    )
    .unwrap();
    writeln!(out, "pub const WEB_CLIENT: &[(&str, &str, &str)] = &[").unwrap();
    for (route, content_type, include_target) in text_entries {
        writeln!(
            out,
            "    ({route:?}, {content_type:?}, include_str!({include_target})),"
        )
        .unwrap();
    }
    writeln!(out, "];").unwrap();
}

fn collect_files(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) {
    let mut read: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("failed to read directory {}: {err}", dir.display()))
        .map(|entry| entry.expect("read_dir entry"))
        .collect();
    read.sort_by_key(|entry| entry.file_name());

    for entry in read {
        let path = entry.path();
        let name = entry
            .file_name()
            .into_string()
            .unwrap_or_else(|_| panic!("non-UTF-8 file name in {}", dir.display()));
        if name.starts_with('.') {
            continue;
        }
        println!("cargo:rerun-if-changed={}", path.display());
        let file_type = entry.file_type().expect("file_type");
        if file_type.is_dir() {
            collect_files(&path, &format!("{prefix}{name}/"), out);
        } else if file_type.is_file() {
            let route = if prefix == "/" && name == "index.html" {
                "/".to_owned()
            } else {
                format!("{prefix}{name}")
            };
            out.push((route, path));
        }
    }
}

fn is_immutable_path(path: &str) -> bool {
    path.starts_with("/assets/") || path.starts_with("/fonts/")
}

fn content_type_for(path: &str) -> &'static str {
    if path == "/" || path.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if path.ends_with(".js") || path.ends_with(".mjs") {
        "text/javascript; charset=utf-8"
    } else if path.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if path.ends_with(".woff2") {
        "font/woff2"
    } else if path.ends_with(".woff") {
        "font/woff"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".json") || path.ends_with(".map") {
        "application/json; charset=utf-8"
    } else if path.ends_with(".ico") {
        "image/x-icon"
    } else if path.ends_with(".webp") {
        "image/webp"
    } else if path.ends_with(".txt") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

fn should_gzip(path: &str) -> bool {
    path == "/"
        || path.ends_with(".html")
        || path.ends_with(".js")
        || path.ends_with(".mjs")
        || path.ends_with(".css")
        || path.ends_with(".svg")
        || path.ends_with(".json")
        || path.ends_with(".txt")
}

/// Deterministic 128-bit FNV-1a digest rendered as 32 lowercase hex digits.
fn fnv1a_128_hex(data: &[u8]) -> String {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET_BASIS;
    for &byte in data {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:032x}")
}

// ----------------------------------------------------------------------------
// Pure-Rust RFC 1951 (LZ77 + Fixed Huffman DEFLATE) & RFC 1952 GZIP encoder
// ----------------------------------------------------------------------------

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

struct BitWriter {
    out: Vec<u8>,
    buf: u64,
    bits: u8,
}

impl BitWriter {
    fn new(capacity: usize) -> Self {
        Self {
            out: Vec::with_capacity(capacity),
            buf: 0,
            bits: 0,
        }
    }

    fn write_bits(&mut self, value: u32, count: u8) {
        self.buf |= u64::from(value) << self.bits;
        self.bits += count;
        while self.bits >= 8 {
            self.out.push((self.buf & 0xFF) as u8);
            self.buf >>= 8;
            self.bits -= 8;
        }
    }

    fn write_huffman(&mut self, code: u16, bits: u8) {
        let reversed = code.reverse_bits() >> (16 - bits);
        self.write_bits(u32::from(reversed), bits);
    }

    fn write_litlen(&mut self, sym: u16) {
        match sym {
            0..=143 => self.write_huffman(0x30 + sym, 8),
            144..=255 => self.write_huffman(0x190 + (sym - 144), 9),
            256..=279 => self.write_huffman(sym - 256, 7),
            280..=287 => self.write_huffman(0xC0 + (sym - 280), 8),
            _ => unreachable!("invalid DEFLATE literal/length symbol"),
        }
    }

    fn finish_byte(&mut self) {
        if self.bits > 0 {
            self.out.push((self.buf & 0xFF) as u8);
            self.buf = 0;
            self.bits = 0;
        }
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn emit_length(writer: &mut BitWriter, len: usize) {
    if len == 258 {
        writer.write_litlen(285);
        return;
    }
    let len = len as u16;
    let idx = LEN_BASE
        .partition_point(|&base| base <= len)
        .saturating_sub(1)
        .min(27);
    writer.write_litlen(257 + idx as u16);
    let extra = LEN_EXTRA[idx];
    if extra > 0 {
        writer.write_bits(u32::from(len - LEN_BASE[idx]), extra);
    }
}

fn emit_distance(writer: &mut BitWriter, dist: usize) {
    let dist = dist as u16;
    let idx = DIST_BASE
        .partition_point(|&base| base <= dist)
        .saturating_sub(1);
    writer.write_huffman(idx as u16, 5);
    let extra = DIST_EXTRA[idx];
    if extra > 0 {
        writer.write_bits(u32::from(dist - DIST_BASE[idx]), extra);
    }
}

fn hash3(data: &[u8], pos: usize) -> usize {
    let v =
        (u32::from(data[pos]) << 16) | (u32::from(data[pos + 1]) << 8) | u32::from(data[pos + 2]);
    ((v.wrapping_mul(0x1E35_A7BD)) >> 17) as usize & 0x7FFF
}

fn gzip_compress(input: &[u8]) -> Vec<u8> {
    const WINDOW: usize = 32_768;
    const HASH_SIZE: usize = 32_768;
    const MAX_MATCH: usize = 258;
    const MAX_CHAIN: usize = 24;
    const NO_POS: u32 = u32::MAX;

    let mut writer = BitWriter::new(input.len() / 2 + 32);
    // RFC 1952 GZIP header: ID1, ID2, CM=deflate, FLG=0, MTIME=0, XFL=0, OS=255
    writer
        .out
        .extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff]);
    // RFC 1951 final block, fixed Huffman codes
    writer.write_bits(1, 1);
    writer.write_bits(1, 2);

    let mut head = vec![NO_POS; HASH_SIZE];
    let mut prev = vec![NO_POS; WINDOW];
    let mut pos = 0usize;
    let len = input.len();

    while pos < len {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;

        if pos + 3 <= len {
            let h = hash3(input, pos);
            let mut candidate = head[h];
            prev[pos & (WINDOW - 1)] = candidate;
            head[h] = pos as u32;

            let min_pos = pos.saturating_sub(WINDOW);
            let max_len = (len - pos).min(MAX_MATCH);
            let mut steps = 0usize;
            while candidate != NO_POS && steps < MAX_CHAIN {
                let cpos = candidate as usize;
                if cpos < min_pos || cpos >= pos {
                    break;
                }
                if input[cpos] == input[pos]
                    && input[cpos + 1] == input[pos + 1]
                    && input[cpos + 2] == input[pos + 2]
                {
                    let mut m = 3usize;
                    while m < max_len && input[cpos + m] == input[pos + m] {
                        m += 1;
                    }
                    if m > best_len {
                        best_len = m;
                        best_dist = pos - cpos;
                        if best_len == max_len {
                            break;
                        }
                    }
                }
                let next = prev[cpos & (WINDOW - 1)];
                if next >= candidate {
                    break;
                }
                candidate = next;
                steps += 1;
            }
        }

        if best_len >= 3 {
            emit_length(&mut writer, best_len);
            emit_distance(&mut writer, best_dist);
            // Insert intermediate positions into hash chain so subsequent matches find them.
            let end = pos + best_len;
            let mut p = pos + 1;
            while p < end && p + 3 <= len {
                let h = hash3(input, p);
                prev[p & (WINDOW - 1)] = head[h];
                head[h] = p as u32;
                p += 1;
            }
            pos = end;
        } else {
            writer.write_litlen(u16::from(input[pos]));
            pos += 1;
        }
    }

    writer.write_litlen(256);
    writer.finish_byte();
    writer.out.extend_from_slice(&crc32(input).to_le_bytes());
    writer
        .out
        .extend_from_slice(&(input.len() as u32).to_le_bytes());
    writer.out
}
