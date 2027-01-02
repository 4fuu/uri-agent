//! Durable working notes for a session. The state is fed by note events in
//! the append-only session log; the model reaches it through the `notes_*`
//! tools, and the runtime reads the same events when it injects context.

mod host;
pub use host::HostContextCommand;

use crate::builtins::history::{
    ConversationRecord, RecordType, RecordTypes, WindowRange, conversation_records,
    parse_record_id, record_id, records_around, validate_anchor, window_ranges,
};
use crate::context_block::encode_handoff;
use crate::context_meter::{self, ContextAccuracy, ContextUsage};
#[cfg(feature = "retrieval")]
use crate::retrieval::{
    ConversationDocument, CorpusCatalog, IndexSpec, IndexState, LiveCorpus, SearchFilter,
    SearchMode, conversation_catalog, conversation_snapshot, conversation_source_key,
    conversation_spec, index_status, rebuild_live_corpus, search_live_corpus,
};
use crate::session::{EventKind, Session, SessionEvent};
use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
#[cfg(feature = "retrieval")]
use std::collections::BTreeSet;
use std::fmt::Write as _;
#[cfg(feature = "retrieval")]
use std::future::ready;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex;
#[cfg(feature = "retrieval")]
use tokio_util::sync::CancellationToken;

const MAX_ACTIVE_NOTES: usize = 20;
const NOTE_BUDGET_PERCENT: usize = 20;
const NOTE_WARNING_PERCENT: usize = 15;
const CONTEXT_SAFETY_TOKENS: usize = 4_096;
const MAX_TITLE_CHARS: usize = 120;
const DEFAULT_NOTE_READ_CHARS: usize = 7_000;
const MAX_NOTE_READ_CHARS: usize = 7_000;
const DEFAULT_HISTORY_LIMIT: usize = 20;
const MAX_HISTORY_LIMIT: usize = 50;
const DEFAULT_AROUND_COUNT: usize = 10;
const MAX_AROUND_TOTAL: usize = 50;
const MAX_QUERY_CHARS: usize = 500;
const MAX_RECORD_CHARS: usize = 6_000;
const MAX_HISTORY_OUTPUT_TOKENS: usize = 7_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ContextSearchMode {
    Exact,
    Semantic,
    Hybrid,
}

impl ContextSearchMode {
    pub(super) fn parse(value: Option<&str>) -> Result<Self> {
        match value.unwrap_or("exact") {
            "exact" => Ok(Self::Exact),
            "semantic" => Ok(Self::Semantic),
            "hybrid" => Ok(Self::Hybrid),
            _ => bail!("context search mode must be exact, semantic, or hybrid"),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Semantic => "semantic",
            Self::Hybrid => "hybrid",
        }
    }

