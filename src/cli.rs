//! Command line interface: argument definitions, command execution and the formatters of every
//! result.
//!
//! The formatters are pure functions over the store's outcome types with a writer parameter; `mcp`
//! reuses them for its text output.
//!
//! # Output
//!
//! Text output of every command that reads a workspace ends with
//! `N issue(s) in the workspace; run `todograph doctor`` when the workspace has diagnostics.
//! `doctor` lists them instead of the reminder; `init` reads no workspace.
//!
//! With `--json` every command prints one pretty-printed JSON object. A result that is not an
//! object is wrapped under the key named below, and every command but `init` adds the number of
//! diagnostics as top-level `issues`:
//!
//! - `init`: `{"dir": <path>, "created": <bool>}`
//! - `create`: `{"todo": <TodoMeta>, "issues": <n>}`
//! - `show`: `{"todos": [{"meta": <TodoMeta or null>, "frontmatter": <str>, "body": <str>,
//!   "diagnostics": [<Diagnostic>]}], "issues": <n>}`
//! - `list`: `{"todos": [{"meta": <TodoMeta>, "ready": <bool>, "blocked_by": [<id>]}], "total":
//!   <n>, "truncated": <bool>, "issues": <n>}`
//! - `update`: `{"before": <TodoMeta>, "after": <TodoMeta>, "unlocked": <Unlocked>, "issues": <n>}`
//! - `split`: `{"kept": <TodoMeta>, "created": [<TodoMeta>], "rewired": [<id>], "issues": <n>}`
//! - `pick`: `{"picked": [{"meta": <TodoMeta>, "transitive_unblocks": <n>}], "issues": <n>}`
//! - `unpick`: `{"unpicked": [<TodoMeta>], "skipped": [{"id": <id>, "reason": <reason>}], "issues":
//!   <n>}`
//! - `done`: `{"completed": [<TodoMeta>], "unlocked": <Unlocked>, "skipped": [{"id": <id>,
//!   "reason": <reason>}], "issues": <n>}`
//! - `graph`: `{"format": <wave, mermaid or json>, "graph": <text or document>, "issues": <n>}`
//! - `doctor`: `{"diagnostics": [<Diagnostic>], "issues": <n>}`
//!
//! `<Unlocked>` is `{"tasks": [<TodoMeta>], "decisions": [<TodoMeta>], "milestones":
//! [<TodoMeta>]}`.

use std::{
    borrow::Cow,
    fs,
    io::{self, Read as _, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::{Args, Parser, Subcommand};
use serde::{Serialize, ser::SerializeMap};
use serde_json::{Map, Value as JsonValue, json};

use crate::{
    mcp::McpError,
    model::{
        Diagnostic, GraphFormat, Priority, RankMode, Severity, TodoMeta, TodoStatus, TodoType,
    },
    store::{
        CreateInput, DoneOutcome, GraphInput, GraphOutput, GraphStore, ListFilter, ListOutcome,
        NewTodo, Patch, PickInput, PickedTodo, ShownTodo, SkippedId, SplitInput, SplitOutcome,
        StoreError, Unlocked, UnpickOutcome, UpdateInput, UpdateOutcome,
    },
    workspace::{
        find_workspace_dir, init_workspace_dir, project_workspace_dir, resolve_workspace_dir,
    },
};

/// Exit code of a failed command; usage errors exit with 2.
pub const FAILURE: u8 = 1;

/// Manage the todo dependency graph in `.agents/todograph`.
#[derive(Debug, Parser)]
#[command(name = "todograph", version)]
pub struct Cli {
    /// Print the result as JSON instead of text
    #[arg(long, global = true)]
    pub json: bool,

    /// Project directory that holds `.agents/todograph`; defaults to the main worktree's
    /// workspace, then the nearest one above the current directory
    #[arg(long, global = true, value_name = "PATH")]
    pub dir: Option<PathBuf>,

    /// The command to run
    #[command(subcommand)]
    pub command: Command,
}

/// The subcommands of [`Cli`].
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create `.agents/todograph` with a default config
    Init,

    /// Create a todo
    Create(CreateArgs),

    /// Print the frontmatter and body of todos
    Show {
        /// Todo ids
        #[arg(required = true, value_name = "ID")]
        ids: Vec<String>,
    },

    /// List todos, one line each
    List(ListArgs),

    /// Change the metadata or body of a todo
    Update(UpdateArgs),

    /// Pick and claim ready todos
    Pick(PickArgs),

    /// Release claimed todos back to open
    Unpick(UnpickArgs),

    /// Mark todos as done and list what they unlock
    Done {
        /// Todo ids
        #[arg(required = true, value_name = "ID")]
        ids: Vec<String>,
    },

    /// Split a todo into a done part and a chain of new todos
    Split(SplitArgs),

    /// Render the dependency graph
    Graph(GraphArgs),

    /// List every problem in the workspace with how to fix it
    Doctor,

    /// Serve the workspace over stdio MCP for AI agents
    Mcp,
}

/// Arguments of `create`.
#[derive(Debug, Args)]
pub struct CreateArgs {
    /// Todo id, also the file name
    pub id: String,

    /// Short summary
    #[arg(short, long)]
    pub description: String,

    /// Priority level, 0 is the highest (default: the workspace default)
    #[arg(long, value_name = "0-3")]
    pub priority: Option<Priority>,

    /// Kind of todo (default: task)
    #[arg(long = "type", value_name = "task|decision|milestone")]
    pub ty: Option<TodoType>,

    /// Ids of the dependencies, comma-separated
    #[arg(long, value_delimiter = ',', value_name = "ID,ID")]
    pub deps: Vec<String>,

    /// Tags, comma-separated
    #[arg(long, value_delimiter = ',', value_name = "TAG,TAG")]
    pub tags: Vec<String>,

    /// Name of who works on the todo
    #[arg(long)]
    pub assignee: Option<String>,

    /// Markdown body
    #[arg(long, conflicts_with = "body_file")]
    pub body: Option<String>,

    /// Read the markdown body from PATH, or stdin when PATH is `-`
    #[arg(long, value_name = "PATH")]
    pub body_file: Option<PathBuf>,
}

impl CreateArgs {
    /// Maps arguments after execution has resolved the body text.
    fn input(&self, body: String) -> CreateInput {
        CreateInput {
            id: self.id.clone(),
            description: self.description.clone(),
            priority: self.priority,
            ty: self.ty,
            deps: split_list(&self.deps),
            tags: split_list(&self.tags),
            assignee: self.assignee.clone(),
            body,
        }
    }
}

/// Arguments of `update`. Every omitted option keeps the stored value.
#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Todo id
    pub id: String,

    /// New short summary
    #[arg(long)]
    pub description: Option<String>,

    /// New priority level, 0 is the highest
    #[arg(long, value_name = "0-3")]
    pub priority: Option<Priority>,

    /// New kind of todo
    #[arg(long = "type", value_name = "task|decision|milestone")]
    pub ty: Option<TodoType>,

    /// New status
    #[arg(long, value_name = "open|in_progress|done|cancelled")]
    pub status: Option<TodoStatus>,

    /// New dependencies, comma-separated; replaces the whole list (empty to clear)
    #[arg(long, value_delimiter = ',', value_name = "ID,ID")]
    pub deps: Option<Vec<String>>,

    /// New tags, comma-separated; replaces the whole list (empty to clear)
    #[arg(long, value_delimiter = ',', value_name = "TAG,TAG")]
    pub tags: Option<Vec<String>>,

    /// New assignee
    #[arg(long)]
    pub assignee: Option<String>,

    /// Remove the assignee
    #[arg(long, conflicts_with = "assignee")]
    pub clear_assignee: bool,

    /// New markdown body, replacing the whole body
    #[arg(long, conflicts_with_all = ["body_file", "append_body", "append_body_file"])]
    pub body: Option<String>,

    /// Read the replacement markdown body from PATH, or stdin when PATH is `-`
    #[arg(long, value_name = "PATH", conflicts_with_all = ["append_body", "append_body_file"])]
    pub body_file: Option<PathBuf>,

    /// Append exactly this text to the markdown body
    #[arg(long, conflicts_with_all = ["append_body_file"])]
    pub append_body: Option<String>,

    /// Append the exact contents of PATH, or stdin when PATH is `-`
    #[arg(long, value_name = "PATH")]
    pub append_body_file: Option<PathBuf>,
}

