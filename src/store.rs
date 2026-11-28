//! Filesystem-backed graph store over the `.agents/todograph/` directory.
//!
//! The store loads every todo file through the frontmatter-only parser, keeps the active graph
//! in memory and writes mutations back atomically (`.tmp.` temporary file + rename). Loading is
//! permissive: broken files stay out of the graph as diagnostics. Writing is strict: cycles,
//! over-long descriptions and invalid ids are rejected before anything touches the disk.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use serde::{Serialize, Serializer};

pub use crate::workspace::find_workspace_dir;
use crate::{
    dag::{ByType, Candidate, Dag},
    lock::WorkspaceLock,
    model::{
        Config, Diagnostic, DiagnosticCode, GraphFormat, InvalidId, Priority, RankMode, Severity,
        Timestamp, TodoMeta, TodoStatus, TodoType, validate_id,
    },
    parser::{self, FileFormat, ParsedTodo},
    watcher::TMP_PREFIX,
};

/// Name of the workspace configuration file inside the `.agents/todograph` directory.
pub const CONFIG_FILE: &str = "config.toml";

/// Field patch for `update`: `Keep` leaves the stored value untouched, `Set` replaces it,
/// `Clear` removes an optional value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Patch<T> {
    #[default]
    Keep,
    Set(T),
    Clear,
}

impl<T> Patch<T> {
    /// Whether this patch is `Patch::Clear`.
    fn is_clear(&self) -> bool {
        matches!(self, Self::Clear)
    }
}

/// Values for a new todo. See [`GraphStore::create`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CreateInput {
    pub id: String,
    pub description: String,
    /// `None` selects `config.default_priority`.
    pub priority: Option<Priority>,
    /// `None` selects `TodoType::Task`.
    pub ty: Option<TodoType>,
    pub deps: Vec<String>,
    pub tags: Vec<String>,
    pub assignee: Option<String>,
    /// Initial markdown body, possibly empty.
    pub body: String,
}

/// Field patches for [`GraphStore::update`]. `Set` and `Clear` on lists replace the whole list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateInput {
    pub description: Patch<String>,
    pub priority: Patch<Priority>,
    pub ty: Patch<TodoType>,
    pub status: Patch<TodoStatus>,
    pub deps: Patch<Vec<String>>,
    pub tags: Patch<Vec<String>>,
    pub assignee: Patch<String>,
    /// Replaces the whole markdown body.
    pub body: Patch<String>,
    /// Appends these exact bytes to the markdown body.
    pub append_body: Option<String>,
}

impl UpdateInput {
    /// Whether every field is `Patch::Keep`.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        matches!(self, Self {
            description: Patch::Keep,
            priority: Patch::Keep,
            ty: Patch::Keep,
            status: Patch::Keep,
            deps: Patch::Keep,
            tags: Patch::Keep,
            assignee: Patch::Keep,
            body: Patch::Keep,
            append_body: None,
        })
    }
}

/// Options of [`GraphStore::pick`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickInput {
    /// Explicit ids to pick; empty selects ranked ready tasks.
    pub ids: Vec<String>,
    /// Maximum number of ranked nodes returned. Explicit ids are all returned.
    pub n: usize,
    pub rank: RankMode,
    pub include_milestones: bool,
    /// Sets picked nodes to `in_progress`.
    pub claim: bool,
    /// Assignee recorded on claimed nodes; `None` keeps the stored assignee.
    pub assignee: Option<String>,
}

impl Default for PickInput {
    fn default() -> Self {
        Self {
            ids: Vec::new(),
            n: 1,
            rank: RankMode::Priority,
            include_milestones: false,
            claim: true,
            assignee: None,
        }
    }
}

/// Filters of [`GraphStore::list`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListFilter {
    /// Empty selects active items (`open` and `in_progress`).
    pub statuses: Vec<TodoStatus>,
    /// Every tag must be present.
    pub tags: Vec<String>,
    pub ty: Option<TodoType>,
    pub assignee: Option<String>,
    /// How many todos to return at most; `None` or `0` returns all of them.
    pub limit: Option<usize>,
}

/// Options of [`GraphStore::graph`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphInput {
    pub format: GraphFormat,
    pub focus: Option<String>,
    pub max_waves: Option<usize>,
    /// Renders every todo; otherwise [`Dag::HEAD_NODES`] from the head of the graph.
    pub full: bool,
}

/// One todo picked by [`GraphStore::pick`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PickedTodo {
    pub meta: TodoMeta,
    /// Active nodes that transitively depend on this node.
    pub transitive_unblocks: usize,
}

/// `open` nodes whose dependencies all became done through one completion.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Unlocked {
    pub tasks: Vec<TodoMeta>,
    pub decisions: Vec<TodoMeta>,
    pub milestones: Vec<TodoMeta>,
}

/// Result of [`GraphStore::unpick`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UnpickOutcome {
    pub released: Vec<TodoMeta>,
    /// Ids the command skipped, in the order they were given.
    pub skipped: Vec<SkippedId>,
}

/// Result of [`GraphStore::done`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoneOutcome {
    pub completed: Vec<TodoMeta>,
    pub unlocked: Unlocked,
    /// Ids that were `done` already, in the order they were given.
    pub skipped: Vec<SkippedId>,
}

/// Why [`GraphStore::unpick`] or [`GraphStore::done`] skipped an id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// No todo file with this id.
    NotFound,
    /// An active todo whose status is not `in_progress`.
    NotInProgress,
    /// A todo whose status is already `done`.
    AlreadyDone,
    /// A cancelled todo.
    Cancelled,
}

impl SkipReason {
    /// Short machine-readable name, also the JSON value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::NotInProgress => "not_in_progress",
            Self::AlreadyDone => "already_done",
            Self::Cancelled => "cancelled",
        }
    }
}

impl Serialize for SkipReason {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// One id a batch command skipped, with why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedId {
    pub id: String,
    pub reason: SkipReason,
}

/// Result of [`GraphStore::list`]: the matching todos after [`ListFilter::limit`] and how many
/// matched before it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ListOutcome {
    pub todos: Vec<ListedTodo>,
    /// Todos that matched the filter, before the limit truncated them.
    pub total: usize,
}

impl ListOutcome {
    /// Whether the limit dropped matching todos.
    #[must_use]
    pub fn truncated(&self) -> bool {
        self.total > self.todos.len()
    }
}

/// Result of [`GraphStore::update`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateOutcome {
    pub before: TodoMeta,
    pub after: TodoMeta,
    /// Non-empty only when the update completes an active node.
    pub unlocked: Unlocked,
}

/// One new todo of a [`SplitInput`] chain. `id: None` auto-generates the next free
/// `<original>-2`, `<original>-3`, … name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTodo {
    /// Explicit id of the new todo; `None` generates one from the original id.
    pub id: Option<String>,
    pub description: String,
}

/// Input of [`GraphStore::split`]: the description of the kept (done) part and the new chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitInput {
    /// Replacement description of the original todo; `None` keeps the stored one.
    pub keep: Option<String>,
    /// The new todos, in chain order. Must not be empty.
    pub new: Vec<NewTodo>,
}

