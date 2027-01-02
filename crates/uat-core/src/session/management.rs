use super::{
    EventKind, MAX_EVENT_PAGE, SESSION_DATABASE_BUSY_TIMEOUT, SessionEvent, ThinkingLevel,
    execute_one, normalize_collaboration_name, payload_kind, sql_conversion_failure,
    stored_event_from_row, upsert_collaboration_identity, validate_collaboration_name,
    validate_session_id, with_immediate_transaction,
};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::fs;
use tokio_rusqlite::{
    Connection,
    rusqlite::{
        Error as SqliteError, OpenFlags, OptionalExtension, Transaction, params, params_from_iter,
    },
};

const SDK_DATABASE_FILE: &str = "sessions.db";
/// Maximum Unicode scalar count of `ManagedSessionSummary::preview`, truncated in SQL.
pub const MANAGEMENT_PREVIEW_MAX_CHARS: usize = 200;

/// Persisted summary of one SDK-owned root session. Binding payloads from
/// `session_private_records` are never exposed; `owner` is only the matching key.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManagedSessionSummary {
    pub id: String,
    pub owner: String,
    pub name: Option<String>,
    pub updated_at: DateTime<Utc>,
    pub provider: String,
    pub model: String,
    pub thinking: ThinkingLevel,
    pub preview: String,
    pub archived: bool,
}

/// One forward-only page of persisted events for an exact session ID.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManagedEventPage {
    pub events: Vec<SessionEvent>,
    pub next_after: Option<u64>,
    pub has_more: bool,
}

/// Offline SDK session management over `<data_dir>/sessions.db`.
///
/// The caller holds the exclusive data-directory lock for this manager's
/// lifetime; this type never locks the directory itself. It never builds an
/// `AgentHost`, resolves model credentials, resumes pending inputs, or runs tasks.
/// List, get, and history methods use `SQLITE_OPEN_READ_ONLY` connections with
/// `PRAGMA query_only = ON` and never create files, directories, or schema rows.
pub struct OfflineSessionManager {
    database_path: PathBuf,
}

impl std::fmt::Debug for OfflineSessionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OfflineSessionManager")
            .field("database_path", &self.database_path)
            .finish()
    }
}

impl OfflineSessionManager {
    /// Open management over the SDK store at `<data_dir>/sessions.db`.
    pub fn for_data_directory(data_directory: impl Into<PathBuf>) -> Self {
        Self {
            database_path: data_directory.into().join(SDK_DATABASE_FILE),
        }
    }

    /// Open management over an explicit SDK `sessions.db` file path.
    pub fn from_database_path(database_path: impl Into<PathBuf>) -> Self {
        Self {
            database_path: database_path.into(),
        }
    }

    pub fn database_path(&self) -> &Path {
        &self.database_path
    }

    /// List persisted root sessions for `project_directory` whose private records
    /// contain at least one owner from `allowed_owners`, ordered `updated_at DESC,
    /// id DESC`. `owner` reports the first matching key in `allowed_owners`
    /// preference order; private payloads are never selected or returned.
    pub async fn list(
        &self,
        project_directory: &Path,
        allowed_owners: &[impl AsRef<str>],
    ) -> Result<Vec<ManagedSessionSummary>> {
        let owners = validate_allowed_owners(allowed_owners)?;
        let project = project_key(project_directory)?;
        let connection = self.open_readonly().await?;
        connection
            .call(move |db| -> SqlResult<_> {
                ensure_store_tables(db)?;
                query_summaries(db, &project, None, &owners)
            })
            .await
            .context("cannot list managed sessions read-only")
    }

    /// Read one exact session ID in `project_directory` and `allowed_owners`.
    /// Returns `Ok(None)` for unknown IDs, prefixes, cross-project IDs, or IDs
    /// without an allowed owner record; rejects `"latest"` with `Err`.
    pub async fn get(
        &self,
        project_directory: &Path,
        id: &str,
        allowed_owners: &[impl AsRef<str>],
    ) -> Result<Option<ManagedSessionSummary>> {
        validate_exact_id(id)?;
        let owners = validate_allowed_owners(allowed_owners)?;
        let project = project_key(project_directory)?;
        let id = id.to_string();
        let connection = self.open_readonly().await?;
        connection
            .call(move |db| -> SqlResult<_> {
                ensure_store_tables(db)?;
                Ok(query_summaries(db, &project, Some(&id), &owners)?.pop())
            })
            .await
            .context("cannot read managed session read-only")
    }

    /// Read one page of persisted events for an exact session ID in project and
    /// owner scope. `after` is the exclusive last-seen sequence (`None` starts at
    /// the first event, including sequence 0). `limit` must be `1..=512`.
    pub async fn history_page(
        &self,
        project_directory: &Path,
        id: &str,
        allowed_owners: &[impl AsRef<str>],
        after: Option<u64>,
        limit: usize,
    ) -> Result<Option<ManagedEventPage>> {
        validate_exact_id(id)?;
        let owners = validate_allowed_owners(allowed_owners)?;
        if limit == 0 || limit > MAX_EVENT_PAGE {
            bail!("history page limit must be between 1 and {MAX_EVENT_PAGE}");
        }
        let project = project_key(project_directory)?;
        let id = id.to_string();
        let connection = self.open_readonly().await?;
        connection
            .call(move |db| -> SqlResult<_> {
                ensure_store_tables(db)?;
                if !session_in_scope(db, &project, &id, &owners)? {
                    return Ok(None);
                }
                let after_sequence = match after {
                    None => -1,
                    Some(value) => match i64::try_from(value) {
                        Ok(value) => value,
                        Err(_) => {
                            return Ok(Some(ManagedEventPage {
                                events: Vec::new(),
                                next_after: None,
                                has_more: false,
                            }));
                        }
                    },
                };
                let fetch = limit + 1;
                let mut statement = db.prepare(
                    "SELECT sequence, at, payload_json FROM events
                     WHERE session_id = ? AND sequence > ? ORDER BY sequence LIMIT ?",
                )?;
                let rows = statement.query_map(
                    params![id, after_sequence, fetch as i64],
                    stored_event_from_row,
                )?;
                let mut events = Vec::with_capacity(limit);
                for row in rows {
                    events.push(row?);
                }
                let has_more = events.len() > limit;
                if has_more {
                    events.truncate(limit);
                }
                let next_after = if has_more {
                    events.last().map(|event| event.sequence)
                } else {
                    None
                };
                Ok(Some(ManagedEventPage {
                    events,
                    next_after,
                    has_more,
                }))
            })
            .await
            .context("cannot read managed session history read-only")
    }

