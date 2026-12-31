//! Offline CPU embeddings. Only explicit installation performs network I/O.

use anyhow::{Context, Result, bail, ensure};
use builder_core::domain::{
    embedding::{BoxedEmbedding, Embedder},
    memory::{DigestHasher, digest, validate_vector},
};
use fastembed::{
    InitOptionsUserDefined, Pooling, TextEmbedding, TokenizerFiles, UserDefinedEmbeddingModel,
};
use futures_util::StreamExt;
use std::{
    fs::OpenOptions,
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, OnceCell, mpsc};

pub const MODEL: &str = "all-MiniLM-L6-v2";
pub const REVISION: &str = "5f1b8cd78bc4fb444dd171e59b18f3a3af89a079";
pub const DIMENSIONS: usize = 384;
pub const FINGERPRINT: &str =
    "local:minilm-l6-v2:5f1b8cd78bc4fb444dd171e59b18f3a3af89a079:mean:256:384:v1";
/// Where the pinned assets are downloaded from: `{SOURCE}/{REVISION}/{name}`.
const SOURCE: &str = "https://huggingface.co/Qdrant/all-MiniLM-L6-v2-onnx/resolve";

/// A model file: its name, its size in bytes and its SHA-256.
type Asset = (&'static str, u64, &'static str);

const FILES: &[Asset] = &[
    (
        "model.onnx",
        90387630,
        "bbd7b466f6d58e646fdc2bd5fd67b2f5e93c0b687011bd4548c420f7bd46f0c5",
    ),
    (
        "config.json",
        650,
        "1b4d8e2a3988377ed8b519a31d8d31025a25f1c5f8606998e8014111438efcd7",
    ),
    (
        "tokenizer.json",
        711661,
        "da0e79933b9ed51798a3ae27893d3c5fa4a201126cef75586296df9b4d2c62a0",
    ),
    (
        "special_tokens_map.json",
        695,
        "5d5b662e421ea9fac075174bb0688ee0d9431699900b90662acd44b2a350503a",
    ),
    (
        "tokenizer_config.json",
        1433,
        "bd2e06a5b20fd1b13ca988bedc8763d332d242381b4fbc98f8fead4524158f79",
    ),
];

/// Platform `O_NOFOLLOW` flag for `OpenOptionsExt::custom_flags` without extra crates.
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const O_NOFOLLOW: i32 = 0x0100;

#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "riscv32",
        target_arch = "riscv64"
    )
))]
const O_NOFOLLOW: i32 = 0o400000;

#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
const O_NOFOLLOW: i32 = 0o100000;

/// Open `root/name` as a regular file without following symlinks.
/// Returns `Ok(None)` only when the path does not exist (`ErrorKind::NotFound`);
/// symlinks, directories/special files, and other I/O errors are propagated.
fn open_regular_asset(root: &Path, name: &str) -> Result<Option<std::fs::File>> {
    let path = root.join(name);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Could not inspect local embedding asset: {name}"));
        }
    };
    if meta.file_type().is_symlink() {
        bail!("Local embedding asset cannot be a symlink: {name}");
    }
    if !meta.file_type().is_file() {
        bail!("Local embedding asset must be a regular file: {name}");
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        all(
            target_os = "linux",
            any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "riscv32",
                target_arch = "riscv64",
                target_arch = "aarch64",
                target_arch = "arm"
            )
        )
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(O_NOFOLLOW);
    }
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Could not open local embedding asset: {name}"));
        }
    };
    ensure!(
        file.metadata()?.file_type().is_file(),
        "Local embedding asset must be a regular file: {name}"
    );
    Ok(Some(file))
}

fn checked_file(root: &Path, name: &str) -> Result<Vec<u8>> {
    checked_asset(FILES, root, name)
}

/// The bytes of `name` under `root`, once its size and digest match `files`.
fn checked_asset(files: &[Asset], root: &Path, name: &str) -> Result<Vec<u8>> {
    let (_, size, hash) = files
        .iter()
        .find(|(file, _, _)| *file == name)
        .context("Unknown model asset")?;
    let file = open_regular_asset(root, name)?
        .context("Local embedding model missing; open /memory and choose local setup")?;
    ensure!(
        file.metadata()?.len() == *size,
        "Local embedding asset size mismatch: {name}; run local setup again"
    );
    let mut bytes = Vec::with_capacity(usize::try_from(*size).unwrap_or(0));
    file.take(size + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == *size && digest(&bytes) == *hash,
        "Local embedding asset checksum mismatch: {name}; run local setup again"
    );
    Ok(bytes)
}