/// Result of [`GraphStore::split`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SplitOutcome {
    /// The original todo after the split: `done`, with `done_at` set.
    pub kept: TodoMeta,
    /// The new chain, in creation order.
    pub created: Vec<TodoMeta>,
    /// The active dependents whose dependency moved to the chain's last node, sorted.
    pub rewired: Vec<String>,
}

/// One row of [`GraphStore::list`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListedTodo {
    pub meta: TodoMeta,
    /// `status == open` and every dependency is done.
    pub ready: bool,
    /// Dependencies that are active nodes, sorted.
    pub blocked_by: Vec<String>,
}

/// One todo returned by [`GraphStore::show`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShownTodo {
    /// `None` when the frontmatter cannot be parsed.
    pub meta: Option<TodoMeta>,
    /// Text between the `---` delimiters, empty when absent.
    pub frontmatter: String,
    /// Bytes after the closing delimiter, as stored.
    pub body: String,
    pub diagnostics: Vec<Diagnostic>,
}

/// Rendered graph of [`GraphStore::graph`].
#[derive(Debug, Clone, PartialEq)]
pub enum GraphOutput {
    Wave(String),
    Mermaid(String),
    Json(serde_json::Value),
}

/// Why a store operation failed.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("`{}` is not an initialized workspace (run `todograph init`)", .0.display())]
    NotInitialized(PathBuf),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("invalid id `{id}`: {reason}")]
    InvalidId { id: String, reason: String },
    #[error("todo `{0}` not found")]
    NotFound(String),
    #[error("todo `{0}` already exists")]
    AlreadyExists(String),
    #[error("todo `{id}` is already claimed{}", claim_assignee(.assignee.as_deref()))]
    AlreadyClaimed {
        id: String,
        assignee: Option<String>,
    },
    #[error("cannot resolve the primary worktree from `{}`: {reason}; use `--dir` to select the shared project explicitly", .start.display())]
    WorkspaceResolution { start: PathBuf, reason: String },
    #[error("description of `{id}` is {actual} chars, limit is {limit}")]
    DescriptionTooLong {
        id: String,
        actual: usize,
        limit: usize,
    },
    #[error("dependency cycle: {}", path.join(" -> "))]
    Cycle { path: Vec<String> },
    #[error("{0}")]
    InvalidRequest(String),
    #[error(
        "`{file}` cannot be updated safely: {message}; run `todograph doctor` and fix the file \
         first"
    )]
    Malformed { file: String, message: String },
}

impl StoreError {
    /// Stable machine-readable code, also used in `--json` error output.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NotInitialized(_) => "not_initialized",
            Self::Io(_) => "io",
            Self::InvalidId { .. } => "invalid_id",
            Self::NotFound(_) => "not_found",
            Self::AlreadyExists(_) => "already_exists",
            Self::AlreadyClaimed { .. } => "already_claimed",
            Self::WorkspaceResolution { .. } => "workspace_resolution",
            Self::DescriptionTooLong { .. } => "description_too_long",
            Self::Cycle { .. } => "cycle",
            Self::InvalidRequest(_) => "invalid_request",
            Self::Malformed { .. } => "malformed",
        }
    }
}

impl From<InvalidId> for StoreError {
    fn from(err: InvalidId) -> Self {
        Self::InvalidId {
            id: err.id,
            reason: err.reason.to_owned(),
        }
    }
}

impl From<parser::ParseError> for StoreError {
    fn from(err: parser::ParseError) -> Self {
        match err {
            parser::ParseError::Io { source, .. } => Self::Io(source),
            other => Self::Malformed {
                message: other.to_string(),
                file: match other {
                    parser::ParseError::NoFrontmatter { path }
                    | parser::ParseError::Serialize { path, .. } => file_name(&path),
                    parser::ParseError::Io { .. } => String::new(),
                },
            },
        }
    }
}

fn claim_assignee(assignee: Option<&str>) -> String {
    assignee.map_or_else(
        || " (no assignee recorded)".to_owned(),
        |assignee| format!(" by `{assignee}`"),
    )
}

/// The last component of `path`, for diagnostics about a single file.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

/// One scanned todo file: its meta when the frontmatter parsed, plus the problems found in it.
#[derive(Debug)]
struct FileEntry {
    meta: Option<TodoMeta>,
    diagnostics: Vec<Diagnostic>,
}

/// The todos of one `.agents/todograph/` directory: the active graph in memory, the config and
/// every diagnostic found on disk.
#[derive(Debug)]
pub struct GraphStore {
    dir: PathBuf,
    /// `false` while `dir` does not exist: the store is empty and [`Self::create`] reloads first.
    initialized: bool,
    config: Config,
    /// `MissingConfig` or `InvalidConfig`, when `config.toml` needs attention.
    config_diagnostic: Option<Diagnostic>,
    /// One entry per `.md` file, keyed by the todo id (the file name stem).
    files: BTreeMap<String, FileEntry>,
    dag: Dag,
    diagnostics: Vec<Diagnostic>,
}

impl GraphStore {
    /// Creates `dir`, its persistent lock file and a default `config.toml` when missing. A default
    /// `.gitignore` excludes the lock when no ignore file exists.
    ///
    /// # Errors
    ///
    /// When `dir` cannot be created or `config.toml` cannot be written.
    pub fn init(dir: &Path) -> Result<bool, StoreError> {
        fs::create_dir_all(dir)?;
        let _lock = WorkspaceLock::acquire(dir)?;
        let ignore_path = dir.join(".gitignore");
        if !ignore_path.exists() {
            fs::write(ignore_path, "/.lock\n")?;
        }
        let config_path = dir.join(CONFIG_FILE);
        if config_path.exists() {
            return Ok(false);
        }
        let text = toml::to_string(&Config::default())
            .map_err(|err| StoreError::InvalidRequest(format!("default config: {err}")))?;
        fs::write(config_path, text)?;
        Ok(true)
    }

    /// Scans `dir` (the `.agents/todograph` directory). Malformed files produce diagnostics and
    /// stay out of the graph; the load itself only fails on I/O.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotInitialized`] when `dir` is missing, otherwise only I/O.
    pub fn load(dir: &Path) -> Result<Self, StoreError> {
        let store = Self::open(dir)?;
        if store.initialized { Ok(store) } else { Err(StoreError::NotInitialized(dir.to_owned())) }
    }

    /// Loads `dir` like [`Self::load`], except that a missing `dir` gives an empty store: reads
    /// answer as over an empty workspace and [`Self::create`] fails until the directory exists.
    ///
    /// # Errors
    ///
    /// Only I/O, when an existing `dir` cannot be read.
    pub fn open(dir: &Path) -> Result<Self, StoreError> {
        let (config, config_diagnostic) = load_config(dir);
        let mut store = Self {
            dir: dir.to_owned(),
            initialized: dir.is_dir(),
            config,
            config_diagnostic,
            files: BTreeMap::new(),
            dag: Dag::default(),
            diagnostics: Vec::new(),
        };
        if store.initialized {
            store.rescan_dir()?;
        } else {
            store.rebuild();
        }
        Ok(store)
    }

