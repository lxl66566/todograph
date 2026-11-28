# Changelog

All notable changes to this project are documented in this file. The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## v0.2.0

- Linked Git worktrees automatically share the primary worktree's `.agents/todograph/`; explicit `--dir` overrides this resolution.
- Claims are serialized with a persistent inter-process workspace lock and visible through shared files without a commit. `pick --ids ... --assignee ...` claims explicit IDs for a lane, while `unpick` records progress notes and releases the assignee. Generic `update` rejects claim transfer or release while a todo is `in_progress`.
- Body operations accept file or stdin input and support appending exact text to existing content. Done todos accept body-only progress and history updates while remaining `done`.

## v0.1.1

- `graph` renders the head of the graph by default, the first 30 todos in wave order, and counts the rest; `--full` (`full` over MCP) renders every todo. Empty sections are left out of the wave output, and the JSON format reports `hidden_nodes`.
- The MCP server starts without an initialized workspace: reads name the missing directory, `create` returns `not_initialized` until `todograph init` ran, and the running session follows the directory once it exists.
- MCP tool input schemas use plain JSON types only: `type`, `status`, `rank` and `format` are plain strings, which fixes clients that sent enum values without quotes.
- Shorter MCP tool and parameter descriptions; mutation results point at `todograph_doctor`.

## v0.1.0

- Per-file Markdown storage: one todo per file under `.agents/todograph/`, with YAML frontmatter and a Markdown body.
- Byte-preserving frontmatter parser: unknown keys survive read-modify-write roundtrips, and indexing reads only the frontmatter.
- DAG engine with topological waves, cycle detection, critical path and readiness computation, rendered as `wave`, `mermaid` or `json`.
- Atomic writes through a hidden temporary file plus rename.
- Live incremental reload of changed files via a debounced directory watcher.
- CLI with 11 task subcommands: `init`, `create`, `show`, `list`, `update`, `pick`, `unpick`, `done`, `split`, `graph` and `doctor`, plus the `mcp` server mode.
- `split`: crystallizes the finished part of a task as done, adds the remaining work as a chain of new todos, and re-wires downstream dependencies to the tail of that chain.
- Stdio MCP server (`todograph mcp`) exposing the same operations as the CLI.
- `doctor` reporting every workspace problem with a severity, code, message and `fix_hint`.
