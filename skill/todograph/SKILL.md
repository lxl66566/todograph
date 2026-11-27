---
name: todograph
description: Manage work as a dependency graph for humans and AI agents. Use it when the project keeps todos in `.agents/todograph/` as Markdown files with YAML frontmatter, and follow the pick/done/split discipline below.
---

# todograph

todograph stores the project's work as a single flat DAG inside `.agents/todograph/`: one Markdown file per todo, YAML frontmatter for metadata, Markdown body for details. It computes which todos are ready, ranks them, and renders the graph in LLM-friendly formats. Malformed files never block work: `doctor` reports every problem with a `fix_hint` naming the file, the key and the exact change, so you can repair the file directly.

Setup is manual by design. Copy this skill into your agent setup (for example `~/.agents/skills/`), and use todograph through the `todograph` binary or the stdio MCP server `todograph mcp`; you or the user wire the MCP server into the client config.

## Working discipline

1. Orient before working: run `graph` to see the head of the DAG, the ready and in-progress todos with the waves behind them. It renders the first 30 todos and counts the rest; `graph --full` renders all of them. Read the frontmatter and body of the candidates with `show` before claiming anything.
2. Claim at most a couple of items with `pick`. It marks them `in_progress` so parallel agents do not collide. Use `unpick` when you claimed something you will not finish.
3. Do the claimed work, then mark it `done` early and often. Completing a todo unlocks its downstream dependencies; the command output lists what just became ready.
4. Split as soon as a task turns out too big, or your context is nearly exhausted. `split` records the finished part as done, adds the remaining work as new nodes chained after it, and re-wires the original todo's downstream to the tail. Never finish a bloated task out of sunk cost.
5. When any command reports issues, run `doctor` and fix each diagnostic per its `fix_hint` before continuing.
6. Respect node types: `decision` todos belong to the human and stay unpicked until they (or an authorized instruction) settle them; `milestone` todos need explicit verification before completion. Never auto-complete either.

## Readiness and node types

- A todo is ready when its status is `open` and every entry in its `deps` refers to a `done` todo. A dependency on a cancelled todo raises a doctor warning; a dependency on a missing todo raises an error.
- `task` is routine work and the only type `pick` selects by default. `decision` gates a human choice. `milestone` marks wrap-up work such as tagging or a release check and stays `open` until verified manually.
- Done and cancelled todos stay on disk with their history; they leave the active graph and keep satisfying dependencies of remaining work.

## Command reference

CLI forms (MCP tool names map 1:1, `todograph_<command>`). The global flags `--json` (machine-readable output) and `--dir <path>` (workspace location) apply to every command:

- `todograph init` — create `.agents/todograph/config.toml` in a fresh workspace.
- `todograph graph [--format wave|mermaid|json] [--focus <id>] [--max-waves <n>] [--full]` — render the head of the active graph, the first 30 todos in wave order, plus the critical path, cycles and milestones; `--full` renders every todo.
- `todograph list [--status <s>]... [--tag <t>]... [--type <t>] [--assignee <a>] [--all]` — flat filtered listing, one line per todo; the way to find todos by tag, assignee, type or status, with `--all` including done and cancelled.
- `todograph pick [--n <count>] [--rank priority|dependents] [--no-claim] [--include-milestones]` — claim up to `--n` ready tasks, ranked by priority or unblock count.
- `todograph done <id>...` — mark items done and report newly unlocked tasks, decisions and milestones.
- `todograph unpick <id>...` — release claimed items back to `open`.
- `todograph show <id>...` — print full frontmatter plus body.
- `todograph create <id> --description <desc> [--priority 0-3] [--type task|decision|milestone] [--deps <ids>] [--tags <tags>] [--assignee <a>] [--body <text>]` — create a todo; rejects cycles and over-length descriptions.
- `todograph update <id> [<same flags>] [--status <s>] [--clear-assignee]` — patch metadata and body with the same validation.
- `todograph split` — split a half-finished todo into a done part plus a chain of new todos, as described in the next section.
- `todograph doctor` — list every active diagnostic with its `fix_hint`.

Descriptions are capped at `max_description_chars` from `.agents/todograph/config.toml` (default 160); write descriptions that fit, and put details in the Markdown body.

## Split surface

```
todograph split <id> [--keep <description>] --new <new-id> <description> [--new <new-id> <description>]...
```

- `--keep` describes the finished part that stays in the original todo, which becomes `done`. Omit it when nothing is finished yet.
- Each `--new` adds one remaining node. The new nodes form a chain in the given order: the kept part comes first, then each new node, so finishing one part unblocks the next.
- An empty `new-id` lets todograph generate an ID. Downstream dependencies of the split todo are re-wired to the last node of the chain, so the original ordering survives the split.
- MCP tool: `todograph_split` with `{id, keep?, new: [{id?, description}]}`.
