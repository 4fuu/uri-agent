use super::*;
use serde::{Deserialize, Serialize};

/// Host operations use the session's context without selecting model tools.
#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostContextCommand {
    ContextHistory {
        window: Option<u64>,
        before: Option<String>,
        limit: Option<usize>,
        types: Option<Vec<String>>,
    },
    ContextSearch {
        query: String,
        window: Option<u64>,
        before: Option<String>,
        limit: Option<usize>,
        types: Option<Vec<String>>,
    },
    ContextUsers {
        before: Option<String>,
        limit: Option<usize>,
    },
    ContextAround {
        record_id: String,
        before: Option<usize>,
        after: Option<usize>,
        types: Option<Vec<String>>,
    },
    ContextRecord {
        record_id: String,
        offset: Option<usize>,
        limit: Option<usize>,
    },
    ContextNoteRevisions {
        id: String,
    },
    ContextNoteContext {
        id: String,
        revision: Option<u64>,
        before: Option<usize>,
        after: Option<usize>,
        types: Option<Vec<String>>,
    },
    NotesList {},
    NotesRead {
        id: String,
        offset: Option<usize>,
        limit: Option<usize>,
    },
    NotesAdd {
        title: String,
        content: String,
    },
    NotesReplace {
        id: String,
        title: String,
        content: String,
    },
    NotesDelete {
        id: String,
    },
    ContextRollover {
        handoff: Option<String>,
    },
}

impl NoteRecord {
    pub(super) fn metadata(&self) -> Value {
        json!({"id": self.id, "title": self.title, "revision": self.revision,
            "window_id": self.window_id, "anchor": record_id(self.context_sequence), "deleted": self.deleted})
    }
}

impl HostContextCommand {
    pub fn is_write(&self) -> bool {
        matches!(
            self,
            Self::NotesAdd { .. }
                | Self::NotesReplace { .. }
                | Self::NotesDelete { .. }
                | Self::ContextRollover { .. }
        )
    }

    pub(crate) async fn execute(self, state: &ContextState) -> Result<Value> {
        let page = match self {
            Self::ContextHistory {
                window,
                before,
                limit,
                types,
            } => history_tool(state, window, before.as_deref(), limit, types).await?,
            Self::ContextSearch {
                query,
                window,
                before,
                limit,
                types,
            } => {
                search_tool(
                    state,
                    &HistorySearchArgs {
                        query: &query,
                        mode: ContextSearchMode::Exact,
                        window,
                        types,
                        before: before.as_deref(),
                        offset: None,
                        limit,
                    },
                )
                .await?
            }
            Self::ContextUsers { before, limit } => {
                users_tool(state, before.as_deref(), limit).await?
            }
            Self::ContextAround {
                record_id,
                before,
                after,
                types,
            } => around_tool(state, &record_id, before, after, types).await?,
            Self::ContextRecord {
                record_id,
                offset,
                limit,
            } => record_tool(state, &record_id, offset, limit).await?,
            Self::ContextNoteRevisions { id } => note_revisions_tool(state, &id).await?,
            Self::ContextNoteContext {
                id,
                revision,
                before,
                after,
                types,
            } => note_context_tool(state, &id, revision, before, after, types).await?,
            Self::NotesList {} => {
                let notes = notes_from_events(&state.events().await?);
                return Ok(
                    json!({"notes": notes.values().map(NoteRecord::metadata).collect::<Vec<_>>()}),
                );
            }
            Self::NotesRead { id, offset, limit } => {
                validate_note_id(&id)?;
                let notes = notes_from_events(&state.events().await?);
                let note = notes.get(&id).ok_or_else(|| anyhow!("missing note"))?;
                let mut value = note.metadata();
                let limit = limit
                    .unwrap_or(DEFAULT_NOTE_READ_CHARS)
                    .clamp(1, MAX_NOTE_READ_CHARS);
                let (page, next) =
                    character_page(note.content.as_deref().unwrap_or_default(), offset, limit)?;
                value["content"] = json!(note.content.as_ref().map(|_| page));
                value["next_offset"] = json!(next);
                return Ok(value);
            }
            Self::NotesAdd { title, content } => {
                return Ok(mutate_note(state, NoteMutation::Add { title }, &content)
                    .await?
                    .1);
            }
            Self::NotesReplace { id, title, content } => {
                return Ok(
                    mutate_note(state, NoteMutation::Replace { id, title }, &content)
                        .await?
                        .1,
                );
            }
            Self::NotesDelete { id } => {
                return Ok(mutate_note(state, NoteMutation::Delete { id }, "").await?.1);
            }
            Self::ContextRollover { .. } => bail!("rollover requires the session runtime"),
        };
        Ok(serde_json::from_str(&page)?)
    }
}
