use super::*;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;

const A: &[u8] = b"first asset";
const B: &[u8] = b"second, longer asset";

/// A local HTTP server that answers `GET /<path>` from its routes (404
/// otherwise) and records every path it was asked for.
struct Server {
    base: String,
    asked: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Server {
    fn start(routes: &[(&str, &[u8])]) -> Self {
        let routes: HashMap<String, Vec<u8>> = routes
            .iter()
            .map(|(path, body)| ((*path).to_owned(), body.to_vec()))
            .collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut header = String::new();
                while reader.read_line(&mut header).unwrap() > 2 {
                    header.clear();
                }
                let path = request.split_whitespace().nth(1).unwrap_or("/");
                let path = path.trim_start_matches('/').to_owned();
                log.lock().unwrap().push(path.clone());
                let (status, body) = match routes.get(&path) {
                    Some(body) => ("200 OK", body.as_slice()),
                    None => ("404 Not Found", b"missing".as_slice()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
            }
        });
        Self { base, asked }
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

fn asset(name: &'static str, bytes: &[u8]) -> Asset {
    (name, bytes.len() as u64, digest(bytes).leak())
}

fn assets() -> Vec<Asset> {
    vec![asset("a.json", A), asset("b.onnx", B)]
}

fn corrupt(bytes: &[u8]) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    bytes[0] ^= 1;
    bytes
}

fn names(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn install_downloads_checks_and_writes_each_asset() {
    let server = Server::start(&[("rev/a.json", A), ("rev/b.onnx", B)]);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("model");

    install_from(&root, &format!("{}/rev", server.base), &assets())
        .await
        .unwrap();

    assert_eq!(std::fs::read(root.join("a.json")).unwrap(), A);
    assert_eq!(std::fs::read(root.join("b.onnx")).unwrap(), B);
    // No temporary file is left beside them.
    assert_eq!(names(&root), ["a.json", "b.onnx"]);
    assert_eq!(server.asked(), ["rev/a.json", "rev/b.onnx"]);
}

#[tokio::test]
async fn install_downloads_only_the_assets_that_are_missing_or_damaged() {
    let server = Server::start(&[("a.json", A), ("b.onnx", B)]);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.json"), A).unwrap();
    // The right size with the wrong bytes: only the digest can tell.
    std::fs::write(dir.path().join("b.onnx"), corrupt(B)).unwrap();

    install_from(dir.path(), &server.base, &assets())
        .await
        .unwrap();

    assert_eq!(server.asked(), ["b.onnx"]);
    assert_eq!(std::fs::read(dir.path().join("b.onnx")).unwrap(), B);
}

#[tokio::test]
async fn a_download_that_fails_its_checksum_is_refused_and_not_written() {
    let damaged = corrupt(B);
    let server = Server::start(&[("a.json", A), ("b.onnx", &damaged)]);
    let dir = tempfile::tempdir().unwrap();

    let error = install_from(dir.path(), &server.base, &assets())
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Model download failed checksum validation: b.onnx"
    );
    // The asset checked before it stays, so the next install fetches only the rest.
    assert_eq!(names(dir.path()), ["a.json"]);
}

#[tokio::test]
async fn a_download_longer_or_shorter_than_its_asset_is_refused() {
    let long = [A, b"!"].concat();
    let short = &A[..A.len() - 1];
    for (body, refusal) in [
        (long.as_slice(), "Model download exceeds expected size"),
        (short, "Model download failed checksum validation: a.json"),
    ] {
        let server = Server::start(&[("a.json", body)]);
        let dir = tempfile::tempdir().unwrap();

        let error = install_from(dir.path(), &server.base, &assets())
            .await
            .unwrap_err();

        assert_eq!(error.to_string(), refusal);
        assert!(names(dir.path()).is_empty());
    }
}

#[tokio::test]
async fn an_http_error_stops_the_install_at_that_asset() {
    let server = Server::start(&[("b.onnx", B)]);
    let dir = tempfile::tempdir().unwrap();

    let error = install_from(dir.path(), &server.base, &assets())
        .await
        .unwrap_err();

    assert!(error.to_string().contains("404 Not Found"), "{error}");
    assert_eq!(server.asked(), ["a.json"]);
    assert!(names(dir.path()).is_empty());
}

#[test]
fn a_stored_asset_is_read_only_when_its_size_and_digest_match() {
    let dir = tempfile::tempdir().unwrap();
    let (files, root) = (assets(), dir.path());
    let refusal = |name: &str| checked_asset(&files, root, name).unwrap_err().to_string();

    assert_eq!(refusal("c.bin"), "Unknown model asset");
    assert!(refusal("a.json").starts_with("Local embedding model missing"));
    std::fs::write(root.join("a.json"), b"short").unwrap();
    assert!(refusal("a.json").starts_with("Local embedding asset size mismatch: a.json"));
    std::fs::write(root.join("a.json"), corrupt(A)).unwrap();
    assert!(refusal("a.json").starts_with("Local embedding asset checksum mismatch: a.json"));
    std::fs::write(root.join("a.json"), A).unwrap();
    assert_eq!(checked_asset(&files, root, "a.json").unwrap(), A);
    verify_asset_on_disk(root, files[0]).unwrap();
    std::fs::write(root.join("a.json"), corrupt(A)).unwrap();
    assert!(verify_asset_on_disk(root, files[0]).is_err());
}

#[tokio::test]
async fn install_streams_multi_chunk_asset_without_leaving_temp_files() {
    let payload: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
    let files = vec![asset("big.onnx", &payload)];
    let server = Server::start(&[("big.onnx", &payload)]);
    let dir = tempfile::tempdir().unwrap();

    install_from(dir.path(), &server.base, &files)
        .await
        .unwrap();

    assert_eq!(std::fs::read(dir.path().join("big.onnx")).unwrap(), payload);
    assert_eq!(names(dir.path()), ["big.onnx"]);
    // Second run verifies on disk in streaming chunks and skips network.
    install_from(dir.path(), &server.base, &files)
        .await
        .unwrap();
    assert_eq!(server.asked(), ["big.onnx"]);
}

#[test]
fn the_pinned_model_is_one_revision_with_every_file_it_loads() {
    assert!(FINGERPRINT.contains(REVISION));
    assert!(FINGERPRINT.ends_with(&format!(":{DIMENSIONS}:v1")));
    for name in [
        "model.onnx",
        "config.json",
        "tokenizer.json",
        "special_tokens_map.json",
        "tokenizer_config.json",
    ] {
        assert!(
            FILES.iter().any(|(file, ..)| *file == name),
            "{name} is not pinned"
        );
    }
}

#[tokio::test]
async fn a_batch_holds_one_to_128_inputs_of_one_to_8192_bytes() {
    let local = LocalEmbedding::new(None);
    for batch in [
        vec![],
        vec![String::new()],
        vec!["x".repeat(8193)],
        vec!["x".to_owned(); 129],
    ] {
        let error = local.embed_batch(batch).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Embedding batch must contain 1–128 inputs of 1–8192 bytes"
        );
    }
    // The limits themselves pass, so this batch gets as far as the install check.
    let error = local
        .embed_batch(vec!["x".repeat(8192); 128])
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("Local embeddings are not installed")
    );
}

