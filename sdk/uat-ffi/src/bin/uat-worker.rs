#[path = "../protocol.rs"]
mod protocol;
#[path = "uat-worker/read.rs"]
mod read;

use anyhow::{Result, ensure};
use protocol::*;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::{fs::DirBuilderExt, net::UnixStream};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uat_core::prelude::{AgentHandle, AgentHost, AgentSpec, DirectModelBuilder, TurnOutcome};

async fn serve(
    agent: &AgentHandle,
    socket: &mut UnixStream,
    mut commands: mpsc::Receiver<Control>,
) -> Result<()> {
    let mut last = 0;
    socket.write_all(&encode(&Reply::Ready(agent.session_id().into()))?)?;
    while let Some(command) = commands.recv().await {
        let (id, prompt) = match command {
            Control::Close => break,
            Control::Cancel(id) if id == last => continue,
            Control::Submit { id, prompt } if id > last => (id, prompt),
            _ => anyhow::bail!("unexpected command"),
        };
        last = id;
        let cancel = CancellationToken::new();
        let request = agent.settle_turn(prompt, cancel.clone());
        tokio::pin!(request);
        let mut closing = false;
        let settled = loop {
            tokio::select! {
                biased;
                result = &mut request => break result?,
                control = commands.recv(), if !closing => match control {
                    Some(Control::Cancel(target)) if target == id => cancel.cancel(),
                    Some(Control::Close) | None => {
                        closing = true;
                        cancel.cancel();
                    }
                    _ => anyhow::bail!("unexpected command during submission"),
                }
            }
        };
        let result = match settled.outcome {
            TurnOutcome::Completed => settled.text.ok_or(FAILED),
            TurnOutcome::Cancelled => Err(CANCELLED),
            _ => Err(FAILED),
        };
        socket.write_all(&encode(&Reply::Settled { id, result })?)?;
        if closing {
            break;
        }
    }
    Ok(())
}

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<()> {
    let mut socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    socket.write_all(HELLO)?;
    let mut input = socket.try_clone()?;
    let req: Request = decode(&mut input)?;
    let (tx, commands) = mpsc::channel(2);
    std::thread::spawn(move || {
        while let Ok(command) = decode(&mut input) {
            if tx.blocking_send(command).is_err() {
                return;
            }
        }
        drop(tx);
        std::thread::sleep(std::time::Duration::from_secs(5));
        std::process::exit(1);
    });
    let data = Path::new(&req.data);
    if req.resume.is_some() {
        ensure!(data.join("sessions.db").is_file(), "missing store");
    } else {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(data)?;
    }
    ensure!(data.is_dir(), "expected data directory");
    let ownership = File::open(data)?;
    ownership.try_lock()?;
    let read = read::SessionRead::new(req.cwd.clone().into(), data.into())?;
    let binding =
        serde_json::json!({"endpoint_sha256": Sha256::digest(req.endpoint.as_bytes()).as_slice()});
    let backend = DirectModelBuilder::new(&req.model, req.endpoint, req.key)
        .build()
        .await?;
    let limits = backend.limits().clone();
    let host = AgentHost::builder()
        .working_directory(&req.cwd)
        .data_directory(req.data)
        .builtin_plugins(false)
        .local_tools_only(true)
        .plugin(read)
        .model_backend(Arc::new(backend), limits)
        .build()
        .await?;
    let spec = AgentSpec::root("custom", req.model, Default::default(), &req.cwd)
        .with_tools(req.read.then_some("read"));
    let agent = if req.persistent {
        host.open_bound_root(req.resume.as_deref(), spec, "uat-ffi/2", binding)
            .await?
    } else {
        host.open_root(None, spec).await?
    };
    let result = serve(&agent, &mut socket, commands).await;
    agent.close().await;
    result?;
    socket.write_all(&encode(&Reply::Closed)?)?;
    Ok(())
}
