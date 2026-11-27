//! The todo file format: YAML frontmatter between two `---` lines, then a Markdown body.
//!
//! Reading never fails on bad content. Each problem becomes an error [`Diagnostic`] and the file
//! yields no [`TodoMeta`]; [`ParseError`] is reserved for I/O failures.
//!
//! [`read_frontmatter_only`] stops right after the closing `---`, so indexing a file never reads
//! its body. A rewrite keeps the body bytes, the BOM and the line ending of the file it replaces.

use std::{
    borrow::Cow,
    fmt::Write as _,
    fs::{self, File},
    io::{self, BufRead, BufReader, Cursor, Read, Write as _},
    path::{Path, PathBuf},
    str,
};

use serde::de::DeserializeOwned;
use serde_norway::{Mapping, Value};

use crate::model::{
    Diagnostic, DiagnosticCode, InvalidId, Priority, Severity, Timestamp, TodoMeta, TodoStatus,
    TodoType, validate_id,
};

/// Most bytes allowed between the two `---` lines, line endings included.
pub const MAX_FRONTMATTER_BYTES: usize = 64 * 1024;
/// Most lines allowed between the two `---` lines.
pub const MAX_FRONTMATTER_LINES: usize = 256;

const BYTE_CAP: u64 = MAX_FRONTMATTER_BYTES as u64;
/// Bytes a bounded line read may go past the byte cap, so that a `---` line with trailing blanks
/// right after a full block is still read whole.
const LINE_SLACK: u64 = 16;
const UTF8_BOM: [u8; 3] = [0xef, 0xbb, 0xbf];
const MAX_SHOWN: usize = 60;
/// Frontmatter of a valid todo file.
const FRONTMATTER_TEMPLATE: &str = concat!(
    "a line `---`, the lines `description: <one-line summary>`, ",
    "`created_at: <RFC 3339 UTC timestamp>` and `updated_at: <RFC 3339 UTC timestamp>`, ",
    "then a line `---`"
);

/// Line ending of a todo file. A rewrite reuses the ending of the first line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineEnding {
    #[default]
    Lf,
    Crlf,
}

impl LineEnding {
    /// The ending as stored: `"\n"` or `"\r\n"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::Crlf => "\r\n",
        }
    }
}

/// Byte-level layout of a todo file that a rewrite must keep. The default (LF, no BOM) is the
/// layout of a new file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FileFormat {
    /// Whether the file starts with a UTF-8 BOM.
    pub bom: bool,
    /// Line ending of the frontmatter.
    pub line_ending: LineEnding,
}

/// A todo file split into its raw parts, exactly as stored.
///
/// Without a closed frontmatter block, `frontmatter` holds the lines read after the opening `---`
/// (nothing when there is none) and `body` the rest of the file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawTodo {
    /// Whether the file starts with a UTF-8 BOM.
    pub bom: bool,
    /// Ending of the first line.
    pub line_ending: LineEnding,
    /// Bytes between the two `---` lines, line endings included.
    pub frontmatter: Vec<u8>,
    /// Bytes after the closing `---` line.
    pub body: Vec<u8>,
}

impl RawTodo {
    /// The layout a rewrite of this file must keep.
    #[must_use]
    pub const fn format(&self) -> FileFormat {
        FileFormat {
            bom: self.bom,
            line_ending: self.line_ending,
        }
    }

    /// [`Self::frontmatter`] for display: invalid UTF-8 becomes U+FFFD.
    #[must_use]
    pub fn frontmatter_text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.frontmatter)
    }

    /// [`Self::body`] for display: invalid UTF-8 becomes U+FFFD.
    #[must_use]
    pub fn body_text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
    }
}

/// Frontmatter of one todo file, parsed or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTodo {
    /// `None` whenever `diagnostics` is not empty.
    pub meta: Option<TodoMeta>,
    /// Problems found in the frontmatter.
    pub diagnostics: Vec<Diagnostic>,
}

/// One todo file: its frontmatter, the problems found in it and its raw parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullTodo {
    /// `None` whenever `diagnostics` is not empty.
    pub meta: Option<TodoMeta>,
    /// Problems found in the frontmatter.
    pub diagnostics: Vec<Diagnostic>,
    /// The file as stored.
    pub raw: RawTodo,
}

/// Why a todo file could not be read or written. Bad content is reported as diagnostics instead.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    /// The file could not be opened, read or written.
    #[error("`{}`: {source}", path.display())]
    Io {
        /// The file that failed.
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The file has no frontmatter block to replace.
    #[error(
        "`{}` has no frontmatter block delimited by `---` lines; run `todograph doctor` and fix \
         the file first",
        path.display()
    )]
    NoFrontmatter {
        /// The file without a frontmatter block.
        path: PathBuf,
    },
    /// A frontmatter value has no YAML representation.
    #[error(
        "`{}` has a frontmatter value that cannot be written as YAML: {source}",
        path.display()
    )]
    Serialize {
        /// The file that was being written.
        path: PathBuf,
        #[source]
        source: serde_norway::Error,
    },
}

fn io_error(path: impl AsRef<Path>, source: io::Error) -> ParseError {
    ParseError::Io {
        path: path.as_ref().to_owned(),
        source,
    }
}

fn file_name(path: &Path) -> Result<String, ParseError> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| {
            io_error(
                path,
                io::Error::new(io::ErrorKind::InvalidInput, "the path has no file name"),
            )
        })
}

/// Reads the frontmatter of the todo file `path` without reading its body.
///
/// The file is streamed line by line through the closing `---`, where the handle is dropped. The
/// id is the file name without its `.md` extension.
///
/// # Errors
///
/// Only when `path` cannot be opened or read.
pub fn read_frontmatter_only(path: &Path) -> Result<ParsedTodo, ParseError> {
    let name = file_name(path)?;
    let file = File::open(path).map_err(|source| io_error(path, source))?;
    let split =
        split_reader(BufReader::new(file), Tail::Skip).map_err(|source| io_error(path, source))?;
    let FullTodo {
        meta, diagnostics, ..
    } = interpret(split, &name);
    Ok(ParsedTodo { meta, diagnostics })
}

/// Reads the whole todo file `path`: its raw parts and the problems found in the frontmatter.
///
/// # Errors
///
/// Only when `path` cannot be read.
pub fn read_full(path: &Path) -> Result<FullTodo, ParseError> {
    let name = file_name(path)?;
    let bytes = fs::read(path).map_err(|source| io_error(path, source))?;
    Ok(parse(&name, &bytes))
}

