# AGENTS.md — todograph

## 1. Project Mission

`todograph` is a minimalist, high-performance, local-first task dependency graph (DAG) manager written in Rust for humans and AI coding agents.
Each todo item is a standalone Markdown file with YAML frontmatter inside `.agents/todograph/`.

### Strict Non-Goals (Do NOT implement)

- NO external config injection / `install` commands: Never modify `~/.claude/`, `.claude/`, `~/.cursor/`, git hooks, or any files outside `.agents/todograph/`. Integration with AI tools is strictly manual by the user.
- NO databases or heavy search indexes: Do not add embedded SQL engines, full-text search engines, GraphQL layers, or background daemons beyond the stdio MCP server process.
- NO nested task hierarchies: No `parent`/`epic` tree model. Use the single flat DAG (with `milestone` nodes and `tags` when grouping is needed).
- NO body scanning on startup: Startup and file-watcher indexing MUST read only the YAML frontmatter and stop immediately at the closing `` delimiter.

## 2. Repository & Data Layout

### Runtime Workspace (`.agents/todograph/`)

All persisted project data lives exclusively inside `.agents/todograph/`:

- `.agents/todograph/config.toml` — Workspace settings (e.g., `max_description_chars`, default priority).
- `.agents/todograph/.lock` — Persistent lock file with stable identity across config replacement. `init` adds it to `.agents/todograph/.gitignore` when no ignore file exists.
- `.agents/todograph/<id>.md` — Individual todo items. `<id>` is the filename stem (validated `[a-z0-9_-]+`).

The primary worktree's `.agents/todograph/` is the shared workspace for all linked Git worktrees. Commands launched in linked worktrees MUST resolve to it automatically. An explicit `--dir` overrides worktree resolution.

### Rust Source Layout (`src/`)

Maintain strict separation between pure DAG domain logic, filesystem I/O, and transport interfaces (CLI / MCP):

- `src/model.rs` — Core domain types: `TodoMeta`, `TodoStatus`, `TodoType`, `Diagnostic`, `Config`.
- `src/parser.rs` — Streaming frontmatter-only parser + byte-preserving frontmatter/body splitter & writer.
- `src/dag.rs` — Pure in-memory DAG engine: topological waves, cycle detection, critical path, readiness, `pick` ranking, graph renderers (Wave/Mermaid/JSON). Zero filesystem I/O in this module.
- `src/store.rs` — `.agents/todograph/` loader, atomic file writes (temp file + rename), pre-write validation, and incremental single-file reload.
- `src/workspace.rs` — Automatic workspace discovery and primary-worktree resolution.
- `src/lock.rs` — Cross-process workspace mutation locking.
- `src/watcher.rs` — Debounced directory watcher.
- `src/live.rs` — Thread-safe store with watcher-driven reloads and locked mutations.
- `src/cli.rs` — CLI argument parsing, command dispatch, and human/JSON formatters.
- `src/mcp.rs` — stdio MCP server exposing tools backed by the shared thread-safe graph store.
- `src/main.rs` — Entrypoint dispatching CLI subcommands vs MCP stdio server mode.

## 3. Core Domain Rules & Invariants

### Frontmatter Schema

Recognized YAML keys:

- `description`: string (required, subject to `config.max_description_chars`)
- `status`: `open` | `in_progress` | `done` | `cancelled` (default: `open`)
- `priority`: integer `0..=3` (default: `2`; `0` is highest)
- `type`: `task` | `decision` | `milestone` (default: `task`)
- `deps`: list of todo IDs (default: `[]`)
- `tags`: list of strings (default: `[]`)
- `assignee`: optional string
- `created_at`: RFC3339 UTC timestamp
- `updated_at`: RFC3339 UTC timestamp
- `done_at`: optional RFC3339 UTC timestamp (set when `status == done`)
- Unknown keys: Any unrecognized frontmatter keys MUST be preserved on read-modify-write roundtrips.

