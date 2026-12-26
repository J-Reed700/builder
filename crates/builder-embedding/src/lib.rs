//! Offline CPU embeddings. Only explicit installation performs network I/O.

use anyhow::{Context, Result, ensure};
use builder_core::domain::{
    embedding::{BoxedEmbedding, Embedder},
    memory::{DigestHasher, digest, validate_vector},
};
use fastembed::{
    InitOptionsUserDefined, Pooling, TextEmbedding, TokenizerFiles, UserDefinedEmbeddingModel,
};
use futures_util::StreamExt;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, mpsc};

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

fn checked_file(root: &Path, name: &str) -> Result<Vec<u8>> {
    checked_asset(FILES, root, name)
}

/// The bytes of `name` under `root`, once its size and digest match `files`.
fn checked_asset(files: &[Asset], root: &Path, name: &str) -> Result<Vec<u8>> {
    let (_, size, hash) = files
        .iter()
        .find(|(file, _, _)| *file == name)
        .context("Unknown model asset")?;
    let file = std::fs::File::open(root.join(name))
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

/// Verify an on-disk asset's size and SHA-256 by streaming in fixed chunks
/// without loading the entire file into memory.
fn verify_asset_on_disk(root: &Path, (name, size, hash): Asset) -> Result<()> {
    let mut file = std::fs::File::open(root.join(name))
        .context("Local embedding model missing; open /memory and choose local setup")?;
    ensure!(
        file.metadata()?.len() == size,
        "Local embedding asset size mismatch: {name}; run local setup again"
    );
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
        ensure!(
            read_total <= size,
            "Local embedding asset size mismatch: {name}; run local setup again"
        );
        hasher.update(&buf[..n]);
    }
    ensure!(
        read_total == size && hasher.finish() == hash,
        "Local embedding asset checksum mismatch: {name}; run local setup again"
    );
    Ok(())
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
        let valid = tokio::task::spawn_blocking(move || {
            verify_asset_on_disk(&check_root, (name, size, hash)).is_ok()
        })
        .await
        .context("Local embedding asset check failed")?;
        if valid {
            continue;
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

pub struct LocalEmbedding {
    root: Option<PathBuf>,
    // The owned guard stays with any in-flight blocking inference on cancellation.
    // Subsequent callers cannot queue additional model loads/inferences behind it.
    model: Arc<Mutex<Option<TextEmbedding>>>,
}

impl LocalEmbedding {
    pub fn new(root: Option<PathBuf>) -> Self {
        Self {
            root,
            model: Arc::new(Mutex::new(None)),
        }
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
        let root = self
            .root
            .clone()
            .context("Local embeddings are not installed; open /memory and choose local setup")?;
        let expected = texts.len();
        let mut guard = self.model.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || -> Result<Vec<Vec<f32>>> {
            if guard.is_none() {
                let tokenizer = TokenizerFiles {
                    tokenizer_file: checked_file(&root, "tokenizer.json")?,
                    config_file: checked_file(&root, "config.json")?,
                    special_tokens_map_file: checked_file(&root, "special_tokens_map.json")?,
                    tokenizer_config_file: checked_file(&root, "tokenizer_config.json")?,
                };
                let model =
                    UserDefinedEmbeddingModel::new(checked_file(&root, "model.onnx")?, tokenizer)
                        .with_pooling(Pooling::Mean);
                *guard = Some(TextEmbedding::try_new_from_user_defined(
                    model,
                    InitOptionsUserDefined::new()
                        .with_max_length(256)
                        .with_intra_threads(2),
                )?);
            }
            let vectors = guard
                .as_mut()
                .context("Local model unavailable")?
                .embed(texts, Some(32))?;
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