/// Pure counterpart of [`read_full`]: interprets `bytes` as the content of the file `file_name`.
#[must_use]
pub fn parse(file_name: &str, bytes: &[u8]) -> FullTodo {
    let split = split_reader(Cursor::new(bytes), Tail::Read).expect("a cursor cannot fail");
    interpret(split, file_name)
}

/// The bytes of the todo file that holds `meta` and `body` in `format`.
///
/// The frontmatter is a block mapping with one key per line, lists in flow style and every
/// scalar on a single line, closed by `---` and one line ending. The same meta always gives the
/// same bytes. Values of unknown keys are emitted by `serde_norway` unless they are strings.
///
/// # Errors
///
/// When the value of an unknown key cannot be emitted as YAML.
pub fn render(
    meta: &TodoMeta,
    body: &[u8],
    format: FileFormat,
) -> Result<Vec<u8>, serde_norway::Error> {
    let eol = format.line_ending.as_str().as_bytes();
    let mut out = Vec::new();
    if format.bom {
        out.extend_from_slice(&UTF8_BOM);
    }
    out.extend_from_slice(b"---");
    out.extend_from_slice(eol);
    let Value::Mapping(entries) = serde_norway::to_value(meta)? else {
        return Err(serde::ser::Error::custom(
            "frontmatter must serialize to a mapping",
        ));
    };
    for (key, value) in &entries {
        let inline = value.as_str();
        let items = match value {
            Value::Sequence(items) => items.iter().map(Value::as_str).collect::<Option<Vec<_>>>(),
            _ => None,
        };
        match (key.as_str(), inline, items) {
            (Some(key), Some(text), _) => {
                write_scalar(&mut out, key, Context::Key);
                out.extend_from_slice(b": ");
                write_scalar(&mut out, text, Context::Value);
            },
            (Some(key), None, Some(items)) => {
                write_scalar(&mut out, key, Context::Key);
                out.extend_from_slice(b": [");
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.extend_from_slice(b", ");
                    }
                    write_scalar(&mut out, item, Context::Element);
                }
                out.push(b']');
            },
            (..) => {
                write_foreign(&mut out, key, value, format)?;
                continue;
            },
        }
        out.extend_from_slice(eol);
    }
    out.extend_from_slice(b"---");
    out.extend_from_slice(eol);
    out.extend_from_slice(body);
    Ok(out)
}

/// Writes one frontmatter entry that has no layout of its own (a non-string key, a map, a list
/// of non-strings, a tagged value) with `serde_norway`, in block style.
fn write_foreign(
    out: &mut Vec<u8>,
    key: &Value,
    value: &Value,
    format: FileFormat,
) -> Result<(), serde_norway::Error> {
    let mut single = Mapping::new();
    single.insert(key.clone(), value.clone());
    let text = serde_norway::to_string(&single)?;
    if format.line_ending == LineEnding::Crlf {
        out.extend(text.replace('\n', "\r\n").as_bytes());
    } else {
        out.extend_from_slice(text.as_bytes());
    }
    Ok(())
}

/// Writes the file [`render`] produces to `target`, creating or truncating it.
///
/// Callers that need an atomic update write to a temporary path and rename it themselves.
///
/// # Errors
///
/// When `target` cannot be written or the frontmatter cannot be rendered.
pub fn write(
    target: &Path,
    meta: &TodoMeta,
    body: &[u8],
    format: FileFormat,
) -> Result<(), ParseError> {
    let bytes = render(meta, body, format).map_err(|source| ParseError::Serialize {
        path: target.to_owned(),
        source,
    })?;
    fs::write(target, bytes).map_err(|source| io_error(target, source))
}

/// Rewrites `path` in place with `new_meta` and the body it has on disk.
///
/// The body bytes, the BOM and the line ending are kept. Pass a meta that comes from
/// [`read_frontmatter_only`] or [`read_full`] so that unknown keys survive.
///
/// # Errors
///
/// When `path` has no frontmatter block or cannot be read or written.
pub fn write_frontmatter_preserving_body(
    path: &Path,
    new_meta: &TodoMeta,
) -> Result<(), ParseError> {
    let file = File::open(path).map_err(|source| io_error(path, source))?;
    let split =
        split_reader(BufReader::new(file), Tail::Read).map_err(|source| io_error(path, source))?;
    if split.status != Status::Closed {
        return Err(ParseError::NoFrontmatter {
            path: path.to_owned(),
        });
    }
    write(path, new_meta, &split.raw.body, split.raw.format())
}

/// What happens to the bytes after the frontmatter.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tail {
    /// They are left unread.
    Skip,
    /// They are collected into [`RawTodo::body`].
    Read,
}

/// Outcome of locating the frontmatter block of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    /// Both `---` lines were found within the caps.
    Closed,
    /// The file has no bytes.
    Empty,
    /// The first line is not a `---` line. `first` is that line for a message.
    NoOpening { first: String },
    /// The file ended after `lines` content lines without a closing `---`.
    Unclosed { lines: usize },
    /// A closing `---` was still missing after `lines` content lines and `bytes` bytes.
    TooLarge { lines: usize, bytes: usize },
}

impl Status {
    /// The diagnostic for a file whose frontmatter block is missing, `None` when it is closed.
    fn diagnostic(&self, target: &Target<'_>) -> Option<Diagnostic> {
        let file = target.file;
        Some(match self {
            Self::Closed => return None,
            Self::Empty => target.error(
                DiagnosticCode::MissingFrontmatter,
                format!("`{file}` is empty"),
                format!("Write `{file}` as {FRONTMATTER_TEMPLATE}, then the markdown body."),
            ),
            Self::NoOpening { first } => target.error(
                DiagnosticCode::MissingFrontmatter,
                format!("`{file}` does not start with a `---` line (line 1 is {first})"),
                format!("In `{file}`, insert {FRONTMATTER_TEMPLATE} before the content."),
            ),
            Self::Unclosed { lines } => target.error(
                DiagnosticCode::UnclosedFrontmatter,
                format!(
                    "frontmatter of `{file}` is not closed: the file ends at line {} without a \
                     `---` line",
                    lines + 1
                ),
                format!(
                    "In `{file}`, add a line `---` after line {} to close the frontmatter opened \
                     on line 1.",
                    lines + 1
                ),
            ),
            Self::TooLarge { lines, bytes } => target.error(
                DiagnosticCode::FrontmatterTooLarge,
                format!(
                    "frontmatter of `{file}` has no closing `---` line within \
                     {MAX_FRONTMATTER_LINES} lines and {MAX_FRONTMATTER_BYTES} bytes ({bytes} \
                     bytes on {lines} lines were read)"
                ),
                format!(
                    "In `{file}`, move the closing `---` line up to line {} or earlier: the \
                     frontmatter may hold at most {MAX_FRONTMATTER_LINES} lines and \
                     {MAX_FRONTMATTER_BYTES} bytes.",
                    MAX_FRONTMATTER_LINES + 2
                ),
            ),
        })
    }
}