    #[cfg(feature = "retrieval")]
    fn retrieval_mode(self) -> Option<SearchMode> {
        match self {
            Self::Exact => None,
            Self::Semantic => Some(SearchMode::Semantic),
            Self::Hybrid => Some(SearchMode::Hybrid),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ContextState {
    inner: Arc<ContextStateInner>,
}

struct ContextStateInner {
    session: Session,
    context_window: AtomicUsize,
    base_context_tokens: AtomicUsize,
    usage: RwLock<ContextUsage>,
    rollover_enabled: AtomicBool,
    pending_rollover: Mutex<Option<String>>,
    note_write: Mutex<()>,
}

impl ContextState {
    pub(crate) fn new(session: Session) -> Self {
        Self {
            inner: Arc::new(ContextStateInner {
                session,
                context_window: AtomicUsize::new(1),
                base_context_tokens: AtomicUsize::new(0),
                usage: RwLock::new(ContextUsage {
                    tokens: 0,
                    accuracy: ContextAccuracy::Estimated,
                }),
                rollover_enabled: AtomicBool::new(true),
                pending_rollover: Mutex::new(None),
                note_write: Mutex::new(()),
            }),
        }
    }

    pub(crate) fn update_meter(
        &self,
        context_window: usize,
        base_context_tokens: usize,
        usage: ContextUsage,
    ) {
        self.inner
            .context_window
            .store(context_window.max(1), Ordering::Release);
        self.inner
            .base_context_tokens
            .store(base_context_tokens, Ordering::Release);
        *self
            .inner
            .usage
            .write()
            .expect("context usage lock poisoned") = usage;
    }

    pub(crate) async fn take_rollover_request(&self) -> Option<String> {
        self.inner.pending_rollover.lock().await.take()
    }

    pub(crate) fn set_rollover_enabled(&self, enabled: bool) {
        self.inner
            .rollover_enabled
            .store(enabled, Ordering::Release);
    }

    pub(crate) fn checked_handoff(&self, handoff: &str) -> Result<String> {
        if !self.inner.rollover_enabled.load(Ordering::Acquire) {
            bail!("context rollover is disabled");
        }
        let handoff = encode_handoff(handoff);
        if context_meter::estimate_text_tokens(&handoff) > context_meter::MAX_HANDOFF_TOKENS {
            bail!(
                "context rollover handoff exceeds {} estimated tokens",
                context_meter::MAX_HANDOFF_TOKENS
            );
        }
        Ok(handoff)
    }

    pub(crate) async fn request_rollover(&self, handoff: &str) -> Result<String> {
        let handoff = self.checked_handoff(handoff)?;
        let mut pending = self.inner.pending_rollover.lock().await;
        if pending.is_some() {
            bail!("a context rollover is already requested");
        }
        *pending = Some(handoff);
        Ok("Context rollover requested. It will start after all tool results from this response are durably recorded.".to_string())
    }

    fn note_budget(&self) -> NoteBudget {
        let context_window = self.inner.context_window.load(Ordering::Acquire).max(1);
        let available = context_window
            .saturating_sub(self.inner.base_context_tokens.load(Ordering::Acquire))
            .saturating_sub(CONTEXT_SAFETY_TOKENS);
        let hard = available.saturating_mul(NOTE_BUDGET_PERCENT) / 100;
        let warning = available.saturating_mul(NOTE_WARNING_PERCENT) / 100;
        NoteBudget { hard, warning }
    }

    async fn events(&self) -> Result<Vec<SessionEvent>> {
        self.inner.session.snapshot().await
    }

    pub(crate) async fn notes_index(&self) -> Result<String> {
        let events = self.events().await?;
        format_notes_index(self, &events)
    }
}

#[derive(Clone, Copy)]
struct NoteBudget {
    hard: usize,
    warning: usize,
}

#[derive(Clone, Debug)]
struct NoteRevision {
    revision: u64,
    title: String,
    content: Option<String>,
    window_id: u64,
    context_sequence: u64,
    deleted: bool,
}

#[derive(Clone, Debug)]
struct NoteRecord {
    id: String,
    title: String,
    revision: u64,
    content: Option<String>,
    window_id: u64,
    context_sequence: u64,
    deleted: bool,
    revisions: Vec<NoteRevision>,
}

impl NoteRecord {
    fn summary_line(&self) -> String {
        let mut line = format!("{} · {} · revision={}", self.id, self.title, self.revision);
        if !self.deleted {
            let _ = write!(
                line,
                " · tokens≈{}",
                estimate_note_tokens(&self.title, self.content.as_deref())
            );
        }
        let _ = write!(
            line,
            " · window={} · anchor={}",
            self.window_id,
            record_id(self.context_sequence)
        );
        if self.deleted {
            line.push_str(" · deleted");
        }
        line
    }
}

fn notes_from_events(events: &[SessionEvent]) -> BTreeMap<String, NoteRecord> {
    let mut notes = BTreeMap::new();
    for event in events {
        match &event.kind {
            EventKind::ContextNote {
                id,
                revision,
                title,
                content,
                window_id,
                context_sequence,
            } => apply_note_event(
                &mut notes,
                id,
                NoteRevision {
                    revision: *revision,
                    title: title.clone(),
                    content: Some(content.clone()),
                    window_id: *window_id,
                    context_sequence: *context_sequence,
                    deleted: false,
                },
            ),
            EventKind::ContextNoteDeleted {
                id,
                revision,
                title,
                window_id,
                context_sequence,
            } => apply_note_event(
                &mut notes,
                id,
                NoteRevision {
                    revision: *revision,
                    title: title.clone(),
                    content: None,
                    window_id: *window_id,
                    context_sequence: *context_sequence,
                    deleted: true,
                },
            ),
            _ => {}
        }
    }
    notes
}

fn apply_note_event(notes: &mut BTreeMap<String, NoteRecord>, id: &str, event: NoteRevision) {
    let note = notes.entry(id.to_string()).or_insert_with(|| NoteRecord {
        id: id.to_string(),
        title: String::new(),
        revision: 0,
        content: None,
        window_id: 0,
        context_sequence: 0,
        deleted: false,
        revisions: Vec::new(),
    });
    note.title.clone_from(&event.title);
    note.revision = event.revision;
    note.content.clone_from(&event.content);
    note.window_id = event.window_id;
    note.context_sequence = event.context_sequence;
    note.deleted = event.deleted;
    note.revisions.push(event);
}

fn estimate_note_tokens(title: &str, content: Option<&str>) -> usize {
    context_meter::estimate_text_tokens(title).saturating_add(
        content
            .map(context_meter::estimate_text_tokens)
            .unwrap_or_default(),
    )
}

fn note_tokens(notes: &BTreeMap<String, NoteRecord>) -> usize {
    notes
        .values()
        .filter(|note| !note.deleted)
        .map(|note| estimate_note_tokens(&note.title, note.content.as_deref()))
        .sum()
}

fn format_notes_index(state: &ContextState, events: &[SessionEvent]) -> Result<String> {
    let notes = notes_from_events(events);
    if notes.is_empty() {
        return Ok(
            "No context notes. Add one with a title when durable working state is needed."
                .to_string(),
        );
    }
    let used = note_tokens(&notes);
    let budget = state.note_budget();
    let mut output = format!(
        "Context notes · approximately {used}/{} tokens · at most {MAX_ACTIVE_NOTES} active\n",
        budget.hard
    );
    for note in notes.values() {
        let _ = writeln!(output, "{}", note.summary_line());
    }
    if budget.warning > 0 && used >= budget.warning {
        output.push_str(
            "Warning: notes have reached the cleanup threshold. Consolidate, shrink, or delete stale entries.\n",
        );
    }
    Ok(output.trim_end().to_string())
}

enum NoteMutation {
    Add { title: String },
    Replace { id: String, title: String },
    Delete { id: String },
}

async fn mutate_note(
    state: &ContextState,
    mutation: NoteMutation,
    content: &str,
) -> Result<(String, Value)> {
    let _write = state.inner.note_write.lock().await;
    let events = state.events().await?;
    let mut notes = notes_from_events(&events);
    let previous_used = note_tokens(&notes);
    let budget = state.note_budget();
    let window_id = state.inner.session.context_window_id().await;
    let context_sequence = state
        .inner
        .session
        .head_sequence()
        .await
        .unwrap_or_default();

    let (id, revision, title, deleted) = match mutation {
        NoteMutation::Add { title } => {
            let title = validate_note_title(&title)?;
            if content.trim().is_empty() {
                bail!("context note content must not be empty; use delete for removal");
            }
            if notes.values().filter(|note| !note.deleted).count() >= MAX_ACTIVE_NOTES {
                bail!(
                    "context notes already contain the maximum of {MAX_ACTIVE_NOTES} active entries; delete or replace an existing note"
                );
            }
            let next = notes
                .keys()
                .filter_map(|id| id.strip_prefix('n')?.parse::<u64>().ok())
                .max()
                .unwrap_or_default()
                .saturating_add(1);
            let id = format!("n{next:03}");
            notes.insert(
                id.clone(),
                NoteRecord {
                    id: id.clone(),
                    title: title.clone(),
                    revision: 1,
                    content: Some(content.to_string()),
                    window_id,
                    context_sequence,
                    deleted: false,
                    revisions: Vec::new(),
                },
            );
            (id, 1, title, false)
        }
        NoteMutation::Replace { id, title } => {
            validate_note_id(&id)?;
            let title = validate_note_title(&title)?;
            if content.trim().is_empty() {
                bail!("context note content must not be empty; use delete for removal");
            }
            let note = notes.get_mut(&id).ok_or_else(|| {
                anyhow!("context note not found: {id}; use notes_list() to find a valid note ID")
            })?;
            if note.deleted {
                bail!("context note {id} is deleted and cannot be replaced");
            }
            note.title.clone_from(&title);
            note.revision = note.revision.saturating_add(1);
            note.content = Some(content.to_string());
            note.window_id = window_id;
            note.context_sequence = context_sequence;
            (id, note.revision, title, false)
        }
        NoteMutation::Delete { id } => {
            validate_note_id(&id)?;
            let note = notes.get_mut(&id).ok_or_else(|| {
                anyhow!("context note not found: {id}; use notes_list() to find a valid note ID")
            })?;
            if note.deleted {
                return Ok((note.summary_line(), note.metadata()));
            }
            note.revision = note.revision.saturating_add(1);
            note.content = None;
            note.deleted = true;
            note.window_id = window_id;
            note.context_sequence = context_sequence;
            (id, note.revision, note.title.clone(), true)
        }
    };

    let used = note_tokens(&notes);
    if !deleted && used > budget.hard && used >= previous_used {
        bail!(
            "context note write would use approximately {used} tokens, above the hard budget of {}; delete or shrink notes and retry",
            budget.hard
        );
    }

    if deleted {
        state
            .inner
            .session
            .append(EventKind::ContextNoteDeleted {
                id: id.clone(),
                revision,
                title: title.clone(),
                window_id,
                context_sequence,
            })
            .await?;
    } else {
        state
            .inner
            .session
            .append(EventKind::ContextNote {
                id: id.clone(),
                revision,
                title: title.clone(),
                content: content.to_string(),
                window_id,
                context_sequence,
            })
            .await?;
    }

    let mut result = if deleted {
        format!(
            "{id} · {title} · revision={revision} · window={window_id} · anchor={} · deleted",
            record_id(context_sequence)
        )
    } else {
        format!(
            "{id} · {title} · revision={revision} · window={window_id} · anchor={} · notes≈{used}/{} tokens",
            record_id(context_sequence),
            budget.hard
        )
    };
    if !deleted && budget.warning > 0 && used >= budget.warning {
        let _ = write!(
            result,
            "\nWarning: notes have reached the cleanup threshold (approximately {used} tokens). Consolidate, shrink, or delete stale notes before adding more."
        );
    }
    Ok((result, notes[&id].metadata()))
}

pub(crate) async fn notes_list_tool(state: &ContextState) -> Result<String> {
    state.notes_index().await
}

pub(crate) async fn notes_read_tool(
    state: &ContextState,
    id: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<String> {
    validate_note_id(id)?;
    let events = state.events().await?;
    let notes = notes_from_events(&events);
    let note = notes.get(id).ok_or_else(|| {
        anyhow!("context note not found: {id}; use notes_list() to find a valid note ID")
    })?;
    if note.deleted {
        return Ok(note.summary_line());
    }
    let content = note.content.as_deref().unwrap_or_default();
    let limit = limit
        .unwrap_or(DEFAULT_NOTE_READ_CHARS)
        .clamp(1, MAX_NOTE_READ_CHARS);
    let (page, next) = character_page(content, offset, limit)?;
    let mut output = format!(
        "{} · {} · revision={} · window={} · anchor={}\n\n{}",
        note.id,
        note.title,
        note.revision,
        note.window_id,
        record_id(note.context_sequence),
        page
    );
    if let Some(offset) = next {
        let _ = write!(output, "\n\nNext: offset {offset}");
    }
    Ok(output)
}

pub(crate) async fn notes_add_tool(
    state: &ContextState,
    title: &str,
    content: &str,
) -> Result<String> {
    Ok(mutate_note(
        state,
        NoteMutation::Add {
            title: title.into(),
        },
        content,
    )
    .await?
    .0)
}

pub(crate) async fn notes_replace_tool(
    state: &ContextState,
    id: &str,
    title: &str,
    content: &str,
) -> Result<String> {
    Ok(mutate_note(
        state,
        NoteMutation::Replace {
            id: id.to_string(),
            title: title.into(),
        },
        content,
    )
    .await?
    .0)
}

pub(crate) async fn notes_delete_tool(state: &ContextState, id: &str) -> Result<String> {
    Ok(
        mutate_note(state, NoteMutation::Delete { id: id.to_string() }, "")
            .await?
            .0,
    )
}

fn validate_note_title(title: &str) -> Result<String> {
    let title = title.trim();
    if title.is_empty() {
        bail!("context note title is required");
    }
    if title.chars().any(char::is_control) {
        bail!("context note title must be one line without control characters");
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        bail!("context note title must not exceed {MAX_TITLE_CHARS} characters");
    }
    Ok(title.to_string())
}

fn validate_note_id(id: &str) -> Result<()> {
    if id.len() < 2
        || !id.starts_with('n')
        || !id[1..].chars().all(|character| character.is_ascii_digit())
    {
        bail!("invalid context note ID: {id}");
    }
    Ok(())
}

fn character_page(
    content: &str,
    offset: Option<usize>,
    limit: usize,
) -> Result<(String, Option<usize>)> {
    let offset = offset.unwrap_or_default();
    let total = content.chars().count();
    if offset > total {
        bail!("context note offset exceeds its content length");
    }
    let page = content.chars().skip(offset).take(limit).collect::<String>();
    let next = (offset.saturating_add(page.chars().count()) < total)
        .then_some(offset.saturating_add(page.chars().count()));
    Ok((page, next))
}

pub(crate) struct HistorySearchArgs<'a> {
    pub query: &'a str,
    pub mode: ContextSearchMode,
    pub window: Option<u64>,
    pub types: Option<Vec<String>>,
    pub before: Option<&'a str>,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

pub(crate) struct UserSearchArgs<'a> {
    pub query: &'a str,
    pub mode: ContextSearchMode,
    pub before: Option<&'a str>,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

#[cfg(feature = "retrieval")]
#[derive(Clone)]
struct CurrentConversationCorpus {
    spec: IndexSpec,
    catalog: CorpusCatalog,
    documents: BTreeMap<String, ConversationDocument>,
}

#[cfg(feature = "retrieval")]
impl LiveCorpus for CurrentConversationCorpus {
    fn spec(&self) -> &IndexSpec {
        &self.spec
    }

    fn catalog(&self) -> &CorpusCatalog {
        &self.catalog
    }

    fn snapshot(
        &self,
        sources: BTreeSet<String>,
        _cancellation: CancellationToken,
    ) -> impl Future<Output = Result<crate::retrieval::CorpusSnapshot>> + Send {
        let documents = sources
            .iter()
            .filter_map(|source| self.documents.get(source).cloned())
            .collect();
        ready(conversation_snapshot(
            self.catalog.clone(),
            sources,
            documents,
        ))
    }
}

#[cfg(feature = "retrieval")]
async fn current_conversation_corpus(
    state: &ContextState,
    events: &[SessionEvent],
) -> Result<CurrentConversationCorpus> {
    let session = &state.inner.session;
    let session_id = session.id().to_string();
    let cwd = crate::config::display_path(&session.spec().await.working_directory);
    let documents = conversation_records(events, &RecordTypes::all())
        .into_iter()
        .map(|record| ConversationDocument {
            session_id: session_id.clone(),
            cwd: cwd.clone(),
            anchor: record_id(record.sequence),
            header: record.header(),
            text: record.text,
            record_type: record.record_type.label().to_string(),
            window_id: record.window_id,
        })
        .collect::<Vec<_>>();
    let catalog = conversation_catalog(&documents);
    let documents = documents
        .into_iter()
        .map(|document| {
            (
                conversation_source_key(&document.session_id, &document.anchor),
                document,
            )
        })
        .collect();
    let spec = conversation_spec(
        "context",
        &session_id,
        "Current session",
        format!("session {session_id}"),
    )?;
    Ok(CurrentConversationCorpus {
        spec,
        catalog,
        documents,
    })
}

fn normalize_history_limit(limit: Option<usize>) -> usize {
    limit
        .unwrap_or(DEFAULT_HISTORY_LIMIT)
        .clamp(1, MAX_HISTORY_LIMIT)
}

fn normalize_around_counts(before: Option<usize>, after: Option<usize>) -> Result<(usize, usize)> {
    let before = before.unwrap_or(DEFAULT_AROUND_COUNT);
    let after = after.unwrap_or(DEFAULT_AROUND_COUNT);
    if before.saturating_add(after) > MAX_AROUND_TOTAL {
        bail!("context around before and after must total at most {MAX_AROUND_TOTAL}");
    }
    Ok((before, after))
}

fn parse_types(types: Option<Vec<String>>) -> Result<RecordTypes> {
    match types {
        Some(values) => RecordTypes::parse_list(&values),
        None => Ok(RecordTypes::all()),
    }
}

fn find_window(events: &[SessionEvent], window_id: u64) -> Result<WindowRange> {
    window_ranges(events)
        .into_iter()
        .find(|range| range.id == window_id)
        .ok_or_else(|| {
            anyhow!(
                "context window not found: {window_id}; use context.windows() to list valid windows"
            )
        })
}

fn validate_query(query: &str) -> Result<&str> {
    let query = query.trim();
    if query.is_empty() {
        bail!(
            "context search query is required; pass the text to find with context.search or context.search_users"
        );
    }
    if query.chars().count() > MAX_QUERY_CHARS {
        bail!(
            "context search query must not exceed {MAX_QUERY_CHARS} characters; narrow the query or search a shorter phrase"
        );
    }
    Ok(query)
}

fn context_call(function: &str, arguments: Value) -> String {
    if arguments.as_object().is_some_and(Map::is_empty) {
        format!("context.{function}()")
    } else {
        format!("context.{function}({arguments})")
    }
}

fn record_value(record: &ConversationRecord) -> Value {
    let (text, next_offset) = character_page(&record.text, None, MAX_RECORD_CHARS)
        .expect("a zero-offset record page is valid");
    let next_call = next_offset.map(|offset| {
        context_call(
            "record",
            json!({
                "record_id": record_id(record.sequence),
                "offset": offset,
                "limit": MAX_RECORD_CHARS,
            }),
        )
    });
    json!({
        "ref": record_id(record.sequence),
        "window_id": record.window_id,
        "type": record.record_type.label(),
        "name": record.name,
        "text": text,
        "failed": record.failed,
        "text_truncated": next_offset.is_some(),
        "next_offset": next_offset,
        "next_call": next_call,
    })
}

fn record_values(records: &[ConversationRecord]) -> Vec<Value> {
    records.iter().map(record_value).collect()
}

fn bounded_page(
    records: &[ConversationRecord],
    before: Option<u64>,
    limit: usize,
) -> (Vec<ConversationRecord>, Option<u64>) {
    let end =
        records.partition_point(|record| before.is_none_or(|before| record.sequence < before));
    let requested_start = end.saturating_sub(limit);
    let mut tokens = 0usize;
    let mut start = end;
    for record in records[requested_start..end].iter().rev() {
        let record_tokens = context_meter::estimate_text_tokens(&record.text)
            .saturating_add(context_meter::estimate_text_tokens(&record.header()))
            .saturating_add(48);
        if start < end && tokens.saturating_add(record_tokens) > MAX_HISTORY_OUTPUT_TOKENS {
            break;
        }
        tokens = tokens.saturating_add(record_tokens);
        start -= 1;
    }
    let next = (start > 0 && start < end).then(|| records[start].sequence);
    (records[start..end].to_vec(), next)
}

fn search_arguments(
    args: &HistorySearchArgs<'_>,
    types: Option<&RecordTypes>,
    before: Option<u64>,
    offset: Option<usize>,
    limit: usize,
) -> Value {
    let mut arguments = Map::new();
    arguments.insert("query".to_string(), json!(args.query));
    arguments.insert("mode".to_string(), json!(args.mode.label()));
    arguments.insert("limit".to_string(), json!(limit));
    if let Some(window) = args.window {
        arguments.insert("window".to_string(), json!(window));
    }
    if let Some(types) = types
        && types.labels().len() != RecordType::ALL.len()
    {
        arguments.insert("types".to_string(), json!(types.labels()));
    }
    if let Some(before) = before {
        arguments.insert("before".to_string(), json!(record_id(before)));
    }
    if let Some(offset) = offset {
        arguments.insert("offset".to_string(), json!(offset));
    }
    Value::Object(arguments)
}

pub(crate) async fn status_tool(state: &ContextState) -> Result<Value> {
    let usage = *state
        .inner
        .usage
        .read()
        .expect("context usage lock poisoned");
    let events = state.events().await?;
    let notes = notes_from_events(&events);
    let budget = state.note_budget();
    let accuracy = match usage.accuracy {
        ContextAccuracy::Api => "api",
        ContextAccuracy::Hybrid => "hybrid",
        ContextAccuracy::Estimated => "estimated",
        ContextAccuracy::Unknown => "unknown",
    };
    Ok(json!({
        "window_id": state.inner.session.context_window_id().await,
        "context_window": state.inner.context_window.load(Ordering::Acquire),
        "tokens": usage.tokens,
        "accuracy": accuracy,
        "rollover_enabled": state.inner.rollover_enabled.load(Ordering::Acquire),
        "notes": {
            "active": notes.values().filter(|note| !note.deleted).count(),
            "tokens": note_tokens(&notes),
            "hard_budget": budget.hard,
            "warning_budget": budget.warning,
        },
        "next_call": context_call("windows", json!({})),
    }))
}

pub(crate) async fn windows_tool(state: &ContextState) -> Result<Value> {
    let events = state.events().await?;
    let records = conversation_records(&events, &RecordTypes::all());
    let current = state.inner.session.context_window_id().await;
    let windows = window_ranges(&events)
        .into_iter()
        .map(|range| {
            let count = records
                .iter()
                .filter(|record| range.start <= record.sequence && record.sequence < range.end)
                .count();
            json!({
                "id": range.id,
                "current": range.id == current,
                "start": record_id(range.start),
                "end_exclusive": record_id(range.end),
                "records": count,
                "history_call": context_call("history", json!({"window": range.id})),
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({"windows": windows, "current_window": current}))
}

pub(crate) async fn users_tool(
    state: &ContextState,
    before: Option<&str>,
    limit: Option<usize>,
) -> Result<String> {
    let events = state.events().await?;
    let before = before.map(parse_record_id).transpose()?;
    let limit = normalize_history_limit(limit);
    let records = conversation_records(&events, &RecordTypes::users());
    let (page, next) = bounded_page(&records, before, limit);
    let next_call =
        next.map(|next| context_call("users", json!({"before": record_id(next), "limit": limit})));
    Ok(json!({
        "records": record_values(&page),
        "next_before": next.map(record_id),
        "next_call": next_call,
    })
    .to_string())
}

pub(crate) async fn history_tool(
    state: &ContextState,
    window: Option<u64>,
    before: Option<&str>,
    limit: Option<usize>,
    types: Option<Vec<String>>,
) -> Result<String> {
    let events = state.events().await?;
    let window = match window {
        Some(window) => window,
        None => state.inner.session.context_window_id().await,
    };
    find_window(&events, window)?;
    let before = before.map(parse_record_id).transpose()?;
    let limit = normalize_history_limit(limit);
    let types = parse_types(types)?;
    let records = conversation_records(&events, &types)
        .into_iter()
        .filter(|record| record.window_id == window)
        .collect::<Vec<_>>();
    let (page, next) = bounded_page(&records, before, limit);
    let next_call = next.map(|next| {
        let arguments = json!({
            "window": window,
            "before": record_id(next),
            "limit": limit,
            "types": types.labels(),
        });
        context_call("history", arguments)
    });
    Ok(json!({
        "window": window,
        "records": record_values(&page),
        "next_before": next.map(record_id),
        "next_call": next_call,
    })
    .to_string())
}

pub(crate) async fn search_users_tool(
    state: &ContextState,
    args: &UserSearchArgs<'_>,
) -> Result<String> {
    let query = validate_query(args.query)?;
    if args.mode == ContextSearchMode::Exact && args.offset.is_some() {
        bail!("exact context search uses before pagination, not offset");
    }
    if args.mode != ContextSearchMode::Exact && args.before.is_some() {
        bail!("ranked context search uses offset pagination, not before");
    }
    let events = state.events().await?;
    let records = conversation_records(&events, &RecordTypes::users());
    let search_args = HistorySearchArgs {
        query,
        mode: args.mode,
        window: None,
        types: None,
        before: args.before,
        offset: args.offset,
        limit: args.limit,
    };
    search_records(state, &records, &search_args, true).await
}

pub(crate) async fn search_tool(
    state: &ContextState,
    args: &HistorySearchArgs<'_>,
) -> Result<String> {
    let query = validate_query(args.query)?;
    if args.mode == ContextSearchMode::Exact && args.offset.is_some() {
        bail!("exact context search uses before pagination, not offset");
    }
    if args.mode != ContextSearchMode::Exact && args.before.is_some() {
        bail!("ranked context search uses offset pagination, not before");
    }
    let events = state.events().await?;
    if let Some(window) = args.window {
        find_window(&events, window)?;
    }
    let types = parse_types(args.types.clone())?;
    let records = conversation_records(&events, &types)
        .into_iter()
        .filter(|record| args.window.is_none_or(|window| record.window_id == window))
        .collect::<Vec<_>>();
    let resolved = HistorySearchArgs {
        query,
        mode: args.mode,
        window: args.window,
        types: args.types.clone(),
        before: args.before,
        offset: args.offset,
        limit: args.limit,
    };
    search_records(state, &records, &resolved, false).await
}

async fn search_records(
    state: &ContextState,
    records: &[ConversationRecord],
    args: &HistorySearchArgs<'_>,
    users_only: bool,
) -> Result<String> {
    let query = args.query;
    let mode = args.mode;
    let window = args.window;
    let before = args.before;
    let limit = normalize_history_limit(args.limit);
    let types = if users_only {
        RecordTypes::users()
    } else {
        parse_types(args.types.clone())?
    };
    if mode == ContextSearchMode::Exact {
        let before = before.map(parse_record_id).transpose()?;
        let query = query.to_lowercase();
        let matches = records
            .iter()
            .filter(|record| record.text.to_lowercase().contains(&query))
            .cloned()
            .collect::<Vec<_>>();
        let (page, next) = bounded_page(&matches, before, limit);
        let next_call = next.map(|next| {
            let function = if users_only { "search_users" } else { "search" };
            let next_args = HistorySearchArgs {
                query: &query,
                mode,
                window,
                types: args.types.clone(),
                before: args.before,
                offset: None,
                limit: Some(limit),
            };
            context_call(
                function,
                search_arguments(
                    &next_args,
                    (!users_only).then_some(&types),
                    Some(next),
                    None,
                    limit,
                ),
            )
        });
        return Ok(json!({
            "mode": mode.label(),
            "records": record_values(&page),
            "next_before": next.map(record_id),
            "next_call": next_call,
        })
        .to_string());
    }

    #[cfg(not(feature = "retrieval"))]
    {
        let _ = state;
        bail!(RETRIEVAL_REQUIRED);
    }
    #[cfg(feature = "retrieval")]
    {
        let offset = args.offset.unwrap_or_default();
        let filter =
            SearchFilter::conversation(types.labels().into_iter().map(str::to_string), window);
        let (_corpus, hits) = search_live_corpus(
            || async {
                let events = state.events().await?;
                if let Some(window) = window {
                    find_window(&events, window)?;
                }
                current_conversation_corpus(state, &events).await
            },
            query,
            mode.retrieval_mode()
                .expect("ranked mode has a retrieval mode"),
            MAX_RECALL_FOR_CONTEXT,
            filter,
            "context history changed repeatedly while preparing ranked search; retry the read",
            CancellationToken::new(),
        )
        .await?;
        let by_sequence = records
            .iter()
            .map(|record| (record.sequence, record))
            .collect::<BTreeMap<_, _>>();
        let mut values = Vec::new();
        let mut tokens = 0usize;
        let mut examined = 0usize;
        for hit in hits.iter().skip(offset) {
            examined += 1;
            let Ok(sequence) = parse_record_id(&hit.anchor) else {
                continue;
            };
            let Some(record) = by_sequence.get(&sequence) else {
                continue;
            };
            let value = record_value(record);
            let hit_tokens = context_meter::estimate_text_tokens(&hit.text)
                .saturating_add(context_meter::estimate_text_tokens(&record.header()))
                .saturating_add(64);
            if !values.is_empty() && tokens.saturating_add(hit_tokens) > MAX_HISTORY_OUTPUT_TOKENS {
                break;
            }
            tokens = tokens.saturating_add(hit_tokens);
            let mut value = value;
            value["window_id"] = json!(hit.window_id);
            value["match_text"] = json!(hit.text);
            values.push(value);
            if values.len() >= limit {
                break;
            }
        }
        let next_offset = (offset + examined < hits.len()).then_some(offset + examined);
        let next_call = next_offset.map(|next| {
            let function = if users_only { "search_users" } else { "search" };
            let next_args = HistorySearchArgs {
                query,
                mode,
                window,
                types: args.types.clone(),
                before: args.before,
                offset: Some(next),
                limit: Some(limit),
            };
            context_call(
                function,
                search_arguments(
                    &next_args,
                    (!users_only).then_some(&types),
                    None,
                    Some(next),
                    limit,
                ),
            )
        });
        Ok(json!({
            "mode": mode.label(),
            "offset": offset,
            "records": values,
            "next_offset": next_offset,
            "next_call": next_call,
        })
        .to_string())
    }
}

pub(crate) async fn around_tool(
    state: &ContextState,
    record: &str,
    before: Option<usize>,
    after: Option<usize>,
    types: Option<Vec<String>>,
) -> Result<String> {
    let anchor = parse_record_id(record)?;
    let (before, after) = normalize_around_counts(before, after)?;
    let types = parse_types(types)?;
    let events = state.events().await?;
    validate_anchor(&events, anchor)?;
    let records = conversation_records(&events, &types);
    around_value(&records, anchor, before, after)
}

fn around_value(
    records: &[ConversationRecord],
    anchor: u64,
    before: usize,
    after: usize,
) -> Result<String> {
    let selected = records_around(records, anchor, before, after);
    let first = selected.first().map(|record| record.sequence);
    let last = selected.last().map(|record| record.sequence);
    let previous_call = first.and_then(|first| {
        records
            .iter()
            .any(|record| record.sequence < first)
            .then(|| {
                let arguments = json!({
                    "record_id": record_id(first),
                    "before": MAX_AROUND_TOTAL,
                    "after": 0,
                });
                context_call("around", arguments)
            })
    });
    let next_call = last.and_then(|last| {
        records
            .iter()
            .any(|record| record.sequence > last)
            .then(|| {
                let arguments = json!({
                    "record_id": record_id(last),
                    "before": 0,
                    "after": MAX_AROUND_TOTAL,
                });
                context_call("around", arguments)
            })
    });
    Ok(json!({
        "anchor": record_id(anchor),
        "records": record_values(&selected),
        "previous_call": previous_call,
        "next_call": next_call,
    })
    .to_string())
}

pub(crate) async fn record_tool(
    state: &ContextState,
    record: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<String> {
    let sequence = parse_record_id(record)?;
    let events = state.events().await?;
    validate_anchor(&events, sequence)?;
    let records = conversation_records(&events, &RecordTypes::all());
    let record =
        records
            .iter()
            .find(|record| record.sequence == sequence)
            .ok_or_else(|| {
                anyhow!(
                    "event {} is not a recoverable context record; use context.search or context.windows to find a queryable record",
                    record_id(sequence)
                )
            })?;
    let limit = limit
        .unwrap_or(MAX_RECORD_CHARS)
        .clamp(1, MAX_NOTE_READ_CHARS);
    let (text, next_offset) = character_page(&record.text, offset, limit)?;
    let next_call = next_offset.map(|next| {
        let arguments = json!({"record_id": record_id(sequence), "offset": next, "limit": limit});
        context_call("record", arguments)
    });
    Ok(json!({
        "ref": record_id(sequence),
        "window_id": record.window_id,
        "type": record.record_type.label(),
        "name": record.name,
        "text": text,
        "failed": record.failed,
        "offset": offset.unwrap_or_default(),
        "next_offset": next_offset,
        "next_call": next_call,
    })
    .to_string())
}

pub(crate) async fn note_revisions_tool(state: &ContextState, id: &str) -> Result<String> {
    validate_note_id(id)?;
    let events = state.events().await?;
    let notes = notes_from_events(&events);
    let note = notes.get(id).ok_or_else(|| {
        anyhow!("context note not found: {id}; use notes_list() to find a valid note ID")
    })?;
    let revisions = note
        .revisions
        .iter()
        .map(|revision| {
            json!({
                "ref": format!("{}@{}", note.id, revision.revision),
                "revision": revision.revision,
                "title": revision.title,
                "window_id": revision.window_id,
                "anchor": record_id(revision.context_sequence),
                "deleted": revision.deleted,
                "has_content": revision.content.is_some(),
                "context_call": context_call("note_context", json!({
                    "id": note.id,
                    "revision": revision.revision,
                })),
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({"note": note.id, "revisions": revisions}).to_string())
}

pub(crate) async fn note_context_tool(
    state: &ContextState,
    id: &str,
    revision: Option<u64>,
    before: Option<usize>,
    after: Option<usize>,
    types: Option<Vec<String>>,
) -> Result<String> {
    validate_note_id(id)?;
    let (before, after) = normalize_around_counts(before, after)?;
    let types = parse_types(types)?;
    let events = state.events().await?;
    let notes = notes_from_events(&events);
    let note = notes.get(id).ok_or_else(|| {
        anyhow!("context note not found: {id}; use notes_list() to find a valid note ID")
    })?;
    let revision = revision
        .map(|revision| {
            note.revisions
                .iter()
                .find(|candidate| candidate.revision == revision)
                .ok_or_else(|| {
                    anyhow!(
                        "context note revision not found: {id}@{revision}; use context.note_revisions({{ id: \"{id}\" }}) to list valid revisions"
                    )
                })
        })
        .transpose()?
        .unwrap_or(
            note.revisions
                .last()
                .expect("a note has at least one revision"),
        );
    validate_anchor(&events, revision.context_sequence)?;
    let records = conversation_records(&events, &types);
    let context: Value = serde_json::from_str(&around_value(
        &records,
        revision.context_sequence,
        before,
        after,
    )?)?;
    Ok(json!({
        "note": {
            "id": note.id,
            "ref": format!("{}@{}", note.id, revision.revision),
            "title": revision.title,
            "revision": revision.revision,
            "window_id": revision.window_id,
            "anchor": record_id(revision.context_sequence),
            "deleted": revision.deleted,
        },
        "context": context,
    })
    .to_string())
}

pub(crate) async fn rollover_tool(state: &ContextState, handoff: Option<&str>) -> Result<String> {
    state.request_rollover(handoff.unwrap_or_default()).await?;
    let window_id = state.inner.session.context_window_id().await;
    Ok(json!({
        "requested": true,
        "current_window_id": window_id,
        "next_window_id": window_id.saturating_add(1),
        "starts_after": "all tool results from this response are durably recorded",
    })
    .to_string())
}

#[cfg(not(feature = "retrieval"))]
const RETRIEVAL_REQUIRED: &str = "semantic search requires the `retrieval` feature";

#[cfg(not(feature = "retrieval"))]
pub(crate) async fn index_tool(_: &ContextState, _: bool) -> Result<String> {
    bail!(RETRIEVAL_REQUIRED)
}

#[cfg(feature = "retrieval")]
pub(crate) async fn index_tool(state: &ContextState, rebuild: bool) -> Result<String> {
    let rebuild_corpus = || async {
        let events = state.events().await?;
        current_conversation_corpus(state, &events).await
    };
    let status = if rebuild {
        rebuild_live_corpus(
            rebuild_corpus,
            "context history changed repeatedly while rebuilding the index",
            CancellationToken::new(),
        )
        .await?
    } else {
        let corpus = rebuild_corpus().await?;
        index_status(corpus.spec(), corpus.catalog()).await?
    };
    let state = match status.state {
        IndexState::Missing => "missing",
        IndexState::Stale => "stale",
        IndexState::Current => "current",
    };
    Ok(json!({
        "state": state,
        "indexed_fragments": status.indexed_fragments,
        "next_call": (state != "current").then(|| context_call("reindex", json!({}))),
    })
    .to_string())
}

#[cfg(feature = "retrieval")]
const MAX_RECALL_FOR_CONTEXT: usize = 2_000;

#[cfg(test)]
mod tests {
    use super::*;
    use rig::message::Message;
    use serde_json::json;

    #[test]
    fn note_titles_are_single_line_and_bounded() {
        assert!(validate_note_title("").is_err());
        assert!(validate_note_title("two\nlines").is_err());
        assert!(validate_note_title(&"x".repeat(MAX_TITLE_CHARS + 1)).is_err());
        assert_eq!(
            validate_note_title("  Working state  ").unwrap(),
            "Working state"
        );
    }

    #[test]
    fn character_pages_return_the_next_offset() {
        let (page, next) = character_page("abcdef", Some(1), 3).unwrap();
        assert_eq!(page, "bcd");
        assert_eq!(next, Some(4));
    }

    #[tokio::test]
    async fn notes_round_trip_through_the_session_event_log() {
        let directory = tempfile::tempdir().unwrap();
        let session = Session::open_at(
            directory.path().join("sessions.db"),
            Some("notes"),
            directory.path(),
            "test",
            "model",
            crate::session::SessionContext {
                system_prompt: "system".to_string(),
            },
        )
        .await
        .unwrap();
        let state = ContextState::new(session);
        state.update_meter(
            200_000,
            10_000,
            crate::context_meter::ContextUsage {
                tokens: 10_000,
                accuracy: crate::context_meter::ContextAccuracy::Estimated,
            },
        );
        let added = notes_add_tool(&state, "Working state", "implemented the text API")
            .await
            .unwrap();
        assert!(added.contains("n001"));
        let listed = notes_list_tool(&state).await.unwrap();
        assert!(listed.contains("Working state"));
        let read = notes_read_tool(&state, "n001", None, None).await.unwrap();
        assert!(read.contains("implemented the text API"));
        notes_replace_tool(&state, "n001", "Working state", "updated")
            .await
            .unwrap();
        let read = notes_read_tool(&state, "n001", None, None).await.unwrap();
        assert!(read.contains("updated"));
        assert!(!read.contains("implemented the text API"));
        notes_delete_tool(&state, "n001").await.unwrap();
        assert!(
            notes_read_tool(&state, "n001", None, None)
                .await
                .unwrap()
                .contains("deleted")
        );
    }

    #[tokio::test]
    async fn context_queries_keep_stable_refs_pagination_and_note_anchors() {
        let directory = tempfile::tempdir().unwrap();
        let session = Session::open_at(
            directory.path().join("sessions.db"),
            Some("context-queries"),
            directory.path(),
            "test",
            "model",
            crate::session::SessionContext {
                system_prompt: "system".to_string(),
            },
        )
        .await
        .unwrap();
        session
            .append(EventKind::User {
                text: "original REQUIREMENT".to_string(),
            })
            .await
            .unwrap();
        session
            .append(EventKind::AssistantText {
                text: "first window answer".to_string(),
            })
            .await
            .unwrap();
        session
            .append(EventKind::ContextRollover {
                window_id: 2,
                tokens_before: 100,
                replacement_history: vec![Message::user("bootstrap")],
                manual: false,
            })
            .await
            .unwrap();
        session
            .append(EventKind::User {
                text: "second window request".to_string(),
            })
            .await
            .unwrap();
        session
            .append_batch(vec![
                EventKind::ToolCall {
                    call_id: "context-query".to_string(),
                    name: "code_exec".to_string(),
                    arguments: json!({"code": "text(context.search({query: \"internal context\"}))"}),
                },
                EventKind::ToolResult {
                    call_id: "context-query".to_string(),
                    name: "code_exec".to_string(),
                    output: "internal context output".to_string(),
                    failed: false,
                },
            ])
            .await
            .unwrap();
        let state = ContextState::new(session.clone());
        state.update_meter(
            200_000,
            10_000,
            ContextUsage {
                tokens: 20_000,
                accuracy: ContextAccuracy::Estimated,
            },
        );
        notes_add_tool(&state, "Working state", "durable details")
            .await
            .unwrap();

        let windows = windows_tool(&state).await.unwrap();
        assert_eq!(windows["windows"].as_array().unwrap().len(), 2);
        assert_eq!(windows["current_window"], 2);

        let users: Value =
            serde_json::from_str(&users_tool(&state, None, Some(1)).await.unwrap()).unwrap();
        assert_eq!(users["records"].as_array().unwrap().len(), 1);
        assert_eq!(users["records"][0]["text"], "second window request");
        let before = users["next_before"].as_str().unwrap();
        let older: Value =
            serde_json::from_str(&users_tool(&state, Some(before), Some(1)).await.unwrap())
                .unwrap();
        assert_eq!(older["records"][0]["text"], "original REQUIREMENT");
        assert!(older["next_call"].is_null());

        let search = search_tool(
            &state,
            &HistorySearchArgs {
                query: "requirement",
                mode: ContextSearchMode::Exact,
                window: None,
                types: None,
                before: None,
                offset: None,
                limit: Some(20),
            },
        )
        .await
        .unwrap();
        let search: Value = serde_json::from_str(&search).unwrap();
        assert_eq!(search["records"].as_array().unwrap().len(), 1);
        let anchor = search["records"][0]["ref"].as_str().unwrap();
        assert!(anchor.starts_with('r'));

        #[cfg(not(feature = "retrieval"))]
        for mode in [ContextSearchMode::Semantic, ContextSearchMode::Hybrid] {
            let args = HistorySearchArgs {
                query: "requirement",
                mode,
                window: None,
                types: None,
                before: None,
                offset: None,
                limit: None,
            };
            assert!(
                search_tool(&state, &args)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("retrieval")
            );
        }
        #[cfg(not(feature = "retrieval"))]
        for rebuild in [false, true] {
            assert!(
                index_tool(&state, rebuild)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("retrieval")
            );
        }

        let context_result = search_tool(
            &state,
            &HistorySearchArgs {
                query: "internal context output",
                mode: ContextSearchMode::Exact,
                window: None,
                types: None,
                before: None,
                offset: None,
                limit: Some(20),
            },
        )
        .await
        .unwrap();
        let context_result: Value = serde_json::from_str(&context_result).unwrap();
        let context_records = context_result["records"].as_array().unwrap();
        assert_eq!(context_records.len(), 1);
        assert_eq!(context_records[0]["text"], "internal context output");
        let internal_ref = context_records[0]["ref"].as_str().unwrap();
        let internal_record: Value =
            serde_json::from_str(&record_tool(&state, internal_ref, None, None).await.unwrap())
                .unwrap();
        assert_eq!(internal_record["text"], "internal context output");

        let context_call = search_tool(
            &state,
            &HistorySearchArgs {
                query: "context.search",
                mode: ContextSearchMode::Exact,
                window: None,
                types: None,
                before: None,
                offset: None,
                limit: Some(20),
            },
        )
        .await
        .unwrap();
        let context_call: Value = serde_json::from_str(&context_call).unwrap();
        assert_eq!(context_call["records"].as_array().unwrap().len(), 1);
        assert!(
            context_call["records"][0]["text"]
                .as_str()
                .unwrap()
                .contains("internal context")
        );

        let around: Value = serde_json::from_str(
            &around_tool(&state, anchor, Some(1), Some(1), None)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(around["records"].as_array().unwrap().len() >= 2);
        let record: Value =
            serde_json::from_str(&record_tool(&state, anchor, None, None).await.unwrap()).unwrap();
        assert_eq!(record["text"], "original REQUIREMENT");

        let revisions: Value =
            serde_json::from_str(&note_revisions_tool(&state, "n001").await.unwrap()).unwrap();
        assert_eq!(revisions["revisions"][0]["ref"], "n001@1");
        assert!(
            revisions["revisions"][0]["context_call"]
                .as_str()
                .unwrap()
                .contains("context.note_context")
        );
        let note_context: Value = serde_json::from_str(
            &note_context_tool(&state, "n001", None, Some(1), Some(1), None)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(note_context["note"]["id"], "n001");
        assert!(note_context["context"]["records"].is_array());

        let requested: Value =
            serde_json::from_str(&rollover_tool(&state, Some("continue")).await.unwrap()).unwrap();
        assert_eq!(requested["requested"], true);
        assert!(
            requested["starts_after"]
                .as_str()
                .unwrap()
                .contains("durably recorded")
        );
        let expected = crate::context_block::encode_handoff("continue");
        assert_eq!(
            state.take_rollover_request().await.as_deref(),
            Some(expected.as_str())
        );
        assert!(state.take_rollover_request().await.is_none());
        assert!(
            rollover_tool(&state, Some(&"x".repeat(20_000)))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn rollover_handoff_budget_uses_the_encoded_payload() {
        let directory = tempfile::tempdir().unwrap();
        let session = Session::open_at(
            directory.path().join("sessions.db"),
            Some("rollover-budget"),
            directory.path(),
            "test",
            "model",
            crate::session::SessionContext {
                system_prompt: "system".to_string(),
            },
        )
        .await
        .unwrap();
        let state = ContextState::new(session);

        let error = state
            .request_rollover(&"&".repeat(14_336))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exceeds"));
        assert!(state.take_rollover_request().await.is_none());
        assert!(state.request_rollover(&"&".repeat(2_867)).await.is_err());

        let accepted = "  a & b  ";
        state.request_rollover(accepted).await.unwrap();
        let pending = state.take_rollover_request().await.unwrap();
        assert_eq!(pending, "\"a &amp; b\"");
        assert_eq!(pending, crate::context_block::encode_handoff(accepted));
        assert!(!pending.contains("&amp;amp;"));

        state.request_rollover(" \n").await.unwrap();
        assert_eq!(state.take_rollover_request().await.unwrap(), "");

        state.request_rollover(&"&".repeat(2_866)).await.unwrap();
        assert!(state.take_rollover_request().await.is_some());
    }

    #[test]
    fn user_search_continuation_uses_only_user_search_arguments() {
        let args = HistorySearchArgs {
            query: "request",
            mode: ContextSearchMode::Exact,
            window: None,
            types: None,
            before: None,
            offset: None,
            limit: Some(20),
        };
        let arguments = search_arguments(&args, None, Some(2), None, 20);
        assert_eq!(arguments["query"], "request");
        assert_eq!(arguments["before"], "r2");
        assert!(arguments.get("types").is_none());
        assert!(arguments.get("window").is_none());
    }

    #[test]
    fn note_summary_uses_the_stable_id_and_anchor() {
        let note = NoteRecord {
            id: "n001".to_string(),
            title: "Working state".to_string(),
            revision: 2,
            content: Some(json!({"ok": true}).to_string()),
            window_id: 1,
            context_sequence: 42,
            deleted: false,
            revisions: Vec::new(),
        };
        let line = note.summary_line();
        assert!(line.contains("n001"));
        assert!(line.contains("anchor=r42"));
        assert!(line.contains("revision=2"));
    }
}
