#[path = "../protocol.rs"]
mod protocol;
#[path = "uat-worker/read.rs"]
mod read;

use anyhow::{Result, ensure};
use protocol::*;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(unix)]
use std::os::unix::{fs::DirBuilderExt, net::UnixStream};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uat_core::prelude::{AgentHandle, AgentHost, AgentSpec, DirectModelBuilder, TurnOutcome};

async fn serve(
    agent: &AgentHandle,
    socket: &mut impl Write,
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

#[cfg(unix)]
fn transport() -> io::Result<(UnixStream, UnixStream)> {
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    Ok((socket.try_clone()?, socket))
}

#[cfg(windows)]
fn transport() -> io::Result<(File, File)> {
    use std::os::windows::io::AsHandle;
    // Raw binary I/O avoids the buffering and text handling of stdio.
    Ok((
        io::stdin().as_handle().try_clone_to_owned()?.into(),
        io::stdout().as_handle().try_clone_to_owned()?.into(),
    ))
}

#[cfg(unix)]
fn lock(data: &Path) -> Result<File> {
    let ownership = File::open(data)?;
    ownership.try_lock()?;
    Ok(ownership)
}

#[cfg(windows)]
fn lock(data: &Path) -> Result<File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    ensure!(
        fs::symlink_metadata(data)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "linked storage"
    );
    // Windows byte-range locks cannot lock directories. Deny other opens and
    // deletion for the lifetime of this worker, without following a junction.
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(data.join(".uat-worker.lock"))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "invalid lock file"
    );
    Ok(file)
}

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<()> {
    let (mut input, mut socket) = transport()?;
    socket.write_all(HELLO)?;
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
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.recursive(true).create(data)?;
    }
    ensure!(data.is_dir(), "expected data directory");
    let _ownership = lock(data)?;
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