struct Split {
    raw: RawTodo,
    status: Status,
}

/// The text of a line, and its ending when the line has one.
fn split_ending(line: &[u8]) -> (&[u8], Option<LineEnding>) {
    if let Some(text) = line.strip_suffix(b"\r\n") {
        (text, Some(LineEnding::Crlf))
    } else if let Some(text) = line.strip_suffix(b"\n") {
        (text, Some(LineEnding::Lf))
    } else {
        (line, None)
    }
}

fn is_delimiter(text: &[u8]) -> bool {
    text.starts_with(b"---") && text[3..].iter().all(|byte| *byte == b' ' || *byte == b'\t')
}

/// Reads one line into `line`, at most `limit` bytes: a longer line is cut.
fn read_line<R: BufRead>(reader: &mut R, limit: u64, line: &mut Vec<u8>) -> io::Result<usize> {
    (&mut *reader).take(limit).read_until(b'\n', line)
}

fn cap_left(read: usize) -> u64 {
    BYTE_CAP.saturating_sub(u64::try_from(read).unwrap_or(u64::MAX))
}

/// Locates the frontmatter of a stream. At most [`MAX_FRONTMATTER_BYTES`] bytes and
/// [`MAX_FRONTMATTER_LINES`] lines are read, plus [`LINE_SLACK`] bytes for the closing `---`.
fn split_reader<R: BufRead>(mut reader: R, tail: Tail) -> io::Result<Split> {
    let mut raw = RawTodo::default();
    // Up to three bytes are pulled to recognize a BOM. `BufRead` cannot peek, so they start the
    // first line when there is none.
    let mut first = Vec::new();
    while first.len() < UTF8_BOM.len() {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            break;
        }
        let take = (UTF8_BOM.len() - first.len()).min(buf.len());
        first.extend_from_slice(&buf[..take]);
        reader.consume(take);
    }
    if first.as_slice() == UTF8_BOM {
        raw.bom = true;
        first.clear();
    }
    read_line(&mut reader, BYTE_CAP + LINE_SLACK, &mut first)?;
    let (text, ending) = split_ending(&first);
    let status = if first.is_empty() {
        Status::Empty
    } else if !is_delimiter(text) {
        Status::NoOpening {
            first: shown_line(text),
        }
    } else {
        raw.line_ending = ending.unwrap_or_default();
        read_block(&mut reader, &mut raw)?
    };
    if tail == Tail::Read {
        // The opening line belongs to the frontmatter once it was found; without one the whole
        // file is body.
        if matches!(status, Status::Empty | Status::NoOpening { .. }) {
            raw.body.extend_from_slice(&first);
        }
        reader.read_to_end(&mut raw.body)?;
    }
    Ok(Split { raw, status })
}

/// Reads the lines after the opening `---` into [`RawTodo::frontmatter`] until the closing one.
fn read_block<R: BufRead>(reader: &mut R, raw: &mut RawTodo) -> io::Result<Status> {
    let block = &mut raw.frontmatter;
    let mut line = Vec::new();
    let mut lines = 0;
    loop {
        line.clear();
        let limit = cap_left(block.len()) + LINE_SLACK;
        let read = read_line(reader, limit, &mut line)?;
        if read == 0 {
            return Ok(Status::Unclosed { lines });
        }
        let (text, ending) = split_ending(&line);
        // The read hit its limit inside a line that has more bytes: the fragment is not a
        // whole line, so it cannot be judged for a closing `---`. A longer line may merely
        // start like one, so the cap is the verdict.
        if u64::try_from(read).is_ok_and(|read| read == limit)
            && ending.is_none()
            && !reader.fill_buf()?.is_empty()
        {
            return Ok(Status::TooLarge {
                lines,
                bytes: block.len() + read,
            });
        }
        if is_delimiter(text) {
            return Ok(Status::Closed);
        }
        lines += 1;
        block.extend_from_slice(&line);
        if block.len() > MAX_FRONTMATTER_BYTES || lines > MAX_FRONTMATTER_LINES {
            return Ok(Status::TooLarge {
                lines,
                bytes: block.len(),
            });
        }
    }
}

/// Interprets a split file: diagnostics for everything that is wrong, and the meta when nothing
/// is.
fn interpret(split: Split, file_name: &str) -> FullTodo {
    let Split { raw, status } = split;
    let target = Target {
        file: file_name,
        id: file_name.strip_suffix(".md").unwrap_or(file_name),
    };
    let mut diagnostics = Vec::new();
    let meta = match validate_id(target.id) {
        Err(err) => {
            diagnostics.push(invalid_file_name(&target, &err));
            None
        },
        Ok(()) => match status {
            Status::Closed => frontmatter(&raw, &target, &mut diagnostics),
            broken => {
                diagnostics.extend(broken.diagnostic(&target));
                None
            },
        },
    };
    FullTodo {
        meta,
        diagnostics,
        raw,
    }
}

/// Every frontmatter key [`TodoMeta`] models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KnownKey {
    Id,
    Description,
    Status,
    Priority,
    Type,
    Deps,
    Tags,
    Assignee,
    CreatedAt,
    UpdatedAt,
    DoneAt,
}

