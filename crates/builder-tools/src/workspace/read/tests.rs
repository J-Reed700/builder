use super::{
    search::{MAX_SEARCH_CONTEXT_LINES, pattern_meant},
    stream::{MAX_LINE_BYTES, OpenedTextFile},
};
use crate::{Action, MAX_FILE, Workspace};
use builder_core::domain::memory::DigestHasher;
use std::path::{Path, PathBuf};

#[test]
fn the_walk_visits_every_file_in_path_order_however_many() {
    let temp = tempfile::tempdir().unwrap();
    let total = 20_050;
    for i in 0..total {
        std::fs::write(temp.path().join(format!("f{i:05}.txt")), "").unwrap();
    }
    std::fs::write(temp.path().join("z_last.txt"), "needle\n").unwrap();
    let workspace = Workspace::unenforced(temp.path()).unwrap();
    let files = workspace.files(None).unwrap();
    let mut expected: Vec<PathBuf> = (0..total)
        .map(|i| PathBuf::from(format!("f{i:05}.txt")))
        .collect();
    expected.push(PathBuf::from("z_last.txt"));
    assert_eq!(files, expected);
    // Search reaches the last file of a large tree.
    let found = workspace
        .search_files("needle", None, false, false, 0)
        .unwrap();
    assert!(found.contains("z_last.txt"), "{found}");
}

#[test]
fn too_much_search_context_is_served_at_the_cap() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
    let workspace = Workspace::unenforced(temp.path()).unwrap();
    let found = workspace
        .search_files("two", None, false, false, MAX_SEARCH_CONTEXT_LINES + 1)
        .unwrap();
    assert!(found.contains("a.txt:2: two"), "{found}");
    assert!(
        found.ends_with(&format!(
            "\n[context_lines capped at {MAX_SEARCH_CONTEXT_LINES}]"
        )),
        "{found}"
    );
}

#[test]
fn a_search_that_finds_nothing_says_what_was_searched() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::write(root.join("a.py"), "from collections import Counter\n").unwrap();
    std::fs::write(root.join("b.py"), "groups = defaultdict(list)\n").unwrap();
    std::fs::write(root.join(".gitignore"), "out/\n").unwrap();
    std::fs::create_dir(root.join("out")).unwrap();
    std::fs::write(root.join("out/problem.json"), "{}\n").unwrap();
    std::fs::write(root.join("out/.env"), "KEY=1\n").unwrap();
    let workspace = Workspace::unenforced(root).unwrap();
    let search = |query: &str, glob: Option<&str>, regex: bool| {
        workspace
            .search_files(query, glob, regex, false, 0)
            .unwrap()
    };

    assert_eq!(
        search("deque", Some("*.py"), false),
        "No matches for `deque` as literal text in 2 files matching `*.py`. Ignored and hidden files are not searched."
    );
    // A pattern sent as text is tried as the pattern, and the result says so.
    for query in ["Counter|defaultdict", r"Counter\|defaultdict"] {
        let found = search(query, None, false);
        assert!(
            found.contains("a.py:1:") && found.contains("b.py:1:"),
            "{found}"
        );
        assert!(found.contains("Set regex=true"), "{found}");
    }
    assert!(search(r"\.absent\(", None, false).contains("or as a regular expression in"));
    // Text that only looks a little like a pattern is not one.
    for text in ["a || b", "x |", "list[int]", "a | b"] {
        assert!(pattern_meant(text, false).is_none(), "{text}");
    }
    assert!(pattern_meant(r"\s*|x", false).is_none(), "matches any line");
    assert!(search(r"Counter\|deque", None, true).contains("write | between"));
    assert!(search("one\ntwo", None, false).contains("within one line"));

    // A glob that names no searched file is not a search that found nothing.
    assert_eq!(
        search("anything", Some("**/*.rs"), false),
        "No files matched glob `**/*.rs`, so nothing was searched."
    );
    let ignored = search("anything", Some("**/problem.json"), false);
    assert!(
        ignored.contains("nothing was searched")
            && ignored.contains(&Path::new("out").join("problem.json").display().to_string()),
        "{ignored}"
    );
    // A protected or gated file is not named.
    std::fs::create_dir(root.join(".buildog")).unwrap();
    std::fs::write(root.join(".buildog/hooks.toml"), "secret = true\n").unwrap();
    assert!(!search("KEY", Some("**/.env"), false).contains("such as"));
    assert!(!search("secret", Some("**/hooks.toml"), false).contains("such as"));
    let listed = workspace
        .inspect(&Action::ListFiles {
            glob: Some("**/problem.json".into()),
        })
        .unwrap();
    assert_eq!(listed, ignored);

    let error = workspace
        .search_files("run(", None, true, false, 0)
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("leave out regex"),
        "{error:#}"
    );
}