#[derive(Debug, PartialEq, Eq)]
enum DiskAssetStatus {
    Valid,
    Missing,
    SizeMismatch,
    ChecksumMismatch,
}

fn inspect_asset_on_disk(root: &Path, (name, size, hash): Asset) -> Result<DiskAssetStatus> {
    let Some(mut file) = open_regular_asset(root, name)? else {
        return Ok(DiskAssetStatus::Missing);
    };
    if file.metadata()?.len() != size {
        return Ok(DiskAssetStatus::SizeMismatch);
    }
    let mut hasher = DigestHasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut read_total = 0u64;
    let mut limited = (&mut file).take(size.saturating_add(1));
    loop {
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
        read_total = read_total.saturating_add(n as u64);
        if read_total > size {
            return Ok(DiskAssetStatus::SizeMismatch);
        }
        hasher.update(&buf[..n]);
    }
    if read_total != size {
        return Ok(DiskAssetStatus::SizeMismatch);
    }
    if hasher.finish() != hash {
        return Ok(DiskAssetStatus::ChecksumMismatch);
    }
    Ok(DiskAssetStatus::Valid)
}

/// Verify an on-disk asset's size and SHA-256 by streaming in fixed chunks
/// without loading the entire file into memory.
#[cfg(test)]
fn verify_asset_on_disk(root: &Path, asset @ (name, _, _): Asset) -> Result<()> {
    match inspect_asset_on_disk(root, asset)? {
        DiskAssetStatus::Valid => Ok(()),
        DiskAssetStatus::Missing => {
            bail!("Local embedding model missing; open /memory and choose local setup")
        }
        DiskAssetStatus::SizeMismatch => {
            bail!("Local embedding asset size mismatch: {name}; run local setup again")
        }
        DiskAssetStatus::ChecksumMismatch => {
            bail!("Local embedding asset checksum mismatch: {name}; run local setup again")
        }
    }
}

enum DownloadChunk {
    Data(Vec<u8>),
    Done,
}

/// Download only pinned public model assets, without using chat/API credentials.
/// Every file is validated before atomic replacement. Cancellation removes temp files.
pub async fn install(root: &Path) -> Result<()> {
    install_from(root, &format!("{SOURCE}/{REVISION}"), FILES).await
}

/// [`install`] from `base`, which serves each of `files` at `{base}/{name}`.
async fn install_from(root: &Path, base: &str, files: &[Asset]) -> Result<()> {
    let root_dir = root.to_path_buf();
    tokio::task::spawn_blocking(move || std::fs::create_dir_all(&root_dir))
        .await
        .context("Local embedding directory setup failed")??;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(60))
        .build()?;
    for &(name, size, hash) in files {
        let check_root = root.to_path_buf();
        let status = tokio::task::spawn_blocking(move || {
            inspect_asset_on_disk(&check_root, (name, size, hash))
        })
        .await
        .context("Local embedding asset check failed")?;
        match status {
            Ok(DiskAssetStatus::Valid) => continue,
            // A file cannot take the place of a directory.
            Err(error) if root.join(name).is_dir() => return Err(error),
            // Whatever else is there, such as a symlink or an unreadable
            // file, is replaced: setup is what repairs an installation.
            _ => {}
        }
        let url = format!("{base}/{name}");
        let response = client.get(url).send().await?.error_for_status()?;
        let (tx, mut rx) = mpsc::channel::<DownloadChunk>(4);
        let write_root = root.to_path_buf();
        let writer = tokio::task::spawn_blocking(move || -> Result<()> {
            let mut temp = tempfile::NamedTempFile::new_in(&write_root)?;
            let mut hasher = DigestHasher::new();
            let mut written = 0u64;
            let mut completed = false;
            while let Some(msg) = rx.blocking_recv() {
                match msg {
                    DownloadChunk::Data(chunk) => {
                        let next = written.checked_add(chunk.len() as u64);
                        ensure!(
                            next.is_some_and(|total| total <= size),
                            "Model download exceeds expected size"
                        );
                        temp.write_all(&chunk)?;
                        hasher.update(&chunk);
                        written = next.expect("checked above");
                    }
                    DownloadChunk::Done => {
                        completed = true;
                        break;
                    }
                }
            }
            if !completed {
                // Sender dropped due to cancellation or transport error; temp file cleans up on drop.
                return Ok(());
            }
            ensure!(
                written == size && hasher.finish() == hash,
                "Model download failed checksum validation: {name}"
            );
            temp.as_file().sync_all()?;
            temp.persist(write_root.join(name))?;
            Ok(())
        });

        let mut stream = response.bytes_stream();
        let mut stream_err: Option<reqwest::Error> = None;
        let mut writer_stopped = false;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    if tx.send(DownloadChunk::Data(bytes.to_vec())).await.is_err() {
                        writer_stopped = true;
                        break;
                    }
                }
                Err(error) => {
                    stream_err = Some(error);
                    break;
                }
            }
        }
        if stream_err.is_none() && !writer_stopped {
            let _ = tx.send(DownloadChunk::Done).await;
        }
        drop(tx);
        let write_result = writer.await.context("Local embedding writer task failed")?;
        if let Some(error) = stream_err {
            return Err(error.into());
        }
        write_result?;
    }
    Ok(())
}