impl KnownKey {
    const ALL: [Self; 11] = [
        Self::Id,
        Self::Description,
        Self::Status,
        Self::Priority,
        Self::Type,
        Self::Deps,
        Self::Tags,
        Self::Assignee,
        Self::CreatedAt,
        Self::UpdatedAt,
        Self::DoneAt,
    ];
    /// Keys for which `key:` without a value means the default.
    const NULL_IS_ABSENT: [Self; 3] = [Self::Id, Self::Deps, Self::Tags];
    /// Keys every frontmatter must hold.
    const REQUIRED: [Self; 3] = [Self::Description, Self::CreatedAt, Self::UpdatedAt];

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|key| key.name() == name)
    }

    /// Position inside [`Self::ALL`].
    const fn index(self) -> usize {
        self as usize
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::Description => "description",
            Self::Status => "status",
            Self::Priority => "priority",
            Self::Type => "type",
            Self::Deps => "deps",
            Self::Tags => "tags",
            Self::Assignee => "assignee",
            Self::CreatedAt => "created_at",
            Self::UpdatedAt => "updated_at",
            Self::DoneAt => "done_at",
        }
    }

    const fn code(self) -> DiagnosticCode {
        match self {
            Self::Id => DiagnosticCode::IdMismatch,
            Self::Description => DiagnosticCode::MissingDescription,
            Self::Status => DiagnosticCode::InvalidStatus,
            Self::Priority => DiagnosticCode::InvalidPriority,
            Self::Type => DiagnosticCode::InvalidType,
            Self::Deps | Self::Tags | Self::Assignee => DiagnosticCode::InvalidYaml,
            Self::CreatedAt | Self::UpdatedAt | Self::DoneAt => DiagnosticCode::InvalidTimestamp,
        }
    }

    /// The diagnostic for a value that does not fit the key, `None` when it fits.
    fn check(self, value: &Value, target: &Target<'_>, line: Option<usize>) -> Option<Diagnostic> {
        fn fits<T: DeserializeOwned>(value: &Value) -> bool {
            serde_norway::from_value::<T>(value.clone()).is_ok()
        }
        let good: Cow<'_, str> = match self {
            Self::Id => {
                if fits::<String>(value) {
                    return None;
                }
                Cow::Owned(format!("the file name stem `{}`", target.id))
            },
            Self::Description => {
                if fits::<String>(value) {
                    return None;
                }
                Cow::Borrowed("a single string such as `description: <one-line summary>`")
            },
            Self::Status => {
                if fits::<TodoStatus>(value) {
                    return None;
                }
                Cow::Owned(quoted_list(
                    TodoStatus::ALL.iter().map(|status| status.as_str()),
                ))
            },
            Self::Priority => {
                if fits::<Priority>(value) {
                    return None;
                }
                Cow::Borrowed("an integer from `0` (highest) to `3` (lowest)")
            },
            Self::Type => {
                if fits::<TodoType>(value) {
                    return None;
                }
                Cow::Owned(quoted_list(TodoType::ALL.iter().map(|ty| ty.as_str())))
            },
            Self::Deps | Self::Tags | Self::Assignee => {
                let example = match self {
                    Self::Deps => "a list of todo ids such as `deps: [a, b]`",
                    Self::Tags => "a list of strings such as `tags: [docs, urgent]`",
                    _ => "a single name such as `assignee: alice`",
                };
                let parsed = if self == Self::Assignee {
                    serde_norway::from_value::<Option<String>>(value.clone()).map(|_| ())
                } else {
                    serde_norway::from_value::<Vec<String>>(value.clone()).map(|_| ())
                };
                match parsed {
                    Ok(()) => return None,
                    Err(err) => Cow::Owned(format!("{example} ({err})")),
                }
            },
            Self::CreatedAt | Self::UpdatedAt | Self::DoneAt => {
                let parsed = if self == Self::DoneAt {
                    serde_norway::from_value::<Option<Timestamp>>(value.clone()).map(|_| ())
                } else {
                    serde_norway::from_value::<Timestamp>(value.clone()).map(|_| ())
                };
                if parsed.is_ok() {
                    return None;
                }
                Cow::Borrowed("an RFC 3339 UTC timestamp such as `2026-11-27T12:00:00Z`")
            },
        };
        Some(target.invalid_value(self, line, value, &good))
    }

    /// The diagnostic for a required key that is absent.
    fn missing(self, target: &Target<'_>) -> Diagnostic {
        let file = target.file;
        let (message, fix_hint) = match self {
            Self::Description => (
                format!("frontmatter of `{file}` has no `description`"),
                format!(
                    "In `{file}`, add a line `description: <one-line summary>` to the frontmatter."
                ),
            ),
            _ => (
                format!("frontmatter of `{file}` has no `{}`", self.name()),
                format!(
                    "In `{file}`, add a line `{}: 2026-11-27T12:00:00Z` (an RFC 3339 UTC \
                     timestamp) to the frontmatter.",
                    self.name()
                ),
            ),
        };
        target.error(self.code(), message, fix_hint)
    }
}

/// The file being interpreted: its name for diagnostics and the id derived from that name.
#[derive(Clone, Copy)]
struct Target<'a> {
    file: &'a str,
    id: &'a str,
}

impl Target<'_> {
    fn error(&self, code: DiagnosticCode, message: String, fix_hint: String) -> Diagnostic {
        Diagnostic {
            file: self.file.to_owned(),
            severity: Severity::Error,
            code,
            message,
            fix_hint,
        }
    }

    /// Diagnostic for a key whose value does not fit. `good` names what fits, example included.
    fn invalid_value(
        &self,
        key: KnownKey,
        line: Option<usize>,
        value: &Value,
        good: &str,
    ) -> Diagnostic {
        let at = line.map_or_else(String::new, |line| format!(" at line {line}"));
        let name = key.name();
        self.error(
            key.code(),
            format!(
                "`{name}` in `{}`{at} is {}; expected {good}",
                self.file,
                describe(value)
            ),
            format!("In `{}`, set `{name}`{at} to {good}.", self.file),
        )
    }
}

fn invalid_file_name(target: &Target<'_>, err: &InvalidId) -> Diagnostic {
    target.error(
        DiagnosticCode::InvalidId,
        format!(
            "`{}` is not a valid todo file name: {}",
            target.file, err.reason
        ),
        format!(
            "Rename `{}` to `<id>.md` with `<id>` built from `a-z`, `0-9`, `_` and `-`, and set \
             the frontmatter `id` to that `<id>` or remove it.",
            target.file
        ),
    )
}

fn id_mismatch(target: &Target<'_>, line: Option<usize>, id: &str) -> Diagnostic {
    let at = line.map_or_else(String::new, |line| format!(" at line {line}"));
    let message = format!(
        "`id` in `{}`{at} is {}; expected the file name stem `{}`",
        target.file,
        describe(&Value::String(id.to_owned())),
        target.id
    );
    let hint = if validate_id(id).is_ok() {
        format!(
            "In `{}`, set `id`{at} to `{}`, or rename the file to `{id}.md`.",
            target.file, target.id
        )
    } else {
        format!("In `{}`, set `id`{at} to `{}`.", target.file, target.id)
    };
    target.error(DiagnosticCode::IdMismatch, message, hint)
}