impl UpdateArgs {
    /// Maps arguments after execution has resolved replacement and append text.
    fn input(&self, body: Option<String>, append_body: Option<String>) -> UpdateInput {
        let list = |items: &Option<Vec<String>>| {
            items
                .as_deref()
                .map_or(Patch::Keep, |items| Patch::Set(split_list(items)))
        };
        UpdateInput {
            description: patch(self.description.clone()),
            priority: patch(self.priority),
            ty: patch(self.ty),
            status: patch(self.status),
            deps: list(&self.deps),
            tags: list(&self.tags),
            assignee: if self.clear_assignee { Patch::Clear } else { patch(self.assignee.clone()) },
            body: body.map_or(Patch::Keep, Patch::Set),
            append_body,
        }
    }
}

/// Arguments of `list`.
#[derive(Debug, Args)]
pub struct ListArgs {
    /// Only todos in this status; repeatable, any of them matches
    #[arg(long, value_name = "STATUS")]
    pub status: Vec<TodoStatus>,

    /// Include done and cancelled todos
    #[arg(long, conflicts_with = "status")]
    pub all: bool,

    /// Only todos with this tag; repeatable, all of them must be present
    #[arg(long, value_name = "TAG")]
    pub tag: Vec<String>,

    /// Only todos of this kind
    #[arg(long = "type", value_name = "TYPE")]
    pub ty: Option<TodoType>,

    /// Only todos assigned to this name
    #[arg(long, value_name = "NAME")]
    pub assignee: Option<String>,

    /// Print at most N todos; 0 or omitted prints all of them
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,
}

impl ListArgs {
    /// The store filter described by these arguments.
    fn filter(&self) -> ListFilter {
        ListFilter {
            statuses: if self.all { TodoStatus::ALL.to_vec() } else { self.status.clone() },
            tags: self.tag.clone(),
            ty: self.ty,
            assignee: self.assignee.clone(),
            limit: self.limit.filter(|&limit| limit > 0),
        }
    }
}

/// Arguments of `pick`.
#[derive(Debug, Args)]
pub struct PickArgs {
    /// Explicit todo ids to pick, comma-separated; decisions and milestones are allowed
    #[arg(long, value_delimiter = ',', value_name = "ID,ID")]
    pub ids: Vec<String>,

    /// Assignee to record on claimed todos
    #[arg(long, conflicts_with = "no_claim")]
    pub assignee: Option<String>,

    /// Maximum number of todos to pick
    #[arg(long = "n", value_name = "N", default_value_t = 1)]
    pub n: usize,

    /// Rank by priority or by number of dependents
    #[arg(long, value_name = "priority|dependents", default_value_t = RankMode::Priority)]
    pub rank: RankMode,

    /// Also pick ready milestones
    #[arg(long)]
    pub include_milestones: bool,

    /// Leave the picked todos open
    #[arg(long)]
    pub no_claim: bool,
}

impl PickArgs {
    /// The store input described by these arguments.
    fn input(&self) -> PickInput {
        PickInput {
            ids: self.ids.iter().map(|id| id.trim().to_owned()).collect(),
            n: self.n,
            rank: self.rank,
            include_milestones: self.include_milestones,
            claim: !self.no_claim,
            assignee: self.assignee.clone(),
        }
    }
}

/// Arguments of `unpick`.
#[derive(Debug, Args)]
pub struct UnpickArgs {
    /// Todo ids
    #[arg(required = true, value_name = "ID")]
    pub ids: Vec<String>,

    /// Progress note appended exactly as supplied to every released body
    #[arg(long, conflicts_with = "note_file")]
    pub note: Option<String>,

    /// Read the progress note from PATH, or stdin when PATH is `-`
    #[arg(long, value_name = "PATH")]
    pub note_file: Option<PathBuf>,
}

/// Arguments of `split`.
#[derive(Debug, Args)]
pub struct SplitArgs {
    /// Todo id to split; it becomes the done part
    pub id: String,

    /// New description of the done part; omit to keep the stored one
    #[arg(long, value_name = "DESCRIPTION")]
    pub keep: Option<String>,

    /// New todo as `<id> <description>`; an empty `<id>` generates the next free id; repeatable
    #[arg(long, value_name = "ID DESCRIPTION", num_args = 2, required = true)]
    pub new: Vec<String>,
}

impl SplitArgs {
    /// The store input described by these arguments.
    fn input(&self) -> SplitInput {
        let new = self
            .new
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[id, description]| NewTodo {
                id: (!id.is_empty()).then(|| id.clone()),
                description: description.clone(),
            })
            .collect();
        SplitInput {
            keep: self.keep.clone(),
            new,
        }
    }
}

/// Arguments of `graph`.
#[derive(Debug, Args)]
pub struct GraphArgs {
    /// Output format
    #[arg(long, value_name = "wave|mermaid|json", default_value_t = GraphFormat::Wave)]
    pub format: GraphFormat,

    /// Render only the part of the graph around this todo
    #[arg(long)]
    pub focus: Option<String>,

    /// Render at most the first N waves
    #[arg(long, value_name = "N")]
    pub max_waves: Option<usize>,

    /// Render every todo instead of the head of the graph
    #[arg(long)]
    pub full: bool,
}

impl GraphArgs {
    /// The store input described by these arguments.
    fn input(&self) -> GraphInput {
        GraphInput {
            format: self.format,
            focus: self.focus.clone(),
            max_waves: self.max_waves,
            full: self.full,
        }
    }
}

/// The items of a comma-separated option, trimmed and without empty ones: `--deps ""` selects
/// nothing, which lets `update` clear a list.
fn split_list(items: &[String]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| {
            let item = item.trim();
            (!item.is_empty()).then(|| item.to_owned())
        })
        .collect()
}

/// `None` keeps the stored value.
fn patch<T>(value: Option<T>) -> Patch<T> {
    value.map_or(Patch::Keep, Patch::Set)
}

