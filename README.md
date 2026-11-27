# todograph

todograph is a local-first task manager for humans and AI coding agents. Tasks are plain Markdown files with YAML frontmatter in `.agents/todograph/`, forming a single flat dependency graph. todograph indexes the frontmatter, computes which tasks are ready, and renders the graph in LLM-friendly formats. It ships two frontends over the same store: a CLI and a stdio MCP server. Setup in AI clients is manual by you; todograph never edits anything outside `.agents/todograph/`.

## Quick start

Install via [Github Releases](https://github.com/lxl66566/todograph/releases).

```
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

Unknown keys are kept and re-emitted unchanged on rewrite; the Markdown body is preserved byte-for-byte. Timestamps are managed by todograph. `.agents/todograph/config.toml` holds `max_description_chars` (default `160`) and `default_priority` (default `2`); `init` creates it and never overwrites an existing one.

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

When serving MCP, stdout carries only JSON-RPC frames; logs go to stderr. A file watcher reloads changed files incrementally, so manual edits appear without a restart. The server starts without an initialized workspace: `todograph_list` and `todograph_graph` then name the missing directory, `todograph_create` returns `not_initialized` until `todograph init` ran, and the running session picks the workspace up once it exists. Tool input schemas use plain JSON types only; `type`, `status`, `rank` and `format` take plain strings, which some clients could not send as enum values.

## Safety

- Indexing reads only the frontmatter, capped at 256 lines and 64 KiB; bodies are never scanned.
- Writes are atomic: a hidden `.tmp.*` file is renamed into place.
- Deleting files, git operations and manual edits all work directly; todograph reconciles on the next scan.
- Global flags `--json` and `--dir <PATH>` are accepted before or after the subcommand.

## Non-goals

- No installer and no configuration injection: todograph never writes outside `.agents/todograph/`.
- No database, no search index, no background daemon: the state on disk is the whole truth.
- No nested hierarchies: one flat DAG, with `milestone` todos and `tags` when grouping helps.
