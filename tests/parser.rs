//! End-to-end tests of the todo file format: streaming reads, disk writes and the byte-level
//! guarantees of a rewrite.

use std::{fs, io::Write as _, path::Path};

use tempfile::TempDir;
use todograph::{
    model::TodoMeta,
    parser::{self, FileFormat, LineEnding, MAX_FRONTMATTER_BYTES, ParseError},
};

const TS: &str = "2026-11-27T12:00:00Z";

fn ts() -> todograph::model::Timestamp {
    TS.parse().expect("valid timestamp")
}

fn write_file(dir: &TempDir, name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let path = dir.path().join(name);
    let mut file = fs::File::create(&path).expect("the temp file can be created");
    file.write_all(bytes).expect("the temp file can be written");
    path
}

fn frontmatter() -> String {
    format!("---\ndescription: ship it\ncreated_at: {TS}\nupdated_at: {TS}\n---\n")
}

/// Frontmatter that must parse, with an unknown key before the required ones.
fn rich_frontmatter() -> String {
    format!(
        "---\nscore: 42\ndescription: ship it\ndeps: [b, c]\ncreated_at: {TS}\nupdated_at: \
         {TS}\n---\n"
    )
}

#[test]
fn read_frontmatter_only_never_reaches_the_body() {
    let dir = TempDir::new().expect("a temp dir");
    // The body is far past every cap and would fail as frontmatter: more `---` lines than a
    // block may hold and an unterminated quote.
    let mut bytes = frontmatter().into_bytes();
    let line = "---\n\"unterminated quote and a lot of padding\n";
    for _ in 0..(MAX_FRONTMATTER_BYTES / line.len() + 2) {
        bytes.extend_from_slice(line.as_bytes());
    }
    let path = write_file(&dir, "a.md", &bytes);

    let read = parser::read_frontmatter_only(&path).expect("the file reads");
    assert!(read.diagnostics.is_empty(), "{:?}", read.diagnostics);
    assert_eq!(read.meta.as_ref().map(|meta| meta.id.as_str()), Some("a"));

    // `read_full` sees the same frontmatter and the whole body.
    let full = parser::read_full(&path).expect("the file reads");
    assert!(full.diagnostics.is_empty(), "{:?}", full.diagnostics);
    assert_eq!(full.meta, read.meta);
    assert_eq!(full.raw.body, &bytes[frontmatter().len()..]);
}

#[test]
fn read_full_keeps_the_layout_of_the_file() {
    let dir = TempDir::new().expect("a temp dir");
    let body = b"body with \r\n mixed \n endings, no trailing newline".to_vec();
    let mut bytes = b"\xEF\xBB\xBF".to_vec();
    bytes.extend_from_slice(
        format!("---\r\ndescription: ship it\r\ncreated_at: {TS}\r\nupdated_at: {TS}\r\n---\r\n")
            .as_bytes(),
    );
    bytes.extend_from_slice(&body);
    let path = write_file(&dir, "a.md", &bytes);

    let full = parser::read_full(&path).expect("the file reads");
    assert!(full.diagnostics.is_empty(), "{:?}", full.diagnostics);
    assert!(full.raw.bom);
    assert_eq!(full.raw.line_ending, LineEnding::Crlf);
    assert_eq!(full.raw.body, body);

    // A rendered file reads back as the same meta with the same body, and renders byte-identical.
    let meta = full.meta.expect("a well-formed frontmatter");
    let rendered =
        parser::render(&meta, &full.raw.body, full.raw.format()).expect("a known meta renders");
    assert!(rendered.starts_with(b"\xEF\xBB\xBF---\r\n"));
    let canonical_dir = TempDir::new().expect("a temp dir");
    let canonical = write_file(&canonical_dir, "a.md", &rendered);
    let again = parser::read_full(&canonical).expect("the file reads");
    assert!(again.diagnostics.is_empty(), "{:?}", again.diagnostics);
    assert_eq!(again.meta, Some(meta));
    assert_eq!(again.raw.body, body);
    assert!(rendered.ends_with(&body));
}

#[test]
fn a_rewrite_keeps_the_body_bytes_and_unknown_keys() {
    let dir = TempDir::new().expect("a temp dir");
    let body = b"# Notes\n\r\nlast line, no trailing newline".to_vec();
    let mut bytes = rich_frontmatter().into_bytes();
    bytes.extend_from_slice(&body);
    let path = write_file(&dir, "a.md", &bytes);

    let mut meta = parser::read_full(&path)
        .expect("the file reads")
        .meta
        .expect("a well-formed frontmatter");
    meta.description = "ship it, again".to_owned();
    meta.updated_at = "2026-11-28T09:30:00Z".parse().expect("valid timestamp");

    parser::write_frontmatter_preserving_body(&path, &meta).expect("the file rewrites");

    let full = parser::read_full(&path).expect("the file reads");
    assert!(full.diagnostics.is_empty(), "{:?}", full.diagnostics);
    assert_eq!(full.meta, Some(meta.clone()));
    assert_eq!(full.raw.body, body);
    // `score: 42` survives as an unknown key.
    assert!(full.raw.frontmatter_text().contains("score: 42"));
    // The rewrite is stable.
    let rendered =
        parser::render(&meta, &full.raw.body, full.raw.format()).expect("a known meta renders");
    assert_eq!(fs::read(&path).expect("the file reads"), rendered);
}

#[test]
fn write_round_trips_through_the_disk() {
    let dir = TempDir::new().expect("a temp dir");
    let mut meta = TodoMeta::new("a", "ship it", ts());
    meta.tags = vec!["release".to_owned(), "a: b".to_owned()];
    meta.deps = vec!["b-c_9".to_owned()];

    let path = dir.path().join("a.md");
    parser::write(&path, &meta, b"body\n", FileFormat::default()).expect("the file writes");
    let full = parser::read_full(&path).expect("the file reads");
    assert!(full.diagnostics.is_empty(), "{:?}", full.diagnostics);
    assert_eq!(full.meta, Some(meta.clone()));
    assert_eq!(full.raw.body, b"body\n");

    // A rewrite of a rendered file is byte-identical.
    let rendered =
        parser::render(&meta, b"body\n", FileFormat::default()).expect("a known meta renders");
    assert_eq!(fs::read(&path).expect("the file reads"), rendered);
}

#[test]
fn write_frontmatter_preserving_body_rejects_files_without_frontmatter() {
    let dir = TempDir::new().expect("a temp dir");
    let path = write_file(&dir, "a.md", b"just a markdown file\n");
    let meta = TodoMeta::new("a", "ship it", ts());
    match parser::write_frontmatter_preserving_body(&path, &meta) {
        Err(ParseError::NoFrontmatter { .. }) => (),
        other => panic!("expected NoFrontmatter, got {other:?}"),
    }
    // Nothing was written.
    assert_eq!(
        fs::read(&path).expect("the file reads"),
        b"just a markdown file\n"
    );
}

#[test]
fn unreadable_paths_fail_with_an_io_error() {
    let dir = TempDir::new().expect("a temp dir");
    let missing = dir.path().join("missing.md");
    for error in [
        parser::read_frontmatter_only(&missing).err(),
        parser::read_full(&missing).err(),
    ] {
        assert!(matches!(error, Some(ParseError::Io { .. })));
    }
    // A directory has no file name to derive an id from.
    assert!(matches!(
        parser::read_full(Path::new("/")).err(),
        Some(ParseError::Io { .. })
    ));
}
