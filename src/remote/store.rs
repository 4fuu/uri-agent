use crate::remote::hub::SharedRemoteHub;
use crate::remote::protocol::AllocationMode;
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
    server_secret: String,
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
pub struct MachineRecord {
    pub id: String,
    pub allocator_id: String,
    pub external_id: Option<String>,
    pub state: String,
    pub spec: Value,
    pub labels: Value,
    pub last_seen_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRecord {
    pub id: String,
    pub machine_id: Option<String>,
    pub external_ref: Option<String>,
    pub state: String,
    pub spec: Value,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutorRecord {
    pub id: String,
    pub machine_id: Option<String>,
    pub allocation_mode: AllocationMode,
    pub sandboxed: bool,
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
    pub workspace_id: String,
    pub binding_generation: i64,
    pub state: String,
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
    pub idempotency_key: &'a str,
    pub payload: Value,
    pub token_hash: &'a str,
    pub machine_id: &'a str,
    pub workspace_id: &'a str,
    pub session_id: &'a str,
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
        let (server_secret, key_id) =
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
            server_secret,
        })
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

    pub async fn register_machine(
        &self,
        allocator_id: &str,
        external_id: Option<&str>,
        state: &str,
        spec: Value,
        labels: Value,
    ) -> Result<MachineRecord> {
        let id = new_id();
        self.register_machine_with_id(allocator_id, &id, external_id, state, spec, labels)
            .await
    }

