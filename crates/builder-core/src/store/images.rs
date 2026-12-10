//! Image bytes, kept once each by content hash. A message carries only the
//! reference; the journal never holds the bytes. The bytes travel with the
//! reference from attaching to the append of the message that carries them,
//! and are stored in the same transaction as that message.
use super::Store;
use crate::image::{ImageRef, fit_for_models};
use crate::protocol::Message;
use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS image_blobs (
 hash TEXT PRIMARY KEY, media_type TEXT NOT NULL, data BLOB NOT NULL);
PRAGMA user_version=22;";

/// How stale `last_used` may get before a request that carries the picture
/// writes it again: ordinary turns do not write.
const REFRESH_AFTER: i64 = DAY;
const DAY: i64 = 24 * 60 * 60;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Schema 23: when a picture was last used, so an unused one can expire.
/// Existing pictures count as used now, so nothing expires on upgrade.
pub(super) fn add_last_used(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let present: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('image_blobs') WHERE name='last_used')",
        [],
        |r| r.get(0),
    )?;
    if !present {
        tx.execute_batch(
            "ALTER TABLE image_blobs ADD COLUMN last_used INTEGER NOT NULL DEFAULT 0;",
        )?;
        tx.execute("UPDATE image_blobs SET last_used=?1", [now()])?;
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS image_blobs_last_used ON image_blobs(last_used);
         PRAGMA user_version=23;",
    )?;
    Ok(())
}

/// Keep the bytes of the pictures `message` carries (those that still have
/// them, as attached) in `tx`, with the message itself, so a picture is never
/// stored without the message that refers to it nor the message without the
/// picture. A picture already stored counts as used now.
pub(super) fn store_blobs(tx: &Transaction<'_>, message: &Message) -> Result<()> {
    for image in &message.images {
        let Some(data) = &image.data else {
            continue;
        };
        let bytes: &[u8] = data.as_slice();
        ensure!(
            bytes.len() as u64 == image.bytes
                && format!("{:x}", Sha256::digest(bytes)) == image.hash,
            "The bytes of {} do not match its reference",
            image.name
        );
        tx.execute(
            "INSERT INTO image_blobs(hash,media_type,data,last_used) VALUES (?1,?2,?3,?4)
             ON CONFLICT(hash) DO UPDATE SET last_used=excluded.last_used",
            params![image.hash, image.media_type, bytes, now()],
        )?;
    }
    Ok(())
}

impl Store {
    /// Validate `data` as an image and return the reference for a message,
    /// carrying its bytes. A picture the models would shrink anyway is
    /// shrunk ([`fit_for_models`]), so the hash, size and dimensions are the
    /// kept bytes'. A bad picture is refused here, when it is attached.
    ///
    /// Nothing is stored yet: the bytes are stored, once however many times
    /// the same picture is sent, in the transaction that appends the message
    /// carrying the reference, so a picture that is attached and never sent
    /// leaves nothing behind. Appending counts as using a picture that is
    /// already stored.
    pub fn put_image(&self, name: &str, data: &[u8]) -> Result<ImageRef> {
        ImageRef::validate(name, data).map_err(anyhow::Error::msg)?;
        // Every attached picture comes through here, so this is the one place
        // that shrinks them: the hash, size and dimensions are the stored bytes',
        // and the one hash is taken of them.
        let data = fit_for_models(data).map_err(anyhow::Error::msg)?;
        let mut image = ImageRef::describe(name, &data).map_err(anyhow::Error::msg)?;
        image.data = Some(Arc::new(data.into_owned()));
        Ok(image)
    }

