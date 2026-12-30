use crate::remote::hub::SharedRemoteHub;
use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tokio_rusqlite::rusqlite::Error as SqliteError;
use tokio_rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

#[derive(Clone)]
pub struct ControlPlane {
    connection: Connection,
    pub hub: SharedRemoteHub,
    pub mutation_lock: Arc<Mutex<()>>,
    control_key: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AllocatorRecord {
    pub id: String,
    pub name: String,
    pub capabilities: Vec<String>,
    pub state: String,
    pub last_seen_at: Option<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutorRecord {
    pub id: String,
    pub allocator_id: String,
    pub capabilities: Vec<String>,
    pub state: String,
    pub last_seen_at: Option<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionBindingRecord {
    pub session_id: String,
    pub executor_id: String,
    pub cwd: Option<String>,
    pub binding_generation: i64,
    pub state: String,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AllocatorCommandRecord {
    pub id: String,
    pub allocator_id: String,
    pub idempotency_key: String,
    pub op: String,
    pub payload: Value,
    pub state: String,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

pub struct AllocatedExecutorCommand<'a> {
    pub allocator_id: &'a str,
    pub command_id: &'a str,
    pub executor_id: &'a str,
    pub session_id: &'a str,
    pub idempotency_key: &'a str,
    pub payload: Value,
    pub token_hash: &'a str,
    pub capabilities: Vec<String>,
}

impl ControlPlane {
    pub async fn open(cwd: &Path) -> Result<Self> {
        let path = crate::session::session_database_path(cwd);
        Self::open_at(&path).await
    }

    pub async fn open_at(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let connection = Connection::open(path).await?;
        let stored_key_id: Option<String> = connection
            .call(|db| {
                db.busy_timeout(Duration::from_secs(5))?;
                db.execute_batch("PRAGMA foreign_keys = ON;")?;
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let initialized = (|| {
                        db.pragma_update(None, "journal_mode", "WAL")?;
                        prepare_schema(db)?;
                        db.execute_batch(SCHEMA)?;
                        Ok::<_, SqliteError>(())
                    })();
                    match initialized {
                        Ok(()) => break,
                        Err(error)
                            if matches!(
                                error,
                                SqliteError::SqliteFailure(
                                    tokio_rusqlite::rusqlite::ffi::Error {
                                        code: tokio_rusqlite::rusqlite::ErrorCode::DatabaseBusy
                                            | tokio_rusqlite::rusqlite::ErrorCode::DatabaseLocked,
                                        ..
                                    },
                                    _
                                )
                            ) && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => return Err(error),
                    }
                }
                db.query_row(
                    "SELECT value FROM control_meta WHERE key = 'key_id'",
                    [],
                    |row| row.get(0),
                )
                .optional()
            })
            .await?;
        let (control_key, key_id) =
            load_or_create_server_key(path, stored_key_id.as_deref()).await?;
        if stored_key_id.is_none() {
            connection
                .call(move |db| {
                    db.execute(
                        "INSERT OR IGNORE INTO control_meta(key, value) VALUES ('key_id', ?1)",
                        params![key_id],
                    )?;
                    let stored: String = db.query_row(
                        "SELECT value FROM control_meta WHERE key = 'key_id'",
                        [],
                        |row| row.get(0),
                    )?;
                    if stored != key_id {
                        return Err(invalid_query(
                            "control key file does not match the database",
                        ));
                    }
                    Ok::<_, SqliteError>(())
                })
                .await?;
        }
        Ok(Self {
            connection,
            hub: Arc::new(crate::remote::hub::RemoteHub::default()),
            mutation_lock: Arc::new(Mutex::new(())),
            control_key,
        })
    }

    #[cfg(feature = "serve")]
    pub(crate) fn connection(&self) -> Connection {
        self.connection.clone()
    }

    pub async fn register_allocator(
        &self,
        name: Option<&str>,
        token: &str,
        capabilities: Vec<String>,
    ) -> Result<AllocatorRecord> {
        validate_token(token)?;
        let token_hash = hash_token(token);
        let name = name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("allocator")
            .to_string();
        let capabilities_json = serde_json::to_string(&capabilities)?;
        let now = now_text();
        let id = new_id();
        let id_for_db = id.clone();
        self.connection
            .call(move |db| {
                db.execute(
                    "INSERT INTO allocators
                     (id, name, token_hash, capabilities_json, state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'offline', ?5, ?5)",
                    params![id_for_db, name, token_hash, capabilities_json, now],
                )?;
                Ok::<_, SqliteError>(())
            })
            .await?;
        self.allocator(&id)
            .await?
            .ok_or_else(|| anyhow!("allocator registration disappeared"))
    }

    pub async fn authenticate_allocator(&self, token: &str) -> Result<AllocatorRecord> {
        validate_token(token)?;
        let token_hash = hash_token(token);
        let now = now_text();
        let id = self
            .connection
            .call(move |db| {
                let id: Option<String> = db
                    .query_row(
                        "SELECT id FROM allocators WHERE token_hash = ?1",
                        params![token_hash],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(id) = id.as_deref() {
                    db.execute(
                        "UPDATE allocators
                         SET state = 'online', last_seen_at = ?2, updated_at = ?2
                         WHERE id = ?1",
                        params![id, now],
                    )?;
                }
                Ok::<_, SqliteError>(id)
            })
            .await?;
        let id = id.ok_or_else(|| anyhow!("invalid allocator token"))?;
        self.allocator(&id)
            .await?
            .ok_or_else(|| anyhow!("allocator disappeared during authentication"))
    }

    pub async fn allocator(&self, id: &str) -> Result<Option<AllocatorRecord>> {
        let id = id.to_string();
        Ok(self
            .connection
            .call(move |db| {
                db.query_row(
                    "SELECT id, name, capabilities_json, state, last_seen_at, created_at
                     FROM allocators WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok(AllocatorRecord {
                            id: row.get(0)?,
                            name: row.get(1)?,
                            capabilities: serde_json::from_str(&row.get::<_, String>(2)?)
                                .map_err(|error| invalid_query(error.to_string()))?,
                            state: row.get(3)?,
                            last_seen_at: row.get(4)?,
                            created_at: row.get(5)?,
                        })
                    },
                )
                .optional()
            })
            .await?)
    }

    pub async fn list_allocators(&self) -> Result<Vec<AllocatorRecord>> {
        Ok(self
            .connection
            .call(|db| {
                let mut statement = db.prepare(
                    "SELECT id, name, capabilities_json, state, last_seen_at, created_at
                     FROM allocators ORDER BY created_at, id",
                )?;
                let mut rows = statement.query([])?;
                let mut allocators = Vec::new();
                while let Some(row) = rows.next()? {
                    allocators.push(AllocatorRecord {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        capabilities: serde_json::from_str(&row.get::<_, String>(2)?)
                            .map_err(|error| invalid_query(error.to_string()))?,
                        state: row.get(3)?,
                        last_seen_at: row.get(4)?,
                        created_at: row.get(5)?,
                    });
                }
                Ok::<_, SqliteError>(allocators)
            })
            .await?)
    }

    pub async fn touch_allocator(&self, id: &str, state: &str) -> Result<()> {
        let id = id.to_string();
        let state = state.to_string();
        let now = now_text();
        self.connection
            .call(move |db| {
                db.execute(
                    "UPDATE allocators
                     SET state = ?2, last_seen_at = ?3, updated_at = ?3
                     WHERE id = ?1",
                    params![id, state, now],
                )?;
                Ok::<_, SqliteError>(())
            })
            .await?;
        Ok(())
    }

    pub async fn authenticate_executor(&self, token: &str) -> Result<ExecutorRecord> {
        validate_token(token)?;
        let token_hash = hash_token(token);
        let now = now_text();
        let id = self
            .connection
            .call(move |db| {
                let id: Option<String> = db
                    .query_row(
                        "SELECT id FROM executors WHERE token_hash = ?1",
                        params![token_hash],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(id) = id.as_deref() {
                    db.execute(
                        "UPDATE executors
                         SET state = 'online', last_seen_at = ?2, updated_at = ?2
                         WHERE id = ?1",
                        params![id, now],
                    )?;
                }
                Ok::<_, SqliteError>(id)
            })
            .await?;
        let id = id.ok_or_else(|| anyhow!("invalid executor token"))?;
        self.executor(&id)
            .await?
            .ok_or_else(|| anyhow!("executor disappeared during authentication"))
    }

    pub async fn executor(&self, id: &str) -> Result<Option<ExecutorRecord>> {
        let id = id.to_string();
        Ok(self
            .connection
            .call(move |db| {
                db.query_row(
                    "SELECT id, allocator_id, capabilities_json, state, last_seen_at, created_at
                     FROM executors WHERE id = ?1",
                    params![id],
                    executor_from_row,
                )
                .optional()
            })
            .await?)
    }

    pub async fn list_executors(&self) -> Result<Vec<ExecutorRecord>> {
        Ok(self
            .connection
            .call(|db| {
                let mut statement = db.prepare(
                    "SELECT id, allocator_id, capabilities_json, state, last_seen_at, created_at
                     FROM executors ORDER BY created_at, id",
                )?;
                let mut rows = statement.query([])?;
                let mut executors = Vec::new();
                while let Some(row) = rows.next()? {
                    executors.push(executor_from_row(row)?);
                }
                Ok::<_, SqliteError>(executors)
            })
            .await?)
    }

    pub fn executor_enrollment_token(&self, command_id: &str, executor_id: &str) -> String {
        let digest = Sha256::digest(
            format!("{}:{}:{}", self.control_key, command_id, executor_id).as_bytes(),
        );
        crate::hex_lower(&digest)
    }

    pub fn executor_token_hash(&self, command_id: &str, executor_id: &str) -> String {
        hash_token(&self.executor_enrollment_token(command_id, executor_id))
    }

    pub async fn set_executor_state(&self, id: &str, state: &str) -> Result<()> {
        let id = id.to_string();
        let state = state.to_string();
        let now = now_text();
        self.connection
            .call(move |db| {
                db.execute(
                    "UPDATE executors
                     SET state = ?2, last_seen_at = ?3, updated_at = ?3
                     WHERE id = ?1",
                    params![id, state, now],
                )?;
                Ok::<_, SqliteError>(())
            })
            .await?;
        Ok(())
    }

    pub async fn binding_for_session(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionBindingRecord>> {
        let session_id = session_id.to_string();
        Ok(self
            .connection
            .call(move |db| {
                db.query_row(
                    "SELECT session_id, executor_id, cwd, binding_generation,
                            state, error, created_at, updated_at
                     FROM session_bindings WHERE session_id = ?1",
                    params![session_id],
                    binding_from_row,
                )
                .optional()
            })
            .await?)
    }

    pub async fn binding_for_executor(
        &self,
        executor_id: &str,
    ) -> Result<Option<SessionBindingRecord>> {
        let executor_id = executor_id.to_string();
        Ok(self
            .connection
            .call(move |db| {
                db.query_row(
                    "SELECT session_id, executor_id, cwd, binding_generation,
                            state, error, created_at, updated_at
                     FROM session_bindings WHERE executor_id = ?1",
                    params![executor_id],
                    binding_from_row,
                )
                .optional()
            })
            .await?)
    }

    pub async fn activate_binding(
        &self,
        executor_id: &str,
        cwd: &str,
    ) -> Result<SessionBindingRecord> {
        let executor_id = executor_id.to_string();
        let cwd = crate::remote::protocol::normalize_remote_cwd(cwd)?;
        let now = now_text();
        let changed = self
            .connection
            .call(move |db| {
                let transaction = db.transaction()?;
                let existing: Option<(String, Option<String>, i64, String)> = transaction
                    .query_row(
                        "SELECT session_id, cwd, binding_generation, state
                         FROM session_bindings WHERE executor_id = ?1",
                        params![executor_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()?;
                let Some((session_id, existing_cwd, _generation, state)) = existing else {
                    return Ok::<_, SqliteError>(None);
                };
                if state == "failed" {
                    return Ok(Some((session_id, false)));
                }
                if let Some(existing_cwd) = existing_cwd
                    && existing_cwd != cwd
                {
                    transaction.execute(
                        "UPDATE session_bindings
                         SET state = 'failed', error = ?2, updated_at = ?3
                         WHERE executor_id = ?1",
                        params![
                            executor_id,
                            "executor cwd does not match the allocation",
                            now
                        ],
                    )?;
                    transaction.commit()?;
                    return Ok(Some((session_id, false)));
                }
                transaction.execute(
                    "UPDATE session_bindings
                     SET cwd = ?2, state = 'online', error = NULL, updated_at = ?3
                     WHERE executor_id = ?1",
                    params![executor_id, cwd, now],
                )?;
                transaction.execute(
                    "UPDATE executors
                     SET state = 'online', last_seen_at = ?2, updated_at = ?2
                     WHERE id = ?1",
                    params![executor_id, now],
                )?;
                transaction.commit()?;
                Ok(Some((session_id, true)))
            })
            .await?;
        let Some((session_id, ok)) = changed else {
            bail!("executor is not bound to a session");
        };
        if !ok {
            bail!("executor binding cannot be activated");
        }
        self.binding_for_session(&session_id)
            .await?
            .ok_or_else(|| anyhow!("session binding disappeared"))
    }

    pub async fn set_binding_state(&self, session_id: &str, state: &str) -> Result<()> {
        let session_id = session_id.to_string();
        let state = state.to_string();
        let now = now_text();
        self.connection
            .call(move |db| {
                db.execute(
                    "UPDATE session_bindings
                     SET state = ?2, updated_at = ?3
                     WHERE session_id = ?1 AND state != 'failed'",
                    params![session_id, state, now],
                )?;
                Ok::<_, SqliteError>(())
            })
            .await?;
        Ok(())
    }

    pub async fn fail_binding(&self, session_id: &str, error: &str) -> Result<()> {
        let session_id = session_id.to_string();
        let error = error.to_string();
        let now = now_text();
        self.connection
            .call(move |db| {
                db.execute(
                    "UPDATE session_bindings
                     SET state = 'failed', error = ?2, updated_at = ?3
                     WHERE session_id = ?1",
                    params![session_id, error, now],
                )?;
                Ok::<_, SqliteError>(())
            })
            .await?;
        Ok(())
    }

    pub async fn create_allocated_executor_command(
        &self,
        command: AllocatedExecutorCommand<'_>,
    ) -> Result<(AllocatorCommandRecord, bool)> {
        let AllocatedExecutorCommand {
            allocator_id,
            command_id,
            executor_id,
            session_id,
            idempotency_key,
            payload,
            token_hash,
            capabilities,
        } = command;
        validate_id(allocator_id, "allocator_id")?;
        validate_id(command_id, "command_id")?;
        validate_id(executor_id, "executor_id")?;
        validate_id(session_id, "session_id")?;
        validate_id(idempotency_key, "idempotency_key")?;
        let allocator_id = allocator_id.to_string();
        let command_id = command_id.to_string();
        let executor_id = executor_id.to_string();
        let session_id = session_id.to_string();
        let idempotency_key = idempotency_key.to_string();
        let payload_json = json_text(&payload)?;
        let token_hash = token_hash.to_string();
        let capabilities_json = serde_json::to_string(&capabilities)?;
        let allocator_id_for_db = allocator_id.clone();
        let command_id_for_db = command_id.clone();
        let (created, existing) = self
            .connection
            .call(move |db| {
                let allocator_id = allocator_id_for_db;
                let command_id = command_id_for_db;
                let transaction = db.transaction()?;
                let existing: Option<AllocatorCommandRecord> = transaction
                    .query_row(
                        "SELECT id, allocator_id, idempotency_key, op, payload_json,
                                state, result_json, error, created_at, updated_at
                         FROM allocator_commands
                         WHERE allocator_id = ?1 AND idempotency_key = ?2",
                        params![allocator_id, idempotency_key],
                        command_from_row,
                    )
                    .optional()?;
                if let Some(existing) = existing {
                    return Ok::<_, SqliteError>((false, Some(existing)));
                }
                let allocator_exists: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM allocators WHERE id = ?1)",
                    params![allocator_id],
                    |row| row.get(0),
                )?;
                if !allocator_exists {
                    return Err(invalid_query("unknown allocator"));
                }
                let session_bound: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM session_bindings WHERE session_id = ?1)",
                    params![session_id],
                    |row| row.get(0),
                )?;
                if session_bound {
                    return Err(invalid_query("session is already bound"));
                }
                let executor_exists: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM executors WHERE id = ?1)",
                    params![executor_id],
                    |row| row.get(0),
                )?;
                if executor_exists {
                    return Err(invalid_query("executor already exists"));
                }
                let now = now_text();
                transaction.execute(
                    "INSERT INTO executors
                     (id, token_hash, allocator_id, capabilities_json, state,
                      created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'offline', ?5, ?5)",
                    params![
                        executor_id,
                        token_hash,
                        allocator_id,
                        capabilities_json,
                        now
                    ],
                )?;
                transaction.execute(
                    "INSERT INTO session_bindings
                     (session_id, executor_id, cwd, binding_generation, state, error,
                      created_at, updated_at)
                     VALUES (?1, ?2, NULL, 1, 'allocating', NULL, ?3, ?3)",
                    params![session_id, executor_id, now],
                )?;
                transaction.execute(
                    "INSERT INTO allocator_commands
                     (id, allocator_id, idempotency_key, op, payload_json,
                      state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'allocate', ?4, 'pending', ?5, ?5)",
                    params![command_id, allocator_id, idempotency_key, payload_json, now],
                )?;
                transaction.commit()?;
                Ok::<_, SqliteError>((true, None))
            })
            .await?;
        if let Some(existing) = existing {
            return Ok((existing, false));
        }
        let command = self
            .command_for_allocator(&allocator_id, &command_id)
            .await?
            .ok_or_else(|| anyhow!("allocator command disappeared"))?;
        Ok((command, created))
    }

    pub async fn command_for_allocator(
        &self,
        allocator_id: &str,
        id: &str,
    ) -> Result<Option<AllocatorCommandRecord>> {
        let allocator_id = allocator_id.to_string();
        let id = id.to_string();
        Ok(self
            .connection
            .call(move |db| {
                db.query_row(
                    "SELECT id, allocator_id, idempotency_key, op, payload_json,
                            state, result_json, error, created_at, updated_at
                     FROM allocator_commands WHERE allocator_id = ?1 AND id = ?2",
                    params![allocator_id, id],
                    command_from_row,
                )
                .optional()
            })
            .await?)
    }

    pub async fn pending_commands(
        &self,
        allocator_id: &str,
    ) -> Result<Vec<AllocatorCommandRecord>> {
        let allocator_id = allocator_id.to_string();
        Ok(self
            .connection
            .call(move |db| {
                let mut statement = db.prepare(
                    "SELECT id, allocator_id, idempotency_key, op, payload_json,
                            state, result_json, error, created_at, updated_at
                     FROM allocator_commands
                     WHERE allocator_id = ?1 AND state IN ('pending', 'sending')
                     ORDER BY created_at, id",
                )?;
                let mut rows = statement.query(params![allocator_id])?;
                let mut commands = Vec::new();
                while let Some(row) = rows.next()? {
                    commands.push(command_from_row(row)?);
                }
                Ok::<_, SqliteError>(commands)
            })
            .await?)
    }

    pub async fn list_commands(&self, allocator_id: &str) -> Result<Vec<AllocatorCommandRecord>> {
        let allocator_id = allocator_id.to_string();
        Ok(self
            .connection
            .call(move |db| {
                let mut statement = db.prepare(
                    "SELECT id, allocator_id, idempotency_key, op, payload_json,
                            state, result_json, error, created_at, updated_at
                     FROM allocator_commands
                     WHERE allocator_id = ?1 ORDER BY created_at, id",
                )?;
                let mut rows = statement.query(params![allocator_id])?;
                let mut commands = Vec::new();
                while let Some(row) = rows.next()? {
                    commands.push(command_from_row(row)?);
                }
                Ok::<_, SqliteError>(commands)
            })
            .await?)
    }

    pub async fn reset_sending_commands(&self, allocator_id: &str) -> Result<()> {
        let allocator_id = allocator_id.to_string();
        let now = now_text();
        self.connection
            .call(move |db| {
                db.execute(
                    "UPDATE allocator_commands
                     SET state = 'pending', updated_at = ?2
                     WHERE allocator_id = ?1 AND state = 'sending'",
                    params![allocator_id, now],
                )?;
                Ok::<_, SqliteError>(())
            })
            .await?;
        Ok(())
    }

    pub async fn mark_command_sending(&self, command_id: &str) -> Result<()> {
        let command_id = command_id.to_string();
        let now = now_text();
        self.connection
            .call(move |db| {
                db.execute(
                    "UPDATE allocator_commands
                     SET state = 'sending', updated_at = ?2
                     WHERE id = ?1 AND state = 'pending'",
                    params![command_id, now],
                )?;
                Ok::<_, SqliteError>(())
            })
            .await?;
        Ok(())
    }

    pub async fn finish_command(
        &self,
        allocator_id: &str,
        command_id: &str,
        ok: bool,
        result: Option<Value>,
        error: Option<&str>,
    ) -> Result<bool> {
        let allocator_id = allocator_id.to_string();
        let command_id = command_id.to_string();
        let error = error.map(str::to_string);
        let result_for_db = result.clone();
        let applied = self
            .connection
            .call(move |db| {
                let transaction = db.transaction()?;
                let command: Option<(String, String)> = transaction
                    .query_row(
                        "SELECT state, payload_json FROM allocator_commands
                         WHERE allocator_id = ?1 AND id = ?2",
                        params![allocator_id, command_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let Some((state, payload)) = command else {
                    return Err(invalid_query("unknown allocator command"));
                };
                if state != "sending" {
                    return Ok::<_, SqliteError>(false);
                }
                let payload: Value = serde_json::from_str(&payload)
                    .map_err(|error| invalid_query(error.to_string()))?;
                let session_id = payload
                    .pointer("/session/id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid_query("allocate command has no session id"))?
                    .to_string();
                let executor_id = payload
                    .pointer("/executor/id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid_query("allocate command has no executor id"))?
                    .to_string();
                let now = now_text();
                let mut effective_ok = ok;
                let mut failure = error;
                let mut cwd_for_binding = None;
                if ok {
                    match result.as_ref() {
                        Some(value) => {
                            let result_executor = value
                                .get("executor_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let cwd = value.get("cwd").and_then(Value::as_str).unwrap_or_default();
                            if result_executor != executor_id {
                                effective_ok = false;
                                failure =
                                    Some("allocator returned a different executor id".to_string());
                            } else if let Ok(normalized_cwd) =
                                crate::remote::protocol::normalize_remote_cwd(cwd)
                            {
                                cwd_for_binding = Some(normalized_cwd);
                            } else {
                                effective_ok = false;
                                failure = Some("allocator returned an unusable cwd".to_string());
                            }
                        }
                        None => {
                            effective_ok = false;
                            failure = Some("allocator returned no result".to_string());
                        }
                    }
                } else if failure.is_none() {
                    failure = Some("allocator allocation failed".to_string());
                }
                if effective_ok {
                    let existing: Option<(Option<String>, String)> = transaction
                        .query_row(
                            "SELECT cwd, state FROM session_bindings WHERE executor_id = ?1",
                            params![executor_id],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()?;
                    let Some((existing_cwd, binding_state)) = existing else {
                        return Err(invalid_query("session binding disappeared"));
                    };
                    if binding_state == "failed" {
                        effective_ok = false;
                        failure = Some("session binding is already failed".to_string());
                    } else if existing_cwd
                        .as_deref()
                        .is_some_and(|existing| Some(existing) != cwd_for_binding.as_deref())
                    {
                        effective_ok = false;
                        failure = Some("allocator cwd does not match the executor cwd".to_string());
                    }
                }
                let (status, command_error) = if effective_ok {
                    ("succeeded", None)
                } else {
                    ("failed", failure)
                };
                if effective_ok {
                    transaction.execute(
                        "UPDATE session_bindings
                         SET cwd = ?2, state = 'offline', error = NULL, updated_at = ?3
                         WHERE executor_id = ?1 AND state != 'online'",
                        params![executor_id, cwd_for_binding, now],
                    )?;
                } else {
                    transaction.execute(
                        "UPDATE session_bindings
                         SET state = 'failed', error = ?2, updated_at = ?3
                         WHERE session_id = ?1",
                        params![session_id, command_error, now],
                    )?;
                }
                let result_json = result_for_db
                    .map(|value| serde_json::to_string(&value))
                    .transpose()
                    .map_err(|error| invalid_query(error.to_string()))?;
                transaction.execute(
                    "UPDATE allocator_commands
                     SET state = ?3, result_json = ?4, error = ?5, updated_at = ?6
                     WHERE allocator_id = ?1 AND id = ?2 AND state = 'sending'",
                    params![
                        allocator_id,
                        command_id,
                        status,
                        result_json,
                        command_error,
                        now
                    ],
                )?;
                transaction.commit()?;
                Ok::<_, SqliteError>(true)
            })
            .await?;
        Ok(applied)
    }
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS control_meta (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS allocators (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  token_hash TEXT NOT NULL UNIQUE,
  capabilities_json TEXT NOT NULL,
  state TEXT NOT NULL,
  last_seen_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS executors (
  id TEXT PRIMARY KEY,
  token_hash TEXT NOT NULL UNIQUE,
  allocator_id TEXT NOT NULL,
  capabilities_json TEXT NOT NULL,
  state TEXT NOT NULL,
  last_seen_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY(allocator_id) REFERENCES allocators(id)
);
CREATE INDEX IF NOT EXISTS executors_allocator_id ON executors(allocator_id);
CREATE TABLE IF NOT EXISTS session_bindings (
  session_id TEXT PRIMARY KEY,
  executor_id TEXT NOT NULL UNIQUE,
  cwd TEXT,
  binding_generation INTEGER NOT NULL,
  state TEXT NOT NULL,
  error TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY(executor_id) REFERENCES executors(id)
);
CREATE TABLE IF NOT EXISTS allocator_commands (
  id TEXT PRIMARY KEY,
  allocator_id TEXT NOT NULL,
  idempotency_key TEXT NOT NULL,
  op TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  state TEXT NOT NULL,
  result_json TEXT,
  error TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE(allocator_id, idempotency_key),
  FOREIGN KEY(allocator_id) REFERENCES allocators(id)
);
CREATE INDEX IF NOT EXISTS allocator_commands_pending
  ON allocator_commands(allocator_id, state, created_at);
"#;

fn prepare_schema(
    db: &mut tokio_rusqlite::rusqlite::Connection,
) -> tokio_rusqlite::rusqlite::Result<()> {
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version < 2 {
        db.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DROP TABLE IF EXISTS session_bindings;
             DROP TABLE IF EXISTS workspaces;
             DROP TABLE IF EXISTS machines;
             DROP TABLE IF EXISTS executors;
             DROP TABLE IF EXISTS allocator_commands;
             DROP TABLE IF EXISTS session_binding_counters;
             PRAGMA user_version = 2;
             PRAGMA foreign_keys = ON;",
        )?;
    }
    Ok(())
}

fn executor_from_row(
    row: &tokio_rusqlite::rusqlite::Row<'_>,
) -> tokio_rusqlite::rusqlite::Result<ExecutorRecord> {
    Ok(ExecutorRecord {
        id: row.get(0)?,
        allocator_id: row.get(1)?,
        capabilities: serde_json::from_str(&row.get::<_, String>(2)?)
            .map_err(|error| invalid_query(error.to_string()))?,
        state: row.get(3)?,
        last_seen_at: row.get(4)?,
        created_at: row.get(5)?,
    })
}

fn binding_from_row(
    row: &tokio_rusqlite::rusqlite::Row<'_>,
) -> tokio_rusqlite::rusqlite::Result<SessionBindingRecord> {
    Ok(SessionBindingRecord {
        session_id: row.get(0)?,
        executor_id: row.get(1)?,
        cwd: row.get(2)?,
        binding_generation: row.get(3)?,
        state: row.get(4)?,
        error: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

fn command_from_row(
    row: &tokio_rusqlite::rusqlite::Row<'_>,
) -> tokio_rusqlite::rusqlite::Result<AllocatorCommandRecord> {
    Ok(AllocatorCommandRecord {
        id: row.get(0)?,
        allocator_id: row.get(1)?,
        idempotency_key: row.get(2)?,
        op: row.get(3)?,
        payload: serde_json::from_str(&row.get::<_, String>(4)?)
            .map_err(|error| invalid_query(error.to_string()))?,
        state: row.get(5)?,
        result: row
            .get::<_, Option<String>>(6)?
            .map(|text| {
                serde_json::from_str(&text).map_err(|error| invalid_query(error.to_string()))
            })
            .transpose()?,
        error: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn validate_token(token: &str) -> Result<()> {
    if token.trim().is_empty() {
        bail!("token cannot be empty");
    }
    Ok(())
}

fn validate_id(value: &str, field: &str) -> Result<()> {
    if value.trim().is_empty() {
        bail!("{field} cannot be empty");
    }
    Ok(())
}

fn hash_token(token: &str) -> String {
    crate::hex_lower(&Sha256::digest(token.as_bytes()))
}

fn json_text(value: &Value) -> Result<String> {
    serde_json::to_string(value).context("cannot serialize control-plane value")
}

fn new_id() -> String {
    Uuid::now_v7().simple().to_string()
}

fn generate_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

async fn load_or_create_server_key(
    path: &Path,
    expected_key_id: Option<&str>,
) -> Result<(String, String)> {
    let key_path = path.with_extension("key");
    let deadline = Instant::now() + Duration::from_secs(5);
    let existing = read_nonempty_key(&key_path, deadline).await?;
    if let Some(key) = existing {
        let key_id = control_key_id(&key);
        if expected_key_id.is_some_and(|expected| expected != key_id) {
            bail!("control key file does not match the database");
        }
        return Ok((key, key_id));
    }
    if expected_key_id.is_some() {
        bail!(
            "control key file is missing; restore {} before starting UAT",
            key_path.display()
        );
    }
    let key = generate_token();
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&key_path)
        .await;
    if let Err(error) = &file
        && error.kind() == std::io::ErrorKind::AlreadyExists
    {
        let key = read_nonempty_key(&key_path, deadline)
            .await?
            .ok_or_else(|| anyhow!("control key file disappeared while being created"))?;
        let key_id = control_key_id(&key);
        if expected_key_id.is_some_and(|expected| expected != key_id) {
            bail!("control key file does not match the database");
        }
        return Ok((key, key_id));
    }
    let mut file = file.context("cannot create control key file")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .await?;
    }
    file.write_all(key.as_bytes()).await?;
    file.flush().await?;
    Ok((key.clone(), control_key_id(&key)))
}

async fn read_nonempty_key(path: &Path, deadline: Instant) -> Result<Option<String>> {
    loop {
        match tokio::fs::read_to_string(path).await {
            Ok(key) if !key.trim().is_empty() => return Ok(Some(key.trim().to_string())),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("cannot read control key file"),
        }
        if Instant::now() >= deadline {
            bail!("control key file is empty: {}", path.display());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn control_key_id(key: &str) -> String {
    crate::hex_lower(&Sha256::digest(key.as_bytes()))
}

fn now_text() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn invalid_query(message: impl Into<String>) -> SqliteError {
    SqliteError::InvalidParameterName(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn plane() -> (tempfile::TempDir, ControlPlane) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("control.db");
        let plane = ControlPlane::open_at(&path).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path.with_extension("key"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        (temp, plane)
    }

    async fn allocate(
        plane: &ControlPlane,
        allocator_id: &str,
        session_id: &str,
        executor_id: &str,
        key: &str,
    ) -> AllocatorCommandRecord {
        let command_id = format!("command-{executor_id}");
        let token_hash = plane.executor_token_hash(&command_id, executor_id);
        plane
            .create_allocated_executor_command(AllocatedExecutorCommand {
                allocator_id,
                command_id: &command_id,
                executor_id,
                session_id,
                idempotency_key: key,
                payload: json!({
                    "session": {"id": session_id},
                    "executor": {"id": executor_id, "control_url": "http://127.0.0.1:8737"}
                }),
                token_hash: &token_hash,
                capabilities: vec!["read".to_string()],
            })
            .await
            .unwrap()
            .0
    }

    #[tokio::test]
    async fn allocation_is_one_to_one_and_fills_the_binding() {
        let (_temp, plane) = plane().await;
        let allocator = plane
            .register_allocator(Some("test"), "allocator-token", vec![])
            .await
            .unwrap();
        let command = allocate(
            &plane,
            &allocator.id,
            "session-1",
            "executor-1",
            "session-1",
        )
        .await;
        let binding = plane
            .binding_for_session("session-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(binding.executor_id, "executor-1");
        assert_eq!(binding.state, "allocating");
        assert_eq!(binding.cwd, None);

        assert!(
            plane
                .create_allocated_executor_command(AllocatedExecutorCommand {
                    allocator_id: &allocator.id,
                    command_id: "other-command",
                    executor_id: "executor-3",
                    session_id: "session-1",
                    idempotency_key: "other",
                    payload: json!({}),
                    token_hash: "unused",
                    capabilities: vec![],
                })
                .await
                .is_err()
        );

        plane.mark_command_sending(&command.id).await.unwrap();
        let cwd = std::env::temp_dir().join("uat-remote-work");
        let cwd = cwd.to_string_lossy().into_owned();
        let cwd_with_separator = format!("{cwd}{}", std::path::MAIN_SEPARATOR);
        assert!(
            plane
                .finish_command(
                    &allocator.id,
                    &command.id,
                    true,
                    Some(json!({"executor_id": "executor-1", "cwd": cwd_with_separator})),
                    None,
                )
                .await
                .unwrap()
        );
        let binding = plane
            .binding_for_session("session-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(binding.state, "offline");
        assert_eq!(binding.cwd.as_deref(), Some(cwd.as_str()));

        let token = plane.executor_enrollment_token(&command.id, "executor-1");
        assert_eq!(
            plane.authenticate_executor(&token).await.unwrap().id,
            "executor-1"
        );
        let binding = plane.activate_binding("executor-1", &cwd).await.unwrap();
        assert_eq!(binding.state, "online");
        assert_eq!(binding.session_id, "session-1");
    }

    #[tokio::test]
    async fn allocator_commands_are_idempotent() {
        let (_temp, plane) = plane().await;
        let allocator = plane
            .register_allocator(None, "allocator-token", vec![])
            .await
            .unwrap();
        let first = allocate(&plane, &allocator.id, "session-1", "executor-1", "same-key").await;
        let second = allocate(&plane, &allocator.id, "session-2", "executor-2", "same-key").await;
        assert_eq!(first.id, second.id);
        assert!(
            plane
                .binding_for_session("session-2")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn invalid_allocation_cwd_marks_the_binding_failed() {
        let (_temp, plane) = plane().await;
        let allocator = plane
            .register_allocator(None, "allocator-token", vec![])
            .await
            .unwrap();
        let command = allocate(
            &plane,
            &allocator.id,
            "session-1",
            "executor-1",
            "session-1",
        )
        .await;
        plane.mark_command_sending(&command.id).await.unwrap();
        let root = std::env::current_dir()
            .unwrap()
            .ancestors()
            .last()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        plane
            .finish_command(
                &allocator.id,
                &command.id,
                true,
                Some(json!({"executor_id": "executor-1", "cwd": root.as_str()})),
                None,
            )
            .await
            .unwrap();
        let binding = plane
            .binding_for_session("session-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(binding.state, "failed");
        assert!(binding.error.is_some());
        assert!(plane.activate_binding("executor-1", &root).await.is_err());
    }

    #[tokio::test]
    async fn concurrent_initializers_share_a_fresh_database() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("control.db");
        let planes =
            futures_util::future::join_all((0..8).map(|_| ControlPlane::open_at(&path))).await;
        let planes = planes
            .into_iter()
            .map(|plane| plane.unwrap())
            .collect::<Vec<_>>();
        assert_eq!(planes.len(), 8);
        drop(planes);
        drop(ControlPlane::open_at(&path).await.unwrap());
    }

    #[tokio::test]
    async fn old_remote_schema_is_rebuilt() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("control.db");
        let db = tokio_rusqlite::rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE machines (id TEXT PRIMARY KEY);
             CREATE TABLE workspaces (id TEXT PRIMARY KEY);
             CREATE TABLE executors (
               id TEXT PRIMARY KEY,
               token_hash TEXT NOT NULL UNIQUE,
               machine_id TEXT,
               allocation_mode TEXT NOT NULL,
               sandboxed INTEGER NOT NULL,
               capabilities_json TEXT NOT NULL,
               state TEXT NOT NULL,
               last_seen_at TEXT,
               created_at TEXT NOT NULL,
               updated_at TEXT NOT NULL
             );
             CREATE TABLE session_bindings (
               session_id TEXT PRIMARY KEY,
               executor_id TEXT NOT NULL UNIQUE,
               workspace_id TEXT NOT NULL,
               binding_generation INTEGER NOT NULL,
               state TEXT NOT NULL,
               created_at TEXT NOT NULL,
               updated_at TEXT NOT NULL
             );
             CREATE TABLE allocator_commands (id TEXT PRIMARY KEY);",
        )
        .unwrap();
        drop(db);

        let plane = ControlPlane::open_at(&path).await.unwrap();
        assert!(plane.list_executors().await.unwrap().is_empty());
        assert!(plane.list_allocators().await.unwrap().is_empty());
        let db = tokio_rusqlite::rusqlite::Connection::open(&path).unwrap();
        let version: i64 = db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 2);
    }

    #[tokio::test]
    async fn missing_or_wrong_control_key_is_rejected() {
        let (temp, plane) = plane().await;
        let path = temp.path().join("control.db");
        drop(plane);
        tokio::fs::remove_file(path.with_extension("key"))
            .await
            .unwrap();
        let error = ControlPlane::open_at(&path).await.err().unwrap();
        assert!(error.to_string().contains("key file is missing"));
        tokio::fs::write(path.with_extension("key"), "wrong-key")
            .await
            .unwrap();
        let error = ControlPlane::open_at(&path).await.err().unwrap();
        assert!(error.to_string().contains("does not match"));
    }
}