/// Why a command failed. Printed on stderr, the process exits with [`FAILURE`].
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The workspace could not be found, loaded or changed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The result could not be written.
    #[error(transparent)]
    Output(#[from] io::Error),
    /// A body or note input could not be read.
    #[error("cannot read {what}: {source}")]
    Input {
        what: String,
        #[source]
        source: io::Error,
    },
    /// The MCP server failed.
    #[error(transparent)]
    Mcp(#[from] McpError),
}

impl RunError {
    /// Stable machine-readable code, also used in `--json` error output.
    #[must_use]
    pub fn code(&self) -> Cow<'static, str> {
        match self {
            Self::Store(error) => Cow::Borrowed(error.code()),
            Self::Output(_) | Self::Input { .. } => Cow::Borrowed("io"),
            Self::Mcp(error) => Cow::Borrowed(error.code()),
        }
    }
}

/// Resolves an optional text/file pair at execution time. A file named `-` reads stdin.
fn optional_text(
    text: Option<&String>,
    file: Option<&PathBuf>,
    kind: &str,
) -> Result<Option<String>, RunError> {
    if let Some(text) = text {
        return Ok(Some(text.clone()));
    }
    let Some(path) = file else {
        return Ok(None);
    };
    if path == Path::new("-") {
        let mut text = String::new();
        io::stdin()
            .read_to_string(&mut text)
            .map_err(|source| RunError::Input {
                what: format!("{kind} from stdin"),
                source,
            })?;
        Ok(Some(text))
    } else {
        fs::read_to_string(path)
            .map(Some)
            .map_err(|source| RunError::Input {
                what: format!("{kind} file `{}`", path.display()),
                source,
            })
    }
}

/// Runs the command and writes its result to `out`. A failure is returned for the caller to print
/// with [`write_error`].
pub fn run(cli: &Cli, out: &mut dyn Write) -> Result<ExitCode, RunError> {
    let code = execute(cli, out)?;
    // Flushed here: a write error of buffered stdout would be lost silently at exit.
    out.flush()?;
    Ok(code)
}

fn execute(cli: &Cli, out: &mut dyn Write) -> Result<ExitCode, RunError> {
    let cwd = std::env::current_dir().map_err(StoreError::Io)?;
    // `init` creates the workspace and needs no loaded store.
    if let Command::Init = cli.command {
        return init(cli.dir.as_deref(), &cwd, cli.json, out);
    }
    let mut session = Session {
        store: GraphStore::load(&store_dir(cli.dir.as_deref(), &cwd)?)?,
        out,
        json: cli.json,
        // `doctor` lists the diagnostics themselves: a reminder to run it repeats them.
        remind: !matches!(cli.command, Command::Doctor),
    };
    session.execute(&cli.command)
}

/// `init` creates `.agents/todograph` under `--dir`, the main worktree, or the current directory.
fn init(
    dir: Option<&Path>,
    cwd: &Path,
    json: bool,
    out: &mut dyn Write,
) -> Result<ExitCode, RunError> {
    let dir = match dir {
        Some(project) => todograph_dir(project),
        None => init_workspace_dir(cwd)?,
    };
    let outcome = InitOutcome {
        created: GraphStore::init(&dir)?,
        dir,
    };
    if json {
        write_json("init", &outcome, None, out)?;
    } else {
        write_init_human(&outcome, out)?;
    }
    Ok(ExitCode::SUCCESS)
}

/// The `.agents/todograph` directory of a project.
fn todograph_dir(project: &Path) -> PathBuf {
    project_workspace_dir(project)
}

/// The `.agents/todograph` directory of the workspace: the one under `--dir`, else the automatic
/// workspace above `cwd`. Nothing found is `not_initialized`, whose message says to run `init`.
fn store_dir(dir: Option<&Path>, cwd: &Path) -> Result<PathBuf, StoreError> {
    if let Some(project) = dir {
        return Ok(todograph_dir(project));
    }
    if let Some(workspace) = find_workspace_dir(cwd)? {
        return Ok(workspace);
    }
    let fallback = resolve_workspace_dir(cwd)?;
    if fallback == todograph_dir(cwd) {
        Err(StoreError::NotInitialized(cwd.to_path_buf()))
    } else {
        // A linked worktree has a main-worktree target even before that workspace is initialized.
        Ok(fallback)
    }
}

/// Runs the stdio MCP server until the client disconnects.
///
/// Unlike [`run`] this takes no writer: the server owns stdout for its whole run, and the binary
/// must not hold any stdout lock while it runs, or the protocol frames deadlock on it. Logs go
/// to stderr only. The server runs on a minimal current-thread tokio runtime; one-shot CLI
/// commands stay sync.
pub fn run_mcp(dir: Option<&Path>, json: bool) -> ExitCode {
    let result = (|| -> Result<ExitCode, RunError> {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_writer(io::stderr)
            .with_ansi(false)
            .try_init();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(McpError::Runtime)?;
        runtime.block_on(crate::mcp::serve(dir))?;
        Ok(ExitCode::SUCCESS)
    })();
    match result {
        Ok(code) => code,
        Err(error) => {
            let mut stderr = io::stderr().lock();
            // A closed stderr leaves no way to report the failure.
            let _ = write_error(&error, json, &mut stderr);
            ExitCode::from(FAILURE)
        },
    }
}

/// A loaded workspace and where its command writes the result.
struct Session<'a> {
    store: GraphStore,
    out: &'a mut dyn Write,
    json: bool,
    /// Whether text output ends with the reminder to run `doctor`.
    remind: bool,
}

