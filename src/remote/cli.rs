use crate::config::{AllocatorCliCommand, Cli, ExecutorCliCommand, WorkspaceCliCommand};
use anyhow::{Context, Result, bail};
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

pub async fn run(cli: &Cli) -> Result<()> {
    match &cli.command {
        Some(crate::config::Subcommand::Allocator { command }) => run_allocator(cli, command).await,
        Some(crate::config::Subcommand::Executor { command }) => run_executor(cli, command).await,
        Some(crate::config::Subcommand::Workspace { command }) => run_workspace(cli, command).await,
        _ => bail!("remote command is missing"),
    }
}

async fn run_allocator(cli: &Cli, command: &AllocatorCliCommand) -> Result<()> {
    let client = Client::new(cli);
    match command {
        AllocatorCliCommand::Register { name, token } => {
            let response: Value = client
                .request(
                    Method::POST,
                    "/v1/allocators",
                    Some(json!({"name": name, "token": token})),
                )
                .await?;
            print_json(&response)?;
        }
        AllocatorCliCommand::List => {
            let response: Value = client.request(Method::GET, "/v1/allocators", None).await?;
            print_json(&response)?;
        }
        AllocatorCliCommand::Machines { allocator } => {
            let path = match allocator {
                Some(allocator) => format!("/v1/machines?allocator={}", urlencode(allocator)),
                None => "/v1/machines".to_string(),
            };
            let response: Value = client.request(Method::GET, &path, None).await?;
            print_json(&response)?;
        }
        AllocatorCliCommand::Connect {
            allocator_token,
            adapter,
            adapter_args,
        } => {
            let allocator_token = allocator_token
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("allocator token is required"))?;
            crate::remote::allocator::connect(
                &cli.control_url,
                allocator_token,
                adapter,
                adapter_args,
            )
            .await?;
        }
        AllocatorCliCommand::Ensure {
            allocator,
            machine,
            workspace,
            session,
            idempotency_key,
        } => {
            let response = lifecycle_command(
                &client,
                allocator,
                "ensure",
                idempotency_key.as_deref(),
                json!({
                    "machine": {"id": machine},
                    "workspace": {"id": workspace},
                    "session_id": session,
                    "control_url": cli.control_url
                }),
            )
            .await?;
            print_json(&response)?;
        }
        AllocatorCliCommand::Sleep {
            allocator,
            machine,
            idempotency_key,
        } => {
            let response = lifecycle_command(
                &client,
                allocator,
                "sleep",
                idempotency_key.as_deref(),
                json!({"machine": {"id": machine}}),
            )
            .await?;
            print_json(&response)?;
        }
        AllocatorCliCommand::Stop {
            allocator,
            machine,
            idempotency_key,
        } => {
            let response = lifecycle_command(
                &client,
                allocator,
                "stop",
                idempotency_key.as_deref(),
                json!({"machine": {"id": machine}}),
            )
            .await?;
            print_json(&response)?;
        }
        AllocatorCliCommand::Destroy {
            allocator,
            machine,
            delete_workspace,
            idempotency_key,
        } => {
            let response = lifecycle_command(
                &client,
                allocator,
                "destroy",
                idempotency_key.as_deref(),
                json!({
                    "machine": {"id": machine},
                    "options": {"delete_workspace": delete_workspace}
                }),
            )
            .await?;
            print_json(&response)?;
        }
        AllocatorCliCommand::Commands { allocator } => {
            let path = format!("/v1/allocators/{}/commands", urlencode(allocator));
            let response: Value = client.request(Method::GET, &path, None).await?;
            print_json(&response)?;
        }
    }
    Ok(())
}