    /// Runs `operation` against a fresh scan while holding the cross-process workspace lock.
    /// The lock covers the operation's validation and all of its writes. A missing workspace
    /// returns [`StoreError::NotInitialized`] without creating it.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotInitialized`] when the workspace is missing. I/O errors cover lock
    /// acquisition, workspace reloads and writes.
    pub fn with_mutation<R>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> R,
    ) -> Result<R, StoreError> {
        if !self.dir.is_dir() {
            return Err(StoreError::NotInitialized(self.dir.clone()));
        }
        let _lock = WorkspaceLock::acquire(&self.dir)?;
        self.reload_all()?;
        Ok(operation(self))
    }

    /// Whether `dir` existed when the store was loaded.
    #[must_use]
    pub const fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// The `.agents/todograph` directory this store manages.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    #[must_use]
    pub const fn config(&self) -> &Config {
        &self.config
    }

    /// Every diagnostic found by the last scan: config, file and structural (graph) problems.
    #[must_use]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Active todo; `None` for done, cancelled and unknown ids.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&TodoMeta> {
        self.dag.get(id)
    }

    /// Creates `<dir>/<id>.md`. The new todo starts `open` with current timestamps.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotInitialized`] while `dir` does not exist,
    /// [`StoreError::InvalidId`] for the id and for dep ids that could never name a todo,
    /// [`StoreError::AlreadyExists`] (done and cancelled included),
    /// [`StoreError::DescriptionTooLong`] and self-dependencies or cycles
    /// ([`StoreError::Cycle`]). Nothing is written when an error is returned.
    pub fn create(&mut self, input: CreateInput) -> Result<TodoMeta, StoreError> {
        // The directory may have appeared since the load, as after `todograph init`.
        if !self.initialized {
            self.reload_all()?;
        }
        validate_id(&input.id)?;
        check_deps(&input.id, &input.deps)?;
        if self.file_path(&input.id).exists() || self.files.contains_key(&input.id) {
            return Err(StoreError::AlreadyExists(input.id));
        }
        check_description(
            &input.id,
            &input.description,
            self.config.max_description_chars,
        )?;
        if let Some(path) = self.dag.would_create_cycle(&input.id, &input.deps) {
            return Err(StoreError::Cycle { path });
        }
        let now = Timestamp::now();
        let mut meta = TodoMeta::new(input.id.clone(), input.description, now);
        meta.priority = input.priority.unwrap_or(self.config.default_priority);
        meta.ty = input.ty.unwrap_or_default();
        meta.deps = input.deps;
        meta.tags = input.tags;
        meta.assignee = input.assignee;
        atomic_write(
            &self.dir,
            &input.id,
            &meta,
            input.body.as_bytes(),
            default_format(),
        )?;
        self.upsert(meta.clone());
        self.rebuild();
        Ok(meta)
    }

    /// Patches the frontmatter and/or body of `<id>` atomically. Unknown frontmatter keys and
    /// the body bytes survive untouched when the body itself is not replaced.
    ///
    /// # Errors
    ///
    /// [`StoreError::InvalidId`], an empty patch or `Patch::Clear` on a field that is not
    /// optional, [`StoreError::NotFound`], [`StoreError::DescriptionTooLong`], invalid
    /// replacement dep ids, new-dependency cycles ([`StoreError::Cycle`]) and
    /// [`StoreError::Malformed`] for a file whose frontmatter cannot be parsed. Nothing is
    /// written when an error is returned.
    pub fn update(&mut self, id: &str, input: UpdateInput) -> Result<UpdateOutcome, StoreError> {
        validate_id(id)?;
        if input.is_empty() {
            return Err(StoreError::InvalidRequest("the patch is empty".to_owned()));
        }
        let UpdateInput {
            description,
            priority,
            ty,
            status,
            deps,
            tags,
            assignee,
            body,
            append_body,
        } = input;
        for (field, clear) in [
            ("description", description.is_clear()),
            ("priority", priority.is_clear()),
            ("type", ty.is_clear()),
            ("status", status.is_clear()),
            ("deps", deps.is_clear()),
            ("tags", tags.is_clear()),
            ("body", body.is_clear()),
        ] {
            if clear {
                return Err(StoreError::InvalidRequest(format!(
                    "`{field}` is not an optional field; use `Set` instead of `Clear`"
                )));
            }
        }
        let path = self.file_path(id);
        if !path.exists() {
            return Err(StoreError::NotFound(id.to_owned()));
        }
        let full = parser::read_full(&path)?;
        let Some(before) = full.meta.clone() else {
            return Err(StoreError::Malformed {
                file: format!("{id}.md"),
                message: problems(&full.diagnostics),
            });
        };
        let changes_claim = before.status == TodoStatus::InProgress
            && (match &assignee {
                Patch::Set(assignee) => Some(assignee) != before.assignee.as_ref(),
                Patch::Clear => true,
                Patch::Keep => false,
            } || matches!(
                &status,
                Patch::Set(TodoStatus::Open | TodoStatus::Cancelled)
            ));
        if changes_claim {
            return Err(StoreError::AlreadyClaimed {
                id: id.to_owned(),
                assignee: before.assignee.clone(),
            });
        }
        let now = Timestamp::now();
        let mut after = before.clone();
        if let Patch::Set(description) = description {
            check_description(id, &description, self.config.max_description_chars)?;
            after.description = description;
        }
        if let Patch::Set(priority) = priority {
            after.priority = priority;
        }
        if let Patch::Set(ty) = ty {
            after.ty = ty;
        }
        if let Patch::Set(status) = status {
            match (before.status, status) {
                (TodoStatus::Done, TodoStatus::Done) => {},
                (_, TodoStatus::Done) => after.done_at = Some(now),
                (TodoStatus::Done, _) => after.done_at = None,
                _ => {},
            }
            after.status = status;
        }
        if let Patch::Set(deps) = deps {
            check_deps(id, &deps)?;
            if let Some(cycle) = self.dag.would_create_cycle(id, &deps) {
                return Err(StoreError::Cycle { path: cycle });
            }
            after.deps = deps;
        }
        if let Patch::Set(tags) = tags {
            after.tags = tags;
        }
        match assignee {
            Patch::Set(assignee) => after.assignee = Some(assignee),
            Patch::Clear => after.assignee = None,
            Patch::Keep => {},
        }
        after.updated_at = now;

        let format = full.raw.format();
        let body = match (body, append_body) {
            (Patch::Set(_), Some(_)) => {
                return Err(StoreError::InvalidRequest(
                    "`body` and `append_body` are mutually exclusive".to_owned(),
                ));
            },
            (Patch::Set(body), None) => body.into_bytes(),
            (Patch::Keep, Some(append)) => {
                let mut body = full.raw.body;
                body.extend_from_slice(append.as_bytes());
                body
            },
            // The body on disk survives untouched.
            (Patch::Keep, None) => full.raw.body,
            (Patch::Clear, _) => unreachable!("`Clear` on `body` is rejected above"),
        };
        atomic_write(&self.dir, id, &after, &body, format)?;

        let unlocked = if before.status != TodoStatus::Done
            && before.status != TodoStatus::Cancelled
            && after.status == TodoStatus::Done
        {
            unlocked_by_ids(&self.dag, [id])
        } else {
            Unlocked::default()
        };
        self.upsert(after.clone());
        self.rebuild();
        Ok(UpdateOutcome {
            before,
            after,
            unlocked,
        })
    }

    /// Picks explicit ready ids in input order, or up to [`PickInput::n`] ready nodes in rank
    /// order when no ids are given. Ranked picks exclude decisions and include milestones only
    /// when requested; explicit picks allow both kinds. Claiming sets `in_progress` and records
    /// [`PickInput::assignee`] when present.
    ///
    /// Explicit ids are all validated against fresh disk state before the first write. Every
    /// claim also checks the file's current status before rewriting it, so a stale store cannot
    /// overwrite a claim that another loaded store already wrote. An I/O failure midway leaves
    /// earlier writes on disk, and the graph is rebuilt before the error is returned.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] for unknown explicit ids, [`StoreError::AlreadyClaimed`] for
    /// claimed ids, [`StoreError::InvalidRequest`] for blocked, done or cancelled ids and other
    /// invalid option combinations, [`StoreError::Malformed`] for unreadable frontmatter, and I/O.
    pub fn pick(&mut self, input: &PickInput) -> Result<Vec<PickedTodo>, StoreError> {
        if !input.claim && input.assignee.is_some() {
            return Err(StoreError::InvalidRequest(
                "`assignee` requires claiming; omit it when `claim` is false".to_owned(),
            ));
        }
        let candidates = if input.ids.is_empty() {
            self.dag.pick(input.n, input.rank, input.include_milestones)
        } else {
            self.explicit_candidates(&input.ids)?
        };
        let mut picked = Vec::new();
        for candidate in candidates {
            let meta = if input.claim {
                self.claim(&candidate.meta.id, input.assignee.as_deref())
            } else {
                Ok(candidate.meta.clone())
            };
            let meta = match meta {
                Ok(meta) => meta,
                Err(err) => return Err(self.err_after_rebuild(err)),
            };
            picked.push(PickedTodo {
                meta,
                transitive_unblocks: candidate.transitive_unblocks,
            });
        }
        if input.claim {
            self.rebuild();
        }
        Ok(picked)
    }

    /// Validates all explicit ids against a fresh graph and reads every file before any claim.
    fn explicit_candidates(&mut self, ids: &[String]) -> Result<Vec<Candidate>, StoreError> {
        self.reload_all()?;
        let mut seen = std::collections::BTreeSet::new();
        let mut candidates = Vec::with_capacity(ids.len());
        for id in ids {
            validate_id(id)?;
            if !seen.insert(id) {
                return Err(StoreError::InvalidRequest(format!(
                    "todo `{id}` occurs more than once in the explicit pick batch"
                )));
            }
            let path = self.file_path(id);
            if !path.exists() {
                return Err(StoreError::NotFound(id.clone()));
            }
            let full = parser::read_full(&path)?;
            let Some(meta) = full.meta else {
                return Err(StoreError::Malformed {
                    file: format!("{id}.md"),
                    message: problems(&full.diagnostics),
                });
            };
            match meta.status {
                TodoStatus::InProgress => {
                    return Err(StoreError::AlreadyClaimed {
                        id: id.clone(),
                        assignee: meta.assignee,
                    });
                },
                TodoStatus::Done | TodoStatus::Cancelled => {
                    return Err(StoreError::InvalidRequest(format!(
                        "todo `{id}` is {}; explicit ids must name open, ready todos",
                        meta.status
                    )));
                },
                TodoStatus::Open if !self.dag.is_ready(id) => {
                    return Err(StoreError::InvalidRequest(format!(
                        "todo `{id}` is blocked; explicit ids must name open, ready todos"
                    )));
                },
                TodoStatus::Open => {},
            }
            candidates.push(Candidate {
                transitive_unblocks: self.dag.transitive_unblocks(id).unwrap_or(0),
                meta,
            });
        }
        Ok(candidates)
    }

    /// Releases `in_progress` todos back to `open` without adding a progress note.
    ///
    /// # Errors
    ///
    /// See [`Self::unpick_with_note`].
    pub fn unpick(&mut self, ids: &[impl AsRef<str>]) -> Result<UnpickOutcome, StoreError> {
        self.unpick_with_note(ids, None)
    }

    /// Releases `in_progress` todos back to `open`, clears their assignees and appends `note`
    /// exactly as supplied to each released body. Every other id is skipped and returned with
    /// its reason: an active todo with another status, and `done`, `cancelled` or unknown ids.
    ///
    /// An I/O failure midway leaves the files already released on disk, and the graph is
    /// rebuilt to follow them before the error is returned.
    ///
    /// # Errors
    ///
    /// Only I/O or [`StoreError::Malformed`], when a file cannot be rewritten safely.
    pub fn unpick_with_note(
        &mut self,
        ids: &[impl AsRef<str>],
        note: Option<&str>,
    ) -> Result<UnpickOutcome, StoreError> {
        let mut outcome = UnpickOutcome::default();
        for id in ids {
            let id = id.as_ref();
            let status = self
                .dag
                .get(id)
                .map(|meta| meta.status)
                .or_else(|| self.stored_status(id));
            let reason = match status {
                Some(TodoStatus::InProgress) => {
                    let released = match self.set_status_inner(
                        id,
                        TodoStatus::Open,
                        Patch::Clear,
                        note,
                        false,
                    ) {
                        Ok(meta) => meta,
                        Err(err) => return Err(self.err_after_rebuild(err)),
                    };
                    outcome.released.push(released);
                    continue;
                },
                Some(TodoStatus::Open) => SkipReason::NotInProgress,
                Some(TodoStatus::Done) => SkipReason::AlreadyDone,
                Some(TodoStatus::Cancelled) => SkipReason::Cancelled,
                None => SkipReason::NotFound,
            };
            outcome.skipped.push(SkippedId {
                id: id.to_owned(),
                reason,
            });
        }
        if !outcome.released.is_empty() {
            self.rebuild();
        }
        Ok(outcome)
    }

    /// Marks every id in `ids` `done`. All ids are validated before the first write, so a
    /// validation failure writes nothing; an I/O failure midway leaves the files already
    /// completed on disk, and the graph is rebuilt to follow them before the error is
    /// returned. Ids that are `done` already are skipped and returned with their reason;
    /// cancelled ids are rejected.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] for unknown ids, [`StoreError::InvalidRequest`] for cancelled
    /// ones and [`StoreError::Malformed`] for files whose frontmatter cannot be parsed.
    pub fn done(&mut self, ids: &[impl AsRef<str>]) -> Result<DoneOutcome, StoreError> {
        let mut completing: Vec<String> = Vec::new();
        let mut skipped = Vec::new();
        for id in ids {
            let id = id.as_ref();
            let Some(entry) = self.files.get(id) else {
                return Err(StoreError::NotFound(id.to_owned()));
            };
            match entry.meta.as_ref().map(|meta| meta.status) {
                Some(TodoStatus::Done) => skipped.push(SkippedId {
                    id: id.to_owned(),
                    reason: SkipReason::AlreadyDone,
                }),
                Some(TodoStatus::Cancelled) => {
                    return Err(StoreError::InvalidRequest(format!(
                        "todo `{id}` is cancelled; cancelled todos cannot be completed"
                    )));
                },
                Some(_) => completing.push(id.to_owned()),
                None => {
                    return Err(StoreError::Malformed {
                        file: format!("{id}.md"),
                        message: problems(&entry.diagnostics),
                    });
                },
            }
        }
        let unlocked = unlocked_by_ids(&self.dag, &completing);
        let mut completed = Vec::new();
        for id in &completing {
            let meta = match self.set_status(id, TodoStatus::Done) {
                Ok(meta) => meta,
                Err(err) => return Err(self.err_after_rebuild(err)),
            };
            completed.push(meta);
        }
        if !completed.is_empty() {
            self.rebuild();
        }
        Ok(DoneOutcome {
            completed,
            unlocked,
            skipped,
        })
    }

    /// Splits the active todo `id`: the original becomes `done` (with `keep` as its new
    /// description, or the stored one) and the new todos form a chain that starts at the
    /// original and inherits its type, priority, assignee and tags. Every active dependent of
    /// the original is re-wired to depend on the chain's last node instead, at the same position
    /// in its `deps`, so completing the original part unlocks nothing prematurely. Done
    /// dependents keep their dependency: they already consumed it.
    ///
    /// Every affected file is rendered before the first write, so a rejected split leaves the
    /// workspace untouched. Multi-file atomicity is impossible with rename, so an IO error
    /// mid-sequence is reported after the remaining files are written anyway;
    /// validation-before-write is the real guard against a partially written split.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] for unknown, done and cancelled ids,
    /// [`StoreError::InvalidRequest`] for a cyclic original or an empty chain,
    /// [`StoreError::InvalidId`] and [`StoreError::AlreadyExists`] for explicit new ids,
    /// [`StoreError::DescriptionTooLong`] for over-long descriptions, [`StoreError::Cycle`] for
    /// the post-split safety check and [`StoreError::Malformed`] for a file whose frontmatter
    /// cannot be parsed. Nothing is written when an error is returned.
    pub fn split(&mut self, id: &str, input: SplitInput) -> Result<SplitOutcome, StoreError> {
        let SplitInput { keep, new } = input;
        validate_id(id)?;
        let Some(orig) = self.dag.get(id).cloned() else {
            return Err(StoreError::NotFound(id.to_owned()));
        };
        if self.dag.is_cyclic(id) {
            return Err(StoreError::InvalidRequest(format!(
                "todo `{id}` is part of a dependency cycle; fix the cycle before splitting it"
            )));
        }
        if new.is_empty() {
            return Err(StoreError::InvalidRequest(
                "a split needs at least one new todo".to_owned(),
            ));
        }
        let limit = self.config.max_description_chars;
        if let Some(keep) = keep.as_deref() {
            check_description(id, keep, limit)?;
        }
        // Resolve the chain ids before anything else: explicit ids must be free on disk, and
        // generated ones walk `<orig>-2`, `<orig>-3`, … skipping taken names.
        let taken = |candidate: &str| {
            self.file_path(candidate).exists() || self.files.contains_key(candidate)
        };
        let mut chain_ids = Vec::with_capacity(new.len());
        let mut suffix = 1;
        for item in &new {
            let new_id = match &item.id {
                Some(explicit) => {
                    validate_id(explicit)?;
                    if taken(explicit) || chain_ids.contains(explicit) {
                        return Err(StoreError::AlreadyExists(explicit.clone()));
                    }
                    explicit.clone()
                },
                None => loop {
                    suffix += 1;
                    let candidate = format!("{id}-{suffix}");
                    if !taken(&candidate) && !chain_ids.contains(&candidate) {
                        break candidate;
                    }
                },
            };
            check_description(&new_id, &item.description, limit)?;
            chain_ids.push(new_id);
        }
        let Some(tail) = chain_ids.last() else {
            unreachable!("the chain has at least one new todo");
        };
        let tail = tail.clone();
        // Active dependents of the original, sorted.
        let rewired = self.dag.dependents(id).unwrap_or_default();

        let now = Timestamp::now();
        let mut created = Vec::with_capacity(new.len());
        for (index, item) in new.iter().enumerate() {
            let mut meta = TodoMeta::new(chain_ids[index].clone(), item.description.clone(), now);
            meta.priority = orig.priority;
            meta.ty = orig.ty;
            meta.tags.clone_from(&orig.tags);
            meta.assignee.clone_from(&orig.assignee);
            // The first node depends on the original, every later one on its predecessor.
            meta.deps = vec![
                index
                    .checked_sub(1)
                    .map_or_else(|| id.to_owned(), |previous| chain_ids[previous].clone()),
            ];
            created.push(meta);
        }

        // Safety re-check of the post-split graph: the chain replaces one node with a
        // dependency path, so a cycle cannot occur; this keeps the write strict should the
        // re-wire logic ever change. Only cycles through a new node are new, cycles elsewhere
        // already existed on disk.
        let mut active = Vec::with_capacity(self.dag.len());
        for meta in self.dag.metas() {
            let mut meta = meta.clone();
            if meta.id != id && rewired.contains(&meta.id) {
                for dep in &mut meta.deps {
                    if dep == id {
                        dep.clone_from(&tail);
                    }
                }
            }
            if meta.id != id {
                active.push(meta);
            }
        }
        active.extend(created.iter().cloned());
        let done = self
            .dag
            .done_ids()
            .iter()
            .cloned()
            .chain(std::iter::once(id.to_owned()));
        let (post, _) = Dag::from_parts(active, done, self.dag.cancelled_ids().iter().cloned());
        if let Some(cycle) = post
            .cycles()
            .iter()
            .find(|cycle| cycle.iter().any(|node| chain_ids.contains(node)))
        {
            return Err(StoreError::Cycle {
                path: cycle.clone(),
            });
        }

        // Render every affected file before the first write; the body and the layout of the
        // rewritten files survive untouched.
        let mut staged: Vec<(String, Vec<u8>)> = Vec::new();
        let mut rewired_metas = Vec::with_capacity(rewired.len());
        let full = parser::read_full(&self.file_path(id))?;
        let Some(mut kept) = full.meta.clone() else {
            return Err(StoreError::Malformed {
                file: format!("{id}.md"),
                message: problems(&full.diagnostics),
            });
        };
        kept.status = TodoStatus::Done;
        kept.done_at = Some(now);
        kept.updated_at = now;
        if let Some(keep) = &keep {
            kept.description.clone_from(keep);
        }
        staged.push((
            id.to_owned(),
            render_bytes(&kept, &full.raw.body, full.raw.format())?,
        ));
        for meta in &created {
            staged.push((meta.id.clone(), render_bytes(meta, &[], default_format())?));
        }
        for dep_id in &rewired {
            let full = parser::read_full(&self.file_path(dep_id))?;
            let Some(mut meta) = full.meta.clone() else {
                return Err(StoreError::Malformed {
                    file: format!("{dep_id}.md"),
                    message: problems(&full.diagnostics),
                });
            };
            for dep in &mut meta.deps {
                if dep == id {
                    dep.clone_from(&tail);
                }
            }
            meta.updated_at = now;
            rewired_metas.push(meta.clone());
            staged.push((
                dep_id.clone(),
                render_bytes(&meta, &full.raw.body, full.raw.format())?,
            ));
        }

        let mut failure = None;
        for (file_id, bytes) in staged {
            let result = atomic_write_bytes(&self.dir, &file_id, &bytes);
            if result.is_err() && failure.is_none() {
                failure = result.err();
            }
        }
        if let Some(err) = failure {
            // A failed write leaves the workspace between the old and the new state; the
            // in-memory graph follows the disk again, so the next command sees what was
            // actually written.
            let _ = self.rescan_dir();
            return Err(err);
        }
        self.upsert(kept.clone());
        for meta in created.iter().chain(&rewired_metas) {
            self.upsert(meta.clone());
        }
        self.rebuild();
        Ok(SplitOutcome {
            kept,
            created,
            rewired,
        })
    }

    /// Reads the raw frontmatter and body of each id. Malformed files are returned with their
    /// diagnostics and `meta = None`.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] for ids without a file on disk.
    pub fn show(&self, ids: &[impl AsRef<str>]) -> Result<Vec<ShownTodo>, StoreError> {
        let mut shown = Vec::new();
        for id in ids {
            let id = id.as_ref();
            let path = self.file_path(id);
            if !path.exists() {
                return Err(StoreError::NotFound(id.to_owned()));
            }
            let full = parser::read_full(&path)?;
            let mut diagnostics = full.diagnostics.clone();
            if let Some(meta) = &full.meta {
                diagnostics.extend(description_warning(meta, self.config.max_description_chars));
            }
            shown.push(ShownTodo {
                meta: full.meta,
                frontmatter: full.raw.frontmatter_text().into_owned(),
                body: full.raw.body_text().into_owned(),
                diagnostics,
            });
        }
        Ok(shown)
    }

    /// Todos matching `filter`, sorted by id, at most [`ListFilter::limit`] of them. Done and
    /// cancelled todos are read from disk on demand and are never `ready`; the rest come from
    /// the active graph.
    #[must_use]
    pub fn list(&self, filter: &ListFilter) -> ListOutcome {
        let mut listed = Vec::new();
        let mut disk_statuses = filter.statuses.clone();
        disk_statuses.retain(|status| matches!(status, TodoStatus::Done | TodoStatus::Cancelled));
        for meta in self.dag.metas() {
            let wanted = filter.statuses.is_empty() || filter.statuses.contains(&meta.status);
            if wanted && matches_filter(meta, filter) {
                listed.push(ListedTodo {
                    ready: self.dag.is_ready(&meta.id),
                    blocked_by: self.dag.blocking_deps(&meta.id).unwrap_or_default(),
                    meta: meta.clone(),
                });
            }
        }
        if !disk_statuses.is_empty() {
            for meta in self.disk_metas(&disk_statuses) {
                if matches_filter(&meta, filter) {
                    listed.push(ListedTodo {
                        meta,
                        ready: false,
                        blocked_by: Vec::new(),
                    });
                }
            }
        }
        listed.sort_by(|a, b| a.meta.id.cmp(&b.meta.id));
        let total = listed.len();
        if let Some(limit) = filter.limit.filter(|&limit| limit > 0) {
            listed.truncate(limit);
        }
        ListOutcome {
            todos: listed,
            total,
        }
    }

    /// Renders the graph in the requested format: every todo with `input.full`, otherwise the
    /// head of the graph, [`Dag::HEAD_NODES`] nodes in wave order.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] when `focus` names no known todo, [`StoreError::InvalidRequest`]
    /// when it names a `done` or `cancelled` one, which the graph excludes.
    pub fn graph(&self, input: &GraphInput) -> Result<GraphOutput, StoreError> {
        if let Some(focus) = input.focus.as_deref()
            && !self.dag.contains(focus)
        {
            if let Some(status) = self.excluded_status(focus) {
                return Err(StoreError::InvalidRequest(format!(
                    "todo `{focus}` is {status}; done and cancelled todos are excluded from the \
                     graph"
                )));
            }
            return Err(StoreError::NotFound(focus.to_owned()));
        }
        let (focus, max_waves) = (input.focus.as_deref(), input.max_waves);
        let max_nodes = (!input.full).then_some(Dag::HEAD_NODES);
        let rendered = match input.format {
            GraphFormat::Wave => self
                .dag
                .render_wave(focus, max_waves, max_nodes, &self.diagnostics)
                .map(GraphOutput::Wave),
            GraphFormat::Mermaid => self
                .dag
                .render_mermaid(focus, max_waves, max_nodes)
                .map(GraphOutput::Mermaid),
            GraphFormat::Json => self
                .dag
                .render_json(focus, max_waves, max_nodes, &self.diagnostics)
                .map(GraphOutput::Json),
        };
        rendered.ok_or_else(|| StoreError::NotFound(input.focus.clone().unwrap_or_default()))
    }

    /// Re-parses one file of the directory (frontmatter only) and recomputes the graph. A file
    /// the scanner ignores is removed from the store.
    ///
    /// This is the incremental reload hook for the directory watcher; `load` is the same
    /// operation applied to every file at once.
    ///
    /// # Errors
    ///
    /// Only I/O, when the file cannot be read.
    pub fn reload_file(&mut self, file: &Path) -> Result<(), StoreError> {
        let Some(id) = todo_id(file) else {
            return Ok(());
        };
        if scannable(file) {
            let entry = scan_file(file, &self.config)?;
            self.files.insert(id, entry);
        } else {
            self.files.remove(&id);
        }
        self.rebuild();
        Ok(())
    }

    /// Drops one file from the store and recomputes the graph.
    pub fn remove_file(&mut self, file: &Path) {
        if let Some(id) = todo_id(file) {
            self.files.remove(&id);
            self.rebuild();
        }
    }

    /// Reloads `config.toml` and re-validates the scanned files against the new limits, without
    /// re-reading them. A missing or malformed config falls back to [`Config::default`] with a
    /// diagnostic, as in [`Self::load`].
    ///
    /// This is the incremental hook for a `config.toml` change reported by the directory
    /// watcher; the description warning is the only diagnostic that depends on the config.
    pub fn reload_config(&mut self) {
        let (config, config_diagnostic) = load_config(&self.dir);
        self.config = config;
        self.config_diagnostic = config_diagnostic;
        let limit = self.config.max_description_chars;
        for entry in self.files.values_mut() {
            entry
                .diagnostics
                .retain(|diagnostic| diagnostic.code != DiagnosticCode::DescriptionTooLong);
            if let Some(meta) = &entry.meta {
                entry.diagnostics.extend(description_warning(meta, limit));
            }
        }
        self.rebuild();
    }

    /// Re-reads the config and every file of the directory, replacing the whole scan state. The
    /// previous state survives untouched when the directory cannot be read.
    ///
    /// This is the full-reload hook for watcher recovery: a watcher that ended by itself may
    /// have missed changes, so nothing scanned before is kept.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotInitialized`] when `dir` is gone, otherwise only I/O.
    pub fn reload_all(&mut self) -> Result<(), StoreError> {
        *self = Self::load(&self.dir)?;
        Ok(())
    }

    /// The stored status of `id`, `None` for unknown and malformed ids.
    fn stored_status(&self, id: &str) -> Option<TodoStatus> {
        self.files
            .get(id)
            .and_then(|entry| entry.meta.as_ref())
            .map(|meta| meta.status)
    }

    /// `done` or `cancelled` when `id` names one of those todos, `None` otherwise.
    fn excluded_status(&self, id: &str) -> Option<&'static str> {
        if self.dag.done_ids().contains(id) {
            Some("done")
        } else if self.dag.cancelled_ids().contains(id) {
            Some("cancelled")
        } else {
            None
        }
    }

    // ---- loading and recomputation ----

    /// Rebuilds the graph, then returns `err`: a batch write that failed midway leaves the
    /// files written before the failure on disk and upserted, so the graph must follow the
    /// disk before the error reaches the caller.
    fn err_after_rebuild(&mut self, err: StoreError) -> StoreError {
        self.rebuild();
        err
    }

    /// The path of the todo file with this id.
    fn file_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.md"))
    }

    /// Scans the whole directory (frontmatter only) and recomputes the graph. A file that
    /// cannot be read keeps its id out of the graph and reports itself as a diagnostic, like a
    /// malformed one; the load only fails when the directory itself cannot be read.
    fn rescan_dir(&mut self) -> Result<(), StoreError> {
        for entry in fs::read_dir(&self.dir)? {
            let path = entry?.path();
            let Some(id) = todo_id(&path) else {
                continue;
            };
            if !scannable(&path) {
                continue;
            }
            let entry = match scan_file(&path, &self.config) {
                Ok(entry) => entry,
                Err(StoreError::Io(source)) => unreadable_entry(&id, &source),
                Err(other) => return Err(other),
            };
            self.files.insert(id, entry);
        }
        self.rebuild();
        Ok(())
    }

    /// Inserts or replaces the entry of one todo id.
    fn upsert(&mut self, meta: TodoMeta) {
        let id = meta.id.clone();
        self.files.insert(id, FileEntry {
            diagnostics: description_warning(&meta, self.config.max_description_chars)
                .into_iter()
                .collect(),
            meta: Some(meta),
        });
    }

    /// Rebuilds the active graph and the diagnostic list from the scanned files. One call
    /// recomputes everything a single-file reload needs; no other derived state exists.
    fn rebuild(&mut self) {
        let mut active = Vec::new();
        let mut done = Vec::new();
        let mut cancelled = Vec::new();
        let mut diagnostics = Vec::new();
        if let Some(diagnostic) = &self.config_diagnostic {
            diagnostics.push(diagnostic.clone());
        }
        for (id, entry) in &self.files {
            diagnostics.extend(entry.diagnostics.iter().cloned());
            match &entry.meta {
                Some(meta)
                    if meta.status == TodoStatus::Open || meta.status == TodoStatus::InProgress =>
                {
                    active.push(meta.clone());
                },
                Some(meta) if meta.status == TodoStatus::Done => done.push(id.clone()),
                Some(_) => cancelled.push(id.clone()),
                None => {},
            }
        }
        let (dag, structural) = Dag::from_parts(active, done, cancelled);
        self.dag = dag;
        diagnostics.extend(structural);
        self.diagnostics = diagnostics;
    }

    // ---- writing ----

    /// Claims one todo after checking its current on-disk status. A cross-process filesystem
    /// lock must wrap [`Self::pick`] so explicit batch validation and every fresh
    /// read/check/write sequence share the lock.
    fn claim(&mut self, id: &str, assignee: Option<&str>) -> Result<TodoMeta, StoreError> {
        self.set_status_inner(
            id,
            TodoStatus::InProgress,
            assignee.map_or(Patch::Keep, |name| Patch::Set(name.to_owned())),
            None,
            true,
        )
    }

    /// Rewrites one todo file with a new status (and `done_at`) and the current timestamps,
    /// keeping the body and the file layout. The in-memory graph is stale until [`Self::rebuild`].
    fn set_status(&mut self, id: &str, status: TodoStatus) -> Result<TodoMeta, StoreError> {
        self.set_status_inner(id, status, Patch::Keep, None, false)
    }

    fn set_status_inner(
        &mut self,
        id: &str,
        status: TodoStatus,
        assignee: Patch<String>,
        append_body: Option<&str>,
        require_open: bool,
    ) -> Result<TodoMeta, StoreError> {
        let full = parser::read_full(&self.file_path(id))?;
        let Some(before) = full.meta.clone() else {
            return Err(StoreError::Malformed {
                file: format!("{id}.md"),
                message: problems(&full.diagnostics),
            });
        };
        if require_open {
            match before.status {
                TodoStatus::Open => {},
                TodoStatus::InProgress => {
                    return Err(StoreError::AlreadyClaimed {
                        id: id.to_owned(),
                        assignee: before.assignee,
                    });
                },
                TodoStatus::Done | TodoStatus::Cancelled => {
                    return Err(StoreError::InvalidRequest(format!(
                        "todo `{id}` is {}; only open todos can be claimed",
                        before.status
                    )));
                },
            }
        }
        let now = Timestamp::now();
        let mut after = before;
        after.status = status;
        after.done_at = match status {
            TodoStatus::Done => Some(now),
            _ => None,
        };
        match assignee {
            Patch::Set(assignee) => after.assignee = Some(assignee),
            Patch::Clear => after.assignee = None,
            Patch::Keep => {},
        }
        after.updated_at = now;
        let format = full.raw.format();
        let body = if let Some(append) = append_body {
            let mut body = full.raw.body;
            body.extend_from_slice(append.as_bytes());
            body
        } else {
            full.raw.body
        };
        atomic_write(&self.dir, id, &after, &body, format)?;
        self.upsert(after.clone());
        Ok(after)
    }

    /// Frontmatter-only read of the done or cancelled todos with one of `statuses`. Files that
    /// disappeared or no longer parse are skipped: their problems are already in
    /// [`Self::diagnostics`].
    fn disk_metas(&self, statuses: &[TodoStatus]) -> Vec<TodoMeta> {
        let ids = self
            .dag
            .done_ids()
            .iter()
            .chain(self.dag.cancelled_ids())
            .cloned()
            .collect::<Vec<_>>();
        ids.iter()
            .filter_map(|id| {
                let ParsedTodo { meta, .. } =
                    parser::read_frontmatter_only(&self.file_path(id)).ok()?;
                let meta = meta?;
                statuses.contains(&meta.status).then_some(meta)
            })
            .collect()
    }
}