/// Validates the frontmatter of a closed block and builds the meta when nothing is wrong.
fn frontmatter(
    raw: &RawTodo,
    target: &Target<'_>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<TodoMeta> {
    let content = match str::from_utf8(&raw.frontmatter) {
        Ok(content) => content,
        Err(err) => {
            diagnostics.push(target.error(
                DiagnosticCode::InvalidYaml,
                format!(
                    "frontmatter of `{}` is not valid UTF-8 (first invalid byte at offset {})",
                    target.file,
                    err.valid_up_to() + 1
                ),
                format!(
                    "In `{}`, save the lines between the `---` lines as UTF-8.",
                    target.file
                ),
            ));
            return None;
        },
    };
    // The opening line is put back, so the line numbers libyaml reports are file line numbers.
    let mut text = String::with_capacity(raw.frontmatter.len() + 5);
    text.push_str("---");
    text.push_str(raw.line_ending.as_str());
    text.push_str(content);
    let mut entries = match serde_norway::from_str::<Value>(&text) {
        Ok(Value::Null) => Mapping::new(),
        Ok(Value::Mapping(entries)) => entries,
        Ok(other) => {
            diagnostics.push(target.error(
                DiagnosticCode::InvalidYaml,
                format!(
                    "frontmatter of `{}` is {}; expected `key: value` lines",
                    describe(&other),
                    target.file
                ),
                format!(
                    "In `{}`, write the frontmatter as `key: value` lines such as `description: \
                     <one-line summary>`.",
                    target.file
                ),
            ));
            return None;
        },
        Err(err) => {
            diagnostics.push(target.error(
                DiagnosticCode::InvalidYaml,
                format!("frontmatter of `{}` is not valid YAML: {err}", target.file),
                format!(
                    "In `{}`, fix the YAML{}. Common causes: an unquoted `: ` inside a value \
                     (quote the value), indentation with tabs, an unclosed `[`, `{{` or quote.",
                    target.file,
                    err.location().map_or_else(String::new, |location| format!(
                        " at line {} column {}",
                        location.line(),
                        location.column()
                    )),
                ),
            ));
            return None;
        },
    };
    for key in KnownKey::NULL_IS_ABSENT {
        if entries.get(key.name()) == Some(&Value::Null) {
            entries.remove(key.name());
        }
    }
    let lines = key_lines(content);
    for (key, value) in &entries {
        let Some(name) = key.as_str() else {
            diagnostics.push(target.error(
                DiagnosticCode::InvalidYaml,
                format!(
                    "frontmatter of `{}` has a key that is not a string: {}",
                    describe(key),
                    target.file
                ),
                format!("In `{}`, quote the key or remove its line.", target.file),
            ));
            continue;
        };
        if let Some(known) = KnownKey::from_name(name) {
            diagnostics.extend(known.check(value, target, lines[known.index()]));
        }
    }
    for key in KnownKey::REQUIRED {
        if !entries.contains_key(key.name()) {
            diagnostics.push(key.missing(target));
        }
    }
    if !diagnostics.is_empty() {
        return None;
    }
    let mut meta = match serde_norway::from_value::<TodoMeta>(Value::Mapping(entries)) {
        Ok(meta) => meta,
        Err(err) => {
            diagnostics.push(target.error(
                DiagnosticCode::InvalidYaml,
                format!("frontmatter of `{}` cannot be read: {err}", target.file),
                format!(
                    "In `{}`, keep `key: value` lines whose keys are plain strings.",
                    target.file
                ),
            ));
            return None;
        },
    };
    if meta.id.is_empty() {
        target.id.clone_into(&mut meta.id);
    } else if meta.id != target.id {
        let line = lines[KnownKey::Id.index()];
        diagnostics.push(id_mismatch(target, line, &meta.id));
        return None;
    }
    Some(meta)
}

/// File line of the `key:` line of each known key, `None` when there is not exactly one.
fn key_lines(content: &str) -> [Option<usize>; 11] {
    let mut lines = [None; 11];
    let mut twice = [false; 11];
    for (index, line) in content.lines().enumerate() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(known) = KnownKey::from_name(key) else {
            continue;
        };
        if rest.is_empty() || rest.starts_with([' ', '\t']) {
            let slot = known.index();
            if lines[slot].is_some() {
                twice[slot] = true;
            } else {
                lines[slot] = Some(index + 2);
            }
        }
    }
    for (slot, twice) in twice.iter().enumerate() {
        if *twice {
            lines[slot] = None;
        }
    }
    lines
}

/// A YAML value in one short phrase for a message: `` `finished` ``, `empty`, `a list`.
fn describe(value: &Value) -> String {
    let scalar = match value {
        Value::Null => return "empty".to_owned(),
        Value::Bool(boolean) => boolean.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.escape_debug().to_string(),
        Value::Sequence(_) => return "a list".to_owned(),
        Value::Mapping(_) => return "a mapping".to_owned(),
        Value::Tagged(_) => return "a tagged value".to_owned(),
    };
    let mut shown: String = scalar.chars().take(MAX_SHOWN).collect();
    if shown.chars().count() < scalar.chars().count() {
        shown.push_str("...");
    }
    format!("`{shown}`")
}

/// A line for a message: lossy, cut to [`MAX_SHOWN`] chars, `empty` when blank.
fn shown_line(line: &[u8]) -> String {
    let text = String::from_utf8_lossy(line);
    let text = text.trim();
    if text.is_empty() {
        return "empty".to_owned();
    }
    let mut shown: String = text.chars().take(MAX_SHOWN).collect();
    if shown.chars().count() < text.chars().count() {
        shown.push_str("...");
    }
    format!("`{shown}`")
}

/// `` `a`, `b` or `c` ``
fn quoted_list<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let mut names: Vec<&str> = names.into_iter().collect();
    match names.len() {
        0 => String::new(),
        1 => format!("`{}`", names[0]),
        _ => {
            let last = names.pop().unwrap_or_default();
            let mut joined = String::new();
            for name in &names {
                let _ = write!(joined, "`{name}`, ");
            }
            let _ = write!(joined, "or `{last}`");
            joined
        },
    }
}

