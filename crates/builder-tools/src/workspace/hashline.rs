//! Deterministic 16-bit (4-character hex) line-indexed content-hash anchors
//! (`"42:a3f9"`).
//!
//! Mixing the 1-based line number with the raw line content guarantees that
//! identical lines (`}` or blank lines) at different positions never collide,
//! while letting models verify exact freshness (`start_anchor` / `end_anchor`)
//! without copying whitespace or risking silent overwrites when line numbers
//! drift. Lines modified by secret redaction emit `"number:----|..."` and are
//! cleanly rejected for anchor edits rather than causing stale-hash loops.

use crate::security::redact::LineRedactor;
use anyhow::{Result, bail, ensure};

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// Placeholder hash emitted for lines altered by secret redaction.
pub const REDACTED_ANCHOR: &str = "----";

/// A verified 1-based line number paired with its 16-bit (4-hex-char)
/// line-indexed content hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineAnchor {
    pub line: usize,
    pub hash: [u8; 4],
}

impl LineAnchor {
    /// Canonical `"<line>:<4-hex-hash>"` representation (e.g. `"42:a3f9"`).
    pub fn display(&self) -> String {
        format!(
            "{}:{}{}{}{}",
            self.line,
            self.hash[0] as char,
            self.hash[1] as char,
            self.hash[2] as char,
            self.hash[3] as char,
        )
    }
}

/// Deterministic 16-bit (4 lowercase hex chars) hash of `(line_number, line)`
/// ignoring a trailing `\r` so CRLF and LF files hash identically, while
/// ensuring identical lines (e.g. `}` or empty lines) at different line
/// numbers always produce distinct hashes.
pub fn line_hash(line_number: usize, line: &str) -> [u8; 4] {
    let normalized = line.strip_suffix('\r').unwrap_or(line);
    // 64-bit FNV-1a over (1-based line_number, 0x00 separator, line bytes),
    // mixed and folded to 16 bits (65,536 buckets, platform-independent).
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in (line_number as u64).to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^= 0xff;
    h = h.wrapping_mul(0x0100_0000_01b3);
    for &b in normalized.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    // SplitMix64-style finalizer so nearby line numbers avalanche across all 16 bits.
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^= h >> 31;
    let folded = ((h >> 48) ^ (h >> 32) ^ (h >> 16) ^ h) as u16;
    [
        HEX_LOWER[((folded >> 12) & 0x0f) as usize],
        HEX_LOWER[((folded >> 8) & 0x0f) as usize],
        HEX_LOWER[((folded >> 4) & 0x0f) as usize],
        HEX_LOWER[(folded & 0x0f) as usize],
    ]
}

/// 4-character lowercase hex string for `(line_number, line)`.
pub fn line_hash_str(line_number: usize, line: &str) -> String {
    let bytes = line_hash(line_number, line);
    String::from_utf8(bytes.to_vec()).expect("ASCII hex digits are valid UTF-8")
}

/// Format a numbered hashline (`{line:>5}:{4-hex}|{source}`).
pub fn format_hashline(line_number: usize, line: &str) -> String {
    format_hashline_with_hash(line_number, line_hash(line_number, line), line)
}

/// Format a numbered hashline using a precomputed raw-line hash (computed
/// before secret redaction).
pub fn format_hashline_with_hash(line_number: usize, hash: [u8; 4], display_line: &str) -> String {
    format!(
        "{line_number:>5}:{}{}{}{}|{display_line}",
        hash[0] as char, hash[1] as char, hash[2] as char, hash[3] as char
    )
}

/// Format a redacted line with a non-editable placeholder anchor
/// (`{line:>5}:----|{redacted_line}`).
pub fn format_redacted_hashline(line_number: usize, redacted_line: &str) -> String {
    format!("{line_number:>5}:{REDACTED_ANCHOR}|{redacted_line}")
}

