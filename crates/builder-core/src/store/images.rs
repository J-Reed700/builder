//! Image bytes, kept once each by content hash. A message carries only the
//! reference; the journal never holds the bytes.
use super::Store;
use crate::image::{ImageRef, fit_for_models};
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS image_blobs (
 hash TEXT PRIMARY KEY, media_type TEXT NOT NULL, data BLOB NOT NULL);
PRAGMA user_version=22;";

impl Store {
    /// Validate `data` as an image, keep its bytes (once, however many times
    /// the same picture is sent) and return the reference for a message.
    pub fn put_image(&mut self, name: &str, data: &[u8]) -> Result<ImageRef> {
        ImageRef::validate(name, data).map_err(anyhow::Error::msg)?;
        // Every attached picture comes through here, so this is the one place
        // that shrinks them: the hash, size and dimensions are the stored bytes',
        // and the one hash is taken of them.
        let data = fit_for_models(data).map_err(anyhow::Error::msg)?;
        let image = ImageRef::describe(name, &data).map_err(anyhow::Error::msg)?;
        let tx = self.journal_transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO image_blobs(hash,media_type,data) VALUES (?1,?2,?3)",
            params![image.hash, image.media_type, &*data],
        )?;
        tx.commit()?;
        Ok(image)
    }

    /// The bytes behind a reference, checked against its length and SHA-256.
    /// `None` when the blob is missing or does not match: the caller sends
    /// the image's text marker instead, so one lost blob never fails a request.
    pub fn image_data(&self, image: &ImageRef) -> Result<Option<Vec<u8>>> {
        let data: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT data FROM image_blobs WHERE hash=?1",
                [&image.hash],
                |r| r.get(0),
            )
            .optional()?;
        Ok(data.filter(|data| {
            data.len() as u64 == image.bytes && format!("{:x}", Sha256::digest(data)) == image.hash
        }))
    }

    /// How many distinct images the store holds.
    pub fn image_count(&self) -> Result<usize> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM image_blobs", [], |r| r.get(0))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_or_altered_blob_reads_as_none() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        data.extend([0, 0, 0, 4, 0, 0, 0, 3, 8, 6, 0, 0, 0]);
        let image = store.put_image("a.png", &data).unwrap();
        assert_eq!(store.image_data(&image).unwrap(), Some(data.clone()));
        // Same length, different bytes: only the hash can tell.
        let mut altered = data.clone();
        *altered.last_mut().unwrap() ^= 1;
        store
            .conn
            .execute(
                "UPDATE image_blobs SET data=?1 WHERE hash=?2",
                params![altered, image.hash],
            )
            .unwrap();
        assert_eq!(store.image_data(&image).unwrap(), None);
        store.conn.execute("DELETE FROM image_blobs", []).unwrap();
        assert_eq!(store.image_data(&image).unwrap(), None);
    }

    #[test]
    fn an_oversized_picture_is_stored_shrunk_and_once() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let original = crate::image::tests::encode(
            &crate::image::tests::screenshot(2400, 1600),
            image::ImageFormat::Png,
        );
        let first = store.put_image("big.png", &original).unwrap();
        let second = store.put_image("again.png", &original).unwrap();
        assert_eq!(first.hash, second.hash);
        assert_eq!(store.image_count().unwrap(), 1);
        assert!(first.bytes < original.len() as u64);
        let (w, h) = (first.width.unwrap(), first.height.unwrap());
        assert!(w.max(h) <= 1568 && u64::from(w) * u64::from(h) <= 1_150_000);
        let stored = store.image_data(&first).unwrap().unwrap();
        assert_eq!(stored.len() as u64, first.bytes);
        assert_eq!(first.hash, format!("{:x}", Sha256::digest(&stored)));
    }
}
