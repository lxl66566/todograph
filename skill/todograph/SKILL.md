---
name: todograph
description: Manage work as a dependency graph for humans and AI agents. Use it when the project keeps todos in `.agents/todograph/` as Markdown files with YAML frontmatter, and follow the pick/done/split discipline below.
---

# todograph

todograph stores the project's work as a flat DAG inside `.agents/todograph/`: one Markdown file per todo, YAML frontmatter for metadata, Markdown body for details. Linked Git worktrees automatically use the primary worktree's shared `.agents/todograph/`; the global `--dir <path>` selects a project directory explicitly and overrides that resolution. Use it via the stdio MCP server `todograph mcp` (ten tools, `todograph_<command>`) or the CLI, where every tool has a same-named subcommand with `--kebab-case` flags. Setup is manual by design: copy this skill into your agent setup (for example `~/.agents/skills/`) and wire the MCP server into the client config yourself.

IDs match `[a-z0-9_-]`, at most 64 chars. Descriptions are capped at `max_description_chars` from `config.toml` (default 160); put details in the body. Errors and diagnostics are self-describing: when a tool response reports issues, call `todograph_doctor` and fix each entry per its `fix_hint`.

## Working discipline

1. Orient before working: `todograph_graph` or `todograph_list`, then `todograph_show` on candidates, before claiming anything.
2. Claim only your lane's IDs with a unique assignee: `todograph_pick` with explicit IDs and `assignee`, or `todograph pick --ids ... --assignee ...`. Claims are process-locked and immediately visible through shared storage. Never use generic `todograph_update` to take another lane's `in_progress` item.
3. Record the current state and next slice in a progress note when using `todograph_unpick`; it clears the assignee and returns the item to `open`.
4. Mark work `done` early and often; the response lists what just became ready.
5. Split a task as soon as it is too big or context is nearly exhausted: `todograph_split` records the finished part as `done`, chains the remaining work as new nodes, and re-wires downstream deps to the tail. Never finish a bloated task out of sunk cost.
6. Respect node types: ranked `pick` excludes `decision`; target one explicitly only with authorization to act on it. `milestone` needs explicit verification. Never auto-complete either.
7. For long bodies, keep current state and next slice at the top, with append-only dated history below. Done todos can receive body-only progress and history updates while remaining `done`.
8. Commit todo state with the related landing or in a chore batch. No commit is required merely to publish a claim.

## Semantics

- A todo is ready when it is `open` and every id in its `deps` is done. Deps on cancelled todos warn, on missing todos error.
- `task` is routine work, the only type ranked `pick` selects. Explicit pick IDs may target ready tasks, decisions, or milestones. `decision` gates a human choice. `milestone` marks wrap-up work (tagging, release checks) and stays `open` until verified manually.
- Done and cancelled todos stay on disk with their history; they leave the active graph and keep satisfying deps.

## Tools

- `todograph_graph {format?, focus?, max_waves?, full?}` — head of the DAG: ready and in-progress todos, what they block, cycles, milestones. `format`: `wave` (default; topological layers + critical path), `mermaid`, `json`. Default renders the first 30 nodes; `full: true` renders all. `focus` limits to one todo plus its deps and dependents.
- `todograph_pick {ids?, n?, rank?, include_milestones?, claim?, assignee?}` — claim up to `n` ready tasks (default 1), ranked by `priority` (default; then unblock count, then age) or `dependents`, or claim the explicit `ids` under `assignee`. `claim: false` selects without marking `in_progress`.
- `todograph_done {ids}` marks todos done and reports unlocks. `todograph_unpick {ids, note?}` appends the note exactly as supplied, releases claims, and clears their assignees. `todograph_show {ids}` prints frontmatter + body.
- `todograph_create {id, description, priority?, type?, deps?, tags?, assignee?, body?}` — `priority` 0 (highest) to 3; `deps` and `tags` default to empty.
- `todograph_update {id, ...same fields as create, status?, clear_assignee?, append_body?}` — patch; omitted fields stay. `deps`/`tags` replace the lists; `clear_assignee: true` removes the assignee. An `in_progress` todo rejects assignee changes and transitions to `open` or `cancelled`; use `todograph_unpick` to release it. `append_body` adds text exactly as supplied and conflicts with `body`.
- `todograph_split {id, keep?, new: [{id?, description}]}` — `keep` describes the finished part kept in the original todo (becomes `done`); each `new` entry chains after it, and downstream deps of the split todo re-wire to the last node. Omit `new[].id` to generate.
- `todograph_list {statuses?, tags?, type?, assignee?, limit?}` — filtered listing; `statuses` defaults to open and in_progress, pass `done`/`cancelled` to include archived.
- `todograph_doctor {}` — every active diagnostic with its `fix_hint`.

CLI-only: `todograph init` (create `config.toml` in a fresh workspace; MCP mutations are blocked until it runs), plus global `--json` and `--dir <path>`. `create` and `update` accept `--body-file <path>`; `update` also accepts `--append-body <text>` and `--append-body-file <path>`. Use `-` as a body or note file path to read stdin. `unpick` accepts `--note <text>` and `--note-file <path>`. Appended text and notes are added exactly as supplied.