/// Parse an anchor of the form `"42:a3f9"` (1-based line number + 4 hex chars).
/// Explicitly rejects redacted anchors (`"42:----"`) with a clear diagnostic.
pub fn parse_anchor(raw: &str) -> Result<LineAnchor> {
    let trimmed = raw.trim();
    let Some((line_part, hash_part)) = trimmed.split_once(':') else {
        bail!(
            "Invalid line anchor {raw:?}; expected \"<line>:<4-hex-hash>\" (for example \"42:a3f9\")"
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
    let hash_str = hash_part.trim();
    if hash_str == REDACTED_ANCHOR {
        bail!(
            "Line {line} contains a redacted secret (anchor {line}:{REDACTED_ANCHOR}) and cannot be edited via hashline anchors."
        );
    }
    let hash_bytes = hash_str.as_bytes();
    ensure!(
        hash_bytes.len() == 4 && hash_bytes.iter().all(u8::is_ascii_hexdigit),
        "Invalid hash in anchor {raw:?}; expected 4 hex characters after ':' (for example \"42:a3f9\")"
    );
    Ok(LineAnchor {
        line,
        hash: [
            hash_bytes[0].to_ascii_lowercase(),
            hash_bytes[1].to_ascii_lowercase(),
            hash_bytes[2].to_ascii_lowercase(),
            hash_bytes[3].to_ascii_lowercase(),
        ],
    })
}

/// Stateful verifier for checking a batch of [`LineAnchor`]s against one file
/// in a single pass through [`LineRedactor`].
///
/// Redaction state advances monotonically up to the highest verified line so
/// verifying `M` anchors across an `N`-line file performs O(N) total redaction
/// work instead of O(M * N), while preserving exact multi-line secret tracking
/// (such as PEM blocks).
pub struct AnchorVerifier<'a> {
    lines: &'a [&'a str],
    redactor: LineRedactor,
    redacted: Vec<bool>,
}

impl<'a> AnchorVerifier<'a> {
    pub fn new(lines: &'a [&'a str]) -> Self {
        Self {
            lines,
            redactor: LineRedactor::default(),
            redacted: Vec::new(),
        }
    }

    /// Verify that `anchor` points to an existing, non-redacted line in
    /// `self.lines` whose current 16-bit line-indexed content hash matches
    /// `anchor.hash`.
    pub fn verify(&mut self, anchor: &LineAnchor) -> Result<()> {
        ensure!(
            anchor.line >= 1 && anchor.line <= self.lines.len(),
            "Anchor {} targets line {}, but file only has {} lines",
            anchor.display(),
            anchor.line,
            self.lines.len()
        );
        if self.redacted.len() < anchor.line {
            let start = self.redacted.len();
            self.redacted.reserve(anchor.line - start);
            for line in &self.lines[start..anchor.line] {
                let redacted = self.redactor.redact_line(line);
                self.redacted.push(redacted != *line);
            }
        }
        if self.redacted[anchor.line - 1] {
            bail!(
                "Line {} contains a redacted secret and cannot be edited via hashline anchors.",
                anchor.line
            );
        }
        let actual_line = self.lines[anchor.line - 1];
        let actual_hash = line_hash(anchor.line, actual_line);
        if actual_hash != anchor.hash {
            bail!(
                "Stale line anchor {}: line {} currently has hash `{}{}{}{}` (content: {:?}). Re-read the file with hashline=true and retry.",
                anchor.display(),
                anchor.line,
                actual_hash[0] as char,
                actual_hash[1] as char,
                actual_hash[2] as char,
                actual_hash[3] as char,
                actual_line
            );
        }
        Ok(())
    }
}

