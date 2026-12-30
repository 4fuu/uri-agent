use crate::config::{AllocatorCliCommand, Cli, ExecutorCliCommand, TokenCliCommand};
use anyhow::{Context, Result, bail};
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

pub async fn run(cli: &Cli) -> Result<()> {
    match &cli.command {
        Some(crate::config::Subcommand::Allocator { command }) => run_allocator(cli, command).await,
        Some(crate::config::Subcommand::Executor { command }) => run_executor(cli, command).await,
        Some(crate::config::Subcommand::Token { command }) => run_token(cli, command).await,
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
        AllocatorCliCommand::Commands { allocator } => {
            let path = format!("/v1/allocators/{}/commands", urlencode(allocator));
            let response: Value = client.request(Method::GET, &path, None).await?;
            print_json(&response)?;
        }
    }
    Ok(())
}

async fn run_token(cli: &Cli, command: &TokenCliCommand) -> Result<()> {
    let client = Client::new(cli);
    match command {
        TokenCliCommand::Create {
            name,
            scope,
            expires_at,
        } => {
            let response: Value = client
                .request(
                    Method::POST,
                    "/v1/tokens",
                    Some(json!({
                        "name": name,
                        "scopes": scope,
                        "expiresAt": expires_at,
                    })),
                )
                .await?;
            print_json(&response)?;
        }
        TokenCliCommand::List => {
            let response: Value = client.request(Method::GET, "/v1/tokens", None).await?;
            print_json(&response)?;
        }
        TokenCliCommand::Revoke { id } => {
            let path = format!("/v1/tokens/{}", urlencode(id));
            let response: Value = client.request(Method::DELETE, &path, None).await?;
            print_json(&response)?;
        }
        TokenCliCommand::Whoami => {
            let response: Value = client.request(Method::GET, "/v1/auth/me", None).await?;
            print_json(&response)?;
        }
    }
    Ok(())
}

async fn run_executor(cli: &Cli, command: &ExecutorCliCommand) -> Result<()> {
    match command {
        ExecutorCliCommand::Run { token, root } => {
            let root = root
                .clone()
                .or_else(|| cli.cwd.clone())
                .unwrap_or(std::env::current_dir()?);
            let token = token
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("executor token is required"))?;
            crate::remote::executor::run(&cli.control_url, token, &root).await?;
        }
    }
    Ok(())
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