/// Where a scalar is written. Each position has its own YAML restrictions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Context {
    /// Value of a block mapping entry.
    Value,
    /// Key of a block mapping entry.
    Key,
    /// Element of a flow sequence.
    Element,
}

impl Context {
    /// A YAML snippet holding `text` in this position.
    fn probe(self, text: &str) -> String {
        match self {
            Self::Value => text.to_owned(),
            Self::Key => format!("{text}: v"),
            Self::Element => format!("[{text}]"),
        }
    }

    /// Whether `parsed` is the snippet of [`Self::probe`] read back with `text` intact.
    fn reads_back(self, parsed: &Value, text: &str) -> bool {
        match (self, parsed) {
            (Self::Value, Value::String(scalar)) => scalar == text,
            (Self::Key, Value::Mapping(entries)) => {
                entries.len() == 1 && entries.get(text).is_some()
            },
            (Self::Element, Value::Sequence(items)) => {
                matches!(items.as_slice(), [Value::String(scalar)] if scalar == text)
            },
            _ => false,
        }
    }
}

/// Words YAML 1.1 resolves to a boolean. Quoted for the sake of readers other than
/// `serde_norway`, which treats all but `true`, `false` and `null` as strings.
fn is_yaml_11_boolean(text: &str) -> bool {
    matches!(
        text,
        "y" | "Y"
            | "yes"
            | "Yes"
            | "YES"
            | "n"
            | "N"
            | "no"
            | "No"
            | "NO"
            | "on"
            | "On"
            | "ON"
            | "off"
            | "Off"
            | "OFF"
    )
}

fn is_yaml_printable(char: char) -> bool {
    matches!(
        char,
        '\u{20}'..='\u{7E}'
            | '\u{A0}'..='\u{D7_FF}'
            | '\u{E000}'..='\u{FF_FD}'
            | '\u{1_0000}'..='\u{10_FFFF}'
    )
}

/// A scalar is written plain only where libyaml reads it back as the same string. Everything
/// else is double-quoted, so a round trip can never change a value.
fn plain_safe(text: &str, context: Context) -> bool {
    if text.is_empty()
        || text
            .chars()
            .any(|char| char.is_control() || matches!(char, '\u{2028}' | '\u{2029}' | '\u{FEFF}'))
        || is_yaml_11_boolean(text)
    {
        return false;
    }
    let probe = context.probe(text);
    matches!(serde_norway::from_str::<Value>(&probe), Ok(parsed) if context.reads_back(&parsed, text))
}

/// Writes `text` as a scalar on a single line: plain when safe, double-quoted otherwise.
fn write_scalar(out: &mut Vec<u8>, text: &str, context: Context) {
    if plain_safe(text, context) {
        out.extend_from_slice(text.as_bytes());
        return;
    }
    out.push(b'"');
    for char in text.chars() {
        match char {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            '\u{85}' => out.extend_from_slice(b"\\N"),
            '\u{A0}' => out.extend_from_slice(b"\\_"),
            '\u{2028}' => out.extend_from_slice(b"\\L"),
            '\u{2029}' => out.extend_from_slice(b"\\P"),
            '\u{FEFF}' => out.extend_from_slice(b"\\uFEFF"),
            char if is_yaml_printable(char) => {
                let mut buffer = [0u8; 4];
                out.extend_from_slice(char.encode_utf8(&mut buffer).as_bytes());
            },
            char if u32::from(char) <= 0xff => {
                let _ = write!(out, "\\x{:02X}", u32::from(char));
            },
            char => {
                let _ = write!(out, "\\u{:04X}", u32::from(char));
            },
        }
    }
    out.push(b'"');
}

#[cfg(test)]
mod tests {
    use super::*;

    const TS: &str = "2026-11-27T12:00:00Z";

    fn ts() -> Timestamp {
        TS.parse().expect("valid timestamp")
    }

    /// File `a.md` holding `frontmatter` between the `---` lines and `body` after them.
    fn file(frontmatter: &str, body: &str) -> Vec<u8> {
        format!("---\n{frontmatter}---\n{body}").into_bytes()
    }

    /// Frontmatter text with all required keys, `extra` appended.
    fn required(extra: &str) -> String {
        format!("description: ship it\ncreated_at: {TS}\nupdated_at: {TS}\n{extra}")
    }

    fn codes(diagnostics: &[Diagnostic]) -> Vec<DiagnosticCode> {
        diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect()
    }

    /// `parse` of a well-formed file `a.md`.
    fn parsed(frontmatter: &str) -> FullTodo {
        let full = parse("a.md", &file(&required(frontmatter), "body\n"));
        assert!(full.diagnostics.is_empty(), "{:?}", full.diagnostics);
        full
    }

    /// `parse` of a well-formed file, keeping only its meta.
    fn meta(frontmatter: &str) -> TodoMeta {
        parsed(frontmatter).meta.expect("a well-formed frontmatter")
    }

    /// `render` of the parse of `bytes`: the output of a rewrite of that file.
    fn rewritten(file_name: &str, bytes: &[u8]) -> Vec<u8> {
        let full = parse(file_name, bytes);
        assert!(full.diagnostics.is_empty(), "{:?}", full.diagnostics);
        let meta = full.meta.expect("a well-formed frontmatter");
        render(&meta, &full.raw.body, full.raw.format()).expect("a known meta renders")
    }

    #[test]
    fn empty_file_is_missing_frontmatter() {
        let full = parse("a.md", b"");
        assert_eq!(codes(&full.diagnostics), [
            DiagnosticCode::MissingFrontmatter
        ]);
        assert!(full.meta.is_none());
    }

    #[test]
    fn content_without_an_opening_delimiter_is_missing_frontmatter() {
        let full = parse("a.md", b"# just markdown\n");
        assert_eq!(codes(&full.diagnostics), [
            DiagnosticCode::MissingFrontmatter
        ]);
        assert!(full.diagnostics[0].message.contains("`# just markdown`"));
        assert_eq!(full.raw.body, b"# just markdown\n");
    }

    #[test]
    fn unclosed_frontmatter_is_reported() {
        let full = parse("a.md", &format!("---\n{}", required("")).into_bytes());
        assert_eq!(codes(&full.diagnostics), [
            DiagnosticCode::UnclosedFrontmatter
        ]);
        assert!(full.diagnostics[0].fix_hint.contains("after line 4"));
        assert!(full.meta.is_none());
    }

