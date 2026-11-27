---
name: todograph
description: Manage work as a dependency graph for humans and AI agents. Use it when the project keeps todos in `.agents/todograph/` as Markdown files with YAML frontmatter, and follow the pick/done/split discipline below.
---

# todograph

todograph stores the project's work as a flat DAG inside `.agents/todograph/`: one Markdown file per todo, YAML frontmatter for metadata, Markdown body for details. Use it via the stdio MCP server `todograph mcp` (ten tools, `todograph_<command>`) or the CLI, where every tool has a same-named subcommand with `--kebab-case` flags. Setup is manual by design: copy this skill into your agent setup (for example `~/.agents/skills/`) and wire the MCP server into the client config yourself.

IDs match `[a-z0-9_-]`, at most 64 chars. Descriptions are capped at `max_description_chars` from `config.toml` (default 160); put details in the body. Errors and diagnostics are self-describing: when a tool response reports issues, call `todograph_doctor` and fix each entry per its `fix_hint`.

## Working discipline

1. Orient before working: `todograph_graph` or `todograph_list`, then `todograph_show` on candidates, before claiming anything.
2. Claim at most a couple of items with `todograph_pick` (marks them `in_progress`, so parallel agents do not collide). `todograph_unpick` releases a claim you will not finish.
3. Mark work `done` early and often; the response lists what just became ready.
4. Split a task as soon as it is too big or context is nearly exhausted: `todograph_split` records the finished part as `done`, chains the remaining work as new nodes, and re-wires downstream deps to the tail. Never finish a bloated task out of sunk cost.
5. Respect node types: `decision` belongs to the human and stays unpicked until settled; `milestone` needs explicit verification. Never auto-complete either.

## Semantics

- A todo is ready when it is `open` and every id in its `deps` is done. Deps on cancelled todos warn, on missing todos error.
- `task` is routine work, the only type `pick` selects. `decision` gates a human choice. `milestone` marks wrap-up work (tagging, release checks) and stays `open` until verified manually.
- Done and cancelled todos stay on disk with their history; they leave the active graph and keep satisfying deps.

## Tools

- `todograph_graph {format?, focus?, max_waves?, full?}` — head of the DAG: ready and in-progress todos, what they block, cycles, milestones. `format`: `wave` (default; topological layers + critical path), `mermaid`, `json`. Default renders the first 30 nodes; `full: true` renders all. `focus` limits to one todo plus its deps and dependents.
- `todograph_pick {n?, rank?, include_milestones?, claim?}` — claim up to `n` ready tasks (default 1), ranked by `priority` (default; then unblock count, then age) or `dependents`. `claim: false` selects without marking `in_progress`.
- `todograph_done {ids}` / `todograph_unpick {ids}` / `todograph_show {ids}` — mark done (reports unlocks), release claims, print frontmatter + body.
- `todograph_create {id, description, priority?, type?, deps?, tags?, assignee?, body?}` — `priority` 0 (highest) to 3; `deps` and `tags` default to empty.
- `todograph_update {id, ...same fields as create, status?, clear_assignee?}` — patch; omitted fields stay. `deps`/`tags` replace the lists; `clear_assignee: true` removes the assignee.
- `todograph_split {id, keep?, new: [{id?, description}]}` — `keep` describes the finished part kept in the original todo (becomes `done`); each `new` entry chains after it, and downstream deps of the split todo re-wire to the last node. Omit `new[].id` to generate.
- `todograph_list {statuses?, tags?, type?, assignee?, limit?}` — filtered listing; `statuses` defaults to open and in_progress, pass `done`/`cancelled` to include archived.
- `todograph_doctor {}` — every active diagnostic with its `fix_hint`.

CLI-only: `todograph init` (create `config.toml` in a fresh workspace; MCP mutations are blocked until it runs), plus global `--json` and `--dir <path>`.
