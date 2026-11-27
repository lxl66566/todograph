//! Core domain types shared by every layer: todo metadata, enum wire names, diagnostics and
//! workspace config.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Point in time. Serialized as an RFC 3339 string.
pub type Timestamp = jiff::Timestamp;

/// YAML types of `serde_norway`, the crate that defines the frontmatter format (`parser` owns
/// it).
pub use serde_norway::{Mapping, Value};

/// Maximum length of a todo id, in chars.
const MAX_ID_LEN: usize = 64;

/// Error returned by [`validate_id`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid id `{id}`: {reason}")]
pub struct InvalidId {
    /// The rejected id.
    pub id: String,
    /// What is wrong with it.
    pub reason: &'static str,
}

/// Accepts 1..=64 chars, each in `[a-z0-9_-]`.
pub fn validate_id(id: &str) -> Result<(), InvalidId> {
    let reject = |reason: &'static str| {
        Err(InvalidId {
            id: id.to_owned(),
            reason,
        })
    };
    if id.is_empty() {
        reject("must not be empty")
    } else if id.chars().count() > MAX_ID_LEN {
        reject("must be at most 64 chars")
    } else if !id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        reject("may only contain `a-z`, `0-9`, `_` and `-`")
    } else {
        Ok(())
    }
}

/// Error returned by the `FromStr` impls of the enums.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} `{input}`, expected one of: {expected}")]
pub struct ParseEnumError {
    kind: &'static str,
    input: String,
    expected: String,
}

impl ParseEnumError {
    fn new(kind: &'static str, input: &str, expected: impl Into<String>) -> Self {
        Self {
            kind,
            input: input.to_owned(),
            expected: expected.into(),
        }
    }
}

/// Defines a unit enum whose variants carry their wire name (`Variant = "name"`).
///
/// The name is the single source of truth: serde uses it, `Display` prints it and `FromStr` accepts
/// only it.
macro_rules! wire_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $( $(#[$variant_meta:meta])* $variant:ident = $wire:literal ),+ $(,)?
        }
        kind = $kind:literal;
    ) => {
        $(#[$meta])*
        #[derive(Deserialize, Serialize)]
        pub enum $name {
            $(
                $(#[$variant_meta])*
                #[serde(rename = $wire)]
                $variant,
            )+
        }

        impl $name {
            /// Every variant, in declaration order.
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            /// Wire name.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire),+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = ParseEnumError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::ALL
                    .iter()
                    .copied()
                    .find(|variant| variant.as_str() == s)
                    .ok_or_else(|| {
                        let expected = Self::ALL
                            .iter()
                            .map(|variant| variant.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        ParseEnumError::new($kind, s, expected)
                    })
            }
        }
    };
}

wire_enum! {
    /// Lifecycle state of a todo.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
    pub enum TodoStatus {
        /// Open, not claimed yet.
        #[default]
        Open = "open",
        InProgress = "in_progress",
        Done = "done",
        Cancelled = "cancelled",
    }
    kind = "status";
}

wire_enum! {
    /// Kind of node, frontmatter key `type`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
    pub enum TodoType {
        /// Routine work, eligible for `pick`.
        #[default]
        Task = "task",
        Decision = "decision",
        Milestone = "milestone",
    }
    kind = "todo type";
}

/// Ordering follows the level: `P0` is the highest priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(u8)]
pub enum Priority {
    P0,
    P1,
    #[default]
    P2,
    P3,
}

impl Priority {
    /// Every level from `P0` to `P3`.
    pub const ALL: &'static [Self] = &[Self::P0, Self::P1, Self::P2, Self::P3];

    /// Integer stored in the frontmatter and accepted on the command line.
    #[must_use]
    pub const fn level(self) -> u8 {
        self as u8
    }

    /// The level for an integer in `0..=3`, `None` for anything else.
    #[must_use]
    pub const fn from_level(level: u8) -> Option<Self> {
        match level {
            0 => Some(Self::P0),
            1 => Some(Self::P1),
            2 => Some(Self::P2),
            3 => Some(Self::P3),
            _ => None,
        }
    }
}

/// Serialized as its integer level. Only integers deserialize: a quoted `"2"` is a string and is
/// rejected.
impl Serialize for Priority {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(self.level())
    }
}

/// The range check runs inside the visitor so that formats attach the key path and position to
/// the error of an out-of-range level.
struct LevelVisitor;

