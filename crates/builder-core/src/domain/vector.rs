//! Shared cryptographic digests and embedding vector math used across
//! bounded contexts (memory, code index, research, tools and store).
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Incremental SHA-256 hasher producing the same lowercase hex [`digest`].
#[derive(Default)]
pub struct DigestHasher(Sha256);

impl DigestHasher {
    pub fn new() -> Self {
        Self(Sha256::new())
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub fn finish(self) -> String {
        format!("{:x}", self.0.finalize())
    }
}

/// [`digest`] of everything `reader` yields, read in pieces so a large file
/// never has to be held in memory to be hashed.
pub fn digest_reader(mut reader: impl std::io::Read) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut reader, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

/// Copy everything `reader` yields into `writer` while computing its SHA-256
/// [`digest`] in the same streaming pass.
pub fn copy_and_digest(
    reader: &mut impl std::io::Read,
    writer: &mut impl std::io::Write,
) -> std::io::Result<String> {
    struct Tee<'a, W> {
        writer: &'a mut W,
        hasher: Sha256,
    }
    impl<W: std::io::Write> std::io::Write for Tee<'_, W> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let n = self.writer.write(buf)?;
            self.hasher.update(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.writer.flush()
        }
    }
    let mut tee = Tee {
        writer,
        hasher: Sha256::new(),
    };
    std::io::copy(reader, &mut tee)?;
    std::io::Write::flush(&mut tee)?;
    Ok(format!("{:x}", tee.hasher.finalize()))
}

pub fn validate_vector(vector: &[f32]) -> Result<()> {
    ensure!(
        !vector.is_empty() && vector.len() <= 8192 && vector.iter().all(|f| f.is_finite()),
        "Invalid embedding dimensions or values"
    );
    ensure!(
        vector.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>() > 0.0,
        "Embedding has zero norm"
    );
    Ok(())
}

/// Measure how similar two embedding vectors are, from `-1.0` (opposite directions) to
/// `1.0` (the same direction, whatever their lengths).
pub fn vector_similarity(a: &[f32], b: &[f32]) -> Result<f64> {
    validate_vector(a)?;
    validate_vector(b)?;
    ensure!(a.len() == b.len(), "Embedding dimension mismatch");
    let dot = a
        .iter()
        .zip(b)
        .map(|(x, y)| f64::from(*x) * f64::from(*y))
        .sum::<f64>();
    let length = |v: &[f32]| v.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>().sqrt();
    Ok(dot / (length(a) * length(b)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn digest_helpers_agree_on_the_same_bytes() {
        let payload = b"builder vector and digest helpers";
        let expected = digest(payload);

        let mut incremental = DigestHasher::new();
        incremental.update(&payload[..10]);
        incremental.update(&payload[10..]);
        assert_eq!(incremental.finish(), expected);

        let from_reader = digest_reader(Cursor::new(payload)).unwrap();
        assert_eq!(from_reader, expected);

        let mut copied = Vec::new();
        let from_copy = copy_and_digest(&mut Cursor::new(payload), &mut copied).unwrap();
        assert_eq!(from_copy, expected);
        assert_eq!(copied, payload);
    }

    #[test]
    fn vector_similarity_and_validation_check_inputs() {
        assert!((vector_similarity(&[1.0, 0.0], &[1.0, 0.0]).unwrap() - 1.0).abs() < 1e-12);
        assert!(vector_similarity(&[1.0, 0.0], &[0.0, 1.0]).unwrap().abs() < 1e-12);
        assert!((vector_similarity(&[1.0, 0.0], &[-1.0, 0.0]).unwrap() + 1.0).abs() < 1e-12);

        assert!(validate_vector(&[]).is_err());
        assert!(validate_vector(&[0.0, 0.0]).is_err());
        assert!(validate_vector(&[f32::NAN, 1.0]).is_err());
        assert!(validate_vector(&[f32::INFINITY, 1.0]).is_err());
        assert!(vector_similarity(&[1.0, 0.0], &[1.0]).is_err());
    }
}
