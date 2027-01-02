#[path = "../protocol.rs"]
mod protocol;
#[path = "uat-worker/read.rs"]
mod read;
#[cfg(feature = "agent-sample")]
#[path = "uat-worker/sample.rs"]
mod sample;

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
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::SECURITY_ANONYMOUS;
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;

    let name = std::env::var("UAT_WORKER_PIPE").map_err(|_| io::ErrorKind::InvalidInput)?;
    let (pid, nonce) = name
        .strip_prefix("uat-")
        .and_then(|s| s.split_once('-'))
        .ok_or(io::ErrorKind::InvalidInput)?;
    let expected = pid
        .parse::<u32>()
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    if nonce.len() != 32 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let open = |suffix: &str, read: bool| -> io::Result<File> {
        let file = File::options()
            .read(read)
            .write(!read)
            .security_qos_flags(SECURITY_ANONYMOUS)
            .open(format!(r"\\.\pipe\{name}-{suffix}"))?;
        let mut actual = 0;
        if unsafe { GetNamedPipeServerProcessId(file.as_raw_handle(), &mut actual) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if actual != expected {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(file)
    };
    Ok((open("request", true)?, open("reply", false)?))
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
    let builder = AgentHost::builder()
        .working_directory(&req.cwd)
        .data_directory(req.data)
        .builtin_plugins(false)
        .local_tools_only(true)
        .model_backend(Arc::new(backend), limits);
    let spec = AgentSpec::root("custom", req.model, Default::default(), &req.cwd);
    #[cfg(feature = "agent-sample")]
    if req.sample {
        ensure!(
            !req.read && req.persistent && req.resume.is_none(),
            "invalid sample options"
        );
        let (requests, approvals) = mpsc::channel(1);
        let host = builder
            .plugin(sample::Marker {
                cwd: req.cwd.into(),
                requests,
            })
            .build()
            .await?;
        let agent = host
            .open_bound_root(
                None,
                spec.with_tools(["create_marker"]),
                "uat-ffi/sample-3",
                binding,
            )
            .await?;
        return sample::serve(agent, socket, commands, approvals).await;
    }
    let host = builder.plugin(read).build().await?;
    let spec = spec.with_tools(req.read.then_some("read"));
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
