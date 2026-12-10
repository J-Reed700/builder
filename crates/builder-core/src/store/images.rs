//! Image bytes, kept once each by content hash. A message carries only the
//! reference; the journal never holds the bytes.
use super::Store;
use crate::image::ImageRef;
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
        let image = ImageRef::describe(name, data).map_err(anyhow::Error::msg)?;
        let tx = self.journal_transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO image_blobs(hash,media_type,data) VALUES (?1,?2,?3)",
            params![image.hash, image.media_type, data],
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
}