async fn run_executor(cli: &Cli, command: &ExecutorCliCommand) -> Result<()> {
    let client = Client::new(cli);
    match command {
        ExecutorCliCommand::Enroll {
            mode,
            machine,
            workspace,
            token,
        } => {
            let mode = match mode.as_str() {
                "direct" => "direct",
                "allocated" => "allocated",
                other => bail!("invalid executor mode {other:?}; use direct or allocated"),
            };
            let response: Value = client
                .request(
                    Method::POST,
                    "/v1/executors",
                    Some(json!({
                        "allocation_mode": mode,
                        "machine_id": machine,
                        "workspace_id": workspace,
                        "token": token
                    })),
                )
                .await?;
            print_json(&response)?;
        }
        ExecutorCliCommand::Bind {
            executor,
            session,
            workspace,
        } => {
            let path = format!("/v1/sessions/{}/executor", urlencode(session));
            let response: Value = client
                .request(
                    Method::PUT,
                    &path,
                    Some(json!({"executor_id": executor, "workspace_id": workspace})),
                )
                .await?;
            print_json(&response)?;
        }
        ExecutorCliCommand::Unbind { session } => {
            let path = format!("/v1/sessions/{}/executor", urlencode(session));
            let response: Value = client.request(Method::DELETE, &path, None).await?;
            print_json(&response)?;
        }
        ExecutorCliCommand::Run {
            token,
            workspace,
            mode,
            machine,
            workspace_root,
        } => {
            let mode = match mode.as_str() {
                "direct" => crate::remote::protocol::AllocationMode::Direct,
                "allocated" => crate::remote::protocol::AllocationMode::Allocated,
                other => bail!("invalid executor mode {other:?}; use direct or allocated"),
            };
            let root = workspace_root
                .clone()
                .or_else(|| cli.cwd.clone())
                .unwrap_or(std::env::current_dir()?);
            let token = token
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("executor token is required"))?;
            crate::remote::executor::run(
                &cli.control_url,
                token,
                workspace,
                &root,
                mode,
                machine.as_deref(),
            )
            .await?;
        }
    }
    Ok(())
}

async fn run_workspace(cli: &Cli, command: &WorkspaceCliCommand) -> Result<()> {
    let client = Client::new(cli);
    match command {
        WorkspaceCliCommand::Create {
            machine,
            external_ref,
            spec,
        } => {
            let spec = match spec {
                Some(spec) => serde_json::from_str(spec).context("invalid workspace spec JSON")?,
                None => json!({}),
            };
            let response: Value = client
                .request(
                    Method::POST,
                    "/v1/workspaces",
                    Some(json!({
                        "machine_id": machine,
                        "external_ref": external_ref,
                        "spec": spec
                    })),
                )
                .await?;
            print_json(&response)?;
        }
    }
    Ok(())
}

async fn lifecycle_command(
    client: &Client<'_>,
    allocator: &str,
    op: &str,
    idempotency_key: Option<&str>,
    payload: Value,
) -> Result<Value> {
    let idempotency_key = idempotency_key
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
    let path = format!("/v1/allocators/{}/commands", urlencode(allocator));
    client
        .request(
            Method::POST,
            &path,
            Some(json!({
                "op": op,
                "idempotency_key": idempotency_key,
                "payload": payload
            })),
        )
        .await
}

struct Client<'a> {
    http: reqwest::Client,
    base: &'a str,
    token: Option<&'a str>,
}

impl<'a> Client<'a> {
    fn new(cli: &'a Cli) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: &cli.control_url,
            token: cli.control_token.as_deref(),
        }
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<T> {
        let url = format!("{}{}", self.base.trim_end_matches('/'), path);
        let mut request = self.http.request(method, &url);
        if let Some(token) = self.token {
            request = request.bearer_auth(token);
        }
        let request = if let Some(body) = body {
            request.json(&body)
        } else {
            request
        };
        let response = request
            .send()
            .await
            .with_context(|| format!("cannot reach UAT control plane at {}", self.base))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .context("cannot read UAT control plane response")?;
        if !status.is_success() {
            bail!("UAT control plane returned {status}: {text}");
        }
        serde_json::from_str(&text)
            .with_context(|| format!("UAT control plane returned invalid JSON for {url}: {text}"))
    }
}

fn print_json(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn urlencode(value: &str) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(byte as char)
            }
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}