/// Reads `config.toml`; a missing or malformed one falls back to [`Config::default`] with a
/// diagnostic.
fn load_config(dir: &Path) -> (Config, Option<Diagnostic>) {
    let path = dir.join(CONFIG_FILE);
    let Ok(text) = fs::read_to_string(&path) else {
        return (Config::default(), Some(missing_config()));
    };
    match toml::from_str(&text) {
        Ok(config) => (config, None),
        Err(err) => (
            Config::default(),
            Some(Diagnostic {
                file: "config.toml".to_owned(),
                severity: Severity::Error,
                code: DiagnosticCode::InvalidConfig,
                message: format!("config.toml is invalid: {err}"),
                fix_hint: format!("Fix the invalid TOML in `config.toml`: {err}."),
            }),
        ),
    }
}

/// The warning of a workspace without `config.toml`, defaults in effect.
fn missing_config() -> Diagnostic {
    Diagnostic {
        file: "config.toml".to_owned(),
        severity: Severity::Warning,
        code: DiagnosticCode::MissingConfig,
        message: "config.toml is missing; workspace defaults are in effect".to_owned(),
        fix_hint: "Run `todograph init` to create `.agents/todograph/config.toml`.".to_owned(),
    }
}

/// Whether the scanner reads this path: a file whose name is a todo file name (see
/// [`todo_id`]). The `.tmp.` temporary files and `config.toml` are no todo file names.
fn scannable(path: &Path) -> bool {
    todo_id(path).is_some() && path.is_file()
}

