//! Lightweight SQLite WAL connection pool for remote HTTP handlers.
//!
//! Keeps up to [`MAX_POOLED_READERS`] warm read handles and one serialized
//! warm write handle so short-lived API routes reuse WAL connections instead
//! of invoking `Store::open` (and repeating PRAGMAs/migrations) on every request.

use super::{error::ApiError, locked};
use builder_store::Store;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Maximum warm SQLite reader handles kept open concurrently in WAL mode.
pub(crate) const MAX_POOLED_READERS: usize = 4;

pub(crate) struct StorePool {
    home: PathBuf,
    readers: Mutex<Vec<Store>>,
    reader_slots: Arc<Semaphore>,
    writer: Mutex<Option<Store>>,
    writer_slot: Arc<Semaphore>,
    opens: AtomicU64,
}

impl StorePool {
    pub(crate) fn new(home: PathBuf) -> Self {
        Self {
            home,
            readers: Mutex::new(Vec::with_capacity(MAX_POOLED_READERS)),
            reader_slots: Arc::new(Semaphore::new(MAX_POOLED_READERS)),
            writer: Mutex::new(None),
            writer_slot: Arc::new(Semaphore::new(1)),
            opens: AtomicU64::new(0),
        }
    }

    pub(crate) async fn acquire_reader(&self) -> Result<OwnedSemaphorePermit, ApiError> {
        self.reader_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ApiError::internal("Storage reader pool closed"))
    }

    pub(crate) async fn acquire_writer(&self) -> Result<OwnedSemaphorePermit, ApiError> {
        self.writer_slot
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ApiError::internal("Storage writer pool closed"))
    }

    /// Checkout a warm reader `Store`, opening lazily on first use.
    pub(crate) fn checkout_reader<'a>(
        &'a self,
        closing: &'a AtomicBool,
    ) -> Result<PooledStore<'a>, ApiError> {
        let existing = locked(&self.readers).pop();
        let store = match existing {
            Some(store) => store,
            None => {
                self.opens.fetch_add(1, Ordering::Relaxed);
                Store::open(&self.home)?
            }
        };
        Ok(PooledStore {
            pool: self,
            closing,
            store: Some(store),
            is_writer: false,
            healthy: false,
        })
    }

    /// Checkout the warm writer `Store`, opening lazily on first use.
    pub(crate) fn checkout_writer<'a>(
        &'a self,
        closing: &'a AtomicBool,
    ) -> Result<PooledStore<'a>, ApiError> {
        let existing = locked(&self.writer).take();
        let store = match existing {
            Some(store) => store,
            None => {
                self.opens.fetch_add(1, Ordering::Relaxed);
                Store::open(&self.home)?
            }
        };
        Ok(PooledStore {
            pool: self,
            closing,
            store: Some(store),
            is_writer: true,
            healthy: false,
        })
    }

    /// Drop all idle pooled connections (called on shutdown/cancel so SQLite
    /// file handles are released promptly).
    pub(crate) fn clear(&self) {
        locked(&self.readers).clear();
        locked(&self.writer).take();
    }

    #[cfg(test)]
    pub(crate) fn open_count(&self) -> u64 {
        self.opens.load(Ordering::Relaxed)
    }
}

/// RAII checkout guard returning a healthy `Store` back to [`StorePool`] on
/// normal completion and dropping it if the closure panicked or the host is
/// shutting down.
pub(crate) struct PooledStore<'a> {
    pool: &'a StorePool,
    closing: &'a AtomicBool,
    store: Option<Store>,
    is_writer: bool,
    healthy: bool,
}

impl PooledStore<'_> {
    pub(crate) fn get(&self) -> &Store {
        self.store.as_ref().expect("pooled store present")
    }

    pub(crate) fn get_mut(&mut self) -> &mut Store {
        self.store.as_mut().expect("pooled store present")
    }

    /// Mark the connection safe to return to the pool once work finishes
    /// without unwinding.
    pub(crate) fn mark_healthy(&mut self) {
        self.healthy = true;
    }
}

impl Drop for PooledStore<'_> {
    fn drop(&mut self) {
        let Some(store) = self.store.take() else {
            return;
        };
        if !self.healthy || self.closing.load(Ordering::Acquire) {
            return;
        }
        if self.is_writer {
            let mut slot = locked(&self.pool.writer);
            if slot.is_none() {
                *slot = Some(store);
            }
        } else {
            let mut readers = locked(&self.pool.readers);
            if readers.len() < MAX_POOLED_READERS {
                readers.push(store);
            }
        }
    }
}