impl serde::de::Visitor<'_> for LevelVisitor {
    type Value = Priority;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an integer in 0..=3")
    }

    fn visit_u64<E: serde::de::Error>(self, level: u64) -> Result<Self::Value, E> {
        u8::try_from(level)
            .ok()
            .and_then(Priority::from_level)
            .ok_or_else(|| E::invalid_value(serde::de::Unexpected::Unsigned(level), &self))
    }

    fn visit_i64<E: serde::de::Error>(self, level: i64) -> Result<Self::Value, E> {
        match u64::try_from(level) {
            Ok(level) => self.visit_u64(level),
            Err(_) => Err(E::invalid_value(
                serde::de::Unexpected::Signed(level),
                &self,
            )),
        }
    }
}

impl<'de> Deserialize<'de> for Priority {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_u8(LevelVisitor)
    }
}

impl fmt::Display for Priority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.level())
    }
}

impl FromStr for Priority {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse::<u8>()
            .ok()
            .and_then(Self::from_level)
            .ok_or_else(|| ParseEnumError::new("priority", s, "0, 1, 2, 3"))
    }
}

wire_enum! {
    /// How `pick` orders ready nodes.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
    pub enum RankMode {
        #[default]
        Priority = "priority",
        Dependents = "dependents",
    }
    kind = "rank mode";
}

wire_enum! {
    /// Output format of `graph`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
    pub enum GraphFormat {
        #[default]
        Wave = "wave",
        Mermaid = "mermaid",
        Json = "json",
    }
    kind = "graph format";
}

wire_enum! {
    /// How serious a [`Diagnostic`] is.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
    pub enum Severity {
        Error = "error",
        Warning = "warning",
    }
    kind = "severity";
}

wire_enum! {
    /// Machine-readable kind of a [`Diagnostic`]. Snake_case on the wire.
    ///
    /// New diagnostic sites add variants; existing variants are never renamed.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
    pub enum DiagnosticCode {
        MissingFrontmatter = "missing_frontmatter",
        UnclosedFrontmatter = "unclosed_frontmatter",
        FrontmatterTooLarge = "frontmatter_too_large",
        InvalidYaml = "invalid_yaml",
        InvalidId = "invalid_id",
        IdMismatch = "id_mismatch",
        MissingDescription = "missing_description",
        InvalidPriority = "invalid_priority",
        InvalidStatus = "invalid_status",
        InvalidType = "invalid_type",
        InvalidTimestamp = "invalid_timestamp",
        DescriptionTooLong = "description_too_long",
        UnreadableFile = "unreadable_file",
        DanglingDep = "dangling_dep",
        CancelledDep = "cancelled_dep",
        Cycle = "cycle",
        MissingConfig = "missing_config",
        InvalidConfig = "invalid_config",
    }
    kind = "diagnostic code";
}

/// One problem found in a workspace file, written so that an LLM can repair it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    /// File name inside `.agents/todograph/`, e.g. `foo.md` or `config.toml`.
    pub file: String,
    pub severity: Severity,
    pub code: DiagnosticCode,
    pub message: String,
    /// Actionable for an LLM: names the file, the key and the exact change.
    pub fix_hint: String,
}

/// Workspace settings from `.agents/todograph/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Upper bound for `description`, in chars.
    pub max_description_chars: usize,
    /// Priority of a new todo whose priority is not given.
    pub default_priority: Priority,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_description_chars: 160,
            default_priority: Priority::P2,
        }
    }
}

/// Frontmatter of one todo file.
///
/// Only `description`, `created_at` and `updated_at` are required. Unknown keys are kept in
/// [`Mapping`] form, which preserves their order and non-string keys, and written again on
/// serialization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoMeta {
    /// File name stem. A frontmatter `id` key must equal it; the parser compares the two.
    /// An empty id is never written.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    pub description: String,
    #[serde(default)]
    pub status: TodoStatus,
    #[serde(default)]
    pub priority: Priority,
    /// Frontmatter key `type`.
    #[serde(default, rename = "type")]
    pub ty: TodoType,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deps: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_at: Option<Timestamp>,
    /// Frontmatter keys this struct does not model.
    #[serde(flatten)]
    extra: Mapping,
}