impl Session<'_> {
    /// Runs a command that needs the workspace; `init` returns before a session exists.
    fn execute(&mut self, command: &Command) -> Result<ExitCode, RunError> {
        match command {
            Command::Init => unreachable!("`init` runs without a loaded workspace"),
            Command::Mcp => unreachable!("`mcp` runs without a loaded workspace"),
            Command::Create(args) => {
                let body = optional_text(args.body.as_ref(), args.body_file.as_ref(), "body")?
                    .unwrap_or_default();
                let meta = self
                    .store
                    .with_mutation(|store| store.create(args.input(body)))??;
                self.report("todo", &meta, |out| write_create_human(&meta, out))?;
            },
            Command::Show { ids } => {
                let shown = self.store.show(ids)?;
                self.report("todos", shown.as_slice(), |out| {
                    write_show_human(&shown, out)
                })?;
            },
            Command::List(args) => {
                let outcome = self.store.list(&args.filter());
                let value = json!({
                    "todos": outcome.todos,
                    "total": outcome.total,
                    "truncated": outcome.truncated(),
                });
                self.report("todos", &value, |out| write_list_human(&outcome, out))?;
            },
            Command::Update(args) => {
                let body = optional_text(args.body.as_ref(), args.body_file.as_ref(), "body")?;
                let append = optional_text(
                    args.append_body.as_ref(),
                    args.append_body_file.as_ref(),
                    "appended body",
                )?;
                let outcome = self
                    .store
                    .with_mutation(|store| store.update(&args.id, args.input(body, append)))??;
                self.report("update", &outcome, |out| write_update_human(&outcome, out))?;
            },
            Command::Pick(args) => {
                let picked = self
                    .store
                    .with_mutation(|store| store.pick(&args.input()))??;
                self.report("picked", picked.as_slice(), |out| {
                    write_pick_human(&picked, out)
                })?;
            },
            Command::Unpick(args) => {
                let note = optional_text(args.note.as_ref(), args.note_file.as_ref(), "note")?;
                let outcome = self
                    .store
                    .with_mutation(|store| store.unpick_with_note(&args.ids, note.as_deref()))??;
                let value = json!({
                    "unpicked": outcome.released,
                    "skipped": outcome.skipped,
                });
                self.report("unpicked", &value, |out| write_unpick_human(&outcome, out))?;
            },
            Command::Done { ids } => {
                let outcome = self.store.with_mutation(|store| store.done(ids))??;
                self.report("done", &outcome, |out| write_done_human(&outcome, out))?;
            },
            Command::Split(args) => {
                let outcome = self
                    .store
                    .with_mutation(|store| store.split(&args.id, args.input()))??;
                self.report("split", &outcome, |out| write_split_human(&outcome, out))?;
            },
            Command::Graph(args) => {
                let output = self.store.graph(&args.input())?;
                // JSON wraps the output in an object; the text formatter takes it as is.
                self.report("graph", &GraphJson(&output), |out| {
                    write_graph_human(&output, out)
                })?;
            },
            Command::Doctor => {
                let diagnostics = self.store.diagnostics().to_vec();
                self.report("diagnostics", diagnostics.as_slice(), |out| {
                    write_diagnostics_human(&diagnostics, out)
                })?;
                // Only an `error` fails the check: warnings are reported with exit code 0.
                if diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.severity == Severity::Error)
                {
                    return Ok(ExitCode::from(FAILURE));
                }
            },
        }
        Ok(ExitCode::SUCCESS)
    }

    /// Prints `value` in `--json` mode; otherwise the text that `human` writes, followed by the
    /// reminder. Both carry the diagnostics the workspace has now.
    fn report<J: Serialize + ?Sized>(
        &mut self,
        key: &str,
        value: &J,
        human: impl FnOnce(&mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
        // Read after the command ran: it may have added or resolved diagnostics.
        let issues = self.store.diagnostics().len();
        if self.json {
            write_json(key, value, Some(issues), self.out)
        } else {
            human(self.out)?;
            if self.remind { write_issue_reminder(issues, self.out) } else { Ok(()) }
        }
    }
}

/// Result of `init`.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct InitOutcome {
    /// The `.agents/todograph` directory.
    pub dir: PathBuf,
    /// Whether `config.toml` was created; `false` when the workspace existed already.
    pub created: bool,
}

/// A graph result in `--json` mode, see [`write_graph_human`] for its shape.
#[derive(Debug)]
pub struct GraphJson<'a>(pub &'a GraphOutput);

impl Serialize for GraphJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // `graph` is the text of the wave and mermaid formats and the document of the json format.
        let mut map = serializer.serialize_map(Some(2))?;
        match self.0 {
            GraphOutput::Wave(text) => {
                map.serialize_entry("format", &GraphFormat::Wave)?;
                map.serialize_entry("graph", text)?;
            },
            GraphOutput::Mermaid(text) => {
                map.serialize_entry("format", &GraphFormat::Mermaid)?;
                map.serialize_entry("graph", text)?;
            },
            GraphOutput::Json(value) => {
                map.serialize_entry("format", &GraphFormat::Json)?;
                map.serialize_entry("graph", value)?;
            },
        }
        map.end()
    }
}

/// Writes `error` as one line on stderr: `todograph error[<code>]: <message>`, or with `json` set
/// `{"error": {"code": "<code>", "message": "<message>"}}`.
pub fn write_error(error: &RunError, json: bool, out: &mut dyn Write) -> io::Result<()> {
    let message = error.to_string();
    if json {
        writeln!(
            out,
            "{}",
            json!({ "error": { "code": error.code(), "message": message } })
        )
    } else {
        writeln!(out, "todograph error[{}]: {message}", error.code())
    }
}

/// Writes `value` as one pretty-printed JSON object followed by a newline. An object is printed as
/// is, any other value is wrapped as `{"<key>": <value>}`. `issues`, when given, is added as a
/// top-level field.
pub fn write_json<T: Serialize + ?Sized>(
    key: &str,
    value: &T,
    issues: Option<usize>,
    out: &mut dyn Write,
) -> io::Result<()> {
    let object = match serde_json::to_value(value).map_err(io::Error::other)? {
        JsonValue::Object(object) => object,
        value => Map::from_iter([(key.to_owned(), value)]),
    };
    let object = match issues {
        Some(issues) => {
            let mut object = object;
            object.insert("issues".to_owned(), json!(issues));
            object
        },
        None => object,
    };
    serde_json::to_writer_pretty(&mut *out, &object)?;
    writeln!(out)
}

/// Text: `Initialized: <dir>` or `Already initialized: <dir>` when the workspace existed.
pub fn write_init_human(outcome: &InitOutcome, out: &mut dyn Write) -> io::Result<()> {
    let state = if outcome.created { "Initialized" } else { "Already initialized" };
    writeln!(out, "{state}: {}", outcome.dir.display())
}

/// Text: `Created <id>: <description>`.
pub fn write_create_human(meta: &TodoMeta, out: &mut dyn Write) -> io::Result<()> {
    writeln!(out, "Created {}: {}", meta.id, meta.description)
}

/// Text: each todo as its frontmatter in a code fence labelled `yaml`, then the body as stored,
/// a blank line between todos. A todo without frontmatter prints no fence; diagnostics of the
/// file follow its body in the format of [`write_diagnostics_human`].
pub fn write_show_human(todos: &[ShownTodo], out: &mut dyn Write) -> io::Result<()> {
    for (index, todo) in todos.iter().enumerate() {
        if index > 0 {
            writeln!(out)?;
        }
        if !todo.frontmatter.is_empty() {
            writeln!(out, "```yaml")?;
            write_terminated(&todo.frontmatter, out)?;
            writeln!(out, "```")?;
        }
        if !todo.body.is_empty() {
            write_terminated(&todo.body, out)?;
        }
        if !todo.diagnostics.is_empty() {
            if !todo.body.is_empty() {
                writeln!(out)?;
            }
            write_diagnostics_human(&todo.diagnostics, out)?;
        }
    }
    Ok(())
}

/// Text: one line per todo, `<id>  <status>  <priority>  <type>  <ready>  <description>` with
/// `yes` or `no` for ready, columns padded to their widest value; nothing when there is no todo.
/// When the limit dropped todos, one final line `... and N more (raise --limit)`.
pub fn write_list_human(outcome: &ListOutcome, out: &mut dyn Write) -> io::Result<()> {
    let rows: Vec<[String; 6]> = outcome
        .todos
        .iter()
        .map(|todo| {
            let [id, status, priority, ty] = meta_cells(&todo.meta);
            [
                id,
                status,
                priority,
                ty,
                yes_no(todo.ready),
                todo.meta.description.clone(),
            ]
        })
        .collect();
    write_table(&rows, "", out)?;
    if outcome.truncated() {
        writeln!(
            out,
            "... and {} more (raise --limit)",
            outcome.total - outcome.todos.len()
        )?;
    }
    Ok(())
}