/// Verify pinned assets under `root` and construct the ONNX embedding session.
fn load_model(root: &Path) -> Result<TextEmbedding> {
    let tokenizer = TokenizerFiles {
        tokenizer_file: checked_file(root, "tokenizer.json")?,
        config_file: checked_file(root, "config.json")?,
        special_tokens_map_file: checked_file(root, "special_tokens_map.json")?,
        tokenizer_config_file: checked_file(root, "tokenizer_config.json")?,
    };
    let model = UserDefinedEmbeddingModel::new(checked_file(root, "model.onnx")?, tokenizer)
        .with_pooling(Pooling::Mean);
    Ok(TextEmbedding::try_new_from_user_defined(
        model,
        InitOptionsUserDefined::new()
            .with_max_length(256)
            .with_intra_threads(2),
    )?)
}

pub struct LocalEmbedding {
    root: Option<PathBuf>,
    // One-time initialization (`OnceCell`) is separated from serialized
    // inference (`Mutex<TextEmbedding>`). A failed load leaves the cell empty
    // so later calls retry, and the owned mutex guard stays with any in-flight
    // blocking inference on cancellation.
    model: Arc<OnceCell<Arc<Mutex<TextEmbedding>>>>,
}

impl LocalEmbedding {
    pub fn new(root: Option<PathBuf>) -> Self {
        Self {
            root,
            model: Arc::new(OnceCell::new()),
        }
    }

    async fn ensure_model(&self) -> Result<Arc<Mutex<TextEmbedding>>> {
        if let Some(model) = self.model.get() {
            return Ok(Arc::clone(model));
        }
        let cell = Arc::clone(&self.model);
        let root = self
            .root
            .clone()
            .context("Local embeddings are not installed; open /memory and choose local setup")?;
        // On its own task, so a caller that stops waiting does not throw away
        // a load that is under way or let a second one start beside it.
        tokio::spawn(async move {
            cell.get_or_try_init(|| async {
                let loaded = tokio::task::spawn_blocking(move || load_model(&root))
                    .await
                    .context("Local embedding initializer failed")??;
                Ok::<_, anyhow::Error>(Arc::new(Mutex::new(loaded)))
            })
            .await
            .map(Arc::clone)
        })
        .await
        .context("Local embedding initializer failed")?
    }

    pub async fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let mut vectors = self.embed_batch(vec![text.to_owned()]).await?;
        Ok(vectors.remove(0))
    }

    pub async fn embed_batch(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
        ensure!(
            !texts.is_empty()
                && texts.len() <= 128
                && texts
                    .iter()
                    .all(|text| !text.is_empty() && text.len() <= 8192),
            "Embedding batch must contain 1–128 inputs of 1–8192 bytes"
        );
        let model = self.ensure_model().await?;
        let expected = texts.len();
        let mut guard = model.lock_owned().await;
        tokio::task::spawn_blocking(move || -> Result<Vec<Vec<f32>>> {
            let vectors = guard.embed(texts, Some(32))?;
            ensure!(
                vectors.len() == expected,
                "Local model returned an unexpected batch"
            );
            for vector in &vectors {
                validate_vector(vector)?;
                ensure!(
                    vector.len() == DIMENSIONS,
                    "Local embedding dimensions changed"
                );
            }
            Ok(vectors)
        })
        .await
        .context("Local embedding worker failed")?
    }
}

impl Embedder for LocalEmbedding {
    fn embed<'a>(&'a self, text: &'a str) -> BoxedEmbedding<'a, Vec<f32>> {
        Box::pin(LocalEmbedding::embed(self, text))
    }

    fn embed_batch<'a>(&'a self, texts: &'a [String]) -> BoxedEmbedding<'a, Vec<Vec<f32>>> {
        Box::pin(LocalEmbedding::embed_batch(self, texts.to_vec()))
    }
}

#[cfg(test)]
mod tests;