#[test]
fn a_file_shorter_than_a_signature_is_read_whole_and_an_image_is_named() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::unenforced(temp.path()).unwrap();
    std::fs::write(temp.path().join("tiny.txt"), "hi\n").unwrap();
    assert_eq!(
        workspace.read(&temp.path().join("tiny.txt")).unwrap(),
        "hi\n"
    );
    // A WebP gives its size 30 bytes in, past what one short read may return.
    let mut webp = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0".to_vec();
    webp.extend([0; 4]);
    webp.extend([9, 0, 0, 19, 0, 0]);
    std::fs::write(temp.path().join("w.dat"), webp).unwrap();
    let error = workspace.read(&temp.path().join("w.dat")).unwrap_err();
    assert!(error.to_string().contains("WEBP image"), "{error}");
    // Text that merely begins like a GIF is read as text.
    std::fs::write(temp.path().join("t.txt"), "GIF89a is a format\n").unwrap();
    assert_eq!(
        workspace.read(&temp.path().join("t.txt")).unwrap(),
        "GIF89a is a format\n"
    );
}

#[cfg(unix)]
#[test]
fn a_named_pipe_is_refused_without_waiting_for_a_writer() {
    let temp = tempfile::tempdir().unwrap();
    let pipe = temp.path().join("pipe");
    let made = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .unwrap();
    assert!(made.success());
    let workspace = Workspace::unenforced(temp.path()).unwrap();
    let error = workspace.read_range("pipe", None, None, false).unwrap_err();
    assert!(error.to_string().contains("Not a regular file"), "{error}");
    let error = workspace.read_bounded(&pipe, Some(MAX_FILE)).unwrap_err();
    assert!(error.to_string().contains("Not a regular file"), "{error}");
}