/// The todo id of a todo file name: `<id>.md` with a lowercase extension, a non-empty id and
/// no leading dot. `a.MD` is no todo file name, like `notes.txt`; the scanner ignores it
/// without reading it or reporting a diagnostic.
fn todo_id(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let id = name.strip_suffix(".md")?;
    (!name.starts_with('.')).then(|| id.to_owned())
}

/// The store entry of a todo file that cannot be read: no meta, one error diagnostic.
fn unreadable_entry(id: &str, source: &std::io::Error) -> FileEntry {
    FileEntry {
        meta: None,
        diagnostics: vec![Diagnostic {
            file: format!("{id}.md"),
            severity: Severity::Error,
            code: DiagnosticCode::UnreadableFile,
            message: format!("`{id}.md` cannot be read: {source}"),
            fix_hint: format!(
                "Inspect `{id}.md` and make it readable (e.g. `chmod +r {id}.md`), then scan the \
                 workspace again."
            ),
        }],
    }
}

/// Parses one todo file (frontmatter only) and adds the store-level warning for an over-long
/// description.
fn scan_file(path: &Path, config: &Config) -> Result<FileEntry, StoreError> {
    let ParsedTodo { meta, diagnostics } = parser::read_frontmatter_only(path)?;
    let mut diagnostics = diagnostics;
    if let Some(meta) = &meta {
        diagnostics.extend(description_warning(meta, config.max_description_chars));
    }
    Ok(FileEntry { meta, diagnostics })
}