    #[test]
    fn broken_yaml_is_invalid_yaml() {
        let full = parse("a.md", b"---\ndescription: \"unterminated\n---\n");
        assert_eq!(codes(&full.diagnostics), [DiagnosticCode::InvalidYaml]);
        assert!(full.diagnostics[0].fix_hint.contains("quote the value"));
    }

    #[test]
    fn frontmatter_over_the_line_cap_is_too_large() {
        let lines = "unknown: 1\n".repeat(MAX_FRONTMATTER_LINES + 1);
        let full = parse("a.md", &format!("---\n{lines}").into_bytes());
        assert_eq!(codes(&full.diagnostics), [
            DiagnosticCode::FrontmatterTooLarge
        ]);
        assert!(full.meta.is_none());
    }

    #[test]
    fn frontmatter_over_the_byte_cap_is_too_large() {
        let long = format!("unknown: {}\n", "x".repeat(MAX_FRONTMATTER_BYTES));
        let full = parse("a.md", &format!("---\n{long}").into_bytes());
        assert_eq!(codes(&full.diagnostics), [
            DiagnosticCode::FrontmatterTooLarge
        ]);
    }

    #[test]
    fn frontmatter_at_the_caps_still_parses() {
        // Content lines up to the cap, all unknown keys, closed after the last one.
        let mut frontmatter = required("");
        for count in 0..(MAX_FRONTMATTER_LINES - 3) {
            let _ = writeln!(frontmatter, "unknown_{count}: 1");
        }
        let full = parse("a.md", &file(&frontmatter, ""));
        assert!(full.diagnostics.is_empty(), "{:?}", full.diagnostics);
        assert!(full.meta.is_some());
    }

    #[test]
    fn frontmatter_of_exactly_the_byte_cap_still_closes() {
        // 256 lines of 256 bytes fill the byte cap exactly; the `---` after them closes whole.
        let mut frontmatter = String::new();
        for count in 0..MAX_FRONTMATTER_LINES {
            let _ = writeln!(frontmatter, "unknown_{count:03}: {}", "x".repeat(242));
        }
        assert_eq!(frontmatter.len(), MAX_FRONTMATTER_BYTES);
        let full = parse("a.md", &format!("---\n{frontmatter}---\n").into_bytes());
        assert_eq!(codes(&full.diagnostics), [
            DiagnosticCode::MissingDescription,
            DiagnosticCode::InvalidTimestamp,
            DiagnosticCode::InvalidTimestamp
        ]);
        assert!(full.meta.is_none());
    }

    #[test]
    fn a_line_cut_at_the_byte_cap_is_too_large_even_when_it_starts_like_a_delimiter() {
        // One content line of exactly the byte cap, then a longer line whose first bytes are
        // `---` followed by blanks: its cut fragment must not close the block.
        let filler = format!("unknown: {}\n", "x".repeat(MAX_FRONTMATTER_BYTES - 10));
        assert_eq!(filler.len(), MAX_FRONTMATTER_BYTES);
        let starts_like_a_delimiter = format!("---{}tail\n", " ".repeat(100));
        let full = parse(
            "a.md",
            &format!("---\n{filler}{starts_like_a_delimiter}").into_bytes(),
        );
        assert_eq!(codes(&full.diagnostics), [
            DiagnosticCode::FrontmatterTooLarge
        ]);
        assert!(full.meta.is_none());
    }

    #[test]
    fn a_multibyte_char_cut_at_the_byte_cap_is_too_large() {
        // A block of odd length, so the next line is cut inside a two-byte char; the verdict is
        // the cap, never a half-read character misread as YAML.
        let odd = format!("unknown: {}\n", "x".repeat(MAX_FRONTMATTER_BYTES - 11));
        assert_eq!(odd.len(), MAX_FRONTMATTER_BYTES - 1);
        let greek = format!("{}\n", "\u{3b1}".repeat(40));
        let full = parse("a.md", &format!("---\n{odd}{greek}").into_bytes());
        assert_eq!(codes(&full.diagnostics), [
            DiagnosticCode::FrontmatterTooLarge
        ]);
    }

    #[test]
    fn bom_is_recognized_and_kept() {
        let mut bytes = file(&required(""), "");
        let mut with_bom = UTF8_BOM.to_vec();
        with_bom.append(&mut bytes);
        let full = parse("a.md", &with_bom);
        assert!(full.raw.bom);
        assert!(full.diagnostics.is_empty(), "{:?}", full.diagnostics);
        let rendered = rewritten("a.md", &with_bom);
        assert!(rendered.starts_with(&UTF8_BOM));
        assert_eq!(rewritten("a.md", &rendered), rendered);
    }

    #[test]
    fn crlf_files_keep_their_ending() {
        let bytes = format!(
            "---\r\ndescription: ship it\r\ncreated_at: {TS}\r\nupdated_at: \
             {TS}\r\n---\r\n\r\nbody\r\n"
        )
        .into_bytes();
        let full = parse("a.md", &bytes);
        assert_eq!(full.raw.line_ending, LineEnding::Crlf);
        assert!(full.diagnostics.is_empty(), "{:?}", full.diagnostics);
        assert_eq!(full.raw.body, b"\r\nbody\r\n");
    }

    #[test]
    fn mixed_line_endings_parse() {
        // The ending of the opening line wins; the content lines use the other one.
        let bytes =
            format!("---\r\ndescription: ship it\ncreated_at: {TS}\nupdated_at: {TS}\n---\nbody\n")
                .into_bytes();
        let full = parse("a.md", &bytes);
        assert_eq!(full.raw.line_ending, LineEnding::Crlf);
        assert!(full.diagnostics.is_empty(), "{:?}", full.diagnostics);
        assert_eq!(full.raw.body, b"body\n");
    }

    #[test]
    fn every_bad_key_reports_on_its_own() {
        let full = parse(
            "a.md",
            &file(
                "status: weird\npriority: '2'\ntype: epic\ndeps: {a: 1}\ncreated_at: not-a-time\n",
                "",
            ),
        );
        assert_eq!(codes(&full.diagnostics), [
            DiagnosticCode::InvalidStatus,
            DiagnosticCode::InvalidPriority,
            DiagnosticCode::InvalidType,
            DiagnosticCode::InvalidYaml,
            DiagnosticCode::InvalidTimestamp,
            DiagnosticCode::MissingDescription,
            DiagnosticCode::InvalidTimestamp,
        ]);
        for diagnostic in full.diagnostics.iter().take(5) {
            assert!(
                diagnostic.message.contains("at line"),
                "{}",
                diagnostic.message
            );
            assert!(diagnostic.fix_hint.starts_with("In `a.md`"));
        }
        assert!(full.meta.is_none());
    }