/// Verify that `anchor` points to an existing, non-redacted line in `lines`
/// whose current 16-bit line-indexed content hash matches `anchor.hash`.
pub fn verify_anchor(lines: &[&str], anchor: &LineAnchor) -> Result<()> {
    AnchorVerifier::new(lines).verify(anchor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_hash_is_16bit_crlf_invariant_and_distinguishes_identical_lines_at_different_positions()
    {
        let lf = line_hash(10, "fn main() {");
        let crlf = line_hash(10, "fn main() {\r");
        assert_eq!(lf, crlf);
        assert_eq!(lf.len(), 4);
        assert!(lf.iter().all(u8::is_ascii_hexdigit));
        assert_ne!(line_hash(10, "let a = 1;"), line_hash(10, "let a = 2;"));

        // Identical lines (`}` or empty lines) at different line numbers MUST
        // produce distinct line-indexed hashes so stale anchors never collide.
        let closing_hashes: std::collections::HashSet<_> =
            (1..=16).map(|n| line_hash(n, "}")).collect();
        assert_eq!(closing_hashes.len(), 16);
        let blank_hashes: std::collections::HashSet<_> =
            (1..=16).map(|n| line_hash(n, "")).collect();
        assert_eq!(blank_hashes.len(), 16);
    }

    #[test]
    fn parse_and_verify_anchor_accepts_fresh_and_rejects_stale_redacted_or_invalid() {
        let lines = ["fn a() {", "    let x = 1;", "}"];
        let hash = line_hash_str(2, lines[1]);
        assert_eq!(hash.len(), 4);
        let anchor = parse_anchor(&format!("2:{}", hash.to_ascii_uppercase())).unwrap();
        assert_eq!(anchor.line, 2);
        verify_anchor(&lines, &anchor).unwrap();

        let wrong_byte = if anchor.hash[0] == b'0' { b'1' } else { b'0' };
        let stale = LineAnchor {
            line: 2,
            hash: [wrong_byte, anchor.hash[1], anchor.hash[2], anchor.hash[3]],
        };
        let err = verify_anchor(&lines, &stale).unwrap_err().to_string();
        assert!(err.contains("Stale line anchor"), "{err}");
        assert!(err.contains("let x = 1;"), "{err}");

        // Redacted placeholder anchor is explicitly rejected with a clear message.
        let redacted_err = parse_anchor("2:----").unwrap_err().to_string();
        assert!(redacted_err.contains("redacted secret"), "{redacted_err}");

        // Targeting a line containing a secret is also rejected on verify_anchor.
        let secret_line = "const KEY: &str = \"sk-ant-api03-1234567890abcdef1234567890abcdef\";";
        let secret_lines = ["fn a() {", secret_line, "}"];
        let raw_anchor = LineAnchor {
            line: 2,
            hash: line_hash(2, secret_line),
        };
        let secret_err = verify_anchor(&secret_lines, &raw_anchor)
            .unwrap_err()
            .to_string();
        assert!(secret_err.contains("redacted secret"), "{secret_err}");

        for bad in [
            "42", "0:abcd", "2:ab", "2:abcde", "2:zzzz", ":abcd", "abc:abcd",
        ] {
            assert!(parse_anchor(bad).is_err(), "{bad} should fail");
        }
    }

    #[test]
    fn format_hashline_emits_aligned_number_4hex_and_source() {
        let formatted = format_hashline(42, "    let v = 1;");
        let expected_hash = line_hash_str(42, "    let v = 1;");
        assert_eq!(formatted, format!("   42:{expected_hash}|    let v = 1;"));
        assert_eq!(
            format_redacted_hashline(42, "KEY=[REDACTED]"),
            "   42:----|KEY=[REDACTED]"
        );
    }

    #[test]
    fn anchor_verifier_matches_verify_anchor_across_batches_pem_blocks_and_mismatches() {
        let lines = [
            "fn header() {}",
            "-----BEGIN RSA PRIVATE KEY-----",
            "MIIEpAIBAAKCAQEA0Z3VS5JJcds3xfn/ygWyF8PbnGy0AHB7Mhg0abcdef123456",
            "-----END RSA PRIVATE KEY-----",
            "let safe_middle = 42;",
            "const KEY: &str = \"sk-ant-api03-1234567890abcdef1234567890abcdef\";",
            "fn footer() {",
            "    safe_middle + 1",
            "}",
        ];

        let mut verifier = AnchorVerifier::new(&lines);
        // Verify in descending, ascending, and interleaved order so monotonic
        // scanning is exercised both forwards and via cached lookups.
        let cases = [
            LineAnchor {
                line: 9,
                hash: line_hash(9, lines[8]),
            },
            LineAnchor {
                line: 5,
                hash: line_hash(5, lines[4]),
            },
            // Inside multi-line PEM block (must be rejected as redacted).
            LineAnchor {
                line: 3,
                hash: line_hash(3, lines[2]),
            },
            // Inline secret (must be rejected as redacted).
            LineAnchor {
                line: 6,
                hash: line_hash(6, lines[5]),
            },
            // Stale hash on safe line (must emit identical mismatch error).
            LineAnchor {
                line: 8,
                hash: {
                    let h = line_hash(8, lines[7]);
                    let flipped = if h[0] == b'0' { b'1' } else { b'0' };
                    [flipped, h[1], h[2], h[3]]
                },
            },
            // Out of bounds.
            LineAnchor {
                line: 99,
                hash: *b"0000",
            },
            // Safe line before PEM block.
            LineAnchor {
                line: 1,
                hash: line_hash(1, lines[0]),
            },
        ];

        for anchor in &cases {
            let batch_res = verifier.verify(anchor);
            let single_res = verify_anchor(&lines, anchor);
            match (batch_res, single_res) {
                (Ok(()), Ok(())) => {}
                (Err(batch_err), Err(single_err)) => {
                    assert_eq!(batch_err.to_string(), single_err.to_string());
                }
                (batch, single) => {
                    panic!(
                        "mismatch for {}: batch={batch:?}, single={single:?}",
                        anchor.display()
                    );
                }
            }
        }
        // Confirm specific expected outcomes so neither path silently regresses.
        assert!(verifier.verify(&cases[0]).is_ok());
        assert!(verifier.verify(&cases[1]).is_ok());
        assert!(
            verifier
                .verify(&cases[2])
                .unwrap_err()
                .to_string()
                .contains("redacted secret")
        );
        assert!(
            verifier
                .verify(&cases[3])
                .unwrap_err()
                .to_string()
                .contains("redacted secret")
        );
        assert!(
            verifier
                .verify(&cases[4])
                .unwrap_err()
                .to_string()
                .contains("Stale line anchor")
        );
        assert!(
            verifier
                .verify(&cases[5])
                .unwrap_err()
                .to_string()
                .contains("only has 9 lines")
        );
    }
}