/// Rejects a description longer than `limit` chars.
fn check_description(id: &str, description: &str, limit: usize) -> Result<(), StoreError> {
    let actual = description.chars().count();
    if actual > limit {
        return Err(StoreError::DescriptionTooLong {
            id: id.to_owned(),
            actual,
            limit,
        });
    }
    Ok(())
}

/// Rejects dep ids that could never name a todo file. Valid ids that do not exist stay legal:
/// a dangling dependency is reported on disk, never rejected on write.
fn check_deps(id: &str, deps: &[String]) -> Result<(), StoreError> {
    for dep in deps {
        if let Err(err) = validate_id(dep) {
            return Err(StoreError::InvalidId {
                id: err.id,
                reason: format!("dependency of `{id}` {}", err.reason),
            });
        }
    }
    Ok(())
}

/// The on-disk warning for an over-long description; the parser loads such files normally.
fn description_warning(meta: &TodoMeta, limit: usize) -> Option<Diagnostic> {
    let actual = meta.description.chars().count();
    (actual > limit).then(|| Diagnostic {
        file: format!("{}.md", meta.id),
        severity: Severity::Warning,
        code: DiagnosticCode::DescriptionTooLong,
        message: format!(
            "description of `{}` is {actual} chars, limit is {limit}",
            meta.id
        ),
        fix_hint: format!(
            "Shorten `description` in `{}.md` to at most {limit} chars.",
            meta.id
        ),
    })
}

