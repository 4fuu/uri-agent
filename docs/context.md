# Context

## Frozen startup context

A new session builds its system prompt from:

- the text-mode operating prompt;
- the selected tool names with short summaries; tool schemas carry the full descriptions;
- the project's `AGENTS.md`, when present.

The complete prompt is frozen in the session's `session_context` event before
the first model request. Resuming a session reuses that frozen prompt even if
`AGENTS.md` or the tool registry changed later. A new session picks up current
files.

`AGENTS.md` content is wrapped in `<project_rule_md>` and identified as project
instructions. Files are read once at startup; UAT does not rescan during the
session.

## Tools and prompt size

The model sees only selected tools. The simple spec selects:

```text
read, write, edit, bash, grep, semantic_search, notes_list, notes_read, notes_add,
notes_replace, notes_delete, apply_patch, code_exec, tool_search
```

Tool definitions are part of every request and therefore part of the measured
context. Adding tools is not free. Prefer extending `code_exec` or an MCP server
over adding another always-visible tool. MCP server tools and the `sessions` and
`context` modules remain script-only and appear as native
`module.function(args)` calls. The system prompt lists script modules without
their members; `tool_search` and the script-only `tool_describe` global read the
same frozen catalog used to generate those functions.

## Notes

The `notes_*` tools are the durable working-state channel. Note events live in
the session log independently of model history, so they remain readable after a
context rollover, a restart, or a connection from another session that reads
the same session record.

Use notes for:

- the current goal and constraints;
- decisions and rejected alternatives;
- exact file paths and commands that matter;
- verified results and remaining work.

Do not use notes as a transcript copy. Keep entries short and replace stale
entries instead of accumulating duplicates.

The note budget is a percentage of the context available after the base prompt
and current usage. A hard budget rejects writes that would exceed it; a warning
budget appears in the note index first. Delete or consolidate stale notes when
the warning appears.

## Search and history

`grep` and `semantic_search` read the live workspace. They do not depend on
session history and do not index previous conversations.

The script-only `context` module recovers the current session's durable record
across context windows:

```javascript
const windows = context.windows();
const users = context.users({ limit: 20 });
const hits = context.search({ query: "rollover", mode: "hybrid", limit: 20 });
text(windows);
text(users);
text(hits);
```

Records have stable IDs such as `r42`. `context.history` reads one window,
`context.users` reads original user statements across every window, and
`context.search_users` searches only those statements. `context.search` supports
case-insensitive exact search plus semantic and hybrid ranking over the current
session. Ranked searches incrementally synchronize a private local index;
`context.index` reports its status and `context.reindex` rebuilds it.

`context.around` expands from a record anchor, and `context.record` pages one
record by character offset. Results include explicit follow-up calls such as
`context.history({ before: "r123", limit: 20 })`. Note listings expose stable
note IDs and anchors; `context.note_revisions` and `context.note_context` recover
revision metadata and the surrounding records, including for deleted notes.

Context query calls and results are ordinary recoverable records. `code_exec`,
`tool_search`, `notes_*`, and `context.*` records are returned in full and remain
searchable. Raw session events remain available through the HTTP event API.

## Context rollover

UAT does not summarize or compact old turns. When automatic rollover is enabled,
it estimates the next request size and replaces model-visible history with one
host bootstrap near the configured reserve. The bootstrap points the model at
notes and the `context` module; an optional model-supplied handoff is included as
untrusted reference data.

Host reminders appear at 15%, 30%, and 50% for note maintenance, then at 60%,
70%, and 80% for voluntary rollover. A final reminder precedes automatic
rollover near the hard limit. Only the highest newly crossed reminder is sent.

`context.rollover({ handoff? })` requests a fresh window at a safe boundary. The
handoff is limited to 4,096 estimated tokens. The request starts only after every
tool result in the current model response is durably paired. The new window ID
increments, old transcript messages are not replayed, and resume restores the
latest bootstrap plus later messages. Notes, raw events, and queryable records
remain in SQLite.

A context-overflow error triggers one forced rollover and one retry. A second
overflow is reported as an error. Project instructions, selected tools, notes,
and the session record are outside the replaced history.

## Custom instructions

Project instructions come from `<project>/AGENTS.md`. A session can also be
created with an appended or replaced system prompt through the library API.