/// Text: `Updated <id>` and one indented line `<key>: <before> -> <after>` per changed field, in
/// frontmatter order, then the unlocked items.
pub fn write_update_human(outcome: &UpdateOutcome, out: &mut dyn Write) -> io::Result<()> {
    writeln!(out, "Updated {}", outcome.after.id)?;
    for (key, before, after) in changes(&outcome.before, &outcome.after) {
        writeln!(out, "  {key}: {before} -> {after}")?;
    }
    write_unlocked_human(&outcome.unlocked, out)
}

/// Text: `Picked <n> todos:` and one indented line per todo,
/// `<id>  <status>  <priority>  <type>  <unblocks>  <description>`, in rank order;
/// `Nothing to pick.` when there is none.
pub fn write_pick_human(picked: &[PickedTodo], out: &mut dyn Write) -> io::Result<()> {
    if picked.is_empty() {
        return writeln!(out, "Nothing to pick.");
    }
    let todos = if picked.len() == 1 { "todo" } else { "todos" };
    writeln!(out, "Picked {} {todos}:", picked.len())?;
    let rows: Vec<[String; 6]> = picked
        .iter()
        .map(|item| {
            let [id, status, priority, ty] = meta_cells(&item.meta);
            [
                id,
                status,
                priority,
                ty,
                format!("unblocks {}", item.transitive_unblocks),
                item.meta.description.clone(),
            ]
        })
        .collect();
    write_table(&rows, "  ", out)
}

/// Text: `Unpicked: <id, id>` (`Nothing to unpick.` when there is none) and one
/// `skipped <id>: <reason>` line per skipped id.
pub fn write_unpick_human(outcome: &UnpickOutcome, out: &mut dyn Write) -> io::Result<()> {
    if outcome.released.is_empty() {
        writeln!(out, "Nothing to unpick.")?;
    } else {
        writeln!(out, "Unpicked: {}", ids(&outcome.released))?;
    }
    write_skipped_human(&outcome.skipped, out)
}

/// Text: `skipped <id>: <reason>`, one line per skipped id.
fn write_skipped_human(skipped: &[SkippedId], out: &mut dyn Write) -> io::Result<()> {
    for skip in skipped {
        writeln!(out, "skipped {}: {}", skip.id, skip.reason.as_str())?;
    }
    Ok(())
}

/// Text: `Completed: <id, id>` (`Nothing completed.` when every id was done already), one
/// `skipped <id>: <reason>` line per already-done id, then the unlocked items.
pub fn write_done_human(outcome: &DoneOutcome, out: &mut dyn Write) -> io::Result<()> {
    if outcome.completed.is_empty() {
        writeln!(out, "Nothing completed.")?;
    } else {
        writeln!(out, "Completed: {}", ids(&outcome.completed))?;
    }
    write_skipped_human(&outcome.skipped, out)?;
    write_unlocked_human(&outcome.unlocked, out)
}

/// Text: `Done (kept part): <id>: <description>`, one `Created <id>: <description>` line per new
/// todo in chain order, then `Rewired dependents: <id, id>` (`No dependents rewired.` when
/// there is none).
pub fn write_split_human(outcome: &SplitOutcome, out: &mut dyn Write) -> io::Result<()> {
    writeln!(
        out,
        "Done (kept part): {}: {}",
        outcome.kept.id, outcome.kept.description
    )?;
    for meta in &outcome.created {
        writeln!(out, "Created {}: {}", meta.id, meta.description)?;
    }
    if outcome.rewired.is_empty() {
        writeln!(out, "No dependents rewired.")
    } else {
        writeln!(out, "Rewired dependents: {}", outcome.rewired.join(", "))
    }
}

/// Text: `Unlocked <tasks, decisions or milestones>: <id, id>` for every non-empty group.
pub fn write_unlocked_human(unlocked: &Unlocked, out: &mut dyn Write) -> io::Result<()> {
    for (group, todos) in [
        ("tasks", &unlocked.tasks),
        ("decisions", &unlocked.decisions),
        ("milestones", &unlocked.milestones),
    ] {
        if !todos.is_empty() {
            writeln!(out, "Unlocked {group}: {}", ids(todos))?;
        }
    }
    Ok(())
}

/// Text: the wave or mermaid rendering as is, the json format pretty-printed; each ends with a
/// newline.
pub fn write_graph_human(output: &GraphOutput, out: &mut dyn Write) -> io::Result<()> {
    match output {
        GraphOutput::Wave(text) | GraphOutput::Mermaid(text) => write_terminated(text, out),
        GraphOutput::Json(value) => {
            serde_json::to_writer_pretty(&mut *out, value)?;
            writeln!(out)
        },
    }
}

/// Text: one block per diagnostic, `[<severity>] <file> (<code>): <message>` and
/// `  fix: <fix_hint>`.
pub fn write_diagnostics_human(diagnostics: &[Diagnostic], out: &mut dyn Write) -> io::Result<()> {
    for diagnostic in diagnostics {
        writeln!(
            out,
            "[{}] {} ({}): {}",
            diagnostic.severity, diagnostic.file, diagnostic.code, diagnostic.message
        )?;
        writeln!(out, "  fix: {}", diagnostic.fix_hint)?;
    }
    Ok(())
}

/// Text: the last line of a command, `N issue(s) in the workspace; run `todograph doctor``;
/// nothing when the workspace has no diagnostic.
pub fn write_issue_reminder(issues: usize, out: &mut dyn Write) -> io::Result<()> {
    if issues == 0 {
        Ok(())
    } else {
        writeln!(
            out,
            "{issues} issue(s) in the workspace; run `todograph doctor`"
        )
    }
}

/// `(key, before, after)` of every field that differs between the two metas, in frontmatter order.
fn changes(before: &TodoMeta, after: &TodoMeta) -> Vec<(&'static str, String, String)> {
    let list = |items: &[String]| format!("[{}]", items.join(", "));
    let assignee =
        |assignee: &Option<String>| assignee.clone().unwrap_or_else(|| "(none)".to_owned());
    [
        (
            "description",
            before.description.clone(),
            after.description.clone(),
        ),
        (
            "status",
            before.status.to_string(),
            after.status.to_string(),
        ),
        (
            "priority",
            before.priority.to_string(),
            after.priority.to_string(),
        ),
        ("type", before.ty.to_string(), after.ty.to_string()),
        ("deps", list(&before.deps), list(&after.deps)),
        ("tags", list(&before.tags), list(&after.tags)),
        (
            "assignee",
            assignee(&before.assignee),
            assignee(&after.assignee),
        ),
    ]
    .into_iter()
    .filter(|(_, before, after)| before != after)
    .collect()
}

/// `id`, `status`, `priority` and `type`: the leading cells of a table row.
fn meta_cells(meta: &TodoMeta) -> [String; 4] {
    [
        meta.id.clone(),
        meta.status.to_string(),
        meta.priority.to_string(),
        meta.ty.to_string(),
    ]
}

fn yes_no(value: bool) -> String {
    if value { "yes" } else { "no" }.to_owned()
}