/// Whether `meta` matches the non-status parts of `filter`.
fn matches_filter(meta: &TodoMeta, filter: &ListFilter) -> bool {
    filter.tags.iter().all(|tag| meta.tags.contains(tag))
        && filter.ty.is_none_or(|ty| meta.ty == ty)
        && filter
            .assignee
            .as_ref()
            .is_none_or(|assignee| meta.assignee.as_ref() == Some(assignee))
}

/// The nodes `ids` unlock, on the graph as it is before they complete.
fn unlocked_by_ids(dag: &Dag, ids: impl IntoIterator<Item: AsRef<str>>) -> Unlocked {
    let ids = ids
        .into_iter()
        .map(|id| id.as_ref().to_owned())
        .collect::<Vec<_>>();
    let ByType {
        tasks,
        decisions,
        milestones,
    } = dag.unlocked_by(&ids);
    Unlocked {
        tasks,
        decisions,
        milestones,
    }
}

/// Renders `full.diagnostics` into one message for a [`StoreError::Malformed`].
fn problems(diagnostics: &[Diagnostic]) -> String {
    match diagnostics.split_first() {
        Some((first, _)) => first.message.clone(),
        None => "the frontmatter cannot be parsed".to_owned(),
    }
}

/// The layout of a new file: LF, no BOM.
fn default_format() -> FileFormat {
    FileFormat::default()
}

