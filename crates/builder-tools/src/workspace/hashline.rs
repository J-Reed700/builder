//! Deterministic 2-character content-hash line anchors (`"42:a3"`).
//!
//! Lets models reference line ranges with cryptographic-like staleness
//! verification (`start_anchor` / `end_anchor`) without copying whitespace or
//! risking silent overwrites when line numbers drift.

use anyhow::{Result, bail, ensure};

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// A verified 1-based line number paired with its 2-character hex content hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineAnchor {
    pub line: usize,
    pub hash: [u8; 2],
}

impl LineAnchor {
    /// Canonical `"<line>:<hash>"` representation (e.g. `"42:a3"`).
    pub fn display(&self) -> String {
        format!(
            "{}:{}{}",
            self.line, self.hash[0] as char, self.hash[1] as char
        )
    }
}

/// Deterministic 2-character lowercase hex hash of one source line (ignoring a
/// trailing `\r` so CRLF and LF files hash identically).
pub fn line_hash(line: &str) -> [u8; 2] {
    let normalized = line.strip_suffix('\r').unwrap_or(line);
    // 64-bit FNV-1a folded down to 1 byte (256 buckets, platform-independent).
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in normalized.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let folded =
        ((h >> 56) ^ (h >> 48) ^ (h >> 40) ^ (h >> 32) ^ (h >> 24) ^ (h >> 16) ^ (h >> 8) ^ h)
            as u8;
    [
        HEX_LOWER[(folded >> 4) as usize],
        HEX_LOWER[(folded & 0x0f) as usize],
    ]
}

/// 2-character lowercase hex string for `line`.
pub fn line_hash_str(line: &str) -> String {
    let bytes = line_hash(line);
    String::from_utf8(bytes.to_vec()).expect("ASCII hex digits are valid UTF-8")
}

/// Format a numbered hashline (`{line:>5}:{hash}|{source}`).
pub fn format_hashline(line_number: usize, line: &str) -> String {
    let h = line_hash(line);
    format!("{line_number:>5}:{}{}|{line}", h[0] as char, h[1] as char)
}

/// Parse an anchor of the form `"42:a3"` (1-based line number + 2 hex chars).
pub fn parse_anchor(raw: &str) -> Result<LineAnchor> {
    let trimmed = raw.trim();
    let Some((line_part, hash_part)) = trimmed.split_once(':') else {
        bail!(
            "Invalid line anchor {raw:?}; expected \"<line>:<2-hex-hash>\" (for example \"42:a3\")"
        );
    };
    let line: usize = line_part.trim().parse().map_err(|_| {
        anyhow::anyhow!(
            "Invalid line number in anchor {raw:?}; expected 1-based integer before ':'"
        )
    })?;
    ensure!(
        line >= 1,
        "Invalid line anchor {raw:?}; line number must be >= 1"
    );
    let hash_bytes = hash_part.trim().as_bytes();
    ensure!(
        hash_bytes.len() == 2 && hash_bytes.iter().all(u8::is_ascii_hexdigit),
        "Invalid hash in anchor {raw:?}; expected 2 hex characters after ':'"
    );
    Ok(LineAnchor {
        line,
        hash: [
            hash_bytes[0].to_ascii_lowercase(),
            hash_bytes[1].to_ascii_lowercase(),
        ],
    })
}

/// Verify that `anchor` points to an existing line in `lines` whose current
/// content hash matches `anchor.hash`.
pub fn verify_anchor(lines: &[&str], anchor: &LineAnchor) -> Result<()> {
    ensure!(
        anchor.line >= 1 && anchor.line <= lines.len(),
        "Anchor {} targets line {}, but file only has {} lines",
        anchor.display(),
        anchor.line,
        lines.len()
    );
    let actual_line = lines[anchor.line - 1];
    let actual_hash = line_hash(actual_line);
    if actual_hash != anchor.hash {
        bail!(
            "Stale line anchor {}: line {} currently has hash `{}{}` (content: {:?}). Re-read the file with hashline=true and retry.",
            anchor.display(),
            anchor.line,
            actual_hash[0] as char,
            actual_hash[1] as char,
            actual_line
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_hash_is_deterministic_and_crlf_invariant() {
        let lf = line_hash("fn main() {");
        let crlf = line_hash("fn main() {\r");
        assert_eq!(lf, crlf);
        assert!(lf.iter().all(u8::is_ascii_hexdigit));
        assert_ne!(line_hash("let a = 1;"), line_hash("let a = 2;"));
    }

    #[test]
    fn parse_and_verify_anchor_accepts_fresh_and_rejects_stale_or_invalid() {
        let lines = ["fn a() {", "    let x = 1;", "}"];
        let hash = line_hash_str(lines[1]);
        let anchor = parse_anchor(&format!("2:{}", hash.to_ascii_uppercase())).unwrap();
        assert_eq!(anchor.line, 2);
        verify_anchor(&lines, &anchor).unwrap();

        let wrong_byte = if anchor.hash[0] == b'0' { b'1' } else { b'0' };
        let stale = LineAnchor {
            line: 2,
            hash: [wrong_byte, anchor.hash[1]],
        };
        let err = verify_anchor(&lines, &stale).unwrap_err().to_string();
        assert!(err.contains("Stale line anchor"), "{err}");
        assert!(err.contains("let x = 1;"), "{err}");

        for bad in ["42", "0:ab", "2:xyz", "2:zz", ":ab", "abc:ab"] {
            assert!(parse_anchor(bad).is_err(), "{bad} should fail");
        }
    }

    #[test]
    fn format_hashline_emits_aligned_number_hash_and_source() {
        let formatted = format_hashline(42, "    let v = 1;");
        let expected_hash = line_hash_str("    let v = 1;");
        assert_eq!(formatted, format!("   42:{expected_hash}|    let v = 1;"));
    }
}