    pub async fn register_machine_with_id(
        &self,
        allocator_id: &str,
        id: &str,
        external_id: Option<&str>,
        state: &str,
        spec: Value,
        labels: Value,
    ) -> Result<MachineRecord> {
        validate_id(allocator_id, "allocator_id")?;
        validate_id(id, "machine_id")?;
        let allocator_id = allocator_id.to_string();
        let external_id = external_id.map(str::to_string);
        let state = state.to_string();
        let spec_json = json_text(&spec)?;
        let labels_json = json_text(&labels)?;
        let now = now_text();
        let id = id.to_string();
        let id_for_db = id.clone();
        self.connection
            .call(move |db| {
                let existing_allocator: Option<String> = db
                    .query_row(
                        "SELECT allocator_id FROM machines WHERE id = ?1",
                        params![id_for_db],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(existing_allocator) = existing_allocator.as_deref() {
                    if existing_allocator != allocator_id {
                        return Err(invalid_query("machine belongs to another allocator"));
                    }
                    db.execute(
                        "UPDATE machines
                         SET external_id = ?2, state = ?3, spec_json = ?4,
                             labels_json = ?5, last_seen_at = ?6, updated_at = ?6
                         WHERE id = ?1",
                        params![id_for_db, external_id, state, spec_json, labels_json, now],
                    )?;
                } else {
                    db.execute(
                        "INSERT INTO machines
                         (id, allocator_id, external_id, state, spec_json, labels_json,
                          last_seen_at, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?7)",
                        params![
                            id_for_db,
                            allocator_id,
                            external_id,
                            state,
                            spec_json,
                            labels_json,
                            now
                        ],
                    )?;
                }
                Ok::<_, SqliteError>(())
            })
            .await?;
        self.machine(&id)
            .await?
            .ok_or_else(|| anyhow!("machine registration disappeared"))
    }

    pub async fn machine(&self, id: &str) -> Result<Option<MachineRecord>> {
        let id = id.to_string();
        Ok(self
            .connection
            .call(move |db| {
                db.query_row(
                    "SELECT id, allocator_id, external_id, state, spec_json, labels_json,
                            last_seen_at, created_at, updated_at
                     FROM machines WHERE id = ?1",
                    params![id],
                    machine_from_row,
                )
                .optional()
            })
            .await?)
    }

    pub async fn update_machine(
        &self,
        allocator_id: &str,
        machine_id: &str,
        state: &str,
        external_id: Option<&str>,
    ) -> Result<()> {
        let allocator_id = allocator_id.to_string();
        let machine_id = machine_id.to_string();
        let state = state.to_string();
        let external_id = external_id.map(str::to_string);
        let now = now_text();
        let updated = self
            .connection
            .call(move |db| {
                let updated = db.execute(
                    "UPDATE machines
                     SET state = ?3, external_id = COALESCE(?4, external_id),
                         last_seen_at = ?5, updated_at = ?5
                     WHERE id = ?2 AND allocator_id = ?1",
                    params![allocator_id, machine_id, state, external_id, now],
                )?;
                Ok::<_, SqliteError>(updated)
            })
            .await?;
        if updated == 0 {
            bail!("machine does not belong to allocator");
        }
        Ok(())
    }

    pub async fn list_machines(&self, allocator_id: Option<&str>) -> Result<Vec<MachineRecord>> {
        let allocator_id = allocator_id.map(str::to_string);
        Ok(self
            .connection
            .call(move |db| {
                let mut statement = if allocator_id.is_some() {
                    db.prepare(
                        "SELECT id, allocator_id, external_id, state, spec_json, labels_json,
                                last_seen_at, created_at, updated_at
                         FROM machines WHERE allocator_id = ?1 ORDER BY created_at, id",
                    )?
                } else {
                    db.prepare(
                        "SELECT id, allocator_id, external_id, state, spec_json, labels_json,
                                last_seen_at, created_at, updated_at
                         FROM machines ORDER BY created_at, id",
                    )?
                };
                let mut rows = if let Some(allocator_id) = allocator_id.as_deref() {
                    statement.query(params![allocator_id])?
                } else {
                    statement.query([])?
                };
                let mut machines = Vec::new();
                while let Some(row) = rows.next()? {
                    machines.push(machine_from_row(row)?);
                }
                Ok::<_, SqliteError>(machines)
            })
            .await?)
    }

    pub async fn create_workspace(
        &self,
        machine_id: Option<&str>,
        external_ref: Option<&str>,
        spec: Value,
    ) -> Result<WorkspaceRecord> {
        if let Some(machine_id) = machine_id {
            validate_id(machine_id, "machine_id")?;
        }
        let id = new_id();
        let id_for_db = id.clone();
        let machine_id = machine_id.map(str::to_string);
        let external_ref = external_ref.map(str::to_string);
        let spec_json = json_text(&spec)?;
        let now = now_text();
        self.connection
            .call(move |db| {
                db.execute(
                    "INSERT INTO workspaces
                     (id, machine_id, external_ref, state, spec_json, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'registered', ?4, ?5, ?5)",
                    params![id_for_db, machine_id, external_ref, spec_json, now],
                )?;
                Ok::<_, SqliteError>(())
            })
            .await?;
        self.workspace(&id)
            .await?
            .ok_or_else(|| anyhow!("workspace registration disappeared"))
    }

    pub async fn workspace(&self, id: &str) -> Result<Option<WorkspaceRecord>> {
        let id = id.to_string();
        Ok(self
            .connection
            .call(move |db| {
                db.query_row(
                    "SELECT id, machine_id, external_ref, state, spec_json, created_at, updated_at
                     FROM workspaces WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok(WorkspaceRecord {
                            id: row.get(0)?,
                            machine_id: row.get(1)?,
                            external_ref: row.get(2)?,
                            state: row.get(3)?,
                            spec: serde_json::from_str(&row.get::<_, String>(4)?)
                                .map_err(|error| invalid_query(error.to_string()))?,
                            created_at: row.get(5)?,
                            updated_at: row.get(6)?,
                        })
                    },
                )
                .optional()
            })
            .await?)
    }