/// The bytes of the todo file that holds `meta` and `body` in `format`, or
/// [`StoreError::Malformed`] when the frontmatter cannot be rendered.
fn render_bytes(meta: &TodoMeta, body: &[u8], format: FileFormat) -> Result<Vec<u8>, StoreError> {
    parser::render(meta, body, format)
        .map_err(|source| parser::ParseError::Serialize {
            path: PathBuf::from(format!("{}.md", meta.id)),
            source,
        })
        .map_err(StoreError::from)
}

/// Writes pre-rendered `bytes` to `<dir>/<id>.md` atomically: first a `.tmp.` file the watcher
/// ignores, then a rename. `split` renders every affected file before the first call.
fn atomic_write_bytes(dir: &Path, id: &str, bytes: &[u8]) -> Result<(), StoreError> {
    let target = dir.join(format!("{id}.md"));
    let temp = dir.join(format!("{TMP_PREFIX}{id}.md"));
    fs::write(&temp, bytes)?;
    match fs::rename(&temp, &target) {
        Ok(()) => Ok(()),
        Err(source) => {
            let _ = fs::remove_file(&temp);
            Err(source.into())
        },
    }
}

/// Writes `meta` and `body` to `<dir>/<id>.md` atomically: first a `.tmp.` file the watcher
/// ignores, then a rename.
fn atomic_write(
    dir: &Path,
    id: &str,
    meta: &TodoMeta,
    body: &[u8],
    format: FileFormat,
) -> Result<(), StoreError> {
    let bytes = render_bytes(meta, body, format)?;
    atomic_write_bytes(dir, id, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_input_default_claims_one_task() {
        let input = PickInput::default();
        assert_eq!(input.ids, Vec::<String>::new());
        assert_eq!(input.n, 1);
        assert_eq!(input.rank, RankMode::Priority);
        assert!(!input.include_milestones);
        assert!(input.claim);
        assert_eq!(input.assignee, None);
    }

    #[test]
    fn update_input_is_empty_only_when_every_field_is_kept() {
        let empty = UpdateInput::default();
        assert!(empty.is_empty());
        assert!(
            !UpdateInput {
                append_body: Some(String::new()),
                ..empty.clone()
            }
            .is_empty()
        );
        assert!(
            !UpdateInput {
                tags: Patch::Set(vec!["x".to_owned()]),
                ..empty.clone()
            }
            .is_empty()
        );
    }

    #[test]
    fn graph_store_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<GraphStore>();
    }

    #[test]
    fn check_description_counts_chars_not_bytes() {
        // Three two-byte chars: six bytes, three chars.
        let description = "ααα";
        // Six bytes fit a byte limit of four only when chars are counted.
        assert!(check_description("x", description, 4).is_ok());
        let StoreError::DescriptionTooLong { id, actual, limit } =
            check_description("x", description, 2).unwrap_err()
        else {
            panic!("expected an over-long description error")
        };
        assert_eq!((id.as_str(), actual, limit), ("x", 3, 2));
    }
}
