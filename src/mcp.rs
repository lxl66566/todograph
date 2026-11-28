//! stdio MCP server exposing the live graph store as ten tools.
//!
//! The store follows its `.agents/todograph/` directory ([`LiveStore`]), so manual edits made
//! during a long-running session become visible without a restart. stdout carries only protocol
//! frames; logs go through `tracing`, and the CLI's `mcp` command installs a stderr-only subscriber
//! before calling [`serve`], so library users control logging themselves.

use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
};

use rmcp::{
    ErrorData, ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, tool::ToolCallContext, wrapper::Parameters},
    model::{CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorCode},
    schemars::{JsonSchema, Schema, SchemaGenerator},
    service::{RequestContext, RoleServer},
    tool, tool_handler, tool_router,
};
use serde::Deserialize;

use crate::{
    live::{self, LiveStore},
    model::{Diagnostic, GraphFormat, Priority, RankMode, TodoMeta, TodoStatus, TodoType},
    store::{
        self, CreateInput, DoneOutcome, GraphInput, GraphOutput, GraphStore, ListFilter,
        ListOutcome, NewTodo, Patch, PickedTodo, ShownTodo, SkippedId, SplitInput, SplitOutcome,
        StoreError, Unlocked, UnpickOutcome, UpdateInput, UpdateOutcome,
    },
    workspace::{project_workspace_dir, resolve_workspace_dir},
};

/// `TodoStatus` on the tool wire.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum StatusArg {
    Open,
    InProgress,
    Done,
    Cancelled,
}

impl From<StatusArg> for TodoStatus {
    fn from(arg: StatusArg) -> Self {
        match arg {
            StatusArg::Open => TodoStatus::Open,
            StatusArg::InProgress => TodoStatus::InProgress,
            StatusArg::Done => TodoStatus::Done,
            StatusArg::Cancelled => TodoStatus::Cancelled,
        }
    }
}

/// `TodoType` on the tool wire.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum TypeArg {
    Task,
    Decision,
    Milestone,
}

impl From<TypeArg> for TodoType {
    fn from(arg: TypeArg) -> Self {
        match arg {
            TypeArg::Task => TodoType::Task,
            TypeArg::Decision => TodoType::Decision,
            TypeArg::Milestone => TodoType::Milestone,
        }
    }
}

/// `RankMode` on the tool wire.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RankArg {
    Priority,
    Dependents,
}

impl From<RankArg> for RankMode {
    fn from(arg: RankArg) -> Self {
        match arg {
            RankArg::Priority => RankMode::Priority,
            RankArg::Dependents => RankMode::Dependents,
        }
    }
}

/// `GraphFormat` on the tool wire.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum FormatArg {
    Wave,
    Mermaid,
    Json,
}

impl From<FormatArg> for GraphFormat {
    fn from(arg: FormatArg) -> Self {
        match arg {
            FormatArg::Wave => GraphFormat::Wave,
            FormatArg::Mermaid => GraphFormat::Mermaid,
            FormatArg::Json => GraphFormat::Json,
        }
    }
}

/// Gives wire enums the schema of a plain string. An `enum` schema reached some MCP clients as a
/// constrained value that they sent without quotes; the field descriptions name the values and
/// deserialization validates them.
macro_rules! string_schema {
    ($($ty:ty),* $(,)?) => {
        $(
            impl JsonSchema for $ty {
                fn inline_schema() -> bool {
                    true
                }

                fn schema_name() -> std::borrow::Cow<'static, str> {
                    stringify!($ty).into()
                }

                fn json_schema(generator: &mut SchemaGenerator) -> Schema {
                    String::json_schema(generator)
                }
            }
        )*
    };
}

string_schema!(StatusArg, TypeArg, RankArg, FormatArg);