    /// Create an independent root from a complete prefix of a bound session.
    /// The caller supplies only owners whose binding is valid on a new root.
    pub async fn fork(
        &self,
        project_directory: &Path,
        id: &str,
        allowed_owners: &[impl AsRef<str>],
        through: u64,
    ) -> Result<Option<String>> {
        use crate::runtime::tasks::TASK_SESSION_MARKER;
        validate_exact_id(id)?;
        let owners = validate_allowed_owners(allowed_owners)?;
        let project = project_key(project_directory)?;
        let id = id.to_owned();
        let through = i64::try_from(through)?;
        let connection = self.open_writable().await?;
        connection
            .call(move |db| {
                with_immediate_transaction(db, |tx| {
                    let Some((_, head)) = load_scoped_archive_state(&tx, &project, &id, &owners)?
                    else {
                        return Ok(None);
                    };
                    if through < 1 || through > head {
                        return Ok(None);
                    }
                    let mut records = tx.prepare(
                    "SELECT owner, payload_json FROM session_private_records WHERE session_id=?1",
                )?.query_map([&id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                    .collect::<SqlResult<Vec<_>>>()?;
                    records.retain(|(owner, _)| {
                        owner == TASK_SESSION_MARKER || owners.contains(owner)
                    });
                    if records
                        .iter()
                        .filter(|(owner, _)| owner != TASK_SESSION_MARKER)
                        .count()
                        != 1
                    {
                        return Ok(None);
                    }
                    let Some(spec) = fork_spec(&tx, &id, through)? else {
                        return Ok(None);
                    };
                    let new_id = super::new_session_id();
                    records.push((
                        "uat-core/fork/v1".into(),
                        serde_json::json!({
                            "session_id":id, "through":through.to_string()
                        })
                        .to_string(),
                    ));
                    super::insert_prepared_session(
                        &tx,
                        &new_id,
                        &Utc::now().to_rfc3339(),
                        &project,
                        &spec,
                        through,
                        &[],
                        &records,
                        false,
                    )?;
                    let copied = tx.execute(
                        "INSERT INTO events (session_id, sequence, at, kind, payload_json)
                     SELECT ?1, sequence, at, kind, payload_json FROM events
                     WHERE session_id=?2 AND sequence<=?3 ORDER BY sequence",
                        params![new_id, id, through],
                    )?;
                    if copied as u64 != through as u64 + 1 {
                        return Err(SqliteError::StatementChangedRows(copied));
                    }
                    tx.commit()?;
                    Ok(Some(new_id))
                })
            })
            .await
            .context("cannot fork managed session")
    }

    /// Assign a collaboration name using the same validation, normalization, and
    /// non-archived project-session uniqueness rules (case-insensitive normalized
    /// name or session-ID collision -> `name 2`, `name 3`, ...) as online
    /// `AgentHost` naming. Returns the stored name, or `Ok(None)` if the exact ID
    /// is not in project and owner scope. Does not bump `sessions.updated_at`.
    /// The identity upsert must change exactly one row: a write ignored by a
    /// trigger (`RAISE(IGNORE)`) fails with `Err` and rolls back the transaction.
    pub async fn rename(
        &self,
        project_directory: &Path,
        id: &str,
        allowed_owners: &[impl AsRef<str>],
        requested_name: &str,
    ) -> Result<Option<String>> {
        validate_exact_id(id)?;
        let owners = validate_allowed_owners(allowed_owners)?;
        let requested = validate_collaboration_name(requested_name)?;
        let project = project_key(project_directory)?;
        let id = id.to_string();
        let connection = self.open_writable().await?;
        connection
            .call(move |db| {
                with_immediate_transaction(db, |transaction| {
                    if !session_in_scope_tx(&transaction, &project, &id, &owners)? {
                        return Ok(None);
                    }
                    let others = other_project_identities(&transaction, &project, &id)?;
                    let validated = unique_collaboration_candidate(&others, &requested)?;
                    let normalized = normalize_collaboration_name(&validated);
                    let now_text = Utc::now().to_rfc3339();
                    upsert_collaboration_identity(
                        &transaction,
                        &id,
                        &validated,
                        &normalized,
                        &now_text,
                    )?;
                    transaction.commit()?;
                    Ok(Some(validated))
                })
            })
            .await
            .context("cannot rename managed session")
    }

    /// Archive or unarchive one exact session in project and owner scope by
    /// appending a `SessionArchived` event in one `IMMEDIATE` transaction, like
    /// `Session::set_archived`. Never resumes pending inputs or runs tasks.
    /// Unarchiving also ensures the restored session's collaboration name is
    /// unique among non-archived project sessions in that same transaction
    /// (suffixing the restored session's own name, never another session's);
    /// an ignored or failed identity write rolls back the entire restore.
    /// Returns `Ok(Some(current_archived))`, or `Ok(None)` when out of scope.
    pub async fn set_archived(
        &self,
        project_directory: &Path,
        id: &str,
        allowed_owners: &[impl AsRef<str>],
        archived: bool,
    ) -> Result<Option<bool>> {
        validate_exact_id(id)?;
        let owners = validate_allowed_owners(allowed_owners)?;
        let project = project_key(project_directory)?;
        let id = id.to_string();
        let connection = self.open_writable().await?;
        connection
            .call(move |db| {
                with_immediate_transaction(db, |transaction| {
                    let current = load_scoped_archive_state(&transaction, &project, &id, &owners)?;
                    let Some((current_archived, head_sequence)) = current else {
                        return Ok(None);
                    };
                    if current_archived == archived {
                        return Ok(Some(archived));
                    }
                    let at = Utc::now();
                    let at_text = at.to_rfc3339();
                    let sequence = head_sequence.saturating_add(1);
                    let kind = EventKind::SessionArchived { archived };
                    let payload_json = serde_json::to_string(&kind)
                        .map_err(|error| SqliteError::ToSqlConversionFailure(Box::new(error)))?;
                    execute_one(
                        &transaction,
                        "INSERT INTO events (session_id, sequence, at, kind, payload_json)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![id, sequence, at_text, payload_kind(&kind), payload_json],
                    )?;
                    execute_one(
                        &transaction,
                        "UPDATE sessions
                         SET updated_at = ?2, head_sequence = ?3, archived = ?4
                         WHERE id = ?1",
                        params![id, at_text, sequence, archived],
                    )?;
                    if !archived {
                        let current_name: Option<String> = transaction
                            .query_row(
                                "SELECT name FROM collaboration_identities WHERE session_id = ?1",
                                params![id],
                                |row| row.get(0),
                            )
                            .optional()?;
                        if let Some(current_name) = current_name {
                            let others = other_project_identities(&transaction, &project, &id)?;
                            let validated = unique_collaboration_candidate(&others, &current_name)?;
                            if validated != current_name {
                                let normalized = normalize_collaboration_name(&validated);
                                upsert_collaboration_identity(
                                    &transaction,
                                    &id,
                                    &validated,
                                    &normalized,
                                    &at_text,
                                )?;
                            }
                        }
                    }
                    transaction.commit()?;
                    Ok(Some(archived))
                })
            })
            .await
            .context("cannot set managed session archived state")
    }

    async fn open_readonly(&self) -> Result<Connection> {
        ensure_existing_regular_file(&self.database_path).await?;
        let connection = Connection::open_with_flags(
            &self.database_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .await
        .with_context(|| {
            format!(
                "cannot open session database read-only: {}",
                self.database_path.display()
            )
        })?;
        connection
            .call(|db| -> SqlResult<()> {
                db.busy_timeout(SESSION_DATABASE_BUSY_TIMEOUT)?;
                db.execute_batch("PRAGMA query_only = ON;")?;
                Ok(())
            })
            .await
            .context("cannot configure read-only session connection")?;
        Ok(connection)
    }

    async fn open_writable(&self) -> Result<Connection> {
        ensure_existing_regular_file(&self.database_path).await?;
        let connection = Connection::open_with_flags(
            &self.database_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .await
        .with_context(|| {
            format!(
                "cannot open session database read-write: {}",
                self.database_path.display()
            )
        })?;
        connection
            .call(|db| {
                db.busy_timeout(SESSION_DATABASE_BUSY_TIMEOUT)?;
                db.execute_batch("PRAGMA foreign_keys = ON;")?;
                ensure_store_tables(db)
            })
            .await
            .context("cannot validate session database schema")?;
        Ok(connection)
    }
}

type SqlResult<T> = std::result::Result<T, SqliteError>;

fn fork_spec(
    tx: &Transaction<'_>,
    id: &str,
    through: i64,
) -> SqlResult<Option<crate::types::AgentSpec>> {
    use rig::message::{AssistantContent, Message, UserContent};
    use std::collections::HashSet;
    let mut query = tx.prepare(
        "SELECT sequence, at, payload_json FROM events WHERE session_id=?1 AND sequence<=?2 ORDER BY sequence",
    )?;
    let mut spec = None;
    let mut context = false;
    let mut calls = HashSet::new();
    let mut visible = HashSet::new();
    for (index, row) in query
        .query_map(params![id, through], stored_event_from_row)?
        .enumerate()
    {
        let event = row?;
        if event.sequence != index as u64 {
            return Ok(None);
        }
        let last = event.sequence == through as u64;
        match event.kind {
            EventKind::SessionCreated { spec: root }
                if index == 0 && root.parent_session_id.is_none() =>
            {
                spec = Some(root)
            }
            EventKind::SessionContext { .. } if index == 1 => context = true,
            EventKind::TurnFinished if calls.is_empty() && visible.is_empty() && context => (),
            EventKind::SessionCreated { .. }
            | EventKind::SessionContext { .. }
            | EventKind::AgentSpecUpdated { .. }
            | EventKind::TurnFinished => return Ok(None),
            _ if last => return Ok(None),
            EventKind::ToolCall { call_id, name, .. } => {
                if !visible.insert((call_id, name)) {
                    return Ok(None);
                }
            }
            EventKind::ToolResult { call_id, name, .. } => {
                if !visible.remove(&(call_id, name)) {
                    return Ok(None);
                }
            }
            EventKind::ModelMessage {
                message: Message::Assistant { content, .. },
            } => {
                for item in content {
                    if let AssistantContent::ToolCall(call) = item
                        && !calls.insert((call.id.to_string(), call.function.name))
                    {
                        return Ok(None);
                    }
                }
            }
            EventKind::ModelMessage {
                message: Message::User { content },
            } => {
                for item in content {
                    if let UserContent::ToolResult(result) = item
                        && !calls.remove(&(result.call.to_string(), result.name))
                    {
                        return Ok(None);
                    }
                }
            }
            _ => (),
        }
        if last {
            return Ok(spec);
        }
    }
    Ok(None)
}

async fn ensure_existing_regular_file(path: &Path) -> Result<()> {
    let metadata = fs::metadata(path)
        .await
        .with_context(|| format!("session database does not exist: {}", path.display()))?;
    if !metadata.is_file() {
        bail!("session database is not a regular file: {}", path.display());
    }
    Ok(())
}

fn ensure_store_tables(db: &tokio_rusqlite::rusqlite::Connection) -> SqlResult<()> {
    let count: i64 = db.query_row(
        "SELECT count(*) FROM sqlite_master
         WHERE type = 'table' AND name IN
         ('sessions', 'events', 'session_private_records', 'collaboration_identities')",
        [],
        |row| row.get(0),
    )?;
    if count != 4 {
        return Err(SqliteError::InvalidQuery);
    }
    Ok(())
}

fn validate_exact_id(id: &str) -> Result<()> {
    if id == "latest" {
        bail!("offline session management requires an exact session ID, not latest");
    }
    validate_session_id(id)
}

fn validate_allowed_owners(allowed_owners: &[impl AsRef<str>]) -> Result<Vec<String>> {
    if allowed_owners.is_empty() {
        bail!("allowed session owner set must not be empty");
    }
    let mut owners: Vec<String> = Vec::with_capacity(allowed_owners.len());
    for owner in allowed_owners {
        let value = owner.as_ref();
        if value.is_empty() || value.trim() != value {
            bail!("session owner marker must be non-empty and trimmed");
        }
        if !owners.iter().any(|existing| existing == value) {
            owners.push(value.to_string());
        }
    }
    Ok(owners)
}

fn project_key(project_directory: &Path) -> Result<String> {
    Ok(super::canonical_project(project_directory)?.1)
}

fn unique_collaboration_candidate(
    others: &[(String, Option<String>)],
    requested: &str,
) -> SqlResult<String> {
    let base = validate_collaboration_name(requested)
        .map_err(|error| SqliteError::InvalidParameterName(error.to_string()))?;
    let mut suffix = 1_u64;
    loop {
        let candidate = if suffix == 1 {
            base.clone()
        } else {
            format!("{base} {suffix}")
        };
        let validated = validate_collaboration_name(&candidate)
            .map_err(|error| SqliteError::InvalidParameterName(error.to_string()))?;
        let normalized = normalize_collaboration_name(&validated);
        let conflict = others.iter().any(|(other_id, other_name)| {
            other_id.eq_ignore_ascii_case(&normalized)
                || other_name
                    .as_deref()
                    .is_some_and(|name| normalize_collaboration_name(name) == normalized)
        });
        if !conflict {
            return Ok(validated);
        }
        suffix = suffix.saturating_add(1);
    }
}

fn owner_placeholders(owners: &[String]) -> String {
    let mut placeholders = String::new();
    for _ in owners {
        if !placeholders.is_empty() {
            placeholders.push_str(", ");
        }
        placeholders.push('?');
    }
    placeholders
}

fn scoped_where(
    project: &str,
    id: Option<&str>,
    owners: &[String],
    params: &mut Vec<String>,
) -> String {
    params.push(project.to_string());
    let mut where_sql = String::from("s.cwd = ? AND s.depth = 1");
    if let Some(id) = id {
        params.push(id.to_string());
        where_sql.push_str(" AND s.id = ?");
    }
    let placeholders = owner_placeholders(owners);
    for owner in owners {
        params.push(owner.clone());
    }
    where_sql.push_str(&format!(
        " AND EXISTS (SELECT 1 FROM session_private_records r
          WHERE r.session_id = s.id AND r.owner IN ({placeholders}))"
    ));
    where_sql
}

fn session_in_scope(
    db: &tokio_rusqlite::rusqlite::Connection,
    project: &str,
    id: &str,
    owners: &[String],
) -> SqlResult<bool> {
    let mut values = Vec::new();
    let where_sql = scoped_where(project, Some(id), owners, &mut values);
    let sql = format!("SELECT 1 FROM sessions s WHERE {where_sql}");
    Ok(db
        .query_row(&sql, params_from_iter(values.iter()), |_| Ok(()))
        .optional()?
        .is_some())
}

fn session_in_scope_tx(
    transaction: &Transaction<'_>,
    project: &str,
    id: &str,
    owners: &[String],
) -> SqlResult<bool> {
    let mut values = Vec::new();
    let where_sql = scoped_where(project, Some(id), owners, &mut values);
    let sql = format!("SELECT 1 FROM sessions s WHERE {where_sql}");
    Ok(transaction
        .query_row(&sql, params_from_iter(values.iter()), |_| Ok(()))
        .optional()?
        .is_some())
}

fn load_scoped_archive_state(
    transaction: &Transaction<'_>,
    project: &str,
    id: &str,
    owners: &[String],
) -> SqlResult<Option<(bool, i64)>> {
    let mut values = Vec::new();
    let where_sql = scoped_where(project, Some(id), owners, &mut values);
    let sql = format!("SELECT s.archived, s.head_sequence FROM sessions s WHERE {where_sql}");
    transaction
        .query_row(&sql, params_from_iter(values.iter()), |row| {
            Ok((row.get::<_, bool>(0)?, row.get::<_, i64>(1)?))
        })
        .optional()
}

fn other_project_identities(
    transaction: &Transaction<'_>,
    project: &str,
    exclude_id: &str,
) -> SqlResult<Vec<(String, Option<String>)>> {
    let mut statement = transaction.prepare(
        "SELECT s.id, c.name FROM sessions s
         LEFT JOIN collaboration_identities c ON c.session_id = s.id
         WHERE s.cwd = ?1 AND s.depth = 1 AND s.archived = 0 AND s.id != ?2",
    )?;
    let rows = statement.query_map(params![project, exclude_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut others = Vec::new();
    for row in rows {
        others.push(row?);
    }
    Ok(others)
}

fn query_summaries(
    db: &tokio_rusqlite::rusqlite::Connection,
    project: &str,
    id: Option<&str>,
    owners: &[String],
) -> SqlResult<Vec<ManagedSessionSummary>> {
    let mut values = Vec::new();
    let where_sql = scoped_where(project, id, owners, &mut values);
    let sql = format!(
        "SELECT s.id, s.updated_at, s.provider, s.model, s.thinking, s.archived,
                (SELECT substr(json_extract(payload_json, '$.text'), 1, {preview_max})
                 FROM events
                 WHERE events.session_id = s.id AND kind = 'user'
                 ORDER BY sequence DESC LIMIT 1),
                c.name
         FROM sessions s
         LEFT JOIN collaboration_identities c ON c.session_id = s.id
         WHERE {where_sql}
         ORDER BY s.updated_at DESC, s.id DESC",
        preview_max = MANAGEMENT_PREVIEW_MAX_CHARS,
    );
    let mut statement = db.prepare(&sql)?;
    let mapped = statement.query_map(params_from_iter(values.iter()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, bool>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, Option<String>>(7)?,
        ))
    })?;
    let mut rows = Vec::new();
    for row in mapped {
        rows.push(row?);
    }
    let mut owner_stmt = db.prepare(&format!(
        "SELECT r.owner FROM session_private_records r
         WHERE r.session_id = ?1 AND r.owner IN ({})",
        owner_placeholders(owners)
    ))?;
    let mut summaries = Vec::with_capacity(rows.len());
    for (sid, updated_at, provider, model, thinking, archived, payload, name) in rows {
        let mut owner_params: Vec<String> = Vec::with_capacity(owners.len() + 1);
        owner_params.push(sid.clone());
        owner_params.extend(owners.iter().cloned());
        let matched: Vec<String> = owner_stmt
            .query_map(params_from_iter(owner_params.iter()), |row| row.get(0))?
            .collect::<SqlResult<Vec<String>>>()?;
        let Some(owner) = owners
            .iter()
            .find(|want| matched.iter().any(|m| m == *want))
            .cloned()
        else {
            continue;
        };
        let preview = payload.unwrap_or_else(|| "empty session".to_string());
        let updated_at = DateTime::parse_from_rfc3339(&updated_at)
            .map(|value| value.with_timezone(&Utc))
            .map_err(|error| {
                sql_conversion_failure(1, tokio_rusqlite::rusqlite::types::Type::Text, error)
            })?;
        summaries.push(ManagedSessionSummary {
            id: sid,
            owner,
            name,
            updated_at,
            provider,
            model,
            thinking: thinking.parse().unwrap_or_default(),
            preview,
            archived,
        });
    }
    Ok(summaries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentHost, AgentPrompt, AgentSpec, SubmitKind};
    use crate::model::{ModelBackend, ModelDelta, ModelRequest, ModelResponse};
    use crate::runtime::{TaskOptions, TaskState, TurnOutcome};
    use crate::session::Session;
    use async_trait::async_trait;
    use rig::completion::FinishReason;
    use rig::message::{AssistantContent, Message, ToolCall, ToolCallId, ToolFunction};
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SDK_OWNERS: [&str; 3] = ["uat-ffi/2", "uat-ffi/3", "uat-ffi/3/queue"];
    const QUEUE_OWNER: &str = "uat-ffi/3/queue";

    struct StubBackend {
        calls: AtomicUsize,
        responses: std::sync::Mutex<VecDeque<String>>,
    }

    #[async_trait]
    impl ModelBackend for StubBackend {
        async fn complete(
            &self,
            _request: ModelRequest,
            _deltas: mpsc::UnboundedSender<ModelDelta>,
        ) -> Result<ModelResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let text = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| "stub answer".to_string());
            Ok(ModelResponse {
                content: vec![AssistantContent::text(text)],
                usage: None,
                context_tokens: None,
                finish_reason: Some(FinishReason::Stop),
            })
        }
    }

    use tokio::sync::mpsc;

    async fn test_host(
        project: &Path,
        data: &Path,
        answers: &[&str],
    ) -> (AgentHost, AgentSpec, Arc<StubBackend>) {
        let backend = Arc::new(StubBackend {
            calls: AtomicUsize::new(0),
            responses: std::sync::Mutex::new(answers.iter().map(|s| (*s).to_string()).collect()),
        });
        let host = AgentHost::builder()
            .working_directory(project)
            .data_directory(data)
            .builtin_plugins(false)
            .local_tools_only(true)
            .model_backend(backend.clone(), Default::default())
            .build()
            .await
            .unwrap();
        let spec = AgentSpec::root("fake", "fake-model", Default::default(), project);
        (host, spec, backend)
    }

    async fn drain_close() {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    }

    fn dir_files(dir: &Path) -> BTreeMap<String, (u64, std::time::SystemTime, Vec<u8>)> {
        use sha2::{Digest, Sha256};
        let mut map = BTreeMap::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with("-shm") || name.ends_with("-wal") {
                    continue;
                }
                let bytes = std::fs::read(entry.path()).unwrap();
                let meta = entry.metadata().unwrap();
                let len = bytes.len() as u64;
                let digest = Sha256::digest(&bytes).to_vec();
                map.insert(name, (len, meta.modified().unwrap(), digest));
            }
        }
        map
    }

    async fn wait_store_quiescent(dir: &Path) {
        let mut prev = dir_files(dir);
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let next = dir_files(dir);
            if next == prev {
                return;
            }
            prev = next;
        }
        panic!("session store did not become quiescent after host close");
    }

    async fn logical_dump(db_path: &Path) -> String {
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .await
        .unwrap();
        conn.call(|db| -> SqlResult<String> {
            use tokio_rusqlite::rusqlite::types::Value;
            let mut out = String::new();
            for (label, sql, width) in [
                ("sessions", "SELECT id, updated_at, head_sequence, archived, draft FROM sessions ORDER BY id", 5),
                ("events", "SELECT session_id, sequence, kind, payload_json FROM events ORDER BY session_id, sequence", 4),
                ("private", "SELECT session_id, owner, payload_json FROM session_private_records ORDER BY session_id, owner", 3),
                ("names", "SELECT session_id, name, normalized_name FROM collaboration_identities ORDER BY session_id", 3),
                ("pending", "SELECT id, session_id, kind, text FROM pending_inputs ORDER BY id", 4),
                ("tasks", "SELECT session_id, input_id, state, COALESCE(reason, '') FROM task_records ORDER BY session_id, input_id", 4),
                ("resume", "SELECT session_id, version, through_sequence FROM session_resume_index ORDER BY session_id", 3),
            ] {
                let mut stmt = db.prepare(sql)?;
                let mut rows = stmt.query([])?;
                out.push_str(label);
                while let Some(row) = rows.next()? {
                    out.push('[');
                    for i in 0..width {
                        let v: Value = row.get(i)?;
                        out.push_str(&format!("{v:?},"));
                    }
                    out.push(']');
                }
                out.push('\n');
            }
            Ok(out)
        })
        .await
        .unwrap()
    }

    fn binding(tag: &str) -> Value {
        json!({"endpoint_sha256": tag, "tag": tag})
    }

    struct Seeded {
        dir: tempfile::TempDir,
        p1: PathBuf,
        p2: PathBuf,
        data: PathBuf,
        sdk3: String,
        sdk2: String,
        sdkq: String,
        other_owner: String,
        plain: String,
        cross_project: String,
        task_spec: AgentSpec,
    }

    async fn seed_store() -> Seeded {
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("project-one");
        let p2 = dir.path().join("project-two");
        let data = dir.path().join("sdk-data");
        std::fs::create_dir_all(&p1).unwrap();
        std::fs::create_dir_all(&p2).unwrap();
        std::fs::create_dir_all(&data).unwrap();

        let (host1, spec, backend) = test_host(
            &p1,
            &data,
            &[
                "answer one",
                "task one answer",
                "answer two",
                "plain answer",
            ],
        )
        .await;

        let h_sdk3 = host1
            .open_bound_root(None, spec.clone(), "uat-ffi/3", binding("s3"))
            .await
            .unwrap();
        assert_eq!(
            h_sdk3
                .settle_turn("hello one", Default::default())
                .await
                .unwrap()
                .outcome,
            TurnOutcome::Completed
        );
        let sdk3 = h_sdk3.session_id().to_string();

        let h_task = host1
            .open_task_root(None, spec.clone(), QUEUE_OWNER, binding("q"))
            .await
            .unwrap();
        let task_spec = h_task.services().runtime.session().spec().await;
        let runtime_q = h_task.services().runtime.clone();
        let receipt = runtime_q
            .submit_task(
                AgentPrompt::text("first task"),
                SubmitKind::Prompt,
                TaskOptions::default(),
            )
            .await
            .unwrap();
        let done_q = runtime_q
            .wait_for_task(receipt.input_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done_q.state, TaskState::Completed);
        assert_eq!(done_q.text.as_deref(), Some("task one answer"));
        let sdkq = h_task.session_id().to_string();

        let h_sdk2 = host1
            .open_bound_root(None, spec.clone(), "uat-ffi/2", binding("s2"))
            .await
            .unwrap();
        assert_eq!(
            h_sdk2
                .settle_turn("second owner", Default::default())
                .await
                .unwrap()
                .outcome,
            TurnOutcome::Completed
        );
        let sdk2 = h_sdk2.session_id().to_string();

        let h_other = host1
            .open_bound_root(None, spec.clone(), "other-app", binding("other"))
            .await
            .unwrap();
        h_other
            .services()
            .runtime
            .session()
            .set_collaboration_name("NonSDK Keeper")
            .await
            .unwrap();
        let other_owner = h_other.session_id().to_string();

        let h_plain = host1.open_root(None, spec.clone()).await.unwrap();
        assert_eq!(
            h_plain
                .settle_turn("plain answer", Default::default())
                .await
                .unwrap()
                .outcome,
            TurnOutcome::Completed
        );
        let plain = h_plain.session_id().to_string();

        h_sdk3.close().await;
        h_task.close().await;
        h_sdk2.close().await;
        h_other.close().await;
        h_plain.close().await;
        drop(host1);
        drain_close().await;

        let (host2, spec2, _) = test_host(&p2, &data, &["cross answer"]).await;
        let h_cross = host2
            .open_bound_root(None, spec2, "uat-ffi/3", binding("cross"))
            .await
            .unwrap();
        h_cross
            .settle_turn("cross project prompt", Default::default())
            .await
            .unwrap();
        let cross_project = h_cross.session_id().to_string();
        h_cross.close().await;
        drop(host2);
        drain_close().await;

        assert!(data.join("sessions.db").is_file());
        assert_eq!(
            backend.calls.load(Ordering::SeqCst),
            4,
            "fixture used only scripted stub turns"
        );

        Seeded {
            dir,
            p1,
            p2,
            data,
            sdk3,
            sdk2,
            sdkq,
            other_owner,
            plain,
            cross_project,
            task_spec,
        }
    }

    #[tokio::test]
    async fn offline_list_and_history_are_strictly_read_only_and_owner_scoped() -> Result<()> {
        let fx = seed_store().await;
        let manager = OfflineSessionManager::for_data_directory(&fx.data);
        assert_eq!(manager.database_path(), fx.data.join("sessions.db"));

        wait_store_quiescent(&fx.data).await;
        let db_path = fx.data.join("sessions.db");
        let logical_before = logical_dump(&db_path).await;
        let before_files = dir_files(&fx.data);
        let wal_path = fx.data.join("sessions.db-wal");
        let before_wal = std::fs::read(&wal_path).unwrap_or_default();

        let list = manager.list(&fx.p1, &SDK_OWNERS).await?;
        assert_eq!(list.len(), 3, "only three SDK sessions in project one");
        let ids: Vec<_> = list.iter().map(|s| s.id.as_str()).collect();
        assert!(ids.contains(&fx.sdk3.as_str()));
        assert!(ids.contains(&fx.sdk2.as_str()));
        assert!(ids.contains(&fx.sdkq.as_str()));
        assert!(!ids.contains(&fx.other_owner.as_str()));
        assert!(!ids.contains(&fx.plain.as_str()));
        assert!(!ids.contains(&fx.cross_project.as_str()));
        for item in &list {
            assert!(SDK_OWNERS.contains(&item.owner.as_str()));
        }
        let s_q = list.iter().find(|s| s.id == fx.sdkq).unwrap();
        assert_eq!(s_q.owner, QUEUE_OWNER);
        assert!(s_q.preview.contains("first task") || !s_q.preview.is_empty());
        let s_3 = list.iter().find(|s| s.id == fx.sdk3).unwrap();
        assert_eq!(s_3.preview, "hello one");
        let encoded = serde_json::to_string(s_3)?;
        let decoded: ManagedSessionSummary = serde_json::from_str(&encoded)?;
        assert_eq!(&decoded, s_3);
        let value: Value = serde_json::from_str(&encoded)?;
        let keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys.len(),
            9,
            "summary JSON exposes only summary fields, no binding: {keys:?}"
        );
        assert!(!encoded.contains("endpoint_sha256"));

        let only_v3 = manager.list(&fx.p1, &["uat-ffi/3"]).await?;
        assert_eq!(only_v3.len(), 1);
        assert_eq!(only_v3[0].owner, "uat-ffi/3");

        let owners_owned = vec!["uat-ffi/3".to_string(), "uat-ffi/3/queue".to_string()];
        let string_slice = manager.list(&fx.p1, &owners_owned).await?;
        assert_eq!(string_slice.len(), 2);

        let other_list = manager.list(&fx.p1, &["other-app"]).await?;
        assert_eq!(other_list.len(), 1);
        assert_eq!(other_list[0].id, fx.other_owner);
        assert_eq!(other_list[0].name.as_deref(), Some("NonSDK Keeper"));

        let cross_list = manager.list(&fx.p2, &SDK_OWNERS).await?;
        assert_eq!(cross_list.len(), 1);
        assert_eq!(cross_list[0].id, fx.cross_project);

        // Strict exact IDs and cross-project / non-SDK invisibility on reads.
        assert!(manager.get(&fx.p1, &fx.sdk3, &SDK_OWNERS).await?.is_some());
        assert!(manager.get(&fx.p1, "latest", &SDK_OWNERS).await.is_err());
        assert!(manager.get(&fx.p1, "", &SDK_OWNERS).await.is_err());
        assert!(
            manager
                .get(&fx.p1, &fx.sdk3[..8], &SDK_OWNERS)
                .await?
                .is_none()
        );
        assert!(
            manager
                .get(&fx.p1, &fx.cross_project, &SDK_OWNERS)
                .await?
                .is_none()
        );
        assert!(
            manager
                .get(&fx.p1, &fx.other_owner, &SDK_OWNERS)
                .await?
                .is_none()
        );
        assert!(manager.get(&fx.p1, &fx.plain, &SDK_OWNERS).await?.is_none());

        // History pages through sequence 0 with exclusive cursor.
        let full_first = manager
            .history_page(&fx.p1, &fx.sdk3, &SDK_OWNERS, None, 512)
            .await?
            .unwrap();
        assert!(full_first.events.first().is_some_and(|e| e.sequence == 0));
        let total = full_first.events.len();
        let mut cursor = None;
        let mut collected = Vec::new();
        let mut pages = 0;
        loop {
            let page = manager
                .history_page(&fx.p1, &fx.sdk3, &SDK_OWNERS, cursor, 2)
                .await?
                .unwrap();
            pages += 1;
            for ev in &page.events {
                if let Some(prev) = collected
                    .last()
                    .map(|e: &crate::session::SessionEvent| e.sequence)
                {
                    assert!(prev < ev.sequence);
                }
                collected.push(ev.clone());
            }
            if !page.has_more {
                assert_eq!(page.next_after, None);
                break;
            }
            cursor = page.next_after;
            assert!(cursor.is_some());
            assert!(pages < 1000);
        }
        assert_eq!(collected.len(), total);
        assert_eq!(full_first.events.len(), total);
        assert_eq!(collected, full_first.events);
        assert!(pages > 1);

        let out_of_range = manager
            .history_page(&fx.p1, &fx.sdk3, &SDK_OWNERS, Some(u64::MAX), 5)
            .await?
            .unwrap();
        assert!(out_of_range.events.is_empty());
        assert!(!out_of_range.has_more);
        assert_eq!(out_of_range.next_after, None);
        assert!(
            manager
                .history_page(&fx.p1, &fx.cross_project, &SDK_OWNERS, None, 5)
                .await?
                .is_none()
        );
        assert!(
            manager
                .history_page(&fx.p1, &fx.other_owner, &SDK_OWNERS, None, 5)
                .await?
                .is_none()
        );
        assert!(
            manager
                .history_page(&fx.p1, "latest", &SDK_OWNERS, None, 5)
                .await
                .is_err()
        );
        assert!(
            manager
                .history_page(&fx.p1, &fx.sdk3, &SDK_OWNERS, None, 0)
                .await
                .is_err()
        );
        assert!(
            manager
                .history_page(&fx.p1, &fx.sdk3, &SDK_OWNERS, None, 513)
                .await
                .is_err()
        );

        let empty: &[&str] = &[];
        assert!(manager.list(&fx.p1, empty).await.is_err());
        assert!(manager.list(&fx.p1, &[""]).await.is_err());
        assert!(manager.list(&fx.p1, &[" uat-ffi/3"]).await.is_err());

        let after_files = dir_files(&fx.data);
        assert_eq!(
            before_files, after_files,
            "read-only management changed sessions.db bytes/mtime or other non-WAL files"
        );
        let after_wal = std::fs::read(&wal_path).unwrap_or_default();
        assert!(
            after_wal.is_empty() || after_wal == before_wal,
            "read-only management appended WAL frames"
        );
        assert!(!fx.data.join("sessions.db-journal").exists());
        let logical_after = logical_dump(&db_path).await;
        assert_eq!(
            logical_before, logical_after,
            "read-only management modified logical rows in store tables"
        );

        // Missing store or non-UAT sqlite file is never created or migrated.
        let missing_dir = fx.dir.path().join("never-created");
        let missing_mgr = OfflineSessionManager::for_data_directory(&missing_dir);
        assert!(missing_mgr.list(&fx.p1, &SDK_OWNERS).await.is_err());
        assert!(!missing_dir.exists());

        let fake_dir = fx.dir.path().join("fake-db-dir");
        std::fs::create_dir_all(&fake_dir)?;
        let fake_db = fake_dir.join("sessions.db");
        {
            let raw = tokio_rusqlite::rusqlite::Connection::open(&fake_db)?;
            raw.execute("CREATE TABLE decoy (id INTEGER)", [])?;
        }
        let fake_bytes = std::fs::read(&fake_db)?;
        let fake_mgr = OfflineSessionManager::for_data_directory(&fake_dir);
        assert!(fake_mgr.list(&fx.p1, &SDK_OWNERS).await.is_err());
        assert!(
            fake_mgr
                .rename(&fx.p1, &fx.sdk3, &SDK_OWNERS, "nope")
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&fake_db)?, fake_bytes);
        assert!(!fake_dir.join("sessions.db-wal").exists());
        Ok(())
    }

    #[tokio::test]
    async fn offline_rename_uses_online_collaboration_uniqueness_without_cross_scope_edits()
    -> Result<()> {
        let fx = seed_store().await;
        let manager = OfflineSessionManager::for_data_directory(&fx.data);

        // Non-SDK session's name ("NonSDK Keeper") is a conflict because uniqueness
        // scope covers non-archived root sessions in the project.
        let assigned = manager
            .rename(&fx.p1, &fx.sdk3, &SDK_OWNERS, "nonsdk   keeper")
            .await?
            .unwrap();
        assert_eq!(
            assigned, "nonsdk keeper 2",
            "case/space normalized collision suffix"
        );

        let second = manager
            .rename(&fx.p1, &fx.sdkq, &SDK_OWNERS, "nonsdk keeper")
            .await?
            .unwrap();
        assert_eq!(
            second, "nonsdk keeper 3",
            "skips both existing candidate names"
        );

        // Non-SDK holder was not modified by colliding renames.
        let non_sdk = manager
            .get(&fx.p1, &fx.other_owner, &["other-app"])
            .await?
            .unwrap();
        assert_eq!(non_sdk.name.as_deref(), Some("NonSDK Keeper"));

        // Self rename is idempotent without suffix drift.
        let again = manager
            .rename(&fx.p1, &fx.sdk3, &SDK_OWNERS, "  nonsdk   keeper 2 ")
            .await?
            .unwrap();
        assert_eq!(again, "nonsdk keeper 2");

        // Session ID collision (case-insensitive) gets suffix.
        let id_name = manager
            .rename(&fx.p1, &fx.sdk2, &SDK_OWNERS, &fx.sdk3)
            .await?
            .unwrap();
        assert_eq!(id_name, format!("{} 2", fx.sdk3));

        // Invalid names fail with zero writes.
        for bad in ["", "a/b", "a?b", "???", "a\u{7}b"] {
            assert!(
                manager
                    .rename(&fx.p1, &fx.sdk3, &SDK_OWNERS, bad)
                    .await
                    .is_err()
            );
        }
        let too_long = "x".repeat(41);
        assert!(
            manager
                .rename(&fx.p1, &fx.sdk3, &SDK_OWNERS, &too_long)
                .await
                .is_err()
        );

        // Out-of-scope rename attempts never modify cross-project or non-SDK sessions.
        assert!(
            manager
                .rename(&fx.p1, &fx.cross_project, &SDK_OWNERS, "cross renamed")
                .await?
                .is_none()
        );
        assert!(
            manager
                .rename(&fx.p1, &fx.other_owner, &SDK_OWNERS, "other renamed")
                .await?
                .is_none()
        );
        assert!(
            manager
                .rename(&fx.p1, &fx.plain, &SDK_OWNERS, "plain renamed")
                .await?
                .is_none()
        );
        assert!(
            manager
                .rename(&fx.p1, "latest", &SDK_OWNERS, "ok name")
                .await
                .is_err()
        );
        assert_eq!(
            manager
                .get(&fx.p1, &fx.sdk3, &SDK_OWNERS)
                .await?
                .unwrap()
                .name
                .as_deref(),
            Some("nonsdk keeper 2"),
            "failed and rejected renames never change the stored name"
        );
        assert_eq!(
            manager
                .set_archived(&fx.p1, &fx.sdk3, &SDK_OWNERS, true)
                .await?,
            Some(true)
        );
        assert_eq!(
            manager
                .rename(&fx.p1, &fx.sdk2, &SDK_OWNERS, "nonsdk keeper 2")
                .await?
                .unwrap(),
            "nonsdk keeper 2",
            "archived session name does not block online-style reuse"
        );
        assert_eq!(
            manager
                .get(&fx.p2, &fx.cross_project, &SDK_OWNERS)
                .await?
                .unwrap()
                .name,
            None,
            "cross-project session name untouched"
        );
        assert_eq!(
            manager
                .get(&fx.p1, &fx.other_owner, &["other-app"])
                .await?
                .unwrap()
                .name
                .as_deref(),
            Some("NonSDK Keeper")
        );
        assert_eq!(
            manager
                .set_archived(&fx.p1, &fx.sdk3, &SDK_OWNERS, false)
                .await?,
            Some(false)
        );
        Ok(())
    }

    #[tokio::test]
    async fn offline_archive_unarchive_preserves_task_resume_and_reconcile_boundaries() -> Result<()>
    {
        let fx = seed_store().await;
        let manager = OfflineSessionManager::for_data_directory(&fx.data);

        // Cross-project and non-SDK archive requests are rejected without touching rows.
        assert_eq!(
            manager
                .set_archived(&fx.p1, &fx.cross_project, &SDK_OWNERS, true)
                .await?,
            None
        );
        assert_eq!(
            manager
                .set_archived(&fx.p1, &fx.other_owner, &SDK_OWNERS, true)
                .await?,
            None
        );
        assert!(
            manager
                .set_archived(&fx.p1, "latest", &SDK_OWNERS, true)
                .await
                .is_err()
        );

        let task_calls_before = manager.get(&fx.p1, &fx.sdkq, &SDK_OWNERS).await?.unwrap();
        assert!(!task_calls_before.archived);

        assert_eq!(
            manager
                .set_archived(&fx.p1, &fx.sdkq, &SDK_OWNERS, true)
                .await?,
            Some(true)
        );
        assert_eq!(
            manager
                .set_archived(&fx.p1, &fx.sdkq, &SDK_OWNERS, true)
                .await?,
            Some(true)
        );
        let archived_view = manager.get(&fx.p1, &fx.sdkq, &SDK_OWNERS).await?.unwrap();
        assert!(archived_view.archived);
        assert_eq!(
            archived_view.owner, QUEUE_OWNER,
            "owner marker preserved across archive"
        );

        assert_eq!(
            manager
                .set_archived(&fx.p1, &fx.sdkq, &SDK_OWNERS, false)
                .await?,
            Some(false)
        );
        assert!(
            !manager
                .get(&fx.p1, &fx.sdkq, &SDK_OWNERS)
                .await?
                .unwrap()
                .archived
        );

        // Clean task session resumes via open_task_root after offline unarchive (skips
        // trailing SessionArchived events) and can run a new task; open made 0 model calls.
        let (host, _, backend) = test_host(&fx.p1, &fx.data, &["resumed answer"]).await;
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        let reopened = host
            .open_task_root(
                Some(&fx.sdkq),
                fx.task_spec.clone(),
                QUEUE_OWNER,
                binding("q"),
            )
            .await?;
        let r = reopened.services().runtime.clone();
        assert!(!r.task_reconcile_required());
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        assert!(!reopened.is_archived().await);
        let next = r
            .submit_task(
                AgentPrompt::text("second task after restore"),
                SubmitKind::Prompt,
                TaskOptions::default(),
            )
            .await?;
        let next_done = r.wait_for_task(next.input_id).await?.unwrap();
        assert_eq!(next_done.state, TaskState::Completed);
        assert_eq!(next_done.text.as_deref(), Some("resumed answer"));
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        reopened.close().await;
        drop(host);
        drain_close().await;

        // Build an interrupted task session: Running row + dangling tool call + queued input.
        let (host_t, spec_t, _) = test_host(&fx.p1, &fx.data, &[]).await;
        let dirty = host_t
            .open_task_root(None, spec_t.clone(), QUEUE_OWNER, binding("dirty-q"))
            .await?;
        let dirty_id = dirty.session_id().to_string();
        let session = dirty.services().runtime.session().clone();
        let queued_pid = session
            .add_pending_task_input(
                SubmitKind::Prompt,
                "dirty queued task",
                &[],
                true,
                crate::session::TaskLedgerUpsert::insert(
                    0,
                    SubmitKind::Prompt,
                    TaskState::Queued.as_str(),
                ),
            )
            .await?;
        session
            .append_batch_with_tasks(
                vec![
                    EventKind::User {
                        text: "dirty running task".to_string(),
                    },
                    EventKind::ModelMessage {
                        message: Message::user("dirty running task"),
                    },
                    EventKind::ToolCall {
                        call_id: "mgmt-dangling".to_string(),
                        name: "write".to_string(),
                        arguments: json!({"path": "x"}),
                    },
                    EventKind::ModelMessage {
                        message: Message::Assistant {
                            id: None,
                            content: vec![AssistantContent::ToolCall(ToolCall::new(
                                ToolCallId::new("mgmt-dangling").unwrap(),
                                ToolFunction::new("write".to_string(), json!({"path": "x"})),
                            ))],
                        },
                    },
                ],
                vec![],
                vec![{
                    let mut row = crate::session::TaskLedgerUpsert::insert(
                        77777,
                        SubmitKind::Prompt,
                        TaskState::Running.as_str(),
                    );
                    row.start_sequence = crate::session::SeqSpec::FirstEvent;
                    row
                }],
            )
            .await?;
        assert!(session.pending_inputs().await?.len() == 1);
        drop(session);
        dirty.close().await;
        drop(host_t);
        drain_close().await;

        // Archive + unarchive never executes pending or completes running tasks.
        assert_eq!(
            manager
                .set_archived(&fx.p1, &dirty_id, &SDK_OWNERS, true)
                .await?,
            Some(true)
        );
        assert_eq!(
            manager
                .set_archived(&fx.p1, &dirty_id, &SDK_OWNERS, false)
                .await?,
            Some(false)
        );

        let (host_r, spec_r, backend_r) = test_host(&fx.p1, &fx.data, &[]).await;
        assert!(
            host_r
                .open_task_root(
                    Some(&dirty_id),
                    spec_r.clone(),
                    QUEUE_OWNER,
                    binding("dirty-q")
                )
                .await
                .is_err()
        );
        assert_eq!(backend_r.calls.load(Ordering::SeqCst), 0);
        let rec = host_r
            .open_task_root_for_reconcile(&dirty_id, spec_r, QUEUE_OWNER, binding("dirty-q"))
            .await?;
        let rr = rec.services().runtime.clone();
        assert!(rr.task_reconcile_required());
        assert_eq!(backend_r.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            rr.task_result(77777).await?.unwrap().state,
            TaskState::Running
        );
        assert_eq!(rr.session().pending_inputs().await?.len(), 1);
        let count = rr.reconcile_tasks().await?;
        assert_eq!(count, 2, "reconciles running 77777 and queued leftover");
        assert_eq!(
            rr.task_result(77777).await?.unwrap().state,
            TaskState::Interrupted
        );
        assert_eq!(
            rr.task_result(u64::try_from(queued_pid)?)
                .await?
                .unwrap()
                .state,
            TaskState::Unexecuted
        );
        assert_eq!(backend_r.calls.load(Ordering::SeqCst), 0);
        let events = rr.session().snapshot().await?;
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(
                    &e.kind,
                    EventKind::ToolResult { call_id, failed, .. }
                        if call_id == "mgmt-dangling" && *failed
                ))
                .count(),
            1,
            "reconcile repairs the dangling tool result once"
        );
        assert!(!rr.task_reconcile_required());
        rec.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn offline_summary_truncates_long_unicode_preview_in_sql() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = dir.path().join("proj");
        let data = dir.path().join("data");
        std::fs::create_dir_all(&project)?;
        std::fs::create_dir_all(&data)?;
        let (host, spec, _) = test_host(&project, &data, &[]).await;
        let handle = host
            .open_bound_root(None, spec, "uat-ffi/3", binding("long"))
            .await?;
        let id = handle.session_id().to_string();
        let long_text = format!("{}UNIQUE_TAIL_MARKER", "长".repeat(10_000));
        handle
            .services()
            .runtime
            .session()
            .append_batch(vec![EventKind::User { text: long_text }])
            .await?;
        handle.close().await;
        drop(host);
        drain_close().await;

        let manager = OfflineSessionManager::for_data_directory(&data);
        let summary = manager.get(&project, &id, &SDK_OWNERS).await?.unwrap();
        assert_eq!(
            summary.preview.chars().count(),
            MANAGEMENT_PREVIEW_MAX_CHARS
        );
        assert_eq!(summary.preview, "长".repeat(MANAGEMENT_PREVIEW_MAX_CHARS));
        assert!(!summary.preview.contains("UNIQUE_TAIL_MARKER"));
        let listed = manager.list(&project, &SDK_OWNERS).await?;
        assert_eq!(listed[0].preview, summary.preview);

        // Default start of history is sequence 0 on real SQLite sessions.
        let first = manager
            .history_page(&project, &id, &SDK_OWNERS, None, 1)
            .await?
            .unwrap();
        assert_eq!(first.events[0].sequence, 0);
        assert!(first.has_more);
        assert_eq!(first.next_after, Some(0));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_lossless_utf8_canonical_project_paths_rejected_on_all_surfaces() -> Result<()> {
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir()?;
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data)?;
        let ufffd_dir = dir.path().join("real-\u{FFFD}");
        std::fs::create_dir_all(&ufffd_dir)?;
        let raw_dir = dir.path().join(std::ffi::OsStr::from_bytes(b"real-\xff"));
        std::fs::create_dir_all(&raw_dir)?;
        let alias_to_raw = dir.path().join("alias-to-raw");
        std::os::unix::fs::symlink(&raw_dir, &alias_to_raw)?;
        let alias_to_ufffd = dir.path().join("alias-to-ufffd");
        std::os::unix::fs::symlink(&ufffd_dir, &alias_to_ufffd)?;

        assert!(raw_dir.canonicalize()?.to_str().is_none());
        assert!(alias_to_raw.canonicalize()?.to_str().is_none());
        assert!(ufffd_dir.canonicalize()?.to_str().is_some());

        let (host, spec, _) = test_host(&ufffd_dir, &data, &["ufffd answer"]).await;
        let handle = host
            .open_bound_root(None, spec, "uat-ffi/3", binding("ufffd"))
            .await?;
        let ufffd_id = handle.session_id().to_string();
        handle
            .settle_turn("utf8 project ok", Default::default())
            .await?;
        handle.close().await;
        drop(host);
        drain_close().await;
        wait_store_quiescent(&data).await;

        let db_path = data.join("sessions.db");
        let manager = OfflineSessionManager::for_data_directory(&data);
        let ufffd_before = manager
            .get(&ufffd_dir, &ufffd_id, &SDK_OWNERS)
            .await?
            .unwrap();
        assert_eq!(ufffd_before.owner, "uat-ffi/3");
        assert!(!ufffd_before.archived);
        assert_eq!(ufffd_before.name, None);

        // Positive controls for the valid literal U+FFFD path and a symlink to it.
        assert_eq!(
            manager.get(&alias_to_ufffd, &ufffd_id, &SDK_OWNERS).await?,
            Some(ufffd_before.clone())
        );
        assert_eq!(
            Session::list_at_database(&db_path, &ufffd_dir).await?.len(),
            1
        );
        assert!(
            Session::persisted_spec_at_database(&db_path, &ufffd_id, &ufffd_dir)
                .await?
                .is_some()
        );

        let logical_before = logical_dump(&db_path).await;

        for bad in [&raw_dir, &alias_to_raw] {
            assert!(crate::session::canonical_project(bad).is_err());

            // New session open must fail before creating any database file or directory.
            let fresh_parent = dir.path().join("never-created-parent");
            let fresh_db = fresh_parent.join("fresh.db");
            assert!(
                Session::open_at_database(
                    &fresh_db,
                    None,
                    bad,
                    AgentSpec::root("fake", "m", Default::default(), bad)
                )
                .await
                .is_err()
            );
            assert!(!fresh_parent.exists());

            // Resume with an existing session ID must also fail.
            assert!(
                Session::open_at_database(
                    &db_path,
                    Some(&ufffd_id),
                    bad,
                    AgentSpec::root("fake", "m", Default::default(), bad),
                )
                .await
                .is_err()
            );

            // List, spec, and private-record queries reject before touching any store.
            assert!(Session::list_at_database(&db_path, bad).await.is_err());
            assert!(
                Session::persisted_spec_at_database(&db_path, &ufffd_id, bad)
                    .await
                    .is_err()
            );
            assert!(
                Session::persisted_private_record(bad, &ufffd_id, "uat-ffi/3")
                    .await
                    .is_err()
            );

            // Public AgentHost open/list/spec paths also reject.
            let (host_bad, spec_bad, _) = test_host(bad, &data, &[]).await;
            assert!(host_bad.open_root(None, spec_bad.clone()).await.is_err());
            assert!(
                host_bad
                    .open_root(Some(&ufffd_id), spec_bad.clone())
                    .await
                    .is_err()
            );
            assert!(host_bad.sessions().await.is_err());
            assert!(host_bad.persisted_session_spec(&ufffd_id).await.is_err());
            drop(host_bad);

            // Management read and write methods all reject with Err, never touching U+FFFD session.
            assert!(manager.list(bad, &SDK_OWNERS).await.is_err());
            assert!(manager.get(bad, &ufffd_id, &SDK_OWNERS).await.is_err());
            assert!(
                manager
                    .history_page(bad, &ufffd_id, &SDK_OWNERS, None, 10)
                    .await
                    .is_err()
            );
            assert!(
                manager
                    .rename(bad, &ufffd_id, &SDK_OWNERS, "Hijacked Name")
                    .await
                    .is_err()
            );
            assert!(
                manager
                    .set_archived(bad, &ufffd_id, &SDK_OWNERS, true)
                    .await
                    .is_err()
            );
        }

        assert_eq!(logical_before, logical_dump(&db_path).await);
        assert_eq!(
            manager.get(&ufffd_dir, &ufffd_id, &SDK_OWNERS).await?,
            Some(ufffd_before)
        );
        Ok(())
    }

    #[tokio::test]
    async fn rename_rejects_ignored_identity_writes_and_rolls_back() -> Result<()> {
        let fx = seed_store().await;
        let manager = OfflineSessionManager::for_data_directory(&fx.data);
        let db_path = fx.data.join("sessions.db");

        assert_eq!(
            manager
                .rename(&fx.p1, &fx.sdk3, &SDK_OWNERS, "Original Name")
                .await?,
            Some("Original Name".to_string())
        );

        // BEFORE UPDATE RAISE(IGNORE) on an existing name row: UPDATE branch ignored.
        {
            let raw = tokio_rusqlite::rusqlite::Connection::open(&db_path)?;
            raw.execute_batch(
                "CREATE TRIGGER ignore_name_update BEFORE UPDATE ON collaboration_identities
                 BEGIN SELECT RAISE(IGNORE); END",
            )?;
            raw.close().map_err(|(_, e)| e)?;
        }
        assert!(
            manager
                .rename(&fx.p1, &fx.sdk3, &SDK_OWNERS, "Changed Name")
                .await
                .is_err()
        );
        {
            let raw = tokio_rusqlite::rusqlite::Connection::open(&db_path)?;
            raw.execute_batch("DROP TRIGGER ignore_name_update")?;
            raw.close().map_err(|(_, e)| e)?;
        }
        assert_eq!(
            manager
                .get(&fx.p1, &fx.sdk3, &SDK_OWNERS)
                .await?
                .unwrap()
                .name
                .as_deref(),
            Some("Original Name")
        );

        // BEFORE INSERT RAISE(IGNORE) on a session without an identity row.
        {
            let raw = tokio_rusqlite::rusqlite::Connection::open(&db_path)?;
            raw.execute_batch(
                "CREATE TRIGGER ignore_name_insert BEFORE INSERT ON collaboration_identities
                 BEGIN SELECT RAISE(IGNORE); END",
            )?;
            raw.close().map_err(|(_, e)| e)?;
        }
        assert!(
            manager
                .rename(&fx.p1, &fx.sdk2, &SDK_OWNERS, "Brand New")
                .await
                .is_err()
        );
        assert_eq!(
            manager
                .get(&fx.p1, &fx.sdk2, &SDK_OWNERS)
                .await?
                .unwrap()
                .name,
            None
        );
        {
            let raw = tokio_rusqlite::rusqlite::Connection::open(&db_path)?;
            raw.execute_batch("DROP TRIGGER ignore_name_insert")?;
            raw.close().map_err(|(_, e)| e)?;
        }

        // After dropping triggers, normal renames commit again.
        assert_eq!(
            manager
                .rename(&fx.p1, &fx.sdk3, &SDK_OWNERS, "Changed Name")
                .await?,
            Some("Changed Name".to_string())
        );
        Ok(())
    }

    #[tokio::test]
    async fn unarchive_uniquifies_restored_name_atomically_and_rolls_back_on_failure() -> Result<()>
    {
        let fx = seed_store().await;
        let manager = OfflineSessionManager::for_data_directory(&fx.data);
        let db_path = fx.data.join("sessions.db");
        let a = &fx.sdk3;
        let b = &fx.sdk2;

        assert_eq!(
            manager
                .rename(&fx.p1, a, &SDK_OWNERS, "Shared Name")
                .await?,
            Some("Shared Name".to_string())
        );
        assert_eq!(
            manager.set_archived(&fx.p1, a, &SDK_OWNERS, true).await?,
            Some(true)
        );
        assert_eq!(
            manager
                .rename(&fx.p1, b, &SDK_OWNERS, "Shared Name")
                .await?,
            Some("Shared Name".to_string())
        );
        assert_eq!(
            manager.set_archived(&fx.p1, a, &SDK_OWNERS, false).await?,
            Some(false)
        );

        let a_after = manager.get(&fx.p1, a, &SDK_OWNERS).await?.unwrap();
        let b_after = manager.get(&fx.p1, b, &SDK_OWNERS).await?.unwrap();
        assert!(!a_after.archived);
        assert_eq!(a_after.name.as_deref(), Some("Shared Name 2"));
        assert_eq!(b_after.name.as_deref(), Some("Shared Name"), "B unchanged");

        // Failure path: B takes A's restored-name candidate while A is archived again,
        // then a BEFORE UPDATE RAISE(IGNORE) blocks A's identity update on restore.
        assert_eq!(
            manager.set_archived(&fx.p1, a, &SDK_OWNERS, true).await?,
            Some(true)
        );
        assert_eq!(
            manager
                .rename(&fx.p1, b, &SDK_OWNERS, "Shared Name 2")
                .await?,
            Some("Shared Name 2".to_string())
        );
        let logical_before = logical_dump(&db_path).await;
        {
            let raw = tokio_rusqlite::rusqlite::Connection::open(&db_path)?;
            raw.execute_batch(
                "CREATE TRIGGER block_restore_name BEFORE UPDATE ON collaboration_identities
                 BEGIN SELECT RAISE(IGNORE); END",
            )?;
            raw.close().map_err(|(_, e)| e)?;
        }
        assert!(
            manager
                .set_archived(&fx.p1, a, &SDK_OWNERS, false)
                .await
                .is_err()
        );
        let logical_after_failed = logical_dump(&db_path).await;
        {
            let raw = tokio_rusqlite::rusqlite::Connection::open(&db_path)?;
            raw.execute_batch("DROP TRIGGER block_restore_name")?;
            raw.close().map_err(|(_, e)| e)?;
        }
        assert_eq!(
            logical_before, logical_after_failed,
            "failed identity write rolled back SessionArchived event and archived flag too"
        );
        let a_still_archived = manager.get(&fx.p1, a, &SDK_OWNERS).await?.unwrap();
        assert!(a_still_archived.archived);
        assert_eq!(a_still_archived.name.as_deref(), Some("Shared Name 2"));
        assert_eq!(
            manager
                .get(&fx.p1, b, &SDK_OWNERS)
                .await?
                .unwrap()
                .name
                .as_deref(),
            Some("Shared Name 2")
        );

        // Retry without the trigger commits restore and next unique suffix atomically.
        assert_eq!(
            manager.set_archived(&fx.p1, a, &SDK_OWNERS, false).await?,
            Some(false)
        );
        let a_restored = manager.get(&fx.p1, a, &SDK_OWNERS).await?.unwrap();
        assert!(!a_restored.archived);
        assert_eq!(a_restored.name.as_deref(), Some("Shared Name 2 2"));
        assert_eq!(
            manager
                .get(&fx.p1, b, &SDK_OWNERS)
                .await?
                .unwrap()
                .name
                .as_deref(),
            Some("Shared Name 2")
        );
        Ok(())
    }
}