    /// The bytes behind a reference, checked against its length and SHA-256.
    /// `None` when the blob is missing (expired, or never stored) or does not
    /// match: the caller sends the image's text marker instead, so one lost
    /// blob never fails a request. A blob that is sent and was last used over
    /// a day ago is marked used now.
    pub fn image_data(&self, image: &ImageRef) -> Result<Option<Vec<u8>>> {
        let row: Option<(Vec<u8>, i64)> = self
            .conn
            .query_row(
                "SELECT data,last_used FROM image_blobs WHERE hash=?1",
                [&image.hash],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((data, last_used)) = row else {
            return Ok(None);
        };
        if data.len() as u64 != image.bytes || format!("{:x}", Sha256::digest(&data)) != image.hash
        {
            return Ok(None);
        }
        let now = now();
        if last_used < now - REFRESH_AFTER {
            // Best effort: a busy journal must not fail the request.
            let _ = self.conn.execute(
                "UPDATE image_blobs SET last_used=?2 WHERE hash=?1 AND last_used < ?3",
                params![image.hash, now, now - REFRESH_AFTER],
            );
        }
        Ok(Some(data))
    }

    /// Whether the blob for `hash` is still stored (its bytes are not read).
    pub fn image_stored(&self, hash: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM image_blobs WHERE hash=?1)",
            [hash],
            |r| r.get(0),
        )?)
    }

    /// How many distinct images the store holds.
    pub fn image_count(&self) -> Result<usize> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM image_blobs", [], |r| r.get(0))?)
    }

    /// The number of stored images and the bytes they take.
    pub fn image_usage(&self) -> Result<(usize, u64)> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(length(data)), 0) FROM image_blobs",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    /// Delete the images not used for `days` days and return how many went;
    /// 0 days keeps everything. Time since last use is the only rule: no
    /// message is read. When anything went, the freed pages are given back to
    /// the file and the WAL is truncated, so the bytes leave both (the
    /// database also runs with `secure_delete`). Called once per process start
    /// by the code that knows the user's setting.
    pub fn expire_images(&self, days: u32) -> Result<usize> {
        if days == 0 {
            return Ok(0);
        }
        self.expire_images_unused_since(now() - i64::from(days) * DAY)
    }

    /// Delete the images last used before the Unix time `cutoff`, then give
    /// their space back as [`Store::expire_images`] does.
    pub fn expire_images_unused_since(&self, cutoff: i64) -> Result<usize> {
        let gone = self
            .conn
            .execute("DELETE FROM image_blobs WHERE last_used < ?1", [cutoff])?;
        if gone > 0 {
            // The pragma frees one page per step, so step it to the end.
            let mut vacuum = self.conn.prepare("PRAGMA incremental_vacuum")?;
            let mut steps = vacuum.query([])?;
            while steps.next()?.is_some() {}
            drop(steps);
            drop(vacuum);
            self.scrub_wal()?;
        }
        Ok(gone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Role;

    /// Attach `data` and send it: the picture is stored by the append of the
    /// message that carries it, as in a session.
    fn put(store: &mut Store, name: &str, data: &[u8]) -> ImageRef {
        let image = store.put_image(name, data).unwrap();
        let id = store
            .create("t", "local", std::path::Path::new("."), "system")
            .unwrap();
        store
            .append(
                &id,
                &Message::text(Role::User, name).with_images(vec![image.clone()]),
            )
            .unwrap();
        image
    }

    #[test]
    fn a_missing_or_altered_blob_reads_as_none() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        data.extend([0, 0, 0, 4, 0, 0, 0, 3, 8, 6, 0, 0, 0]);
        let image = put(&mut store, "a.png", &data);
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
    fn an_attached_picture_that_is_never_sent_leaves_no_blob() {
        let home = tempfile::tempdir().unwrap();
        let data = blob(b"unsent");
        let image = {
            let store = Store::open(home.path()).unwrap();
            let image = store.put_image("a.png", &data).unwrap();
            // The bytes travel with the reference, and nothing is stored.
            assert_eq!(image.data.as_deref(), Some(&data));
            assert_eq!(store.image_count().unwrap(), 0);
            // The process ends here: attached, never sent.
            image
        };
        let store = Store::open(home.path()).unwrap();
        assert_eq!(store.image_count().unwrap(), 0);
        assert!(!store.image_stored(&image.hash).unwrap());
        // A bad picture is still refused when it is attached.
        assert!(store.put_image("x.png", b"not an image").is_err());
    }

    #[test]
    fn a_picture_is_stored_with_its_message_or_not_at_all() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let id = store
            .create("t", "local", std::path::Path::new("."), "system")
            .unwrap();
        let before = store.messages(&id).unwrap().len();
        // A message whose bytes do not match its reference is refused whole.
        let mut forged = store.put_image("a.png", &blob(b"forged")).unwrap();
        forged.data = Some(Arc::new(blob(b"other")));
        let refused = Message::text(Role::User, "x").with_images(vec![forged]);
        assert!(store.append(&id, &refused).is_err());
        // So is one whose message cannot be written: no such session.
        let image = store.put_image("b.png", &blob(b"b")).unwrap();
        let orphan = Message::text(Role::User, "y").with_images(vec![image.clone()]);
        assert!(store.append("no-such-session", &orphan).is_err());
        assert_eq!(store.image_count().unwrap(), 0);
        assert_eq!(store.messages(&id).unwrap().len(), before);
        // Both land together when it can be.
        store.append(&id, &orphan).unwrap();
        assert!(store.image_stored(&image.hash).unwrap());
        assert_eq!(store.messages(&id).unwrap().len(), before + 1);
    }

    #[test]
    fn an_oversized_picture_is_stored_shrunk_and_once() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let original = crate::image::tests::encode(
            &crate::image::tests::screenshot(2400, 1600),
            image::ImageFormat::Png,
        );
        let first = put(&mut store, "big.png", &original);
        let second = put(&mut store, "again.png", &original);
        assert_eq!(first.hash, second.hash);
        assert_eq!(store.image_count().unwrap(), 1);
        assert!(first.bytes < original.len() as u64);
        let (w, h) = (first.width.unwrap(), first.height.unwrap());
        assert!(w.max(h) <= 1568 && u64::from(w) * u64::from(h) <= 1_150_000);
        let stored = store.image_data(&first).unwrap().unwrap();
        assert_eq!(stored.len() as u64, first.bytes);
        assert_eq!(first.hash, format!("{:x}", Sha256::digest(&stored)));
    }

    /// A valid-looking PNG header followed by `body`: it passes `describe`
    /// and is within the size limits, so it is stored as it is.
    fn blob(body: &[u8]) -> Vec<u8> {
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        data.extend([0, 0, 0, 4, 0, 0, 0, 3, 8, 6, 0, 0, 0]);
        data.extend(body);
        data
    }

    fn last_used(store: &Store, image: &ImageRef) -> i64 {
        store
            .conn
            .query_row(
                "SELECT last_used FROM image_blobs WHERE hash=?1",
                [&image.hash],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn set_last_used(store: &Store, image: &ImageRef, ago: i64) {
        store
            .conn
            .execute(
                "UPDATE image_blobs SET last_used=?2 WHERE hash=?1",
                params![image.hash, now() - ago],
            )
            .unwrap();
    }

    #[test]
    fn an_unused_blob_expires_at_the_retention_and_a_recent_one_stays() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let old = put(&mut store, "old.png", &blob(b"old"));
        let recent = put(&mut store, "recent.png", &blob(b"recent"));
        set_last_used(&store, &old, 31 * DAY);
        set_last_used(&store, &recent, 29 * DAY);
        assert_eq!(store.expire_images(30).unwrap(), 1);
        assert_eq!(store.image_data(&old).unwrap(), None);
        assert!(store.image_data(&recent).unwrap().is_some());
        assert!(!store.image_stored(&old.hash).unwrap());
        assert_eq!(store.image_count().unwrap(), 1);
        // Nothing left to expire is not an error and does no work.
        assert_eq!(store.expire_images(30).unwrap(), 0);
    }

    #[test]
    fn zero_days_keeps_every_picture() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let ancient = put(&mut store, "a.png", &blob(b"ancient"));
        set_last_used(&store, &ancient, 5000 * DAY);
        assert_eq!(store.expire_images(0).unwrap(), 0);
        assert!(store.image_data(&ancient).unwrap().is_some());
    }

    #[test]
    fn sending_a_picture_refreshes_a_stale_last_use_and_a_fresh_one_is_not_written() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let image = put(&mut store, "a.png", &blob(b"a"));
        set_last_used(&store, &image, 3 * DAY);
        assert!(store.image_data(&image).unwrap().is_some());
        assert!(now() - last_used(&store, &image) < 60, "stale: refreshed");
        // Within a day: the stored value is left exactly as it was.
        set_last_used(&store, &image, DAY / 2);
        let before = last_used(&store, &image);
        let changes = store.conn.total_changes();
        assert!(store.image_data(&image).unwrap().is_some());
        assert_eq!(last_used(&store, &image), before);
        assert_eq!(store.conn.total_changes(), changes, "no write happened");
    }

    #[test]
    fn attaching_a_stored_picture_again_counts_as_using_it() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let data = blob(b"again");
        let image = put(&mut store, "a.png", &data);
        set_last_used(&store, &image, 20 * DAY);
        put(&mut store, "b.png", &data);
        assert!(now() - last_used(&store, &image) < 60);
        assert_eq!(store.image_count().unwrap(), 1);
    }

    fn file_len(path: &std::path::Path) -> u64 {
        std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    }

    #[test]
    fn expiry_gives_the_space_back_and_leaves_the_bytes_in_neither_file() {
        const MARK: &[u8] = b"expired-picture-marker-5e0c3a91";
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let database = home.path().join("builder.sqlite3");
        let wal = home.path().join("builder.sqlite3-wal");
        let keeper = put(&mut store, "keep.png", &blob(&[7u8; 1000]));
        let mut old = Vec::new();
        for n in 0..6u8 {
            let mut body = vec![n; 300_000];
            body[100..100 + MARK.len()].copy_from_slice(MARK);
            old.push(put(&mut store, "old.png", &blob(&body)));
        }
        for image in &old {
            set_last_used(&store, image, 40 * DAY);
        }
        store.scrub_wal().unwrap();
        let before = file_len(&database);
        assert!(before > 1_800_000, "the fixture is big enough: {before}");
        let has = |path: &std::path::Path| {
            std::fs::read(path)
                .unwrap_or_default()
                .windows(MARK.len())
                .any(|w| w == MARK)
        };
        assert!(has(&database), "the fixture reached the database file");
        assert_eq!(store.expire_images(30).unwrap(), 6);
        let after = file_len(&database);
        assert!(after < before / 4, "file went from {before} to {after}");
        assert!(!has(&database) && !has(&wal), "bytes left in the files");
        assert!(store.image_data(&keeper).unwrap().is_some());
    }

    #[test]
    fn the_v22_database_upgrades_keeping_its_blobs_as_used_now() {
        let home = tempfile::tempdir().unwrap();
        let data = blob(b"survivor");
        let hash;
        {
            let mut store = Store::open(home.path()).unwrap();
            hash = put(&mut store, "s.png", &data).hash;
            // The journal as schema 22 left it: no last_used, no auto-vacuum.
            store
                .conn
                .execute_batch(
                    "DROP INDEX image_blobs_last_used;
                     ALTER TABLE image_blobs DROP COLUMN last_used;
                     PRAGMA auto_vacuum=NONE; VACUUM; PRAGMA user_version=22;",
                )
                .unwrap();
            let mode: i64 = store
                .conn
                .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode, 0, "the fixture is not incremental");
        }
        let store = Store::open(home.path()).unwrap();
        let (stored, used): (Vec<u8>, i64) = store
            .conn
            .query_row(
                "SELECT data,last_used FROM image_blobs WHERE hash=?1",
                [&hash],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored, data);
        assert!((now() - used).abs() < 60, "last_used is about now");
        let mode: i64 = store
            .conn
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, 2, "incremental");
        let version: u32 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 23);
        assert_eq!(
            store.expire_images(30).unwrap(),
            0,
            "nothing expires on upgrade"
        );
    }

    #[test]
    fn usage_counts_images_and_their_bytes() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        assert_eq!(store.image_usage().unwrap(), (0, 0));
        let a = blob(b"aaaa");
        let b = blob(b"bbbbbbbb");
        put(&mut store, "a.png", &a);
        put(&mut store, "b.png", &b);
        assert_eq!(
            store.image_usage().unwrap(),
            (2, (a.len() + b.len()) as u64)
        );
    }
}
