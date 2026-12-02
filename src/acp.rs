use crate::agent::{
    AgentHandle, AgentHost, AgentOpenOptions, AgentPrompt, AgentStatus, PromptContent,
};
use crate::config::Config;
use crate::execute;
use agent_client_protocol::v1::ConnectionTo as V1ConnectionTo;
use agent_client_protocol::v1::schema as v1;
use agent_client_protocol::v2::ConnectionTo as V2ConnectionTo;
use agent_client_protocol::v2::schema as v2;
use agent_client_protocol::{Agent, ConnectTo, Error, Stdio};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum HistoryRole {
    User,
    Agent,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct HistoryEntry {
    message_id: String,
    role: HistoryRole,
    text: String,
    #[serde(default)]
    content: Vec<PromptContent>,
}

struct AcpSession {
    handle: AgentHandle,
    cwd: PathBuf,
    history: StdMutex<Vec<HistoryEntry>>,
    idempotency: StdMutex<HashMap<String, String>>,
    cancellations: StdMutex<HashMap<String, CancellationToken>>,
    transition: Mutex<()>,
    pending: AtomicUsize,
}

impl AcpSession {
    fn new(handle: AgentHandle, cwd: PathBuf, record: Option<Value>) -> Self {
        let mut history = Vec::new();
        let mut idempotency = HashMap::new();
        if let Some(record) = record {
            if let Some(value) = record.get("history").and_then(Value::as_array) {
                history = serde_json::from_value(Value::Array(value.clone())).unwrap_or_default();
            }
            if let Some(value) = record.get("idempotency").and_then(Value::as_object) {
                idempotency = value
                    .iter()
                    .filter_map(|(key, value)| {
                        value
                            .as_str()
                            .map(|message_id| (key.clone(), message_id.to_string()))
                    })
                    .collect();
            }
        }
        Self {
            handle,
            cwd,
            history: StdMutex::new(history),
            idempotency: StdMutex::new(idempotency),
            cancellations: StdMutex::new(HashMap::new()),
            transition: Mutex::new(()),
            pending: AtomicUsize::new(0),
        }
    }

    fn snapshot(&self) -> (Vec<HistoryEntry>, HashMap<String, String>) {
        (
            self.history
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
            self.idempotency
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
        )
    }

    async fn persist(&self) -> Result<()> {
        let (history, idempotency) = self.snapshot();
        let session = self.handle.services().runtime.session();
        session
            .stage_private_record(
                "acp",
                json!({"history": history, "idempotency": idempotency}),
            )
            .await?;
        session
            .persist_private_records(&["acp".to_string()])
            .await?;
        Ok(())
    }

    fn title(&self) -> Option<String> {
        self.history
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .find(|entry| entry.role == HistoryRole::User)
            .map(|entry| entry.text.chars().take(80).collect())
    }
}

struct AcpState {
    host: AgentHost,
    config: Arc<Config>,
    sessions: Mutex<HashMap<String, Arc<AcpSession>>>,
}

impl AcpState {
    fn new(host: AgentHost, config: Config) -> Self {
        Self {
            host,
            config: Arc::new(config),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    async fn open(
        &self,
        requested: Option<&str>,
        cwd: PathBuf,
        extra_mcp: BTreeMap<String, Value>,
    ) -> Result<Arc<AcpSession>> {
        if !cwd.is_absolute() {
            bail!("ACP session cwd must be absolute");
        }
        let cwd = cwd
            .canonicalize()
            .context("cannot canonicalize ACP session cwd")?;
        if cwd != self.config.cwd {
            bail!(
                "ACP session cwd {} does not match uat --cwd {}; start uat acp in the requested project",
                cwd.display(),
                self.config.cwd.display()
            );
        }
        if let Some(existing) = self
            .sessions
            .lock()
            .await
            .get(requested.unwrap_or_default())
            .cloned()
        {
            return Ok(existing);
        }
        let active = self.config.manager.current().await;
        let spec = execute::simple_spec(
            &active.provider,
            &active.model,
            active.thinking,
            &cwd,
            false,
        );
        let options = AgentOpenOptions { extra_mcp };
        let handle = self
            .host
            .open_root_with_options(requested, spec, options)
            .await?;
        let record = handle
            .services()
            .runtime
            .session()
            .private_record("acp")
            .await;
        let session = Arc::new(AcpSession::new(handle, cwd, record));
        self.sessions
            .lock()
            .await
            .insert(session.handle.session_id().to_string(), session.clone());
        Ok(session)
    }

    async fn get(&self, session_id: &str) -> Result<Arc<AcpSession>> {
        self.sessions
            .lock()
            .await
            .get(session_id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown ACP session: {session_id}"))
    }

    async fn close_all(&self) {
        let sessions = self
            .sessions
            .lock()
            .await
            .drain()
            .map(|(_, session)| session)
            .collect::<Vec<_>>();
        for session in sessions {
            session.cancel_all();
            session.handle.close().await;
        }
    }
}

impl AcpSession {
    fn cancel_all(&self) {
        let cancellations = self
            .cancellations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for cancellation in cancellations {
            cancellation.cancel();
        }
    }
}

pub async fn run(host: AgentHost, config: Config) -> Result<()> {
    let state = Arc::new(AcpState::new(host, config));
    let v1 = v1_agent(state.clone());
    let v2 = v2_agent(state.clone());
    let result = Agent
        .protocol_router()
        .with_v1(v1)
        .with_v2(v2)
        .connect_to(Stdio::new())
        .await
        .map_err(|error| anyhow!("ACP connection failed: {error}"));
    state.close_all().await;
    result
}

fn v1_agent(
    state: Arc<AcpState>,
) -> impl agent_client_protocol::ConnectTo<agent_client_protocol::Client> {
    Agent
        .v1()
        .name("uat-acp-v1")
        .on_receive_request(
            async move |request: v1::InitializeRequest, responder, _connection| {
                responder.respond(
                    v1::InitializeResponse::new(request.protocol_version)
                        .agent_capabilities(v1_capabilities())
                        .agent_info(v1::Implementation::new("uat", env!("CARGO_PKG_VERSION"))),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: v1::NewSessionRequest, responder, _connection| {
                    if !request.additional_directories.is_empty() {
                        return responder.respond_with_error(invalid_params(
                            "additionalDirectories are not advertised by uat acp",
                        ));
                    }
                    let result = async {
                        let extra = v1_mcp_servers(request.mcp_servers)?;
                        state.open(None, request.cwd, extra).await
                    }
                    .await;
                    match result {
                        Ok(session) => responder.respond(v1::NewSessionResponse::new(
                            v1::SessionId::from(session.handle.session_id().to_string()),
                        )),
                        Err(error) => responder.respond_with_error(internal_error(error)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: v1::PromptRequest, responder, connection| {
                    async {
                        let session = state.get(request.session_id.0.as_ref()).await?;
                        let prompt = v1_prompt(&request.prompt)?;
                        let message_id = new_message_id();
                        admit(&session, &prompt, &message_id, None).await?;
                        for block in v1_blocks(&prompt.content) {
                            connection.send_notification(v1::SessionNotification::new(
                                request.session_id.clone(),
                                v1::SessionUpdate::UserMessageChunk(v1::ContentChunk::new(block)),
                            ))?;
                        }
                        let cancellation = CancellationToken::new();
                        session
                            .cancellations
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(message_id.clone(), cancellation.clone());
                        let runtime = session.handle.services().runtime.clone();
                        let updates = runtime.session().subscribe();
                        let answer = execute::run_turn_prompt(
                            &runtime,
                            prompt,
                            updates,
                            |_| {},
                            cancellation,
                        )
                        .await;
                        session
                            .cancellations
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .remove(&message_id);
                        let _transition = session.transition.lock().await;
                        session.pending.fetch_sub(1, Ordering::AcqRel);
                        match answer {
                            Ok(Some(answer)) => {
                                record_answer(&session, &answer).await?;
                                connection.send_notification(v1::SessionNotification::new(
                                    request.session_id.clone(),
                                    v1::SessionUpdate::AgentMessageChunk(v1::ContentChunk::new(
                                        v1::ContentBlock::from(answer),
                                    )),
                                ))?;
                                responder.respond(v1::PromptResponse::new(v1::StopReason::EndTurn))
                            }
                            Ok(None) => {
                                session.persist().await?;
                                responder.respond(v1::PromptResponse::new(v1::StopReason::EndTurn))
                            }
                            Err(error) => {
                                session.persist().await?;
                                if error.to_string().contains("cancelled") {
                                    responder
                                        .respond(v1::PromptResponse::new(v1::StopReason::Cancelled))
                                } else {
                                    responder.respond_with_error(internal_error(error))
                                }
                            }
                        }
                    }
                    .await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let state = state.clone();
                async move |notification: v1::CancelNotification, _connection| {
                    if let Ok(session) = state.get(notification.session_id.0.as_ref()).await {
                        session.cancel_all();
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: v1::LoadSessionRequest, responder, connection| {
                    let result = async {
                        if !request.additional_directories.is_empty() {
                            bail!("additionalDirectories are not advertised by uat acp");
                        }
                        if request.system_prompt.is_some() {
                            bail!("systemPrompt is not advertised by uat acp");
                        }
                        let extra = v1_mcp_servers(request.mcp_servers)?;
                        let session = state
                            .open(Some(request.session_id.0.as_ref()), request.cwd, extra)
                            .await?;
                        replay_v1(&connection, &session).await?;
                        Ok(session)
                    }
                    .await;
                    match result {
                        Ok(_) => responder.respond(v1::LoadSessionResponse::new()),
                        Err(error) => responder.respond_with_error(internal_error(error)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: v1::ResumeSessionRequest, responder, connection| {
                    let result = async {
                        if !request.additional_directories.is_empty() {
                            bail!("additionalDirectories are not advertised by uat acp");
                        }
                        if request.system_prompt.is_some() {
                            bail!("systemPrompt is not advertised by uat acp");
                        }
                        let extra = v1_mcp_servers(request.mcp_servers)?;
                        let session = state
                            .open(Some(request.session_id.0.as_ref()), request.cwd, extra)
                            .await?;
                        replay_v1(&connection, &session).await?;
                        Ok(session)
                    }
                    .await;
                    match result {
                        Ok(_) => responder.respond(v1::ResumeSessionResponse::new()),
                        Err(error) => responder.respond_with_error(internal_error(error)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: v1::ListSessionsRequest, responder, _connection| {
                    if request.cursor.is_some() {
                        return responder.respond_with_error(invalid_params(
                            "uat acp does not issue session/list cursors",
                        ));
                    }
                    let sessions = state.sessions.lock().await;
                    let mut infos = sessions
                        .values()
                        .filter(|session| {
                            request.cwd.as_ref().is_none_or(|cwd| session.cwd == *cwd)
                        })
                        .map(|session| {
                            v1::SessionInfo::new(
                                v1::SessionId::from(session.handle.session_id().to_string()),
                                session.cwd.clone(),
                            )
                            .title(session.title())
                        })
                        .collect::<Vec<_>>();
                    infos.sort_by(|left, right| {
                        left.session_id.0.as_ref().cmp(right.session_id.0.as_ref())
                    });
                    responder.respond(v1::ListSessionsResponse::new(infos))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: v1::CloseSessionRequest, responder, _connection| {
                    let session = state.get(request.session_id.0.as_ref()).await;
                    match session {
                        Ok(session) => {
                            session.cancel_all();
                            session.handle.close().await;
                            state
                                .sessions
                                .lock()
                                .await
                                .remove(request.session_id.0.as_ref());
                            responder.respond(v1::CloseSessionResponse::new())
                        }
                        Err(error) => responder.respond_with_error(internal_error(error)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
}

fn v2_agent(
    state: Arc<AcpState>,
) -> impl agent_client_protocol::ConnectTo<agent_client_protocol::Client> {
    Agent
        .v2()
        .name("uat-acp-v2")
        .on_receive_request(
            async move |request: v2::InitializeRequest, responder, _connection| {
                responder.respond(
                    v2::InitializeResponse::new(
                        request.protocol_version,
                        v2::Implementation::new("uat", env!("CARGO_PKG_VERSION")),
                    )
                    .capabilities(v2::AgentCapabilities::new().session(
                        v2::SessionCapabilities::new().prompt(
                            v2::PromptCapabilities::new().image(v2::PromptImageCapabilities::new()),
                        ),
                    )),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: v2::NewSessionRequest, responder, connection| {
                    let result = async {
                        validate_v2_setup(
                            &request.additional_directories,
                            &request.mcp_servers,
                            request.system_prompt.is_some(),
                        )?;
                        state.open(None, request.cwd.0, BTreeMap::new()).await
                    }
                    .await;
                    match result {
                        Ok(session) => {
                            let session_id =
                                v2::SessionId::from(session.handle.session_id().to_string());
                            connection.send_notification(v2::UpdateSessionNotification::new(
                                session_id.clone(),
                                v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(
                                    v2::IdleStateUpdate::new(),
                                )),
                            ))?;
                            responder.respond(v2::NewSessionResponse::new(session_id))
                        }
                        Err(error) => responder.respond_with_error(internal_error(error)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: v2::PromptRequest, responder, connection| {
                    let result = async {
                        let session = state.get(request.session_id.0.as_ref()).await?;
                        let prompt = v2_prompt(&request.prompt)?;
                        let key = request
                            .idempotency_key
                            .as_ref()
                            .map(|key| key.as_str().to_string());
                        let requested_id = new_message_id();
                        let (message_id, duplicate) =
                            admit(&session, &prompt, &requested_id, key.as_deref()).await?;
                        if duplicate {
                            return Ok((session, message_id, true, prompt));
                        }
                        connection.send_notification(v2::UpdateSessionNotification::new(
                            request.session_id.clone(),
                            v2::SessionUpdate::UserMessage(
                                v2::UserMessage::new(message_id.clone())
                                    .content(v2_blocks(&prompt.content)),
                            ),
                        ))?;
                        connection.send_notification(v2::UpdateSessionNotification::new(
                            request.session_id.clone(),
                            v2::SessionUpdate::StateUpdate(v2::StateUpdate::Running(
                                v2::RunningStateUpdate::new(),
                            )),
                        ))?;
                        Ok((session, message_id, false, prompt))
                    }
                    .await;
                    let (session, message_id, duplicate, prompt) = match result {
                        Ok(value) => value,
                        Err(error) => return responder.respond_with_error(internal_error(error)),
                    };
                    responder.respond(v2::PromptResponse::new(message_id.clone()))?;
                    if duplicate {
                        return Ok(());
                    }
                    let state = state.clone();
                    let session_id = request.session_id.clone();
                    let prompt_connection = connection.clone();
                    let _ = connection.spawn(async move {
                        if let Err(error) = run_v2_prompt(
                            state,
                            session,
                            session_id,
                            message_id,
                            prompt,
                            prompt_connection,
                        )
                        .await
                        {
                            eprintln!("ACP v2 prompt failed: {error:#}");
                        }
                        Ok::<(), Error>(())
                    });
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let state = state.clone();
                async move |notification: v2::CancelSessionNotification, _connection| {
                    if let Ok(session) = state.get(notification.session_id.0.as_ref()).await {
                        session.cancel_all();
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: v2::ListSessionsRequest, responder, _connection| {
                    if request.cursor.is_some() {
                        return responder.respond_with_error(invalid_params(
                            "uat acp does not issue session/list cursors",
                        ));
                    }
                    let sessions = state.sessions.lock().await;
                    let mut infos = sessions
                        .values()
                        .filter(|session| {
                            request.cwd.as_ref().is_none_or(|cwd| session.cwd == cwd.0)
                        })
                        .map(|session| {
                            v2::SessionInfo::new(
                                v2::SessionId::from(session.handle.session_id().to_string()),
                                v2::AbsolutePath::new(session.cwd.clone()),
                            )
                            .title(session.title())
                        })
                        .collect::<Vec<_>>();
                    infos.sort_by(|left, right| {
                        left.session_id.0.as_ref().cmp(right.session_id.0.as_ref())
                    });
                    responder.respond(v2::ListSessionsResponse::new(infos))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: v2::ResumeSessionRequest, responder, connection| {
                    let result = async {
                        validate_v2_setup(
                            &request.additional_directories,
                            &request.mcp_servers,
                            request.system_prompt.is_some(),
                        )?;
                        let replay = match &request.replay_from {
                            None => false,
                            Some(v2::ReplayFrom::Start(_)) => true,
                            Some(_) => bail!("unsupported ACP replay cursor"),
                        };
                        let session = state
                            .open(
                                Some(request.session_id.0.as_ref()),
                                request.cwd.0,
                                BTreeMap::new(),
                            )
                            .await?;
                        if replay {
                            replay_v2(&connection, &session).await?;
                            connection.send_notification(v2::UpdateSessionNotification::new(
                                request.session_id.clone(),
                                v2::SessionUpdate::ReplayComplete(v2::ReplayComplete::new()),
                            ))?;
                        }
                        let running = session.handle.status().await == AgentStatus::Running;
                        let update = if running {
                            v2::SessionUpdate::StateUpdate(v2::StateUpdate::Running(
                                v2::RunningStateUpdate::new(),
                            ))
                        } else {
                            v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(
                                v2::IdleStateUpdate::new(),
                            ))
                        };
                        connection.send_notification(v2::UpdateSessionNotification::new(
                            request.session_id.clone(),
                            update,
                        ))?;
                        Ok(())
                    }
                    .await;
                    match result {
                        Ok(()) => responder.respond(v2::ResumeSessionResponse::new()),
                        Err(error) => responder.respond_with_error(internal_error(error)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = state.clone();
                async move |request: v2::CloseSessionRequest, responder, connection| {
                    let result = async {
                        let session = state.get(request.session_id.0.as_ref()).await?;
                        let running = session.handle.status().await == AgentStatus::Running;
                        session.cancel_all();
                        session.handle.close().await;
                        state
                            .sessions
                            .lock()
                            .await
                            .remove(request.session_id.0.as_ref());
                        if running {
                            connection.send_notification(v2::UpdateSessionNotification::new(
                                request.session_id.clone(),
                                v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(
                                    v2::IdleStateUpdate::new()
                                        .stop_reason(v2::StopReason::Cancelled),
                                )),
                            ))?;
                        }
                        Ok(())
                    }
                    .await;
                    match result {
                        Ok(()) => responder.respond(v2::CloseSessionResponse::new()),
                        Err(error) => responder.respond_with_error(internal_error(error)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
}

async fn run_v2_prompt(
    _state: Arc<AcpState>,
    session: Arc<AcpSession>,
    session_id: v2::SessionId,
    message_id: String,
    prompt: AgentPrompt,
    connection: V2ConnectionTo<agent_client_protocol::Client>,
) -> Result<()> {
    let cancellation = CancellationToken::new();
    session
        .cancellations
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(message_id.clone(), cancellation.clone());
    let runtime = session.handle.services().runtime.clone();
    let updates = runtime.session().subscribe();
    let answer = execute::run_turn_prompt(&runtime, prompt, updates, |_| {}, cancellation).await;
    session
        .cancellations
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&message_id);
    let _transition = session.transition.lock().await;
    let pending = session.pending.fetch_sub(1, Ordering::AcqRel);
    session.persist().await?;
    match answer {
        Ok(Some(answer)) => {
            let agent_message_id = record_answer(&session, &answer).await?;
            connection.send_notification(v2::UpdateSessionNotification::new(
                session_id.clone(),
                v2::SessionUpdate::AgentMessage(
                    v2::AgentMessage::new(agent_message_id)
                        .content(vec![v2::ContentBlock::from(answer)]),
                ),
            ))?;
        }
        Ok(None) => {}
        Err(error) => {
            if pending == 1 {
                let stop = if error.to_string().contains("cancelled") {
                    v2::StopReason::Cancelled
                } else {
                    v2::StopReason::Error(
                        v2::ErrorStopReason::new()
                            .error(v2::Error::internal_error().data(format!("{error:#}"))),
                    )
                };
                connection.send_notification(v2::UpdateSessionNotification::new(
                    session_id.clone(),
                    v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(
                        v2::IdleStateUpdate::new().stop_reason(stop),
                    )),
                ))?;
            }
            return Ok(());
        }
    }
    if pending == 1 {
        connection.send_notification(v2::UpdateSessionNotification::new(
            session_id,
            v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(
                v2::IdleStateUpdate::new().stop_reason(v2::StopReason::EndTurn),
            )),
        ))?;
    }
    Ok(())
}

async fn admit(
    session: &AcpSession,
    prompt: &AgentPrompt,
    requested_id: &str,
    idempotency_key: Option<&str>,
) -> Result<(String, bool)> {
    let _transition = session.transition.lock().await;
    if let Some(key) = idempotency_key {
        let mut idempotency = session
            .idempotency
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(message_id) = idempotency.get(key) {
            return Ok((message_id.clone(), true));
        }
        idempotency.insert(key.to_string(), requested_id.to_string());
    }
    session.pending.fetch_add(1, Ordering::AcqRel);
    session
        .history
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(HistoryEntry {
            message_id: requested_id.to_string(),
            role: HistoryRole::User,
            text: prompt.text.clone(),
            content: prompt.content.clone(),
        });
    session.persist().await?;
    Ok((requested_id.to_string(), false))
}

async fn record_answer(session: &AcpSession, text: &str) -> Result<String> {
    let message_id = new_message_id();
    session
        .history
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(HistoryEntry {
            message_id: message_id.clone(),
            role: HistoryRole::Agent,
            text: text.to_string(),
            content: vec![PromptContent::Text {
                text: text.to_string(),
            }],
        });
    session.persist().await?;
    Ok(message_id)
}

async fn replay_v1(
    connection: &V1ConnectionTo<agent_client_protocol::Client>,
    session: &AcpSession,
) -> Result<()> {
    for entry in session
        .history
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
    {
        let update = match entry.role {
            HistoryRole::User => v1::SessionUpdate::UserMessageChunk,
            HistoryRole::Agent => v1::SessionUpdate::AgentMessageChunk,
        };
        let blocks = if entry.content.is_empty() {
            vec![v1::ContentBlock::from(entry.text)]
        } else {
            v1_blocks(&entry.content)
        };
        for block in blocks {
            connection.send_notification(v1::SessionNotification::new(
                v1::SessionId::from(session.handle.session_id().to_string()),
                update(v1::ContentChunk::new(block)),
            ))?;
        }
    }
    Ok(())
}

async fn replay_v2(
    connection: &V2ConnectionTo<agent_client_protocol::Client>,
    session: &AcpSession,
) -> Result<()> {
    for entry in session
        .history
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
    {
        let update = match entry.role {
            HistoryRole::User => v2::SessionUpdate::UserMessage(
                v2::UserMessage::new(entry.message_id).content(if entry.content.is_empty() {
                    vec![v2::ContentBlock::from(entry.text)]
                } else {
                    v2_blocks(&entry.content)
                }),
            ),
            HistoryRole::Agent => v2::SessionUpdate::AgentMessage(
                v2::AgentMessage::new(entry.message_id).content(if entry.content.is_empty() {
                    vec![v2::ContentBlock::from(entry.text)]
                } else {
                    v2_blocks(&entry.content)
                }),
            ),
        };
        connection.send_notification(v2::UpdateSessionNotification::new(
            v2::SessionId::from(session.handle.session_id().to_string()),
            update,
        ))?;
    }
    Ok(())
}

fn v1_capabilities() -> v1::AgentCapabilities {
    v1::AgentCapabilities::new()
        .load_session(true)
        .prompt_capabilities(v1::PromptCapabilities::new().image(true))
        .mcp_capabilities(v1::McpCapabilities::new().http(true))
        .session_capabilities(
            v1::SessionCapabilities::new()
                .list(v1::SessionListCapabilities::new())
                .resume(v1::SessionResumeCapabilities::new())
                .close(v1::SessionCloseCapabilities::new()),
        )
}

fn validate_v2_setup(
    additional_directories: &[v2::AbsolutePath],
    mcp_servers: &[v2::McpServer],
    system_prompt: bool,
) -> Result<()> {
    if !additional_directories.is_empty() {
        bail!("additionalDirectories are not advertised by uat acp");
    }
    if !mcp_servers.is_empty() {
        bail!("MCP session transports are not advertised by uat acp v2; configure MCP in mcp.json");
    }
    if system_prompt {
        bail!("systemPrompt is not advertised by uat acp");
    }
    Ok(())
}

fn v1_prompt(prompt: &[v1::ContentBlock]) -> Result<AgentPrompt> {
    let mut content = Vec::new();
    for block in prompt {
        match block {
            v1::ContentBlock::Text(text) => content.push(PromptContent::Text {
                text: text.text.clone(),
            }),
            v1::ContentBlock::Image(image) => content.push(PromptContent::Image {
                data: image.data.clone(),
                mime_type: image.mime_type.clone(),
            }),
            v1::ContentBlock::ResourceLink(link) => content.push(PromptContent::Text {
                text: format!(
                    "Resource: {} ({}){}",
                    link.name,
                    link.uri,
                    link.description
                        .as_deref()
                        .map(|description| format!("\n{description}"))
                        .unwrap_or_default()
                ),
            }),
            _ => bail!("prompt content type is not advertised by uat acp"),
        }
    }
    let prompt = AgentPrompt::from_content(content);
    prompt.validate()?;
    Ok(prompt)
}

fn v2_prompt(prompt: &[v2::ContentBlock]) -> Result<AgentPrompt> {
    let mut content = Vec::new();
    for block in prompt {
        match block {
            v2::ContentBlock::Text(text) => content.push(PromptContent::Text {
                text: text.text.clone(),
            }),
            v2::ContentBlock::Image(image) => content.push(PromptContent::Image {
                data: image.data.clone(),
                mime_type: image.mime_type.as_ref().to_string(),
            }),
            v2::ContentBlock::ResourceLink(link) => content.push(PromptContent::Text {
                text: format!(
                    "Resource: {} ({}){}",
                    link.name,
                    link.uri,
                    link.description
                        .as_deref()
                        .map(|description| format!("\n{description}"))
                        .unwrap_or_default()
                ),
            }),
            _ => bail!("prompt content type is not advertised by uat acp"),
        }
    }
    let prompt = AgentPrompt::from_content(content);
    prompt.validate()?;
    Ok(prompt)
}

fn v1_blocks(content: &[PromptContent]) -> Vec<v1::ContentBlock> {
    if content.is_empty() {
        return vec![v1::ContentBlock::from("")];
    }
    content
        .iter()
        .map(|part| match part {
            PromptContent::Text { text } => v1::ContentBlock::from(text.clone()),
            PromptContent::Image { data, mime_type } => {
                v1::ContentBlock::Image(v1::ImageContent::new(data.clone(), mime_type.clone()))
            }
        })
        .collect()
}

fn v2_blocks(content: &[PromptContent]) -> Vec<v2::ContentBlock> {
    if content.is_empty() {
        return vec![v2::ContentBlock::from("")];
    }
    content
        .iter()
        .map(|part| match part {
            PromptContent::Text { text } => v2::ContentBlock::from(text.clone()),
            PromptContent::Image { data, mime_type } => {
                v2::ContentBlock::Image(v2::ImageContent::new(data.clone(), mime_type.clone()))
            }
        })
        .collect()
}

fn v1_mcp_servers(servers: Vec<v1::McpServer>) -> Result<BTreeMap<String, Value>> {
    let mut converted = BTreeMap::new();
    for server in servers {
        let (name, config) = match server {
            v1::McpServer::Stdio(server) => (
                server.name,
                json!({
                    "transport": "stdio",
                    "command": server.command,
                    "args": server.args,
                    "environment": server
                        .env
                        .into_iter()
                        .map(|variable| (variable.name, variable.value))
                        .collect::<BTreeMap<_, _>>(),
                }),
            ),
            v1::McpServer::Http(server) => (
                server.name,
                json!({
                    "transport": "streamable-http",
                    "url": server.url,
                    "headers": server
                        .headers
                        .into_iter()
                        .map(|header| (header.name, header.value))
                        .collect::<BTreeMap<_, _>>(),
                }),
            ),
            v1::McpServer::Sse(_) => bail!("legacy MCP SSE transport is not supported"),
            _ => bail!("unsupported ACP MCP server transport"),
        };
        let mut config = config;
        config["description"] = Value::String(name.clone());
        converted.insert(name, config);
    }
    Ok(converted)
}

fn new_message_id() -> String {
    format!("msg_{}", Uuid::now_v7().simple())
}

fn invalid_params(message: impl Into<String>) -> Error {
    Error::invalid_params().data(message.into())
}

fn internal_error(error: anyhow::Error) -> Error {
    Error::internal_error().data(format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_supports_text_resource_links_and_images() {
        let prompt = v1_prompt(&[
            v1::ContentBlock::from("inspect this"),
            v1::ContentBlock::ResourceLink(
                v1::ResourceLink::new("parser", "file:///src/parser.rs")
                    .description("Parser implementation"),
            ),
            v1::ContentBlock::Image(v1::ImageContent::new("aGVsbG8=", "image/png")),
        ])
        .unwrap();
        assert!(prompt.text.contains("inspect this"));
        assert!(prompt.text.contains("file:///src/parser.rs"));
        assert!(prompt.text.contains("Parser implementation"));
        assert!(matches!(
            &prompt.content[0],
            PromptContent::Text { text } if text == "inspect this"
        ));
        assert!(matches!(
            &prompt.content[2],
            PromptContent::Image { data, mime_type }
                if data == "aGVsbG8=" && mime_type == "image/png"
        ));
        assert!(v1_prompt(&[]).is_err());
    }

    #[test]
    fn v2_prompt_preserves_images() {
        let prompt = v2_prompt(&[
            v2::ContentBlock::from("inspect this"),
            v2::ContentBlock::Image(v2::ImageContent::new("aGVsbG8=", "image/png")),
        ])
        .unwrap();
        assert_eq!(prompt.text, "inspect this");
        assert!(matches!(
            &prompt.content[1],
            PromptContent::Image { data, mime_type }
                if data == "aGVsbG8=" && mime_type == "image/png"
        ));
    }

    #[test]
    fn v1_mcp_servers_become_literal_session_configuration() {
        let server = v1::McpServer::Stdio(
            v1::McpServerStdio::new("docs", "/usr/bin/docs-server")
                .args(vec!["--stdio".to_string()])
                .env(vec![v1::EnvVariable::new("MODE", "test")]),
        );
        let converted = v1_mcp_servers(vec![server]).unwrap();
        assert_eq!(converted["docs"]["transport"], "stdio");
        assert_eq!(converted["docs"]["command"], "/usr/bin/docs-server");
        assert_eq!(converted["docs"]["environment"]["MODE"], "test");
        assert_eq!(converted["docs"]["description"], "docs");
    }
}