    #[test]
    fn empty_frontmatter_lists_every_missing_required_key() {
        let full = parse("a.md", b"---\n---\n");
        assert_eq!(codes(&full.diagnostics), [
            DiagnosticCode::MissingDescription,
            DiagnosticCode::InvalidTimestamp,
            DiagnosticCode::InvalidTimestamp,
        ]);
    }

    #[test]
    fn invalid_file_stems_are_rejected() {
        for name in ["A.md", "a b.md", "a.b.md", ".md"] {
            let full = parse(name, &file(&required(""), ""));
            assert_eq!(
                codes(&full.diagnostics),
                [DiagnosticCode::InvalidId],
                "{name}"
            );
            assert!(full.diagnostics[0].fix_hint.contains("Rename"));
            assert!(full.meta.is_none());
        }
    }

    #[test]
    fn id_must_match_the_file_stem() {
        let full = parse("a.md", &file(&required("id: b\n"), ""));
        assert_eq!(codes(&full.diagnostics), [DiagnosticCode::IdMismatch]);
        assert_eq!(
            full.diagnostics[0].message,
            "`id` in `a.md` at line 5 is `b`; expected the file name stem `a`"
        );
        // The file name is fine, so the hint proposes keeping it.
        assert!(
            full.diagnostics[0]
                .fix_hint
                .contains("set `id` at line 5 to `a`")
        );

        let meta = meta("id: a\n");
        assert_eq!(meta.id, "a");
    }

    #[test]
    fn null_list_keys_mean_absent() {
        let meta = meta("id:\ndeps:\ntags:\n");
        assert_eq!(meta.id, "a");
        assert_eq!(meta.deps, Vec::<String>::new());
        assert_eq!(meta.tags, Vec::<String>::new());
    }

    #[test]
    fn null_description_is_not_absent() {
        let full = parse(
            "a.md",
            &file(
                &format!("description:\ncreated_at: {TS}\nupdated_at: {TS}\n"),
                "",
            ),
        );
        assert_eq!(codes(&full.diagnostics), [
            DiagnosticCode::MissingDescription
        ]);
        assert!(full.meta.is_none());
    }

    #[test]
    fn render_round_trips_tricky_strings() {
        let mut meta = TodoMeta::new("a", "ship it", ts());
        meta.tags = vec![
            "yes".to_owned(),
            "123".to_owned(),
            "a, b".to_owned(),
            ": x".to_owned(),
            " leading".to_owned(),
            "#hash".to_owned(),
            "quote\"x".to_owned(),
            "back\\slash".to_owned(),
            "new\nline".to_owned(),
            "tab\there".to_owned(),
            "null".to_owned(),
            String::new(),
            "日本語".to_owned(),
            "true".to_owned(),
        ];
        meta.deps = vec!["b-c_9".to_owned(), "on".to_owned()];
        let bytes = render(&meta, b"body\n", FileFormat::default()).expect("known values render");
        let full = parse("a.md", &bytes);
        assert!(full.diagnostics.is_empty(), "{:?}", full.diagnostics);
        assert_eq!(full.meta.as_ref(), Some(&meta));
        // Writing the parsed meta again gives the same bytes.
        let again = render(
            full.meta.as_ref().expect("parsed"),
            b"body\n",
            FileFormat::default(),
        )
        .expect("known values render");
        assert_eq!(again, bytes);
    }

    #[test]
    fn a_description_of_160_chars_stays_on_one_line() {
        let description = "d".repeat(160);
        let meta = TodoMeta::new("a", &description, ts());
        let bytes = render(&meta, b"", FileFormat::default()).expect("a plain string renders");
        let text = str::from_utf8(&bytes).expect("rendered UTF-8");
        let line = text
            .lines()
            .find(|line| line.starts_with("description: "))
            .expect("the description line");
        assert_eq!(line, format!("description: {description}"));
        assert_eq!(parse("a.md", &bytes).meta, Some(meta));
    }

    #[test]
    fn unknown_values_round_trip() {
        let frontmatter = concat!(
            "score: 42\n",
            "nested:\n",
            "  a: 1\n",
            "  b: [x, 2]\n",
            "mixed: [1, 2.5, true, null]\n",
            "note: |\n",
            "  first line\n",
            "  second line\n",
        );
        let bytes = file(&required(frontmatter), "body\n");
        let full = parse("a.md", &bytes);
        assert!(full.diagnostics.is_empty(), "{:?}", full.diagnostics);
        let meta = full.meta.expect("a well-formed frontmatter");
        // The rewrite is stable and reads back as the same meta, unknown values included.
        let rendered = rewritten("a.md", &bytes);
        let reparsed = parse("a.md", &rendered);
        assert!(
            reparsed.diagnostics.is_empty(),
            "{:?}",
            reparsed.diagnostics
        );
        assert_eq!(reparsed.meta, Some(meta));
        assert_eq!(rewritten("a.md", &rendered), rendered);
    }

    #[test]
    fn body_bytes_survive_a_rewrite() {
        let body: Vec<u8> = [0xef, 0xbb, 0xbf, b' ', 0xc3, 0xa9, 0xff, 0xfe, b'\r', b'\n']
            .into_iter()
            .chain(std::iter::repeat_n(b'-', 1_000))
            .collect();
        let mut bytes = file(&required(""), "");
        bytes.extend_from_slice(&body);
        let rendered = rewritten("a.md", &bytes);
        assert!(rendered.ends_with(&body));
        assert_eq!(rewritten("a.md", &rendered), rendered);
    }

    #[test]
    fn closing_delimiter_at_eof_without_a_newline() {
        let mut bytes = file(&required(""), "");
        bytes.pop();
        let full = parse("a.md", &bytes);
        assert_eq!(full.diagnostics, []);
        assert_eq!(full.raw.body, [] as [u8; 0]);
        // A rewrite emits the file ending, so the rewritten file ends with one.
        let rendered = rewritten("a.md", &bytes);
        assert!(rendered.ends_with(b"---\n"));
    }
}