/// Validates a priority level coming from tool input.
fn priority_from_level(level: u8) -> Result<Priority, StoreError> {
    Priority::from_level(level).ok_or_else(|| {
        StoreError::InvalidRequest(format!("priority must be in 0..=3, got {level}"))
    })
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GraphParams {
    /// `wave` (default), `mermaid` or `json`.
    format: Option<FormatArg>,
    /// Limit the graph to this todo, its dependencies and its dependents.
    focus: Option<String>,
    /// Render at most the first N waves.
    max_waves: Option<usize>,
    /// Render every todo instead of the head of the graph.
    full: Option<bool>,
}

impl GraphParams {
    fn into_input(self) -> GraphInput {
        GraphInput {
            format: self.format.map_or(GraphFormat::Wave, Into::into),
            focus: self.focus,
            max_waves: self.max_waves,
            full: self.full.unwrap_or(false),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PickParams {
    /// Explicit todo ids to pick; decisions and milestones are allowed.
    #[serde(default)]
    ids: Vec<String>,
    /// Assignee to record on claimed todos.
    assignee: Option<String>,
    /// Maximum number of todos to pick (default 1).
    n: Option<usize>,
    /// `priority` (default) or `dependents`.
    rank: Option<RankArg>,
    /// Also pick ready milestones.
    include_milestones: Option<bool>,
    /// Set picked todos to in_progress (default true).
    claim: Option<bool>,
}

impl PickParams {
    fn into_input(self) -> store::PickInput {
        store::PickInput {
            ids: self.ids,
            n: self.n.unwrap_or(1),
            rank: self.rank.map_or(RankMode::Priority, Into::into),
            include_milestones: self.include_milestones.unwrap_or(false),
            claim: self.claim.unwrap_or(true),
            assignee: self.assignee,
        }
    }
}

/// Common `ids` parameter of `todograph_done` and `todograph_show`.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct IdsParams {
    /// Todo ids.
    ids: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UnpickParams {
    /// Todo ids.
    ids: Vec<String>,
    /// Progress note appended exactly as supplied to every released body.
    note: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateParams {
    /// Todo id: `a-z`, `0-9`, `_` and `-`, at most 64 chars.
    id: String,
    /// One-line summary.
    description: String,
    /// 0 (highest) to 3; defaults to the workspace default.
    priority: Option<u8>,
    /// Node type: task, decision or milestone.
    #[serde(rename = "type")]
    ty: Option<TypeArg>,
    /// Dependency ids.
    #[serde(default)]
    deps: Vec<String>,
    /// Tags.
    #[serde(default)]
    tags: Vec<String>,
    /// Assignee.
    assignee: Option<String>,
    /// Markdown body.
    body: Option<String>,
}

impl CreateParams {
    fn into_input(self) -> Result<CreateInput, StoreError> {
        Ok(CreateInput {
            id: self.id,
            description: self.description,
            priority: self.priority.map(priority_from_level).transpose()?,
            ty: self.ty.map(Into::into),
            deps: self.deps,
            tags: self.tags,
            assignee: self.assignee,
            body: self.body.unwrap_or_default(),
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdateParams {
    /// Todo id.
    id: String,
    /// New one-line summary.
    description: Option<String>,
    /// New priority, 0 (highest) to 3.
    priority: Option<u8>,
    /// New node type: task, decision or milestone.
    #[serde(rename = "type")]
    ty: Option<TypeArg>,
    /// New status: open, in_progress, done or cancelled.
    status: Option<StatusArg>,
    /// New dependency ids, replacing the list.
    deps: Option<Vec<String>>,
    /// New tags, replacing the list.
    tags: Option<Vec<String>>,
    /// New assignee.
    assignee: Option<String>,
    /// Remove the assignee.
    #[serde(default)]
    clear_assignee: bool,
    /// New markdown body, replacing the old one.
    body: Option<String>,
    /// Text appended exactly as supplied to the old markdown body.
    append_body: Option<String>,
}

impl UpdateParams {
    fn into_input(self) -> Result<UpdateInput, StoreError> {
        if self.clear_assignee && self.assignee.is_some() {
            return Err(StoreError::InvalidRequest(
                "`clear_assignee` and `assignee` are mutually exclusive".to_owned(),
            ));
        }
        if self.body.is_some() && self.append_body.is_some() {
            return Err(StoreError::InvalidRequest(
                "`body` and `append_body` are mutually exclusive".to_owned(),
            ));
        }
        Ok(UpdateInput {
            description: self.description.map_or(Patch::Keep, Patch::Set),
            priority: match self.priority {
                Some(level) => Patch::Set(priority_from_level(level)?),
                None => Patch::Keep,
            },
            ty: self.ty.map_or(Patch::Keep, |arg| Patch::Set(arg.into())),
            status: self
                .status
                .map_or(Patch::Keep, |arg| Patch::Set(arg.into())),
            deps: self.deps.map_or(Patch::Keep, Patch::Set),
            tags: self.tags.map_or(Patch::Keep, Patch::Set),
            assignee: if self.clear_assignee {
                Patch::Clear
            } else {
                self.assignee.map_or(Patch::Keep, Patch::Set)
            },
            body: self.body.map_or(Patch::Keep, Patch::Set),
            append_body: self.append_body,
        })
    }
}

/// One remaining part of a `todograph_split`.
#[derive(Deserialize, JsonSchema)]
#[schemars(inline)]
#[serde(deny_unknown_fields)]
struct NewTodoArg {
    /// New todo id; omit to generate one.
    id: Option<String>,
    /// One-line summary.
    description: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SplitParams {
    /// Todo id to split; it becomes the done part.
    id: String,
    /// New description of the done part.
    keep: Option<String>,
    /// The remaining work, in order; each new todo depends on the previous one.
    new: Vec<NewTodoArg>,
}

impl SplitParams {
    fn into_input(self) -> SplitInput {
        SplitInput {
            keep: self.keep,
            new: self
                .new
                .into_iter()
                .map(|item| NewTodo {
                    id: item.id,
                    description: item.description,
                })
                .collect(),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListParams {
    /// Statuses to list: open, in_progress, done or cancelled. Default: open and in_progress.
    statuses: Option<Vec<StatusArg>>,
    /// Only todos carrying all of these tags.
    tags: Option<Vec<String>>,
    /// Only todos of this type: task, decision or milestone.
    #[serde(rename = "type")]
    ty: Option<TypeArg>,
    /// Only todos assigned to this name.
    assignee: Option<String>,
    /// Maximum number of todos; default: all of them.
    limit: Option<usize>,
}

impl ListParams {
    fn into_filter(self) -> ListFilter {
        ListFilter {
            statuses: self
                .statuses
                .map(|statuses| statuses.into_iter().map(Into::into).collect())
                .unwrap_or_default(),
            tags: self.tags.unwrap_or_default(),
            ty: self.ty.map(Into::into),
            assignee: self.assignee,
            limit: self.limit.filter(|&limit| limit > 0),
        }
    }
}

/// One diagnostic, actionable for an LLM.
fn render_diagnostic(diagnostic: &Diagnostic) -> String {
    format!(
        "{} {} {}: {}\n  fix: {}\n",
        diagnostic.severity,
        diagnostic.code,
        diagnostic.file,
        diagnostic.message,
        diagnostic.fix_hint
    )
}

fn render_diagnostics(diagnostics: &[Diagnostic]) -> String {
    diagnostics
        .iter()
        .map(render_diagnostic)
        .collect::<Vec<_>>()
        .concat()
}

fn render_pick(picked: &[PickedTodo]) -> String {
    if picked.is_empty() {
        return "No ready todos.\n".to_owned();
    }
    let mut out = String::new();
    for item in picked {
        let meta = &item.meta;
        let _ = writeln!(
            out,
            "- {} (P{}): {} [unblocks {}]",
            meta.id,
            meta.priority.level(),
            meta.description,
            item.transitive_unblocks
        );
    }
    out
}

fn render_unpick(outcome: &UnpickOutcome) -> String {
    let mut out = String::new();
    if outcome.released.is_empty() {
        let _ = writeln!(out, "No `in_progress` todos were released.");
    } else {
        let ids = outcome
            .released
            .iter()
            .map(|meta| meta.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "Released: {ids}.");
    }
    write_skipped(&mut out, &outcome.skipped);
    out
}

fn render_unlocked(out: &mut String, unlocked: &Unlocked) {
    for (label, metas) in [
        ("tasks", &unlocked.tasks),
        ("decisions", &unlocked.decisions),
        ("milestones", &unlocked.milestones),
    ] {
        if metas.is_empty() {
            continue;
        }
        let ids = metas
            .iter()
            .map(|meta| meta.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "Unlocked {label}: {ids}.");
    }
}

fn render_done(outcome: &DoneOutcome) -> String {
    let mut out = String::new();
    let completed = outcome
        .completed
        .iter()
        .map(|meta| meta.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let _ = writeln!(out, "Completed: {completed}.");
    write_skipped(&mut out, &outcome.skipped);
    render_unlocked(&mut out, &outcome.unlocked);
    out
}

/// One `skipped <id>: <reason>` line per skipped id.
fn write_skipped(out: &mut String, skipped: &[SkippedId]) {
    for skip in skipped {
        let _ = writeln!(out, "skipped {}: {}", skip.id, skip.reason.as_str());
    }
}

fn render_update(outcome: &UpdateOutcome) -> String {
    let mut out = format!(
        "Updated {} ({} -> {}).\n",
        outcome.after.id, outcome.before.status, outcome.after.status
    );
    render_unlocked(&mut out, &outcome.unlocked);
    out
}

fn render_split(outcome: &SplitOutcome) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Done (kept part): {}.", outcome.kept.id);
    for meta in &outcome.created {
        let _ = writeln!(
            out,
            "- {} (P{}): {}",
            meta.id,
            meta.priority.level(),
            meta.description
        );
    }
    if outcome.rewired.is_empty() {
        let _ = writeln!(out, "No dependents rewired.");
    } else {
        let _ = writeln!(out, "Rewired dependents: {}.", outcome.rewired.join(", "));
    }
    out
}

fn render_show(todos: &[ShownTodo]) -> String {
    let mut out = String::new();
    for shown in todos {
        let id = shown.meta.as_ref().map_or("?", |meta| meta.id.as_str());
        let _ = writeln!(out, "--- {id} ---");
        out.push_str(&render_diagnostics(&shown.diagnostics));
        let _ = writeln!(out, "{}", shown.frontmatter.trim_end_matches('\n'));
        let _ = writeln!(out, "---");
        out.push_str(&shown.body);
    }
    out
}

fn render_list(outcome: &ListOutcome) -> String {
    if outcome.todos.is_empty() {
        return "No todos.".to_owned();
    }
    let mut out = String::new();
    for item in &outcome.todos {
        let meta = &item.meta;
        let state = if item.ready {
            " (ready)".to_owned()
        } else if item.blocked_by.is_empty() {
            String::new()
        } else {
            format!(" (blocked by: {})", item.blocked_by.join(", "))
        };
        let _ = writeln!(
            out,
            "- {} [{} P{}]{}: {}",
            meta.id,
            meta.status,
            meta.priority.level(),
            state,
            meta.description
        );
    }
    if outcome.truncated() {
        let _ = writeln!(
            out,
            "... and {} more (raise `limit`)",
            outcome.total - outcome.todos.len()
        );
    }
    out
}

fn render_doctor(diagnostics: &[Diagnostic]) -> String {
    if diagnostics.is_empty() {
        return "No diagnostics.".to_owned();
    }
    render_diagnostics(diagnostics)
}

fn render_graph(output: &GraphOutput) -> String {
    match output {
        GraphOutput::Wave(text) | GraphOutput::Mermaid(text) => text.clone(),
        GraphOutput::Json(value) => {
            serde_json::to_string_pretty(value).expect("serde_json::Value always serializes")
        },
    }
}

fn ok(text: String) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(text)])
}

/// Store failures are tool errors, protocol errors are reserved for unroutable requests.
fn tool_error(err: &StoreError) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(format!("{}: {err}", err.code()))])
}

fn to_result<T>(
    result: Result<T, StoreError>,
    render: impl FnOnce(&T) -> String,
) -> CallToolResult {
    match result {
        Ok(value) => ok(render(&value)),
        Err(err) => tool_error(&err),
    }
}

/// Renders a mutation result the CLI way: the outcome text, plus the reminder to run
/// `todograph_doctor` when the workspace has diagnostics. Errors pass through untouched.
/// `issues` is the number of diagnostics after the mutation ran.
fn mutation_result<T>(
    issues: usize,
    result: Result<T, StoreError>,
    render: impl FnOnce(&T) -> String,
) -> CallToolResult {
    match result {
        Ok(value) => {
            let mut text = render(&value);
            if issues > 0 {
                let _ = writeln!(
                    text,
                    "{issues} issue(s) in the workspace; run `todograph_doctor`"
                );
            }
            ok(text)
        },
        Err(err) => tool_error(&err),
    }
}

/// The result of `graph` and `list` over a directory that does not exist yet; `None` once the
/// workspace is initialized.
fn uninitialized(store: &GraphStore) -> Option<String> {
    (!store.is_initialized()).then(|| {
        format!(
            "{}\n",
            StoreError::NotInitialized(store.dir().to_path_buf())
        )
    })
}

/// MCP server state: the live store behind its own mutex.
pub struct TodographServer {
    live: LiveStore,
    tool_router: ToolRouter<Self>,
}

impl TodographServer {
    #[must_use]
    pub fn new(live: LiveStore) -> Self {
        Self {
            live,
            tool_router: Self::tool_router(),
        }
    }

    /// Reads and mutations share the live store's lock, so a watcher reload never interleaves
    /// with a tool call. The lock is poison-tolerant: store methods validate before they mutate,
    /// so a tool that panicked mid-call leaves usable state behind.
    fn with<R>(&self, f: impl FnOnce(&mut GraphStore) -> R) -> R {
        self.live.with(f)
    }

    fn with_mutation(&self, f: impl FnOnce(&mut GraphStore) -> CallToolResult) -> CallToolResult {
        self.live
            .with_mutation(f)
            .unwrap_or_else(|error| tool_error(&error))
    }
}

#[tool_router(router = tool_router)]
impl TodographServer {
    #[tool(
        description = "Head of the todo DAG: ready and in-progress todos, what they block, \
                       cycles, milestones."
    )]
    fn todograph_graph(&self, Parameters(params): Parameters<GraphParams>) -> CallToolResult {
        self.with(|store| {
            if let Some(note) = uninitialized(store) {
                return ok(note);
            }
            to_result(store.graph(&params.into_input()), render_graph)
        })
    }

    #[tool(
        description = "Claim explicit ready ids, or up to n ready tasks as in_progress, best \
                       first."
    )]
    fn todograph_pick(&self, Parameters(params): Parameters<PickParams>) -> CallToolResult {
        self.with_mutation(|store| {
            let picked = store.pick(&params.into_input());
            mutation_result(store.diagnostics().len(), picked, |picked| {
                render_pick(picked)
            })
        })
    }

    #[tool(description = "Release in_progress todos back to open.")]
    fn todograph_unpick(&self, Parameters(params): Parameters<UnpickParams>) -> CallToolResult {
        self.with_mutation(|store| {
            let released = store.unpick_with_note(&params.ids, params.note.as_deref());
            mutation_result(store.diagnostics().len(), released, render_unpick)
        })
    }

    #[tool(description = "Mark todos done; reports what they unlock.")]
    fn todograph_done(&self, Parameters(params): Parameters<IdsParams>) -> CallToolResult {
        self.with_mutation(|store| {
            let done = store.done(&params.ids);
            mutation_result(store.diagnostics().len(), done, render_done)
        })
    }

    #[tool(description = "Show the frontmatter and body of todos.")]
    fn todograph_show(&self, Parameters(params): Parameters<IdsParams>) -> CallToolResult {
        self.with(|store| to_result(store.show(&params.ids), |shown| render_show(shown)))
    }

    #[tool(description = "Create a todo.")]
    fn todograph_create(&self, Parameters(params): Parameters<CreateParams>) -> CallToolResult {
        let input = match params.into_input() {
            Ok(input) => input,
            Err(err) => return tool_error(&err),
        };
        self.with_mutation(|store| {
            let created = store.create(input);
            mutation_result(store.diagnostics().len(), created, |meta: &TodoMeta| {
                format!(
                    "Created {} (P{}): {}.\n",
                    meta.id,
                    meta.priority.level(),
                    meta.description
                )
            })
        })
    }

    #[tool(description = "Patch a todo; omitted fields stay as they are.")]
    fn todograph_update(&self, Parameters(params): Parameters<UpdateParams>) -> CallToolResult {
        let id = params.id.clone();
        let input = match params.into_input() {
            Ok(input) => input,
            Err(err) => return tool_error(&err),
        };
        self.with_mutation(|store| {
            let outcome = store.update(&id, input);
            mutation_result(store.diagnostics().len(), outcome, render_update)
        })
    }

    #[tool(
        description = "Split a todo: the finished part becomes done and new chained todos hold \
                       the rest."
    )]
    fn todograph_split(&self, Parameters(params): Parameters<SplitParams>) -> CallToolResult {
        let id = params.id.clone();
        let input = params.into_input();
        self.with_mutation(|store| {
            let outcome = store.split(&id, input);
            mutation_result(store.diagnostics().len(), outcome, render_split)
        })
    }

    #[tool(description = "List todos by status, tag, type or assignee, one line each.")]
    fn todograph_list(&self, Parameters(params): Parameters<ListParams>) -> CallToolResult {
        self.with(|store| {
            if let Some(note) = uninitialized(store) {
                return ok(note);
            }
            ok(render_list(&store.list(&params.into_filter())))
        })
    }

    #[tool(description = "List workspace problems with fix hints.")]
    fn todograph_doctor(&self) -> CallToolResult {
        let diagnostics = self.with(|store| store.diagnostics().to_vec());
        ok(render_doctor(&diagnostics))
    }
}

// `list_tools` generated by `#[tool_handler]` is async without awaiting anything.
#[allow(clippy::unused_async_trait_impl)]
#[tool_handler(name = "todograph", router = self.tool_router)]
impl ServerHandler for TodographServer {
    /// Unknown tools are protocol errors, per the JSON-RPC method-not-found convention.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if self.tool_router.get(&request.name).is_none() {
            return Err(ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                format!("tool `{}` not found", request.name),
                None,
            ));
        }
        let tool_call = ToolCallContext::new(self, request, context);
        self.tool_router.call(tool_call).await
    }
}

