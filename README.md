# todograph

todograph is a local-first task manager for humans and AI coding agents. Tasks are plain Markdown files with YAML frontmatter in `.agents/todograph/`, forming a single flat dependency graph. todograph indexes the frontmatter, computes which tasks are ready, and renders the graph in LLM-friendly formats. It ships two frontends over the same store: a CLI and a stdio MCP server. Setup in AI clients is manual by you; todograph never edits anything outside `.agents/todograph/`.

## Installation

Choose **any** of these:

- Use [bpm](https://github.com/lxl66566/bpm): `bpm i https://github.com/lxl66566/todograph`
- Use cargo-binstall: `cargo binstall todograph`
- Install via [Github Releases](https://github.com/lxl66566/todograph/releases) manually.
- For NixOS user, use my [NUR](https://github.com/lxl66566/NUR).

## Quick start

```sh
todograph init
todograph create parser-api --description "Write the frontmatter parsing API" --priority 1
todograph create parser-tests --description "Cover the parser with roundtrip tests" --deps parser-api --tags testing
todograph pick --n 2 --rank dependents
todograph done parser-tests
```

Files are regular Markdown:

```markdown
---
id: parser-tests
description: Cover the parser with roundtrip tests
status: in_progress
priority: 2
type: task
deps: [parser-api]
tags: [testing]
created_at: 2026-02-11T09:13:07Z
updated_at: 2026-02-11T14:05:41Z
---

Property tests for byte-preserving rewrites, unknown keys included.
```

When a task turns out too big to finish, `split` records the finished part as done and adds the remaining work as a chain of new todos; dependents of the original are re-wired to the tail, so ordering survives:

```
$ todograph split parser-api --keep "Parse the frontmatter block" --new parser-emit "Emit frontmatter byte-for-byte"
```

## Shared worktrees and parallel agents

When invoked in a linked Git worktree, todograph uses the primary worktree's `.agents/todograph/`, so every lane sees the same todo files. The global `--dir <PATH>` selects a project directory explicitly and overrides this resolution.

Claims are serialized with an inter-process lock and written to shared storage before `pick` returns. A claim is visible to other lanes immediately, with no Git commit required. Each lane should claim only its intended IDs with a unique assignee:

```sh
todograph pick --ids parser-api --assignee lane-api
```

Do not use generic `update` to change the status or assignee of another lane's `in_progress` todo. When releasing your own claim, use `unpick <ID> --note <TEXT>` or `--note-file <PATH>` to append a progress note exactly as supplied. Use `-` as the path to read the note from stdin. `unpick` clears the assignee and returns the todo to `open`.

Commit todo state together with its related landing or in a chore batch. Claims themselves become visible without commits.

## Body updates

The CLI accepts body text directly. `create` and `update` also accept `--body-file <PATH>`, while `update` accepts `--append-body <TEXT>` and `--append-body-file <PATH>`. Use `-` as the path to read from stdin. Appended text is added exactly as supplied, so include any needed leading newline. Replacement and append options are mutually exclusive, and body-only mutations leave metadata unchanged except managed timestamps and use atomic writes.

For long bodies, keep **Current state** and **Next slice** at the top. Add dated entries to an append-only history below them. Done todos can receive body-only progress and history updates while their status stays `done`.

## Frontmatter reference

One file per todo, named `.agents/todograph/<id>.md` with `id` matching `[a-z0-9_-]+` and at most 64 chars.

| Key                        | Values                                              | Default                 |
| -------------------------- | --------------------------------------------------- | ----------------------- |
| `description`              | string, required, capped at `max_description_chars` | required                |
| `status`                   | `open`, `in_progress`, `done`, `cancelled`          | `open`                  |
| `priority`                 | `0` (highest) to `3`                                | `2`                     |
| `type`                     | `task`, `decision`, `milestone`                     | `task`                  |
| `deps`                     | list of todo IDs                                    | `[]`                    |
| `tags`                     | list of strings                                     | `[]`                    |
| `assignee`                 | string                                              | unset                   |
| `created_at`, `updated_at` | RFC3339 UTC timestamps                              | required on read        |
| `done_at`                  | RFC3339 UTC timestamp                               | set when `status: done` |

Unknown keys are kept and re-emitted unchanged on rewrite; the Markdown body is preserved byte-for-byte. Timestamps are managed by todograph. `.agents/todograph/config.toml` holds `max_description_chars` (default `160`) and `default_priority` (default `2`); `init` creates it without overwriting an existing config. It also creates a default `.gitignore` for the persistent `.lock` when no ignore file exists.

## Graph behavior

- `todograph graph` renders the head of the active graph, the first 30 todos in wave order, and counts the rest; `--full` renders every todo. `--format wave` (default: topological layers plus critical path), `mermaid` or `json`; `--focus <ID>` centers on one todo and its neighborhood, `--max-waves <N>` limits depth.
- A todo is **ready** when it is `open`, outside any dependency cycle, and every entry in `deps` refers to a `done` todo. Dependencies on `cancelled` todos warn; missing todos error.
- **done** and **cancelled** todos stay on disk with their history and leave the active graph. `list` shows active items, filterable with `--status`, `--tag`, `--type` and `--assignee`, bounded by `--limit`; `--all` includes done and cancelled items (conflicts with `--status`). `show` prints any file in full.
- **decision** todos gate human choices: surfaced when unlocked, never picked automatically; you mark them done once decided. **milestone** todos never auto-complete: when their deps are done they are highlighted as ready for wrap-up, and you complete them yourself.

## Validation and doctor

Writes through the CLI and MCP are strict: `create` and `update` reject cycles and over-length descriptions, and nothing is written. Manual edits are trusted: malformed files load without blocking anything, and `todograph doctor` reports every problem with a `severity`, a `code`, a message and a `fix_hint` naming the file, the key and the exact change, so an agent can repair the file directly. Usage errors exit `2`; `doctor` exits `1` when any error-severity diagnostic exists.

## MCP server

`todograph mcp` runs a stdio MCP server exposing the same operations as the CLI (`todograph_graph`, `todograph_pick`, `todograph_unpick`, `todograph_done`, `todograph_show`, `todograph_create`, `todograph_update`, `todograph_split`, `todograph_list`, `todograph_doctor`). Wire it into your AI client by editing that client's MCP configuration yourself:

```json
{
  "mcpServers": {
    "todograph": {
      "command": "todograph",
      "args": ["mcp"]
    }
  }
}
```

When serving MCP, a file watcher reloads changed files incrementally, so manual edits appear without a restart. The initialization needs cli anyway: `todograph init`.

## Safety

- Indexing reads only the frontmatter, capped at 256 lines and 64 KiB; bodies are never scanned.
- Writes are atomic: a hidden `.tmp.*` file is renamed into place. Initialization, CLI and MCP mutations reload under the persistent cross-process `.lock`, whose identity does not change with config edits.
- Automatic discovery in a Git linked worktree uses the main worktree's `.agents/todograph`; `--dir <PATH>` remains an exact project override. If neither Git nor worktree metadata identifies the main checkout, discovery fails instead of selecting a private workspace.
- Deleting files, git operations and manual edits all work directly; todograph reconciles on the next scan.
- Global flags `--json` and `--dir <PATH>` are accepted before or after the subcommand.

## Non-goals

- No installer and no configuration injection: todograph never writes outside `.agents/todograph/`.
- No database, no search index, no background daemon: the state on disk is the whole truth.
- No nested hierarchies: one flat DAG, with `milestone` todos and `tags` when grouping helps.