    pub async fn register_executor(
        &self,
        token: &str,
        machine_id: Option<&str>,
        allocation_mode: AllocationMode,
        capabilities: Vec<String>,
    ) -> Result<ExecutorRecord> {
        validate_token(token)?;
        match allocation_mode {
            AllocationMode::Direct if machine_id.is_some() => {
                bail!("direct executors cannot be attached to a machine")
            }
            AllocationMode::Allocated if machine_id.is_none() => {
                bail!("allocated executors require a machine_id")
            }
            _ => {}
        }
        let sandboxed = allocation_mode == AllocationMode::Allocated;
        let token_hash = hash_token(token);
        let machine_id = machine_id.map(str::to_string);
        let capabilities_json = serde_json::to_string(&capabilities)?;
        let mode_text = match allocation_mode {
            AllocationMode::Direct => "direct",
            AllocationMode::Allocated => "allocated",
        };
        let now = now_text();
        let id = new_id();
        let id_for_db = id.clone();
        self.connection
            .call(move |db| {
                db.execute(
                    "INSERT INTO executors
                     (id, token_hash, machine_id, allocation_mode, sandboxed,
                      capabilities_json, state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'offline', ?7, ?7)",
                    params![
                        id_for_db,
                        token_hash,
                        machine_id,
                        mode_text,
                        sandboxed,
                        capabilities_json,
                        now
                    ],
                )?;
                Ok::<_, SqliteError>(())
            })
            .await?;
        self.executor(&id)
            .await?
            .ok_or_else(|| anyhow!("executor registration disappeared"))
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
                    "SELECT id, machine_id, allocation_mode, sandboxed, capabilities_json,
                            state, last_seen_at, created_at
                     FROM executors WHERE id = ?1",
                    params![id],
                    |row| {
                        let mode: String = row.get(2)?;
                        let allocation_mode = match mode.as_str() {
                            "direct" => AllocationMode::Direct,
                            "allocated" => AllocationMode::Allocated,
                            other => {
                                return Err(invalid_query(format!(
                                    "unknown allocation mode {other}"
                                )));
                            }
                        };
                        Ok(ExecutorRecord {
                            id: row.get(0)?,
                            machine_id: row.get(1)?,
                            allocation_mode,
                            sandboxed: row.get(3)?,
                            capabilities: serde_json::from_str(&row.get::<_, String>(4)?)
                                .map_err(|error| invalid_query(error.to_string()))?,
                            state: row.get(5)?,
                            last_seen_at: row.get(6)?,
                            created_at: row.get(7)?,
                        })
                    },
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
                    "SELECT id, machine_id, allocation_mode, sandboxed, capabilities_json,
                            state, last_seen_at, created_at
                     FROM executors ORDER BY created_at, id",
                )?;
                let mut rows = statement.query([])?;
                let mut executors = Vec::new();
                while let Some(row) = rows.next()? {
                    let mode: String = row.get(2)?;
                    let allocation_mode = match mode.as_str() {
                        "direct" => AllocationMode::Direct,
                        "allocated" => AllocationMode::Allocated,
                        other => {
                            return Err(invalid_query(format!("unknown allocation mode {other}")));
                        }
                    };
                    executors.push(ExecutorRecord {
                        id: row.get(0)?,
                        machine_id: row.get(1)?,
                        allocation_mode,
                        sandboxed: row.get(3)?,
                        capabilities: serde_json::from_str(&row.get::<_, String>(4)?)
                            .map_err(|error| invalid_query(error.to_string()))?,
                        state: row.get(5)?,
                        last_seen_at: row.get(6)?,
                        created_at: row.get(7)?,
                    });
                }
                Ok::<_, SqliteError>(executors)
            })
            .await?)
    }

    pub fn executor_enrollment_token(&self, command_id: &str, executor_id: &str) -> String {
        let digest = Sha256::digest(
            format!("{}:{}:{}", self.server_secret, command_id, executor_id).as_bytes(),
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

    pub async fn bind_session(
        &self,
        session_id: &str,
        executor_id: &str,
        workspace_id: &str,
    ) -> Result<SessionBindingRecord> {
        validate_id(session_id, "session_id")?;
        validate_id(executor_id, "executor_id")?;
        validate_id(workspace_id, "workspace_id")?;
        let session_id = session_id.to_string();
        let session_id_for_db = session_id.clone();
        let executor_id = executor_id.to_string();
        let workspace_id = workspace_id.to_string();
        let now = now_text();
        self.connection
            .call(move |db| {
                let session_id = session_id_for_db;
                let transaction = db.transaction()?;
                let executor_exists: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM executors WHERE id = ?1)",
                    params![executor_id],
                    |row| row.get(0),
                )?;
                if !executor_exists {
                    return Err(invalid_query("unknown executor_id"));
                }
                let workspace_exists: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM workspaces WHERE id = ?1)",
                    params![workspace_id],
                    |row| row.get(0),
                )?;
                if !workspace_exists {
                    return Err(invalid_query("unknown workspace_id"));
                }
                let existing: Option<(String, String, i64)> = transaction
                    .query_row(
                        "SELECT executor_id, workspace_id, binding_generation
                         FROM session_bindings WHERE session_id = ?1",
                        params![session_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                if let Some((bound_executor, bound_workspace, generation)) = existing {
                    if bound_executor != executor_id || bound_workspace != workspace_id {
                        return Err(invalid_query(
                            "session is already bound to a different executor or workspace",
                        ));
                    }
                    transaction.execute(
                        "UPDATE session_bindings
                         SET state = 'bound', updated_at = ?2
                         WHERE session_id = ?1",
                        params![session_id, now],
                    )?;
                    transaction.commit()?;
                    return Ok(generation);
                }
                let executor_bound: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM session_bindings WHERE executor_id = ?1)",
                    params![executor_id],
                    |row| row.get(0),
                )?;
                if executor_bound {
                    return Err(invalid_query(
                        "executor is already bound to another session",
                    ));
                }
                let current_generation: i64 = transaction
                    .query_row(
                        "SELECT generation FROM session_binding_counters WHERE session_id = ?1",
                        params![session_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(0);
                let generation = current_generation + 1;
                transaction.execute(
                    "INSERT INTO session_binding_counters(session_id, generation)
                     VALUES (?1, ?2)
                     ON CONFLICT(session_id) DO UPDATE SET generation = ?2",
                    params![session_id, generation],
                )?;
                transaction.execute(
                    "INSERT INTO session_bindings
                     (session_id, executor_id, workspace_id, binding_generation,
                      state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'bound', ?5, ?5)",
                    params![session_id, executor_id, workspace_id, generation, now],
                )?;
                transaction.commit()?;
                Ok::<_, SqliteError>(generation)
            })
            .await?;
        self.binding_for_session(&session_id)
            .await?
            .ok_or_else(|| anyhow!("session binding disappeared"))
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
                    "SELECT session_id, executor_id, workspace_id, binding_generation,
                            state, created_at, updated_at
                     FROM session_bindings WHERE session_id = ?1",
                    params![session_id],
                    |row| {
                        Ok(SessionBindingRecord {
                            session_id: row.get(0)?,
                            executor_id: row.get(1)?,
                            workspace_id: row.get(2)?,
                            binding_generation: row.get(3)?,
                            state: row.get(4)?,
                            created_at: row.get(5)?,
                            updated_at: row.get(6)?,
                        })
                    },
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
                    "SELECT session_id, executor_id, workspace_id, binding_generation,
                            state, created_at, updated_at
                     FROM session_bindings WHERE executor_id = ?1",
                    params![executor_id],
                    |row| {
                        Ok(SessionBindingRecord {
                            session_id: row.get(0)?,
                            executor_id: row.get(1)?,
                            workspace_id: row.get(2)?,
                            binding_generation: row.get(3)?,
                            state: row.get(4)?,
                            created_at: row.get(5)?,
                            updated_at: row.get(6)?,
                        })
                    },
                )
                .optional()
            })
            .await?)
    }

    pub async fn unbind_session(&self, session_id: &str) -> Result<bool> {
        let session_id = session_id.to_string();
        Ok(self
            .connection
            .call(move |db| {
                let removed = db.execute(
                    "DELETE FROM session_bindings WHERE session_id = ?1",
                    params![session_id],
                )?;
                Ok::<_, SqliteError>(removed > 0)
            })
            .await?)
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
                     WHERE session_id = ?1",
                    params![session_id, state, now],
                )?;
                Ok::<_, SqliteError>(())
            })
            .await?;
        Ok(())
    }

    pub async fn create_command(
        &self,
        allocator_id: &str,
        idempotency_key: &str,
        op: &str,
        payload: Value,
    ) -> Result<(AllocatorCommandRecord, bool)> {
        let id = new_id();
        self.create_command_with_id(allocator_id, &id, idempotency_key, op, payload)
            .await
    }

    pub async fn create_command_with_id(
        &self,
        allocator_id: &str,
        id: &str,
        idempotency_key: &str,
        op: &str,
        payload: Value,
    ) -> Result<(AllocatorCommandRecord, bool)> {
        validate_id(allocator_id, "allocator_id")?;
        validate_id(id, "command_id")?;
        validate_id(idempotency_key, "idempotency_key")?;
        validate_id(op, "op")?;
        let allocator_id = allocator_id.to_string();
        let id = id.to_string();
        let idempotency_key = idempotency_key.to_string();
        let op = op.to_string();
        let payload_json = json_text(&payload)?;
        let now = now_text();
        let allocator_id_for_db = allocator_id.clone();
        let idempotency_key_for_db = idempotency_key.clone();
        let created = self
            .connection
            .call(move |db| {
                let inserted = db.execute(
                    "INSERT INTO allocator_commands
                     (id, allocator_id, idempotency_key, op, payload_json,
                      state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?6)
                     ON CONFLICT(allocator_id, idempotency_key) DO NOTHING",
                    params![
                        id,
                        allocator_id_for_db,
                        idempotency_key_for_db,
                        op,
                        payload_json,
                        now
                    ],
                )?;
                Ok::<_, SqliteError>(inserted > 0)
            })
            .await?;
        let command = self
            .command_by_key(&allocator_id, &idempotency_key)
            .await?
            .ok_or_else(|| anyhow!("allocator command disappeared"))?;
        Ok((command, created))
    }

    pub async fn create_allocated_executor_command(
        &self,
        command: AllocatedExecutorCommand<'_>,
    ) -> Result<(AllocatorCommandRecord, bool)> {
        let AllocatedExecutorCommand {
            allocator_id,
            command_id,
            executor_id,
            idempotency_key,
            payload,
            token_hash,
            machine_id,
            workspace_id,
            session_id,
            capabilities,
        } = command;
        validate_id(allocator_id, "allocator_id")?;
        validate_id(command_id, "command_id")?;
        validate_id(executor_id, "executor_id")?;
        validate_id(idempotency_key, "idempotency_key")?;
        validate_id(machine_id, "machine_id")?;
        validate_id(workspace_id, "workspace_id")?;
        validate_id(session_id, "session_id")?;
        let allocator_id = allocator_id.to_string();
        let command_id = command_id.to_string();
        let executor_id = executor_id.to_string();
        let idempotency_key = idempotency_key.to_string();
        let payload_json = json_text(&payload)?;
        let token_hash = token_hash.to_string();
        let machine_id = machine_id.to_string();
        let workspace_id = workspace_id.to_string();
        let session_id = session_id.to_string();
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
                let machine_allocator: Option<String> = transaction
                    .query_row(
                        "SELECT allocator_id FROM machines WHERE id = ?1",
                        params![machine_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if machine_allocator.as_deref() != Some(allocator_id.as_str()) {
                    return Err(invalid_query("machine does not belong to allocator"));
                }
                let workspace_machine: Option<Option<String>> = transaction
                    .query_row(
                        "SELECT machine_id FROM workspaces WHERE id = ?1",
                        params![workspace_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(workspace_machine) = workspace_machine else {
                    return Err(invalid_query("unknown workspace"));
                };
                if workspace_machine
                    .as_deref()
                    .is_some_and(|id| id != machine_id.as_str())
                {
                    return Err(invalid_query("workspace belongs to another machine"));
                }
                let session_bound: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM session_bindings WHERE session_id = ?1)",
                    params![session_id],
                    |row| row.get(0),
                )?;
                if session_bound {
                    return Err(invalid_query("session is already bound"));
                }
                let now = now_text();
                transaction.execute(
                    "INSERT INTO executors
                     (id, token_hash, machine_id, allocation_mode, sandboxed,
                      capabilities_json, state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'allocated', 1, ?4, 'offline', ?5, ?5)",
                    params![executor_id, token_hash, machine_id, capabilities_json, now],
                )?;
                let current_generation: i64 = transaction
                    .query_row(
                        "SELECT generation FROM session_binding_counters WHERE session_id = ?1",
                        params![session_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(0);
                let generation = current_generation + 1;
                transaction.execute(
                    "INSERT INTO session_binding_counters(session_id, generation)
                     VALUES (?1, ?2)
                     ON CONFLICT(session_id) DO UPDATE SET generation = ?2",
                    params![session_id, generation],
                )?;
                transaction.execute(
                    "INSERT INTO session_bindings
                     (session_id, executor_id, workspace_id, binding_generation,
                      state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'bound', ?5, ?5)",
                    params![session_id, executor_id, workspace_id, generation, now],
                )?;
                transaction.execute(
                    "INSERT INTO allocator_commands
                     (id, allocator_id, idempotency_key, op, payload_json,
                      state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'ensure', ?4, 'pending', ?5, ?5)",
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

    pub async fn command_by_key(
        &self,
        allocator_id: &str,
        idempotency_key: &str,
    ) -> Result<Option<AllocatorCommandRecord>> {
        let allocator_id = allocator_id.to_string();
        let idempotency_key = idempotency_key.to_string();
        Ok(self
            .connection
            .call(move |db| {
                db.query_row(
                    "SELECT id, allocator_id, idempotency_key, op, payload_json,
                            state, result_json, error, created_at, updated_at
                     FROM allocator_commands
                     WHERE allocator_id = ?1 AND idempotency_key = ?2",
                    params![allocator_id, idempotency_key],
                    |row| {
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
                                    serde_json::from_str(&text)
                                        .map_err(|error| invalid_query(error.to_string()))
                                })
                                .transpose()?,
                            error: row.get(7)?,
                            created_at: row.get(8)?,
                            updated_at: row.get(9)?,
                        })
                    },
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

    pub async fn finish_command_with_machine(
        &self,
        allocator_id: &str,
        command_id: &str,
        ok: bool,
        machine_state: Option<&str>,
        result: Option<Value>,
        error: Option<&str>,
    ) -> Result<bool> {
        let allocator_id = allocator_id.to_string();
        let command_id = command_id.to_string();
        let machine_state = machine_state.map(str::to_string);
        let result_json = result
            .map(|value| serde_json::to_string(&value))
            .transpose()?;
        let error = error.map(str::to_string);
        let status = if ok { "succeeded" } else { "failed" };
        let now = now_text();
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
                if let Some(machine_state) = machine_state.as_deref() {
                    let payload: Value = serde_json::from_str(&payload)
                        .map_err(|error| invalid_query(error.to_string()))?;
                    if let Some(machine_id) = payload
                        .pointer("/machine/id")
                        .and_then(|value| value.as_str())
                    {
                        let updated = transaction.execute(
                            "UPDATE machines
                             SET state = ?3, last_seen_at = ?4, updated_at = ?4
                             WHERE allocator_id = ?1 AND id = ?2",
                            params![allocator_id, machine_id, machine_state, now],
                        )?;
                        if updated == 0 {
                            return Err(invalid_query("machine does not belong to allocator"));
                        }
                    }
                }
                transaction.execute(
                    "UPDATE allocator_commands
                     SET state = ?3, result_json = ?4, error = ?5, updated_at = ?6
                     WHERE allocator_id = ?1 AND id = ?2 AND state = 'sending'",
                    params![allocator_id, command_id, status, result_json, error, now],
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
CREATE TABLE IF NOT EXISTS machines (
  id TEXT PRIMARY KEY,
  allocator_id TEXT NOT NULL,
  external_id TEXT,
  state TEXT NOT NULL,
  spec_json TEXT NOT NULL,
  labels_json TEXT NOT NULL,
  last_seen_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY(allocator_id) REFERENCES allocators(id)
);
CREATE INDEX IF NOT EXISTS machines_allocator_id ON machines(allocator_id);
CREATE TABLE IF NOT EXISTS workspaces (
  id TEXT PRIMARY KEY,
  machine_id TEXT,
  external_ref TEXT,
  state TEXT NOT NULL,
  spec_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY(machine_id) REFERENCES machines(id)
);
CREATE TABLE IF NOT EXISTS executors (
  id TEXT PRIMARY KEY,
  token_hash TEXT NOT NULL UNIQUE,
  machine_id TEXT,
  allocation_mode TEXT NOT NULL CHECK (allocation_mode IN ('direct', 'allocated')),
  sandboxed INTEGER NOT NULL CHECK (sandboxed IN (0, 1)),
  capabilities_json TEXT NOT NULL,
  state TEXT NOT NULL,
  last_seen_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY(machine_id) REFERENCES machines(id)
);
CREATE INDEX IF NOT EXISTS executors_machine_id ON executors(machine_id);
CREATE TABLE IF NOT EXISTS session_binding_counters (
  session_id TEXT PRIMARY KEY,
  generation INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS session_bindings (
  session_id TEXT PRIMARY KEY,
  executor_id TEXT NOT NULL UNIQUE,
  workspace_id TEXT NOT NULL,
  binding_generation INTEGER NOT NULL,
  state TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY(executor_id) REFERENCES executors(id),
  FOREIGN KEY(workspace_id) REFERENCES workspaces(id)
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

fn machine_from_row(
    row: &tokio_rusqlite::rusqlite::Row<'_>,
) -> tokio_rusqlite::rusqlite::Result<MachineRecord> {
    Ok(MachineRecord {
        id: row.get(0)?,
        allocator_id: row.get(1)?,
        external_id: row.get(2)?,
        state: row.get(3)?,
        spec: serde_json::from_str(&row.get::<_, String>(4)?)
            .map_err(|error| invalid_query(error.to_string()))?,
        labels: serde_json::from_str(&row.get::<_, String>(5)?)
            .map_err(|error| invalid_query(error.to_string()))?,
        last_seen_at: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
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

    #[tokio::test]
    async fn session_and_executor_bindings_are_one_to_one() {
        let (_temp, plane) = plane().await;
        let allocator = plane
            .register_allocator(Some("test"), "allocator-token", vec![])
            .await
            .unwrap();
        let machine = plane
            .register_machine(
                &allocator.id,
                Some("vm-1"),
                "running",
                json!({"provider":"test"}),
                json!({}),
            )
            .await
            .unwrap();
        let workspace = plane
            .create_workspace(Some(&machine.id), None, json!({}))
            .await
            .unwrap();
        let first = plane
            .register_executor(
                "executor-1",
                Some(&machine.id),
                AllocationMode::Allocated,
                vec![],
            )
            .await
            .unwrap();
        let second = plane
            .register_executor(
                "executor-2",
                Some(&machine.id),
                AllocationMode::Allocated,
                vec![],
            )
            .await
            .unwrap();

        plane
            .bind_session("session-1", &first.id, &workspace.id)
            .await
            .unwrap();
        assert!(
            plane
                .bind_session("session-2", &first.id, &workspace.id)
                .await
                .is_err()
        );
        assert!(
            plane
                .bind_session("session-1", &second.id, &workspace.id)
                .await
                .is_err()
        );

        plane.unbind_session("session-1").await.unwrap();
        let rebound = plane
            .bind_session("session-1", &second.id, &workspace.id)
            .await
            .unwrap();
        assert_eq!(rebound.binding_generation, 2);
    }

    #[tokio::test]
    async fn allocator_commands_are_idempotent() {
        let (_temp, plane) = plane().await;
        let allocator = plane
            .register_allocator(None, "allocator-token", vec!["sleep".into()])
            .await
            .unwrap();
        let (first, created) = plane
            .create_command(&allocator.id, "key-1", "sleep", json!({"machine":"m1"}))
            .await
            .unwrap();
        let (second, created_again) = plane
            .create_command(&allocator.id, "key-1", "sleep", json!({"machine":"m1"}))
            .await
            .unwrap();
        assert!(created);
        assert!(!created_again);
        assert_eq!(first.id, second.id);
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

    #[tokio::test]
    async fn allocated_ensure_is_atomic_and_its_token_is_stable() {
        let (temp, plane) = plane().await;
        let allocator = plane
            .register_allocator(Some("alloc"), "alloc-token", vec![])
            .await
            .unwrap();
        let machine = plane
            .register_machine(&allocator.id, None, "running", json!({}), json!({}))
            .await
            .unwrap();
        let workspace = plane
            .create_workspace(Some(&machine.id), None, json!({}))
            .await
            .unwrap();
        let command_id = "command-1";
        let executor_id = "executor-1";
        let token = plane.executor_enrollment_token(command_id, executor_id);
        let reopened = ControlPlane::open_at(&temp.path().join("control.db"))
            .await
            .unwrap();
        assert_eq!(
            token,
            reopened.executor_enrollment_token(command_id, executor_id)
        );
        let token_hash = plane.executor_token_hash(command_id, executor_id);
        let (command, created) = plane
            .create_allocated_executor_command(AllocatedExecutorCommand {
                allocator_id: &allocator.id,
                command_id,
                executor_id,
                idempotency_key: "ensure-1",
                payload: json!({"executor": {"id": executor_id}}),
                token_hash: &token_hash,
                machine_id: &machine.id,
                workspace_id: &workspace.id,
                session_id: "session-1",
                capabilities: vec!["read".to_string()],
            })
            .await
            .unwrap();
        assert!(created);
        assert_eq!(command.id, command_id);
        assert_eq!(
            plane.authenticate_executor(&token).await.unwrap().id,
            executor_id
        );
        let (duplicate, created_again) = plane
            .create_allocated_executor_command(AllocatedExecutorCommand {
                allocator_id: &allocator.id,
                command_id: "command-2",
                executor_id: "executor-2",
                idempotency_key: "ensure-1",
                payload: json!({}),
                token_hash: "unused",
                machine_id: &machine.id,
                workspace_id: &workspace.id,
                session_id: "session-2",
                capabilities: vec![],
            })
            .await
            .unwrap();
        assert!(!created_again);
        assert_eq!(duplicate.id, command_id);
    }

    #[tokio::test]
    async fn allocator_writes_are_scoped_to_the_owner() {
        let (_temp, plane) = plane().await;
        let first = plane
            .register_allocator(Some("first"), "first-token", vec![])
            .await
            .unwrap();
        let second = plane
            .register_allocator(Some("second"), "second-token", vec![])
            .await
            .unwrap();
        let machine = plane
            .register_machine(&first.id, None, "running", json!({}), json!({}))
            .await
            .unwrap();
        assert!(
            plane
                .update_machine(&second.id, &machine.id, "stopped", None)
                .await
                .is_err()
        );
        let (command, _) = plane
            .create_command(
                &first.id,
                "key-1",
                "sleep",
                json!({"machine": {"id": machine.id}}),
            )
            .await
            .unwrap();
        plane.mark_command_sending(&command.id).await.unwrap();
        assert!(
            plane
                .finish_command_with_machine(&second.id, &command.id, true, None, None, None,)
                .await
                .is_err()
        );
        assert!(
            plane
                .finish_command_with_machine(
                    &first.id,
                    &command.id,
                    true,
                    Some("stopped"),
                    None,
                    None,
                )
                .await
                .unwrap()
        );
        assert!(
            !plane
                .finish_command_with_machine(
                    &first.id,
                    &command.id,
                    true,
                    Some("running"),
                    None,
                    None,
                )
                .await
                .unwrap()
        );
        assert_eq!(
            plane.machine(&machine.id).await.unwrap().unwrap().state,
            "stopped"
        );
    }

    #[tokio::test]
    async fn direct_executors_cannot_claim_a_machine() {
        let (_temp, plane) = plane().await;
        assert!(
            plane
                .register_executor(
                    "direct-token",
                    Some("machine-1"),
                    AllocationMode::Direct,
                    vec![]
                )
                .await
                .is_err()
        );
    }
}