impl TodoMeta {
    /// Defaults: `Open`, `Priority::P2`, `TodoType::Task`, empty lists, `created_at = updated_at =
    /// now`.
    pub fn new(id: impl Into<String>, description: impl Into<String>, now: Timestamp) -> Self {
        Self {
            id: id.into(),
            description: description.into(),
            status: TodoStatus::Open,
            priority: Priority::P2,
            ty: TodoType::Task,
            deps: Vec::new(),
            tags: Vec::new(),
            assignee: None,
            created_at: now,
            updated_at: now,
            done_at: None,
            extra: Mapping::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::de::DeserializeOwned;
    use serde_norway::{from_str, from_value, to_string, to_value};

    use super::*;

    const TS: &str = "2026-11-27T12:00:00Z";

    fn ts(s: &str) -> Timestamp {
        s.parse().expect("valid timestamp")
    }

    /// Document holding the required keys plus whatever the caller appends.
    fn meta(yaml: &str) -> Result<TodoMeta, serde_norway::Error> {
        from_str(&format!(
            "description: x\ncreated_at: {TS}\nupdated_at: {TS}\n{yaml}"
        ))
    }

    #[test]
    fn validate_id_rejects_invalid_ids() {
        assert_eq!(validate_id("a"), Ok(()));
        assert_eq!(validate_id("a-b_9"), Ok(()));
        assert_eq!(validate_id(&"a".repeat(64)), Ok(()));

        let reason = |id: &str| match validate_id(id) {
            Ok(()) => panic!("{id:?} must be rejected"),
            Err(err) => {
                assert_eq!(err.id, id);
                err.reason
            },
        };
        assert!(reason("").contains("empty"));
        assert!(reason(&"a".repeat(65)).contains("64"));
        // 40 chars in 80 bytes: the limit counts chars, so the charset check reports.
        let wide = "é".repeat(40);
        for id in [
            "A",
            "todo-1A",
            "a.b",
            "a/b",
            "../etc/passwd",
            "a b",
            "tâche",
            "日本",
            wide.as_str(),
        ] {
            assert!(reason(id).contains("a-z"), "{id:?}");
        }
    }

    #[test]
    fn priority_is_an_integer_on_the_wire() {
        assert_eq!(meta("").unwrap().priority, Priority::P2);
        assert_eq!(meta("priority: 0").unwrap().priority, Priority::P0);
        assert_eq!(meta("priority: 3").unwrap().priority, Priority::P3);
        for bad in ["4", "-1", "256", "'2'", "2.0", "P2"] {
            assert!(
                meta(&format!("priority: {bad}")).is_err(),
                "priority: {bad} must be rejected"
            );
        }
        // Both the type and the range error name the key and its position.
        assert_eq!(
            meta("priority: 4").unwrap_err().to_string(),
            "priority: invalid value: integer `4`, expected an integer in 0..=3 at line 4 column \
             11"
        );
        assert_eq!(
            meta("priority: '2'").unwrap_err().to_string(),
            "priority: invalid type: string \"2\", expected an integer in 0..=3 at line 4 column \
             11"
        );
        assert_eq!(to_string(&Priority::P1).unwrap(), "1\n");
        for level in 0u8..=3 {
            let variant = Priority::from_level(level).unwrap();
            assert_eq!(variant.to_string(), level.to_string());
            assert_eq!(variant.to_string().parse::<Priority>().unwrap(), variant);
            assert_eq!(
                from_value::<Priority>(to_value(variant).unwrap()).unwrap(),
                variant
            );
        }
        for bad in ["", "4", "-1", "P2"] {
            let err = bad.parse::<Priority>().unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("invalid priority `{bad}`, expected one of: 0, 1, 2, 3")
            );
        }
    }

    #[test]
    fn wire_names_agree_between_serde_display_and_from_str() {
        fn check<T>(kind: &str, all: &[T])
        where
            T: Copy
                + fmt::Debug
                + fmt::Display
                + PartialEq
                + FromStr<Err = ParseEnumError>
                + Serialize
                + DeserializeOwned,
        {
            for variant in all {
                let name = variant.to_string();
                assert_eq!(name.parse::<T>().unwrap(), *variant, "{kind} {name}");
                assert_eq!(to_value(*variant).unwrap(), Value::String(name.clone()));
                assert_eq!(
                    from_value::<T>(Value::String(name.clone())).unwrap(),
                    *variant
                );
                let cased = name.to_uppercase();
                if cased != name {
                    assert!(
                        cased.parse::<T>().is_err(),
                        "{kind} names are case-sensitive"
                    );
                }
            }
            let expected = all
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            for bad in ["", "bogus"] {
                let err = bad.parse::<T>().unwrap_err();
                let want = format!("invalid {kind} `{bad}`, expected one of: {expected}");
                assert_eq!(err.to_string(), want);
            }
        }

        check("status", TodoStatus::ALL);
        check("todo type", TodoType::ALL);
        check("rank mode", RankMode::ALL);
        check("graph format", GraphFormat::ALL);
        check("severity", Severity::ALL);
        check("diagnostic code", DiagnosticCode::ALL);
    }

    #[test]
    fn config_defaults_fill_missing_keys() {
        let default = Config {
            max_description_chars: 160,
            default_priority: Priority::P2,
        };
        assert_eq!(Config::default(), default);
        assert_eq!(from_str::<Config>("").unwrap(), default);
        let partial: Config = from_str("default_priority: 0\n").unwrap();
        assert_eq!(partial, Config {
            max_description_chars: 160,
            default_priority: Priority::P0,
        });
    }

    /// Every frontmatter key `TodoMeta` models itself.
    const KNOWN_KEYS: [&str; 11] = [
        "id",
        "description",
        "status",
        "priority",
        "type",
        "deps",
        "tags",
        "assignee",
        "created_at",
        "updated_at",
        "done_at",
    ];

    #[test]
    fn unknown_keys_survive_a_roundtrip() {
        let doc = concat!(
            "id: foo\n",
            "description: Write the parser\n",
            "status: in_progress\n",
            "priority: 1\n",
            "type: decision\n",
            "deps: [a, b]\n",
            "tags: [p1]\n",
            "assignee: alice\n",
            "created_at: 2026-11-27T12:00:00Z\n",
            "updated_at: 2026-11-27T12:30:00Z\n",
            "done_at: 2026-11-27T13:00:00Z\n",
            "estimate: 3\n",
            "when: 2026-01-02\n",
            "steps: [1, two, {k: v}]\n",
            "nested:\n",
            "  a: 1\n",
            "  b: [x, y]\n",
            "  c: {d: true}\n",
        );
        let meta: TodoMeta = from_str(doc).unwrap();
        assert_eq!(meta.id, "foo");
        assert_eq!(meta.description, "Write the parser");
        assert_eq!(meta.status, TodoStatus::InProgress);
        assert_eq!(meta.priority, Priority::P1);
        assert_eq!(meta.ty, TodoType::Decision);
        assert_eq!(meta.deps, ["a", "b"]);
        assert_eq!(meta.tags, ["p1"]);
        assert_eq!(meta.assignee.as_deref(), Some("alice"));
        assert_eq!(meta.created_at, ts("2026-11-27T12:00:00Z"));
        assert_eq!(meta.updated_at, ts("2026-11-27T12:30:00Z"));
        assert_eq!(meta.done_at, Some(ts("2026-11-27T13:00:00Z")));

        // The update path: patch a field, write back.
        let mut meta = meta;
        meta.status = TodoStatus::Done;
        let text = to_string(&meta).unwrap();
        let reparsed: TodoMeta = from_str(&text).unwrap();
        assert_eq!(reparsed, meta, "serialization loses data");
        assert_eq!(
            to_string(&reparsed).unwrap(),
            text,
            "serialization is not idempotent"
        );

        // `(key, value)` pairs of the document that `TodoMeta` does not model, in document order.
        let unknown = |yaml: &str| {
            from_str::<Value>(yaml)
                .unwrap()
                .as_mapping()
                .unwrap()
                .iter()
                .filter(|(key, _)| !KNOWN_KEYS.contains(&key.as_str().unwrap()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<Vec<_>>()
        };
        let kept = unknown(doc);
        assert_eq!(kept.len(), 4);
        assert_eq!(
            unknown(&text),
            kept,
            "unknown keys must be written again, in order"
        );
    }

    #[test]
    fn minimal_document_gets_defaults_and_empty_optionals_are_not_written() {
        let meta: TodoMeta = from_str(&format!(
            "description: x\ncreated_at: {TS}\nupdated_at: {TS}\n"
        ))
        .unwrap();
        assert_eq!(meta, TodoMeta::new("", "x", ts(TS)));
        assert_eq!(
            to_string(&meta).unwrap(),
            format!(
                "description: x\nstatus: open\npriority: 2\ntype: task\ncreated_at: \
                 {TS}\nupdated_at: {TS}\n"
            )
        );
    }

    #[test]
    fn required_keys_are_enforced() {
        for doc in [
            "",
            &format!("created_at: {TS}\nupdated_at: {TS}\n"),
            &format!("description: x\nupdated_at: {TS}\n"),
            &format!("description: x\ncreated_at: {TS}\n"),
        ] {
            assert!(from_str::<TodoMeta>(doc).is_err(), "{doc:?}");
        }
        let err =
            from_str::<TodoMeta>(&format!("created_at: {TS}\nupdated_at: {TS}\n")).unwrap_err();
        assert_eq!(err.to_string(), "missing field `description`");

        // Value errors name the key and its position, which the diagnostics quote.
        let err = from_str::<TodoMeta>(&format!(
            "description: x\ncreated_at: yesterday\nupdated_at: {TS}\n"
        ))
        .unwrap_err();
        assert!(
            err.to_string().starts_with("created_at: ")
                && err.to_string().ends_with("line 2 column 13"),
            "{err}"
        );
    }
}
