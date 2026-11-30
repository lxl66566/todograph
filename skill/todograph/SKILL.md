---
name: todograph
description: Drive the todograph CLI, which keeps the project's todos in `.agents/todograph/` as Markdown files with YAML frontmatter forming a flat dependency graph.
---

# todograph

Each todo is a Markdown file in `.agents/todograph/`: YAML frontmatter for metadata, body for details. Linked Git worktrees share the primary worktree's directory; `--dir <path>` overrides that resolution.

IDs match `[a-z0-9_-]+`, up to 64 chars. Descriptions are capped at `max_description_chars` from `config.toml` (default 160); details belong in the body. `create` and `update` reject cycles and over-long descriptions without writing. When output ends with an issue reminder, run `todograph doctor` and fix each entry per its `fix_hint`.

## Discipline

1. Orient before claiming: `graph` or `list`, then `show` on the candidates.
2. Claim only your lane's IDs with a unique assignee: `pick --ids a,b --assignee <name>`. Claims are written under lock and visible to every lane at once. `update` on an `in_progress` todo rejects assignee changes and a return to `open` or `cancelled`; release with `unpick`.
3. Release with `unpick --note <text>`, stating the current state and the next slice.
4. Mark work `done` early; the output lists what became ready.
5. Split as soon as a task is too big or context is nearly exhausted: `split` records the finished part as `done`, chains the remaining work as new todos and re-wires dependents to the tail.
6. Respect types: ranked `pick` skips `decision`; target one only with authorization to settle it. `milestone` needs explicit verification before `done`.
7. Long bodies keep **Current state** and **Next slice** at the top, with dated entries appended below. Body-only `update` leaves `done` todos `done`.
8. Commit todo files with the related landing; a claim alone needs no commit.

## Semantics

- A todo is ready when it is `open`, outside any cycle, and every dep is `done`. Deps on `cancelled` todos warn, on missing todos error.
- `task` is routine work. `decision` gates a human choice. `milestone` marks wrap-up work and stays `open` until verified.
- `done` and `cancelled` todos stay on disk, leave the active graph and keep satisfying deps.

## Commands

`--json` and `--dir <path>` go before or after the subcommand. `<ID>...` takes several ids; `--deps` and `--tags` take comma-separated lists.

- `init`: create `.agents/todograph/config.toml`.
- `graph [--format wave|mermaid|json] [--focus <id>] [--max-waves <n>] [--full]`: the first 30 todos in wave order with the critical path; `--full` renders all, `--focus <id>` one todo with its deps and dependents.
- `list [--status <open|in_progress|done|cancelled>]... [--tag <tag>]... [--type <task|decision|milestone>] [--assignee <name>] [--all] [--limit <n>]`: one line per todo; active todos by default, `--all` adds the archived ones, `--status` selects statuses explicitly.
- `show <id>...`: frontmatter and body.
- `create <id> -d <desc> [--priority 0-3] [--type <task|decision|milestone>] [--deps <ids>] [--tags <tags>] [--assignee <name>] [--body <text> | --body-file <path>]`
- `update <id> [--description <desc>] [--priority 0-3] [--type <task|decision|milestone>] [--status <open|in_progress|done|cancelled>] [--deps <ids>] [--tags <tags>] [--assignee <name> | --clear-assignee] [--body <text> | --body-file <path> | --append-body <text> | --append-body-file <path>]`: omitted fields stay; `--deps` and `--tags` replace the list, `--deps ""` clears it.
- `pick [--ids <ids>] [--n <count>] [--rank priority|dependents] [--include-milestones] [--no-claim] [--assignee <name>]`: claim up to `--n` (default 1) ready tasks as `in_progress`, or the explicit ready ids, which may include decisions and milestones. `priority` rank orders by priority, then transitive unblock count, then age; `dependents` puts the unblock count first.
- `unpick <id>... [--note <text> | --note-file <path>]`: return `in_progress` todos to `open` and clear their assignee.
- `done <id>...`: mark done and list newly unlocked todos, decisions and milestones.
- `split <id> [--keep <desc>] --new <id> <desc> [--new <id> <desc>]...`: the original becomes `done`; the new todos chain after it, inherit its type, priority, tags and assignee, and its dependents re-wire to the last one. An empty `<id>` generates `<original>-2`, `-3`, ...
- `doctor`: every problem with its `fix_hint`.

`-` as a body or note file path reads stdin. Appended text and notes land byte-for-byte, so include the leading newline you need.