### Active Index Exclusion for `done` / `cancelled`

- Completed (`done`) and `cancelled` files MUST remain on disk (never auto-deleted) with their timestamps.
- In memory, `done` and `cancelled` nodes MUST be excluded from `active_nodes`, default `list` output, `pick`, and `graph` rendering.
- Maintain `done_ids` and `cancelled_ids` sets separately so active nodes can resolve every dependency into one of four states:
  1. Satisfied (`in done_ids`)
  2. Blocking (`in active_nodes`)
  3. Cancelled (`in cancelled_ids` -> emit diagnostic warning)
  4. Dangling (`missing` -> emit diagnostic error)

### Shared Storage and Claims

- `pick` supports explicit ID and assignee selection with `--ids ... --assignee ...`. Claims MUST reload and write under the persistent inter-process `.lock` before returning. Initialization uses the same lock. A Git commit is never required to publish a claim.
- Each lane claims only its own IDs under a unique assignee. Generic `update` MUST reject assignee transfer and status transitions to `open` or `cancelled` while a todo is `in_progress`; releasing a claim uses `unpick`. Body updates and completion remain available.
- `unpick` accepts a progress note through `--note` or `--note-file`, appends it exactly as supplied, clears the assignee, and returns the todo to `open`. A note file named `-` reads stdin.
- `create` and `update` support `--body-file`, with `-` reading stdin. `update` also supports `--append-body` and `--append-body-file`; appended text MUST be added exactly as supplied. Body-only progress and history updates MAY target done todos and MUST leave their status `done`.

### Strict Write Validation vs Permissive Disk Loading

1. No Cycles on Tool Writes (Reject):
   - CLI and MCP mutations (`create`, `update`) MUST simulate the dependency change against the current graph and reject the write if it introduces a self-dependency or any cycle.
   - Manual edits on disk that introduce cycles MUST NOT block startup or reload; instead, isolate cyclic nodes as blocked/unpickable and emit `Diagnostic` errors with the cycle path.
2. Description Length Limit (Reject on Write, Warn on Disk):
   - `config.toml` defines `max_description_chars` (e.g., `160`, optional/configurable).
   - CLI and MCP mutations (`create`, `update`) MUST reject descriptions exceeding `max_description_chars`.
   - External manual edits on disk exceeding `max_description_chars` MUST load normally and emit a `warning` diagnostic in `doctor`.

### Performance Rules

1. Frontmatter-only scan: Startup and file-watcher indexing must stream line-by-line, validate the opening `(handling optional UTF-8 BOM and CRLF/LF), stop immediately at the closing` (capped at a safe limit such as 64 KiB / 256 lines), and close the file handle without reading the body.
2. Incremental updates: On `.agents/todograph/` filesystem events, re-parse only affected `.md` file(s) and recompute derived DAG state. Reload config and re-validate if `config.toml` changes.
3. Atomic writes: Mutating commands must write to a hidden temporary file inside `.agents/todograph/` (e.g., `.tmp.<id>.md`, ignored by scanner/watcher) and rename atomically. Updating frontmatter MUST preserve the Markdown body byte-for-byte. The persistent `.lock` serializes initialization and every reload/validate/write mutation; the replaceable config file MUST NOT be used as the lock identity.

### Robustness & Self-Healing Rules

- Never fail startup or abort queries due to malformed `.md` files.
- The MCP server MUST start without an initialized workspace: reads answer as over an empty one and name the missing directory, `create` returns `not_initialized` until the directory exists, and the session follows the directory once `todograph init` creates it.
- Collect parse errors, missing/unclosed frontmatter, invalid YAML, invalid enum values, ID/filename mismatches, over-length descriptions, dangling dependencies, and cycles into `Vec<Diagnostic>`.
- Each `Diagnostic` must include `file`, `severity` (`error` | `warning`), `code`, `message`, and an actionable `fix_hint` so an LLM can repair the file directly.

## 4. Node Types & Workflow Semantics

