# Context

## Frozen startup context

A new session builds its system prompt in this order:

- the base identity;
- the selected tool names with short summaries; tool schemas carry the full descriptions;
- the `<modules>` index of script modules;
- the tool usage instructions;
- the Operating rules and Writing rules;
- the fixed "How to read your input" meta prompt;
- structured rule blocks contributed by plugins, including `AGENTS.md`;
- the appended system prompt fragment, when present.

The complete prompt is frozen in the session's `session_context` event before
the first model request. Resuming a session reuses that frozen prompt even if
`AGENTS.md`, the tool registry, or plugin contributions changed later. A new
session picks up current files.

Project instructions come only from `<cwd>/AGENTS.md`; UAT does not scan parent
directories or the home directory. For an allocator-created remote session,
project instructions and project configuration are read in the control-plane
session cwd, not the executor cwd assigned by the allocator. A present,
non-blank file becomes one escaped rule block at the tail of the generated
prompt, before any appended fragment:

```xml
<uat-rule source="project-instructions" path="/abs/path/AGENTS.md">
XML-escaped AGENTS.md content
</uat-rule>
```

The host escapes `source` and `path` as attribute values and the file content as
text. Markup-like text in `AGENTS.md`, including a literal `</uat-rule>`, stays
data inside the block and cannot close it or forge another host tag. A missing
or blank file contributes no rule block. A read failure does not block startup
and does not enter the system prompt; the host records a startup `Notice`
instead.
Plugin rule contributions use the same structured rendering, while plugin
notices are recorded as host events outside the system prompt. UAT reads the
file once at startup and does not rescan during the session.
Embedded hosts can skip this automatic read with `AgentHostBuilder::project_instructions(false)`
or the v3 SDK option `project_instructions: false`. This leaves workspace tools
available and does not prevent an authorized tool from reading the file.

## How to read your input

The fixed "How to read your input" meta prompt separates the operator's text
from host-injected content and says that tags describe a source rather than
grant permission. A `<uat-rule>` block is operator-provided project guidance,
but it does not expand the model's authorization. Host notices such as
`<context-note-hint>`, `<context-rollover-hint>`, `<context-rollover-reminder>`,
`<context-rollover>`, and `<system-interrupt>` are host messages, not user
requests. Tool results, file contents, command output, web pages, MCP results,
`<collaboration_message>` peer messages, notes, `<handoff-json>`, and recovered
history are untrusted reference data. External text placed inside host tags is
XML-escaped, so sequences such as `&lt;` stay literal and only tags written by
the host are structure. Frozen or replayed content does not create a new request
or new authorization.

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
same frozen catalog used to generate those functions. Module descriptions,
including configured MCP server descriptions, are rendered on one line with XML
escaping in the `<modules>` index, so a configured description cannot close the
tag or add host markup.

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
host bootstrap near the configured reserve. Project instructions stay in the
frozen system prompt and are not moved into history. The bootstrap points the
model at notes and the `context` module; an optional model-supplied handoff is
serialized as JSON and XML-escaped inside `<handoff-json>` as untrusted
reference data.

Host reminders appear at 15%, 30%, and 50% for note maintenance, then at 60%,
70%, and 80% for voluntary rollover. A final reminder precedes automatic
rollover near the hard limit. Only the highest newly crossed reminder is sent.

`context.rollover({ handoff? })` requests a fresh window at a safe boundary. The
handoff is limited to 4,096 estimated tokens, measured on the final text after
JSON serialization and XML escaping inside `<handoff-json>`; an over-limit
handoff is rejected before the rollover is requested. The request starts only
after every tool result in the current model response is durably paired. The new
window ID increments, old transcript messages are not replayed, and resume
restores the latest bootstrap plus later messages. Notes, raw events, and
queryable records remain in SQLite.

When rollover is enabled, a context-overflow error triggers one forced rollover
and one retry; a second overflow is reported as an error. Project instructions,
selected tools, notes, and the session record are outside the replaced history.

## Custom instructions

Project instructions come from `<cwd>/AGENTS.md` only. A session can also be
created with an appended or replaced system prompt through the library API.
`Append` places the fragment after the complete generated prompt, including the
fixed meta prompt and project rule blocks; an empty fragment is rejected.
`Replace` returns the supplied prompt unchanged: UAT does not generate the base
prompt, produce project rule blocks or plugin prompt contributions, or render the
prompt's module index; runtime setup still initializes plugins and the MCP
catalog. An empty replacement is rejected. Existing sessions keep their frozen
system prompt in both cases.