/// Comma-separated ids of `todos`.
fn ids(todos: &[TodoMeta]) -> String {
    todos
        .iter()
        .map(|todo| todo.id.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Writes `text` followed by a newline, unless the text already ends with one.
fn write_terminated(text: &str, out: &mut dyn Write) -> io::Result<()> {
    out.write_all(text.as_bytes())?;
    if text.ends_with('\n') { Ok(()) } else { writeln!(out) }
}

/// Writes `rows` as an aligned table: every column but the last is padded to its widest cell, two
/// spaces separate the columns and each line starts with `indent`.
fn write_table<const N: usize>(
    rows: &[[String; N]],
    indent: &str,
    out: &mut dyn Write,
) -> io::Result<()> {
    let mut widths = [0; N];
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    for row in rows {
        let Some((last, cells)) = row.split_last() else {
            continue;
        };
        out.write_all(indent.as_bytes())?;
        for (cell, width) in cells.iter().zip(&widths) {
            write!(out, "{cell:width$}  ")?;
        }
        writeln!(out, "{last}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{DiagnosticCode, Timestamp},
        store::{ListedTodo, SkipReason},
    };

    /// Deterministic timestamp: the Unix epoch.
    const NOW: Timestamp = Timestamp::constant(0, 0);

    fn meta(id: &str, description: &str) -> TodoMeta {
        TodoMeta::new(id, description, NOW)
    }

    fn cli(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("todograph").chain(args.iter().copied()))
            .expect("arguments parse")
    }

    /// `args` must be rejected with a usage error.
    fn assert_rejected(args: &[&str]) {
        assert!(
            Cli::try_parse_from(std::iter::once("todograph").chain(args.iter().copied())).is_err(),
            "arguments must be rejected: {args:?}"
        );
    }

    fn buffer() -> Vec<u8> {
        Vec::new()
    }

    fn text(written: Vec<u8>) -> String {
        String::from_utf8(written).expect("output is UTF-8")
    }

    #[test]
    fn parses_globals_around_the_subcommand() {
        assert!(cli(&["--json", "list"]).json);
        assert!(cli(&["list", "--json"]).json);
        assert_eq!(cli(&["--dir", "/x", "list"]).dir, Some(PathBuf::from("/x")));
        assert_eq!(
            cli(&["list", "--dir", "/x", "--json"]).dir,
            Some(PathBuf::from("/x"))
        );
        assert!(cli(&["list", "--dir", "/x", "--json"]).json);
    }

    #[test]
    fn rejects_conflicting_and_invalid_arguments() {
        assert_rejected(&["list", "--all", "--status", "open"]);
        assert_rejected(&["update", "a", "--assignee", "me", "--clear-assignee"]);
        assert_rejected(&[
            "create",
            "a",
            "-d",
            "s",
            "--body",
            "x",
            "--body-file",
            "x.md",
        ]);
        assert_rejected(&["update", "a", "--body", "x", "--append-body", "y"]);
        assert_rejected(&[
            "update",
            "a",
            "--body-file",
            "x.md",
            "--append-body-file",
            "y.md",
        ]);
        assert_rejected(&["unpick", "a", "--note", "x", "--note-file", "x.md"]);
        assert_rejected(&["pick", "--no-claim", "--assignee", "me"]);
        assert_rejected(&["create", "a", "-d", "s", "--priority", "4"]);
        assert_rejected(&["create", "a", "-d", "s", "--priority", "high"]);
        assert_rejected(&["create", "a", "-d", "s", "--type", "epic"]);
        assert_rejected(&["update", "a", "--status", "bogus"]);
        assert_rejected(&["pick", "--rank", "bogus"]);
        assert_rejected(&["graph", "--format", "bogus"]);
        assert_rejected(&["show"]);
        assert_rejected(&["create", "a"]);
        assert_rejected(&["split", "a"]);
    }

    #[test]
    fn maps_create_arguments() {
        let Command::Create(args) = cli(&[
            "create",
            "task-1",
            "-d",
            "summary",
            "--priority",
            "1",
            "--type",
            "decision",
            "--deps",
            " a , b ,, ",
            "--tags",
            "x, y",
            "--assignee",
            "me",
            "--body",
            "text",
        ])
        .command
        else {
            panic!("wrong subcommand");
        };
        let input = args.input("text".to_owned());
        assert_eq!(input.id, "task-1");
        assert_eq!(input.description, "summary");
        assert_eq!(input.priority, Some(Priority::P1));
        assert_eq!(input.ty, Some(TodoType::Decision));
        assert_eq!(input.deps, ["a", "b"]);
        assert_eq!(input.tags, ["x", "y"]);
        assert_eq!(input.assignee.as_deref(), Some("me"));
        assert_eq!(input.body, "text");

        // Minimal create: workspace defaults everywhere they can apply.
        let Command::Create(args) = cli(&["create", "a", "-d", "s"]).command else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.input(String::new()), CreateInput {
            id: "a".to_owned(),
            description: "s".to_owned(),
            ..CreateInput::default()
        });

        let Command::Create(args) =
            cli(&["create", "a", "-d", "s", "--body-file", "body.md"]).command
        else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.body_file, Some(PathBuf::from("body.md")));
        assert_eq!(args.input("resolved".to_owned()).body, "resolved");
    }

    #[test]
    fn maps_update_arguments() {
        let Command::Update(args) = cli(&[
            "update",
            "a",
            "--description",
            "d",
            "--priority",
            "3",
            "--type",
            "milestone",
            "--status",
            "done",
            "--deps",
            "",
            "--tags",
            "t",
            "--clear-assignee",
            "--body",
            "b",
        ])
        .command
        else {
            panic!("wrong subcommand");
        };
        let input = args.input(Some("b".to_owned()), None);
        assert_eq!(input.description, Patch::Set("d".to_owned()));
        assert_eq!(input.priority, Patch::Set(Priority::P3));
        assert_eq!(input.ty, Patch::Set(TodoType::Milestone));
        assert_eq!(input.status, Patch::Set(TodoStatus::Done));
        // `--deps ""` clears the list, it does not keep the stored one.
        assert_eq!(input.deps, Patch::Set(vec![]));
        assert_eq!(input.tags, Patch::Set(vec!["t".to_owned()]));
        assert_eq!(input.assignee, Patch::Clear);
        assert_eq!(input.body, Patch::Set("b".to_owned()));

        let Command::Update(args) = cli(&["update", "a", "--assignee", "me"]).command else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.input(None, None).assignee, Patch::Set("me".to_owned()));

        // No option at all keeps every field.
        let Command::Update(args) = cli(&["update", "a"]).command else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.input(None, None), UpdateInput::default());

        let Command::Update(args) = cli(&["update", "a", "--append-body-file", "-"]).command else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.append_body_file, Some(PathBuf::from("-")));
        assert_eq!(
            args.input(None, Some("\nresolved".to_owned())).append_body,
            Some("\nresolved".to_owned())
        );
    }

    #[test]
    fn maps_list_filter() {
        let Command::List(args) = cli(&["list"]).command else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.filter(), ListFilter::default());

        let Command::List(args) = cli(&["list", "--all"]).command else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.filter().statuses, TodoStatus::ALL.to_vec());

        let Command::List(args) = cli(&[
            "list",
            "--status",
            "open",
            "--status",
            "done",
            "--tag",
            "a",
            "--tag",
            "b",
            "--type",
            "milestone",
            "--assignee",
            "x",
            "--limit",
            "2",
        ])
        .command
        else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.filter().statuses, [TodoStatus::Open, TodoStatus::Done]);
        assert_eq!(args.filter().tags, ["a", "b"]);
        assert_eq!(args.filter().ty, Some(TodoType::Milestone));
        assert_eq!(args.filter().assignee.as_deref(), Some("x"));
        assert_eq!(args.filter().limit, Some(2));

        // `--limit 0` means unlimited, like an omitted flag.
        let Command::List(args) = cli(&["list", "--limit", "0"]).command else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.filter().limit, None);
    }

    #[test]
    fn maps_pick_arguments() {
        let Command::Pick(args) = cli(&["pick"]).command else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.input(), PickInput {
            ids: Vec::new(),
            n: 1,
            rank: RankMode::Priority,
            include_milestones: false,
            claim: true,
            assignee: None,
        });

        let Command::Pick(args) = cli(&[
            "pick",
            "--n",
            "3",
            "--rank",
            "dependents",
            "--include-milestones",
            "--no-claim",
            "--ids",
            "m,d",
        ])
        .command
        else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.input(), PickInput {
            ids: vec!["m".to_owned(), "d".to_owned()],
            n: 3,
            rank: RankMode::Dependents,
            include_milestones: true,
            claim: false,
            assignee: None,
        });

        let Command::Pick(args) = cli(&["pick", "--ids", "a,b", "--assignee", "me"]).command else {
            panic!("wrong subcommand");
        };
        let input = args.input();
        assert_eq!(input.ids, ["a", "b"]);
        assert_eq!(input.assignee.as_deref(), Some("me"));
        let Command::Pick(args) = cli(&["pick", "--ids", ""]).command else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.input().ids, [""]);
    }

    #[test]
    fn maps_split_arguments() {
        let Command::Split(args) = cli(&[
            "split",
            "big",
            "--keep",
            "kept part",
            "--new",
            "next",
            "second part",
            "--new",
            "",
            "third part",
        ])
        .command
        else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.input(), SplitInput {
            keep: Some("kept part".to_owned()),
            new: vec![
                NewTodo {
                    id: Some("next".to_owned()),
                    description: "second part".to_owned(),
                },
                NewTodo {
                    id: None,
                    description: "third part".to_owned(),
                },
            ],
        });

        // Without `--keep` the stored description stays.
        let Command::Split(args) = cli(&["split", "a", "--new", "b", "d"]).command else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.input(), SplitInput {
            keep: None,
            new: vec![NewTodo {
                id: Some("b".to_owned()),
                description: "d".to_owned(),
            }],
        });
    }

    #[test]
    fn maps_graph_arguments() {
        let Command::Graph(args) = cli(&["graph"]).command else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.input(), GraphInput::default());
        assert!(!args.input().full);

        let Command::Graph(args) = cli(&[
            "graph",
            "--format",
            "mermaid",
            "--focus",
            "a",
            "--max-waves",
            "2",
            "--full",
        ])
        .command
        else {
            panic!("wrong subcommand");
        };
        assert_eq!(args.input(), GraphInput {
            format: GraphFormat::Mermaid,
            focus: Some("a".to_owned()),
            max_waves: Some(2),
            full: true,
        });
    }

    #[test]
    fn splits_lists_trimmed_and_without_empties() {
        assert_eq!(split_list(&[" a ".to_owned(), "b".to_owned()]), ["a", "b"]);
        assert_eq!(
            split_list(&[" ".to_owned(), String::new()]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn store_dir_uses_dir_directly() {
        // `--dir X` is X/.agents/todograph; no upward search happens.
        let dir = store_dir(Some(Path::new("/work/proj")), Path::new("/cwd"))
            .expect("an explicit --dir always resolves");
        assert_eq!(dir, PathBuf::from("/work/proj/.agents/todograph"));
    }

    #[test]
    fn writes_json_wrapped_and_with_issues() {
        // A non-object result is wrapped under the key, `issues` is added.
        let mut out = buffer();
        write_json("picked", &5u32, Some(3), &mut out).unwrap();
        assert_eq!(
            serde_json::from_slice::<JsonValue>(&out).unwrap(),
            json!({"picked": 5, "issues": 3})
        );

        // An object result keeps its fields; `init` has no `issues`.
        let mut out = buffer();
        write_json("todo", &meta("a", "s"), None, &mut out).unwrap();
        let value = serde_json::from_slice::<JsonValue>(&out).unwrap();
        assert_eq!(value["id"], "a");
        assert_eq!(value["issues"], JsonValue::Null);
    }

    #[test]
    fn writes_error_line_and_json() {
        let error = RunError::from(StoreError::NotFound("x".to_owned()));
        let mut out = buffer();
        write_error(&error, false, &mut out).unwrap();
        assert_eq!(
            text(out),
            "todograph error[not_found]: todo `x` not found\n"
        );

        let mut out = buffer();
        write_error(&error, true, &mut out).unwrap();
        assert_eq!(
            serde_json::from_slice::<JsonValue>(&out).unwrap(),
            json!({"error": {"code": "not_found", "message": "todo `x` not found"}})
        );
    }

    #[test]
    fn run_error_codes() {
        assert_eq!(
            RunError::from(StoreError::NotFound("x".to_owned())).code(),
            "not_found"
        );
        assert_eq!(RunError::Output(io::Error::other("x")).code(), "io");
    }

    #[test]
    fn writes_init_human() {
        let outcome = |created| InitOutcome {
            dir: PathBuf::from("/p/.agents/todograph"),
            created,
        };
        let mut out = buffer();
        write_init_human(&outcome(true), &mut out).unwrap();
        assert_eq!(text(out), "Initialized: /p/.agents/todograph\n");
        let mut out = buffer();
        write_init_human(&outcome(false), &mut out).unwrap();
        assert_eq!(text(out), "Already initialized: /p/.agents/todograph\n");
    }

    #[test]
    fn writes_show_human() {
        let todo = ShownTodo {
            meta: Some(meta("a", "s")),
            frontmatter: "id: a".to_owned(),
            body: "text".to_owned(),
            diagnostics: vec![],
        };
        let mut out = buffer();
        write_show_human(std::slice::from_ref(&todo), &mut out).unwrap();
        assert_eq!(text(out), "```yaml\nid: a\n```\ntext\n");

        // A file with only diagnostics prints no fence and no blank line.
        let todo = ShownTodo {
            meta: None,
            frontmatter: String::new(),
            body: String::new(),
            diagnostics: vec![Diagnostic {
                file: "a.md".to_owned(),
                severity: Severity::Error,
                code: DiagnosticCode::MissingDescription,
                message: "no description".to_owned(),
                fix_hint: "add `description:`".to_owned(),
            }],
        };
        let mut out = buffer();
        write_show_human(&[todo.clone(), todo], &mut out).unwrap();
        assert_eq!(
            text(out),
            "[error] a.md (missing_description): no description\n  fix: add \
             `description:`\n\n[error] a.md (missing_description): no description\n  fix: add \
             `description:`\n"
        );
    }

    #[test]
    fn writes_list_human_aligned() {
        let mut listed = ListedTodo {
            meta: meta("setup", "Prepare"),
            ready: true,
            blocked_by: vec![],
        };
        listed.meta.status = TodoStatus::Open;
        let mut other = ListedTodo {
            meta: meta("x", "Decide stuff"),
            ready: false,
            blocked_by: vec!["setup".to_owned()],
        };
        other.meta.status = TodoStatus::InProgress;
        other.meta.priority = Priority::P1;
        other.meta.ty = TodoType::Decision;

        let mut out = buffer();
        write_list_human(
            &ListOutcome {
                todos: vec![listed, other],
                total: 2,
            },
            &mut out,
        )
        .unwrap();
        assert_eq!(
            text(out),
            "setup  open         2  task      yes  Prepare\nx      in_progress  1  decision  no   \
             Decide stuff\n"
        );

        // An empty list prints nothing, a truncated one states how much was dropped.
        let mut out = buffer();
        write_list_human(&ListOutcome::default(), &mut out).unwrap();
        assert_eq!(text(out), "");
        let mut out = buffer();
        write_list_human(
            &ListOutcome {
                todos: vec![],
                total: 3,
            },
            &mut out,
        )
        .unwrap();
        assert_eq!(text(out), "... and 3 more (raise --limit)\n");
    }

    #[test]
    fn writes_update_human() {
        let before = meta("a", "old");
        let mut after = before.clone();
        after.description = "new".to_owned();
        after.status = TodoStatus::Done;
        after.priority = Priority::P1;
        after.deps = vec!["b".to_owned(), "c".to_owned()];
        after.tags = vec!["t".to_owned()];
        after.assignee = Some("me".to_owned());

        let outcome = UpdateOutcome {
            before,
            after,
            unlocked: Unlocked {
                tasks: vec![meta("t", "s")],
                decisions: vec![],
                milestones: vec![],
            },
        };
        let mut out = buffer();
        write_update_human(&outcome, &mut out).unwrap();
        assert_eq!(
            text(out),
            "Updated a\n\x20 description: old -> new\n\x20 status: open -> done\n\x20 priority: 2 \
             -> 1\n\x20 deps: [] -> [b, c]\n\x20 tags: [] -> [t]\n\x20 assignee: (none) -> \
             me\nUnlocked tasks: t\n"
        );
    }

    #[test]
    fn writes_pick_human() {
        let mut out = buffer();
        write_pick_human(&[], &mut out).unwrap();
        assert_eq!(text(out), "Nothing to pick.\n");

        let mut todo = meta("a", "Work");
        todo.priority = Priority::P0;
        let picked = [PickedTodo {
            meta: todo,
            transitive_unblocks: 12,
        }];
        let mut out = buffer();
        write_pick_human(&picked, &mut out).unwrap();
        assert_eq!(
            text(out),
            "Picked 1 todo:\n  a  open  0  task  unblocks 12  Work\n"
        );
    }

    #[test]
    fn writes_unpick_and_done_human() {
        let mut out = buffer();
        write_unpick_human(&UnpickOutcome::default(), &mut out).unwrap();
        assert_eq!(text(out), "Nothing to unpick.\n");

        // Each skipped id is echoed with its reason, in the order it was given.
        let mut out = buffer();
        write_unpick_human(
            &UnpickOutcome {
                released: vec![meta("a", "s"), meta("b", "s")],
                skipped: vec![
                    SkippedId {
                        id: "c".to_owned(),
                        reason: SkipReason::NotInProgress,
                    },
                    SkippedId {
                        id: "ghost".to_owned(),
                        reason: SkipReason::NotFound,
                    },
                ],
            },
            &mut out,
        )
        .unwrap();
        assert_eq!(
            text(out),
            "Unpicked: a, b\nskipped c: not_in_progress\nskipped ghost: not_found\n"
        );

        let outcome = DoneOutcome {
            completed: vec![meta("a", "s"), meta("b", "s")],
            unlocked: Unlocked {
                tasks: vec![],
                decisions: vec![meta("d", "s")],
                milestones: vec![],
            },
            skipped: vec![SkippedId {
                id: "z".to_owned(),
                reason: SkipReason::AlreadyDone,
            }],
        };
        let mut out = buffer();
        write_done_human(&outcome, &mut out).unwrap();
        assert_eq!(
            text(out),
            "Completed: a, b\nskipped z: already_done\nUnlocked decisions: d\n"
        );

        let nothing = DoneOutcome {
            completed: vec![],
            unlocked: Unlocked::default(),
            skipped: vec![],
        };
        let mut out = buffer();
        write_done_human(&nothing, &mut out).unwrap();
        assert_eq!(text(out), "Nothing completed.\n");
    }

    #[test]
    fn serializes_skip_reasons_to_their_names() {
        assert_eq!(
            serde_json::to_value(SkipReason::NotInProgress).unwrap(),
            json!("not_in_progress")
        );
        assert_eq!(SkipReason::NotFound.as_str(), "not_found");
        assert_eq!(SkipReason::AlreadyDone.as_str(), "already_done");
        assert_eq!(SkipReason::Cancelled.as_str(), "cancelled");
    }

    #[test]
    fn writes_graph_human() {
        let mut out = buffer();
        write_graph_human(&GraphOutput::Wave("w".to_owned()), &mut out).unwrap();
        assert_eq!(text(out), "w\n");

        // An already terminated rendering gains no second newline.
        let mut out = buffer();
        write_graph_human(&GraphOutput::Mermaid("m\n".to_owned()), &mut out).unwrap();
        assert_eq!(text(out), "m\n");

        let mut out = buffer();
        write_graph_human(&GraphOutput::Json(json!({"a": 1})), &mut out).unwrap();
        assert_eq!(text(out), "{\n  \"a\": 1\n}\n");
    }

    #[test]
    fn serializes_graph_json() {
        let value = serde_json::to_value(GraphJson(&GraphOutput::Wave("t".to_owned()))).unwrap();
        assert_eq!(value, json!({"format": "wave", "graph": "t"}));
        let value = serde_json::to_value(GraphJson(&GraphOutput::Json(json!({"a": 1})))).unwrap();
        assert_eq!(value, json!({"format": "json", "graph": {"a": 1}}));
    }

    #[test]
    fn writes_diagnostics_human() {
        let diagnostics = [Diagnostic {
            file: "a.md".to_owned(),
            severity: Severity::Warning,
            code: DiagnosticCode::DanglingDep,
            message: "depends on missing `b`".to_owned(),
            fix_hint: "remove `b` from `deps` or create it".to_owned(),
        }];
        let mut out = buffer();
        write_diagnostics_human(&diagnostics, &mut out).unwrap();
        assert_eq!(
            text(out),
            "[warning] a.md (dangling_dep): depends on missing `b`\n  fix: remove `b` from `deps` \
             or create it\n"
        );

        // A clean workspace prints nothing.
        let mut out = buffer();
        write_diagnostics_human(&[], &mut out).unwrap();
        assert_eq!(text(out), "");
    }

    #[test]
    fn writes_issue_reminder_only_with_issues() {
        let mut out = buffer();
        write_issue_reminder(0, &mut out).unwrap();
        assert_eq!(text(out), "");
        let mut out = buffer();
        write_issue_reminder(3, &mut out).unwrap();
        assert_eq!(
            text(out),
            "3 issue(s) in the workspace; run `todograph doctor`\n"
        );
    }
}