### Ready Condition

A node is ready/unlocked when `status == open`, it is not part of a cycle, and every ID in `deps` exists in `done_ids`.

### `task` (Default)

- Routine executable work. Eligible for automatic selection by `pick`.

### `decision` (Human / Authorized Decision Gate)

- Skipped by `pick` by default (never picked automatically as routine work).
- Surfaced distinctly in `graph` and unlock notifications when all its `deps` are `done`.
- CAN be marked `done` by either CLI or MCP (e.g., once the human decides or authorizes the LLM to make/record the decision directly).

### `milestone` (Release / Verification Gate)

- Remains `open` when all its `deps` become `done` — never auto-transitions to `done`.
- When unlocked, it is highlighted as ready for milestone wrap-up work (e.g., tagging, full CI run, release checks).
- Can be included in `pick` when explicitly requested (e.g., `--include-milestones`) or transitioned directly via `update` / `done` once verified.

### `pick` & `done` Behavior

- `pick`:
  - Selects up to `N` ready `task` nodes (optionally including `milestone` if requested; always excluding `decision` unless explicitly targeted), or claims explicitly supplied ready IDs.
  - Supports setting a unique lane `assignee` while claiming.
  - Ranking modes:
    - `priority` (default): `priority ASC`, tie-break `transitive_unblock_count DESC`, then `created_at ASC`.
    - `dependents`: `direct_dependents_count DESC` (or transitive unblock count), tie-break `priority ASC`.
  - When claiming is enabled (default), atomically sets selected nodes to `status: in_progress` and updates `updated_at`.
- `done`:
  - Sets `status: done`, `done_at: now`, `updated_at: now`.
  - Removes the node from the active graph index, adds its ID to `done_ids`, and returns newly unlocked downstream items (explicitly distinguishing newly unlocked `task`, `decision`, and `milestone` nodes).

## 5. CLI & MCP Surface Parity

Both CLI and MCP expose the same core operations:

- `init` (CLI only): initialize `.agents/todograph/config.toml`.
- `graph` / `todograph_graph`: render `wave` (default LLM-friendly topological layers + critical path), `mermaid`, or `json`; support `--focus <id>` and `--max-waves <n>`. The default renders the head of the graph, the first 30 nodes in wave order, and counts the rest; `--full` / `full` renders every node. Counts and id lists always cover the whole scope.
- `pick` / `todograph_pick`: batch pick & claim ready tasks.
- `done` / `todograph_done`: mark one or more IDs done, returning newly unlocked downstream items.
- `unpick` / `todograph_unpick`: release `in_progress` items back to `open`.
- `show` / `todograph_show`: read full frontmatter + markdown body of specific ID(s).
- `create` / `todograph_create`: create `.agents/todograph/<id>.md` with cycle and description-length validation.
- `update` / `todograph_update`: patch metadata and/or body safely with cycle and description-length validation.
- `list` / `todograph_list`: lightweight filtered listing over active items (with optional flag to query `done`/`cancelled`).
- `doctor` / `todograph_doctor`: return all active `Diagnostic` entries with `fix_hint`.

Tool input schemas MUST use plain JSON types only: wire enums are plain strings whose field description names the values, validated on deserialization. `enum`, `$ref`, `$defs` and `anyOf` made clients send values without quotes.

## 6. Coding & Testing Standards

- Keep `dag.rs` 100% pure (no filesystem or async runtime dependencies) with thorough unit tests: diamond dependencies, cycles, dangling deps, `done` exclusion, `decision`/`milestone` gating, `pick` ranking, and critical path calculation.
- Integration tests must cover malformed markdown resilience, byte-level body preservation on frontmatter updates, cycle/description rejection on tool writes vs warning on disk edits, atomic writes, and file-watcher incremental updates.
- When running in MCP stdio mode, never write logs or non-protocol text to `stdout` (`stdout` is reserved exclusively for MCP JSON-RPC frames; all logs go to `stderr`).