#[tokio::test]
async fn embedding_without_an_install_says_how_to_set_it_up() {
    let error = LocalEmbedding::new(None).embed("hello").await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Local embeddings are not installed; open /memory and choose local setup"
    );
}

#[tokio::test]
async fn a_missing_model_file_is_reported_through_the_port_and_nothing_is_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let local = LocalEmbedding::new(Some(dir.path().to_owned()));
    let port: &dyn Embedder = &local;

    let one = port.embed("hello").await.unwrap_err();
    let many = port.embed_batch(&["hello".to_owned()]).await.unwrap_err();

    for error in [one, many] {
        assert!(
            error
                .to_string()
                .starts_with("Local embedding model missing"),
            "{error}"
        );
    }
    // A failed load leaves no model behind, so the next call tries again.
    assert!(local.model.get().is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_and_non_regular_assets_are_rejected_by_check_and_install() {
    use std::os::unix::fs::symlink;

    let server = Server::start(&[("a.json", A), ("b.onnx", B)]);
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("real.json");
    std::fs::write(&target, A).unwrap();
    symlink(&target, dir.path().join("a.json")).unwrap();

    let err = checked_asset(&assets(), dir.path(), "a.json").unwrap_err();
    assert!(
        err.to_string().contains("cannot be a symlink"),
        "unexpected error: {err:#}"
    );
    let install_err = install_from(dir.path(), &server.base, &assets())
        .await
        .unwrap_err();
    assert!(
        install_err.to_string().contains("cannot be a symlink"),
        "unexpected install error: {install_err:#}"
    );
    // Network was never contacted because the invalid local entry aborted install.
    assert!(server.asked().is_empty());

    // A directory at the asset path is also rejected rather than silently overwritten.
    let dir2 = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir2.path().join("a.json")).unwrap();
    let dir_err = install_from(dir2.path(), &server.base, &assets())
        .await
        .unwrap_err();
    assert!(
        dir_err.to_string().contains("must be a regular file"),
        "unexpected dir error: {dir_err:#}"
    );
}