#[test]
fn a_file_of_any_size_reads_and_searches_and_binary_is_refused_from_its_head() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::unenforced(temp.path()).unwrap();
    // Larger than the 4 MiB a spilled tool output may be, so the model
    // can always read back its own output.
    let mut big = String::new();
    let mut line = 0;
    while big.len() < 5 * 1024 * 1024 {
        line += 1;
        big.push_str(&format!("row {line}: some text\n"));
    }
    big.push_str("needle at the end\n");
    std::fs::write(temp.path().join("big.txt"), &big).unwrap();
    let shown = workspace
        .read_range("big.txt", Some(line + 1), None, false)
        .unwrap();
    assert!(shown.contains("needle at the end"), "{shown}");
    let found = workspace
        .search_files("needle at the end", None, false, false, 0)
        .unwrap();
    assert!(found.contains("big.txt"), "{found}");

    let mut binary = vec![0xFF, 0xFE, 0x00, 0x81];
    binary.extend(std::iter::repeat_n(b'x', 1024));
    std::fs::write(temp.path().join("blob.bin"), binary).unwrap();
    let error = workspace
        .read(&temp.path().join("blob.bin"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("not text"), "{error}");

    // Valid UTF-8 containing NUL bytes (e.g. sparse zeros or tar headers)
    // is still binary and must be refused.
    let mut nul_only = vec![b'a', b'b', 0x00, b'c', b'd'];
    nul_only.extend(std::iter::repeat_n(0u8, 1024));
    std::fs::write(temp.path().join("zeros.bin"), nul_only).unwrap();
    let error = workspace
        .read(&temp.path().join("zeros.bin"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("not text"), "{error}");
    let error = workspace
        .read_range("zeros.bin", None, None, false)
        .unwrap_err()
        .to_string();
    assert!(error.contains("not text"), "{error}");

    // Bounded edit reads refuse oversized files before reading them.
    let error = workspace
        .read_bounded(&temp.path().join("big.txt"), Some(MAX_FILE))
        .unwrap_err()
        .to_string();
    assert!(error.contains("exceeds"), "{error}");
}

#[test]
fn oversized_single_line_bounds_ram_and_still_hashes_and_validates_full_line() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = Workspace::unenforced(temp.path()).unwrap();

    // Single physical line larger than MAX_LINE_BYTES with multi-byte UTF-8
    // straddling the MAX_LINE_BYTES cap boundary.
    let mut huge_line = "a".repeat(MAX_LINE_BYTES - 1);
    huge_line.push('🦀');
    huge_line.push_str(&"b".repeat(128 * 1024));
    huge_line.push_str("\nsecond line\n");
    let path = temp.path().join("minified.js");
    std::fs::write(&path, &huge_line).unwrap();

    // Direct OpenedTextFile::next_line bounds `raw` to MAX_LINE_BYTES while
    // hashing every byte of the physical line accurately.
    let mut opened = OpenedTextFile::open(&path, None).unwrap();
    let mut raw = Vec::new();
    let mut bytes_read = 0u64;
    let mut hasher = DigestHasher::new();
    let first = opened
        .next_line(&mut raw, &mut bytes_read, Some(&mut hasher))
        .unwrap()
        .unwrap();
    assert!(first.truncated);
    assert!(raw.len() <= MAX_LINE_BYTES);
    assert!(first.text.len() <= MAX_LINE_BYTES);
    let second = opened
        .next_line(&mut raw, &mut bytes_read, Some(&mut hasher))
        .unwrap()
        .unwrap();
    assert!(!second.truncated);
    assert_eq!(second.text, "second line");
    assert!(
        opened
            .next_line(&mut raw, &mut bytes_read, Some(&mut hasher))
            .unwrap()
            .is_none()
    );
    assert_eq!(bytes_read, huge_line.len() as u64);
    assert_eq!(
        hasher.finish(),
        builder_core::domain::memory::digest(huge_line.as_bytes())
    );

    // `source_hash` and `read_range` work seamlessly on the oversized line.
    assert_eq!(
        workspace.source_hash("minified.js").unwrap(),
        builder_core::domain::memory::digest(huge_line.as_bytes())
    );
    let shown = workspace
        .read_range("minified.js", Some(2), Some(2), false)
        .unwrap();
    assert!(shown.contains("    2|second line"), "{shown}");

    // A NUL byte past MAX_LINE_BYTES is still rejected as non-text.
    let mut bad_tail = vec![b'a'; MAX_LINE_BYTES + 1024];
    bad_tail.push(0);
    bad_tail.push(b'\n');
    std::fs::write(temp.path().join("bad_tail.txt"), bad_tail).unwrap();
    let err = workspace.source_hash("bad_tail.txt").unwrap_err();
    assert!(err.to_string().contains("not text"), "{err}");
}

#[test]
fn a_search_names_the_source_files_it_could_not_read_to_the_end() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::write(root.join("ok.c"), "int plain;\n").unwrap();
    std::fs::write(
        root.join("latin.c"),
        b"int first;\n/* caf\xe9 */\nint needle;\n",
    )
    .unwrap();
    std::fs::write(root.join("blob.bin"), b"\x00\x01\xff\xfe").unwrap();
    let workspace = Workspace::unenforced(root).unwrap();
    for query in ["needle", "plain"] {
        let found = workspace
            .search_files(query, None, false, false, 0)
            .unwrap();
        assert!(found.contains("Not fully searched"), "{found}");
        assert!(found.contains("latin.c"), "{found}");
        assert!(!found.contains("blob.bin"), "{found}");
    }
    let found = workspace
        .search_files("plain", Some("ok.c"), false, false, 0)
        .unwrap();
    assert!(!found.contains("Not fully searched"), "{found}");
}
