---
id: mcp-tool-discipline
description: Decide whether MCP tool descriptions should reference the pick/done/split discipline, since the skill is scoped to the CLI
status: open
priority: 2
type: decision
tags: [mcp, skill]
created_at: 2026-12-01T13:52:56.813469125Z
updated_at: 2026-12-01T13:52:56.813469125Z
---
With the skill scoped to the CLI, an MCP-only session reads neither the skill nor the discipline: claim lanes with a unique assignee, split early, never auto-complete decisions or milestones.

Options: keep it, add one sentence to the `pick` and `create` tool descriptions, or let the skill description trigger for both frontends.