/// Error returned by [`serve`].
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Live(#[from] live::LiveError),
    #[error("mcp runtime failed to start: {0}")]
    Runtime(std::io::Error),
    #[error("mcp session failed to initialize: {0}")]
    Init(String),
    #[error("mcp session task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

impl McpError {
    /// Stable machine-readable code, used in the CLI's error output.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Store(error) => error.code(),
            Self::Live(_) => "live",
            Self::Runtime(_) => "io",
            Self::Init(_) | Self::Task(_) => "mcp",
        }
    }
}

impl From<rmcp::service::ServerInitializeError> for McpError {
    fn from(err: rmcp::service::ServerInitializeError) -> Self {
        Self::Init(err.to_string())
    }
}

/// The `.agents/todograph` directory of the workspace, like the CLI's `--dir`: the one under
/// `Some(project)`, else the automatic workspace for `start`.
pub fn resolve_dir(start: &Path, dir: Option<&Path>) -> Result<PathBuf, StoreError> {
    match dir {
        Some(project) => Ok(project_workspace_dir(project)),
        None => resolve_workspace_dir(start),
    }
}

/// Runs the stdio MCP server until the client disconnects.
///
/// The store follows its `.agents/todograph/` directory while the session runs: manual edits and
/// watcher failures are picked up incrementally, with a full reload when the watcher dies. The
/// session needs no initialized workspace: it starts on a missing directory too, which it loads
/// once `todograph init` creates it.
pub async fn serve(dir: Option<&Path>) -> Result<(), McpError> {
    let start = std::env::current_dir().map_err(StoreError::from)?;
    let dir = resolve_dir(&start, dir)?;
    let live = LiveStore::start(&dir)?;
    tracing::info!(dir = %dir.display(), "todograph mcp server ready");
    let service = TodographServer::new(live)
        .serve((tokio::io::stdin(), tokio::io::stdout()))
        .await?;
    let quit_reason = service.waiting().await?;
    tracing::info!(?quit_reason, "todograph mcp server stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        model::{DiagnosticCode, Severity, Timestamp},
        store::{ListedTodo, SkipReason},
    };

    const TOOL_NAMES: [&str; 10] = [
        "todograph_graph",
        "todograph_pick",
        "todograph_unpick",
        "todograph_done",
        "todograph_show",
        "todograph_create",
        "todograph_update",
        "todograph_split",
        "todograph_list",
        "todograph_doctor",
    ];

    fn ts() -> Timestamp {
        "2026-11-27T12:00:00Z".parse().expect("valid timestamp")
    }

    fn meta(id: &str, description: &str) -> TodoMeta {
        TodoMeta::new(id, description, ts())
    }

    fn params<T: serde::de::DeserializeOwned>(value: Value) -> T {
        serde_json::from_value(value).expect("valid tool arguments")
    }

    #[test]
    fn router_lists_exactly_the_ten_tools_with_object_schemas() {
        let tools = TodographServer::tool_router().list_all();
        let mut names: Vec<_> = tools.iter().map(|tool| tool.name.to_string()).collect();
        names.sort_unstable();
        let mut expected = TOOL_NAMES.to_vec();
        expected.sort_unstable();
        assert_eq!(names, expected);

        for tool in tools {
            assert_eq!(
                tool.input_schema.get("type"),
                Some(&json!("object")),
                "{}",
                tool.name
            );
            assert!(
                tool.input_schema.get("properties").is_some(),
                "{} must declare properties",
                tool.name
            );
        }
    }

    /// Wire enums are plain strings in the schemas, so every argument is a quoted JSON value.
    #[test]
    fn tool_schemas_use_plain_types_only() {
        let tools = TodographServer::tool_router().list_all();
        for tool in &tools {
            let schema = Value::Object(tool.input_schema.as_ref().clone()).to_string();
            for keyword in ["\"$defs\"", "\"$ref\"", "\"anyOf\"", "\"enum\""] {
                assert!(
                    !schema.contains(keyword),
                    "{} has {keyword}: {schema}",
                    tool.name
                );
            }
        }

        let param = |tool: &str, param: &str| {
            let tool = tools
                .iter()
                .find(|listed| listed.name == tool)
                .expect("tool exists");
            Value::Object(tool.input_schema.as_ref().clone())["properties"][param].clone()
        };
        assert_eq!(
            param("todograph_create", "type"),
            json!({
                "description": "Node type: task, decision or milestone.",
                "type": ["string", "null"],
            })
        );
        assert_eq!(param("todograph_pick", "ids")["type"], json!("array"));
        assert_eq!(
            param("todograph_pick", "ids")["items"]["type"],
            json!("string")
        );
        for (tool, field) in [
            ("todograph_pick", "assignee"),
            ("todograph_unpick", "note"),
            ("todograph_update", "append_body"),
        ] {
            assert_eq!(param(tool, field)["type"], json!(["string", "null"]));
        }
        assert_eq!(
            param("todograph_list", "statuses"),
            json!({
                "description": "Statuses to list: open, in_progress, done or cancelled. Default: \
                                open and in_progress.",
                "items": {"type": "string"},
                "type": ["array", "null"],
            })
        );
        assert_eq!(
            param("todograph_split", "new"),
            json!({
                "description": "The remaining work, in order; each new todo depends on the \
                                previous one.",
                "items": {
                    "additionalProperties": false,
                    "description": "One remaining part of a `todograph_split`.",
                    "properties": {
                        "description": {"description": "One-line summary.", "type": "string"},
                        "id": {
                            "description": "New todo id; omit to generate one.",
                            "type": ["string", "null"],
                        },
                    },
                    "required": ["description"],
                    "type": "object",
                },
                "type": "array",
            })
        );
    }

    #[test]
    fn tool_arguments_map_to_store_inputs() {
        let graph = params::<GraphParams>(json!({
            "format": "mermaid", "focus": "a", "max_waves": 3, "full": true
        }))
        .into_input();
        assert_eq!(graph, GraphInput {
            format: GraphFormat::Mermaid,
            focus: Some("a".to_owned()),
            max_waves: Some(3),
            full: true,
        });
        assert_eq!(params::<GraphParams>(json!({})).into_input(), GraphInput {
            format: GraphFormat::Wave,
            focus: None,
            max_waves: None,
            full: false,
        });

        let pick = params::<PickParams>(json!({
            "ids": ["m", "d"], "assignee": "me", "n": 5, "rank": "dependents",
            "include_milestones": true, "claim": true
        }))
        .into_input();
        assert_eq!(pick, store::PickInput {
            ids: vec!["m".to_owned(), "d".to_owned()],
            n: 5,
            rank: RankMode::Dependents,
            include_milestones: true,
            claim: true,
            assignee: Some("me".to_owned()),
        });
        assert_eq!(
            params::<PickParams>(json!({})).into_input(),
            store::PickInput::default()
        );

        let ids = params::<IdsParams>(json!({"ids": ["a", "b"]})).ids;
        assert_eq!(ids, ["a", "b"]);
        let unpick = params::<UnpickParams>(json!({"ids": ["a"], "note": "\nprogress"}));
        assert_eq!(unpick.ids, ["a"]);
        assert_eq!(unpick.note.as_deref(), Some("\nprogress"));

        let create = params::<CreateParams>(json!({
            "id": "a", "description": "Write store", "priority": 0, "type": "decision",
            "deps": ["b"], "tags": ["p1"], "assignee": "me", "body": "Notes"
        }))
        .into_input()
        .expect("create arguments");
        assert_eq!(create, CreateInput {
            id: "a".to_owned(),
            description: "Write store".to_owned(),
            priority: Some(Priority::P0),
            ty: Some(TodoType::Decision),
            deps: vec!["b".to_owned()],
            tags: vec!["p1".to_owned()],
            assignee: Some("me".to_owned()),
            body: "Notes".to_owned(),
        });
        assert_eq!(
            params::<CreateParams>(json!({"id": "a", "description": "d"}))
                .into_input()
                .expect("create defaults"),
            CreateInput {
                id: "a".to_owned(),
                description: "d".to_owned(),
                priority: None,
                ty: None,
                deps: Vec::new(),
                tags: Vec::new(),
                assignee: None,
                body: String::new(),
            }
        );

        let update = params::<UpdateParams>(json!({
            "id": "a", "status": "done", "clear_assignee": true, "tags": []
        }))
        .into_input()
        .expect("update arguments");
        assert_eq!(update.status, Patch::Set(TodoStatus::Done));
        assert_eq!(update.assignee, Patch::Clear);
        assert_eq!(update.tags, Patch::Set(Vec::new()));
        assert_eq!(update.description, Patch::Keep);
        let err = params::<UpdateParams>(json!({
            "id": "a", "assignee": "me", "clear_assignee": true
        }))
        .into_input()
        .expect_err("assignee and clear_assignee are mutually exclusive");
        assert_eq!(err.code(), "invalid_request");
        let update = params::<UpdateParams>(json!({"id": "a", "assignee": "you"}))
            .into_input()
            .expect("update assignee");
        assert_eq!(update.assignee, Patch::Set("you".to_owned()));
        let update = params::<UpdateParams>(json!({"id": "a", "append_body": "\nmore"}))
            .into_input()
            .expect("append body");
        assert_eq!(update.append_body.as_deref(), Some("\nmore"));
        let error = params::<UpdateParams>(json!({
            "id": "a", "body": "replacement", "append_body": "more"
        }))
        .into_input()
        .expect_err("body replacement and append are mutually exclusive");
        assert_eq!(error.code(), "invalid_request");
        assert_eq!(
            params::<UpdateParams>(json!({"id": "a"}))
                .into_input()
                .expect("empty update"),
            UpdateInput::default()
        );

        let split = params::<SplitParams>(json!({
            "id": "a",
            "keep": "kept",
            "new": [{"id": "a-2", "description": "d1"}, {"description": "d2"}]
        }))
        .into_input();
        assert_eq!(split, SplitInput {
            keep: Some("kept".to_owned()),
            new: vec![
                NewTodo {
                    id: Some("a-2".to_owned()),
                    description: "d1".to_owned(),
                },
                NewTodo {
                    id: None,
                    description: "d2".to_owned(),
                },
            ],
        });

        let list = params::<ListParams>(json!({
            "statuses": ["done", "in_progress"], "tags": ["p1"], "type": "milestone",
            "assignee": "me", "limit": 10
        }))
        .into_filter();
        assert_eq!(list, ListFilter {
            statuses: vec![TodoStatus::Done, TodoStatus::InProgress],
            tags: vec!["p1".to_owned()],
            ty: Some(TodoType::Milestone),
            assignee: Some("me".to_owned()),
            limit: Some(10),
        });
        assert_eq!(
            params::<ListParams>(json!({})).into_filter(),
            ListFilter::default()
        );
        // `limit: 0` means unlimited, like an omitted limit.
        assert_eq!(
            params::<ListParams>(json!({"limit": 0}))
                .into_filter()
                .limit,
            None
        );
    }

    #[test]
    fn tool_arguments_reject_unknown_values() {
        assert!(serde_json::from_value::<PickParams>(json!({"rank": "urgency"})).is_err());
        assert!(serde_json::from_value::<CreateParams>(json!({"priority": 4})).is_err());
        assert!(
            serde_json::from_value::<CreateParams>(json!({
                "id": "a", "description": "d", "type": "epic"
            }))
            .is_err()
        );
        // Unknown keys fail instead of being dropped.
        assert!(serde_json::from_value::<GraphParams>(json!({"wave_count": 2})).is_err());
        // Out-of-range priorities map to a store error with a code.
        let err = params::<CreateParams>(json!({"id": "a", "description": "d", "priority": 7}))
            .into_input()
            .expect_err("priority 7 is invalid");
        assert_eq!(err.code(), "invalid_request");
    }

    #[test]
    fn renders_compact_summaries() {
        let a = meta("a", "Write parser");
        let mut b = meta("b", "Design API");
        b.status = TodoStatus::InProgress;
        b.priority = Priority::P1;

        assert_eq!(
            render_pick(&[PickedTodo {
                meta: a.clone(),
                transitive_unblocks: 2,
            }]),
            "- a (P2): Write parser [unblocks 2]\n"
        );
        assert_eq!(render_pick(&[]), "No ready todos.\n");

        assert_eq!(
            render_unpick(&UnpickOutcome::default()),
            "No `in_progress` todos were released.\n"
        );
        assert_eq!(
            render_unpick(&UnpickOutcome {
                released: vec![a.clone()],
                skipped: vec![SkippedId {
                    id: "c".to_owned(),
                    reason: SkipReason::NotInProgress,
                }],
            }),
            "Released: a.\nskipped c: not_in_progress\n"
        );

        let done = DoneOutcome {
            completed: vec![a.clone()],
            unlocked: Unlocked {
                tasks: vec![b.clone()],
                decisions: vec![],
                milestones: vec![],
            },
            skipped: vec![],
        };
        assert_eq!(render_done(&done), "Completed: a.\nUnlocked tasks: b.\n");

        let before = meta("a", "d");
        let mut after = before.clone();
        after.status = TodoStatus::Done;
        assert_eq!(
            render_update(&UpdateOutcome {
                before,
                after,
                unlocked: Unlocked::default(),
            }),
            "Updated a (open -> done).\n"
        );

        assert_eq!(render_list(&ListOutcome::default()), "No todos.");
        assert_eq!(
            render_list(&ListOutcome {
                todos: vec![
                    ListedTodo {
                        meta: b.clone(),
                        ready: false,
                        blocked_by: vec!["a".to_owned()],
                    },
                    ListedTodo {
                        meta: a.clone(),
                        ready: true,
                        blocked_by: Vec::new(),
                    },
                ],
                total: 2,
            }),
            "- b [in_progress P1] (blocked by: a): Design API\n- a [open P2] (ready): Write \
             parser\n"
        );
        // A limit that dropped matching todos is stated in the last line.
        assert_eq!(
            render_list(&ListOutcome {
                todos: vec![ListedTodo {
                    meta: a.clone(),
                    ready: true,
                    blocked_by: Vec::new(),
                }],
                total: 4,
            }),
            "- a [open P2] (ready): Write parser\n... and 3 more (raise `limit`)\n"
        );

        assert_eq!(render_doctor(&[]), "No diagnostics.");
        let diagnostic = Diagnostic {
            file: "a.md".to_owned(),
            severity: Severity::Warning,
            code: DiagnosticCode::DanglingDep,
            message: "depends on missing todo `x`".to_owned(),
            fix_hint: "create `x` or remove it from `deps`".to_owned(),
        };
        assert_eq!(
            render_doctor(std::slice::from_ref(&diagnostic)),
            "warning dangling_dep a.md: depends on missing todo `x`\n  fix: create `x` or remove \
             it from `deps`\n"
        );

        let show = ShownTodo {
            meta: Some(a),
            frontmatter: "description: d\n".to_owned(),
            body: "# d\n".to_owned(),
            diagnostics: vec![diagnostic],
        };
        assert_eq!(
            render_show(&[show]),
            "--- a ---\nwarning dangling_dep a.md: depends on missing todo `x`\n  fix: create `x` \
             or remove it from `deps`\ndescription: d\n---\n# d\n"
        );
        assert_eq!(
            render_show(&[ShownTodo {
                meta: None,
                frontmatter: String::new(),
                body: String::new(),
                diagnostics: Vec::new(),
            }]),
            "--- ? ---\n\n---\n"
        );
    }

    #[test]
    fn resolve_dir_walks_up_for_the_workspace() {
        let root = tempfile::tempdir().expect("tempdir");
        let workspace = root.path().join(".agents/todograph");
        std::fs::create_dir_all(&workspace).expect("create workspace");
        let nested = root.path().join("a").join("b");
        std::fs::create_dir_all(&nested).expect("create nested dir");
        let empty = tempfile::tempdir().expect("tempdir without a workspace");

        assert_eq!(resolve_dir(&nested, None).unwrap(), workspace.clone());
        // An explicit `--dir` is the project directory; no upward search happens.
        assert_eq!(resolve_dir(&nested, Some(root.path())).unwrap(), workspace);
        // Without a workspace above, the directory `init` would create under the start is used.
        assert_eq!(
            resolve_dir(empty.path(), None).unwrap(),
            empty.path().join(".agents/todograph")
        );
    }

    #[test]
    fn reads_over_a_missing_directory_name_it() {
        let root = tempfile::tempdir().expect("tempdir");
        let missing = root.path().join(".agents/todograph");
        let store = GraphStore::open(&missing).expect("a missing directory opens");
        assert!(!store.is_initialized());
        let note = uninitialized(&store).expect("the directory is missing");
        assert_eq!(
            note,
            format!("{}\n", StoreError::NotInitialized(missing.clone()))
        );
        assert_eq!(store.list(&ListFilter::default()), ListOutcome::default());
        assert_eq!(store.diagnostics().len(), 1);

        GraphStore::init(&missing).expect("init");
        let store = GraphStore::open(&missing).expect("the directory exists");
        assert!(store.is_initialized());
        assert!(uninitialized(&store).is_none());
    }
}
