#[path = "uat-worker/manage.rs"]
mod manage;
#[path = "../protocol.rs"]
mod protocol;
#[path = "uat-worker/read.rs"]
mod read;
#[path = "uat-worker/v3.rs"]
mod v3;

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

#[cfg(unix)]
fn guard_socket(fd: impl AsFd) -> Result<UnixStream> {
    let pid = std::process::id() as libc::pid_t;
    ensure!(
        pid > 1 && unsafe { libc::getsid(0) == pid && libc::getpgrp() == pid },
        "expected isolated command session"
    );
    let socket = UnixStream::from(fd.as_fd().try_clone_to_owned()?);
    socket.peer_addr()?;
    Ok(socket)
}

#[cfg(unix)]
fn stop_group() -> Result<()> {
    unsafe {
        libc::kill(0, libc::SIGKILL);
    }
    anyhow::bail!("cannot stop command group")
}

#[cfg(unix)]
async fn guard_mcp() -> Result<()> {
    use std::collections::BTreeMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut socket = guard_socket(io::stderr())?;
    let (program, args, environment): (String, Vec<String>, BTreeMap<String, String>) =
        decode(&mut socket)?;
    socket.set_nonblocking(true)?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .envs(environment)
        .stderr(std::process::Stdio::null());
    let mut byte = [0];
    match io::Read::read(&mut socket, &mut byte) {
        Ok(0) => return Ok(()),
        Ok(_) => {
            ensure!(byte == [1], "invalid MCP guard command");
            socket.write_all(&byte)?;
            return Ok(());
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(error) => return Err(error.into()),
    }
    let mut control = tokio::net::UnixStream::from_std(socket)?;
    let mut server = command.spawn()?;
    tokio::select! {
        _ = server.wait() => {}
        request = control.read_u8() => if let Ok(1) = request {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(1), server.kill()).await;
            let _ = control.write_u8(1).await;
        }
    }
    stop_group()
}

#[cfg(unix)]
async fn guard_bash() -> Result<()> {
    use std::os::unix::process::ExitStatusExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let socket = guard_socket(io::stdin())?;
    socket.set_nonblocking(true)?;
    let mut control = tokio::net::UnixStream::from_std(socket)?;
    let size = control.read_u64().await?;
    ensure!(
        (1..=MAX_FRAME as u64).contains(&size),
        "invalid command length"
    );
    let mut script = vec![0; size as usize];
    control.read_exact(&mut script).await?;
    let mut shell = tokio::process::Command::new("bash")
        .args(["--noprofile", "--norc"])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    let run = async {
        let mut input = shell.stdin.take().unwrap();
        if let Err(error) = input.write_all(&script).await
            && error.kind() != io::ErrorKind::BrokenPipe
        {
            return Err(error);
        }
        drop(input);
        shell.wait().await
    };
    tokio::select! {
        biased;
        _ = control.read_u8() => {}
        result = run => if let Ok(status) = result {
            let _ = control.write_i32(status.into_raw()).await;
        }
    }
    stop_group()
}

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<()> {
    #[cfg(unix)]
    match std::env::args().nth(1).as_deref() {
        Some("--guard-bash") => return guard_bash().await,
        Some("--guard-mcp") => return guard_mcp().await,
        _ => {}
    }
    let (mut input, mut socket) = transport()?;
    socket.write_all(HELLO)?;
    let open: Open = decode(&mut input)?;
    let (data, cwd, resume) = match &open {
        Open::Legacy(req) => (&req.data, &req.cwd, &req.resume),
        Open::Agent { v3 } => (&v3.data, &v3.cwd, &v3.resume),
        Open::Manage { manage } => {
            let reply = manage::run(manage).await;
            socket.write_all(&encode(&reply).or_else(|_| encode(&Err::<(), _>(FAILED)))?)?;
            return Ok(());
        }
    };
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
    let data = Path::new(data);
    if resume.is_some() {
        ensure!(data.join("sessions.db").is_file(), "missing store");
    } else {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.recursive(true).create(data)?;
    }
    ensure!(data.is_dir(), "expected data directory");
    let _ownership = lock(data)?;
    let read = read::SessionRead::new(cwd.into(), data.into())?;
    let req = match open {
        Open::Agent { v3 } => return v3::serve(*v3, read, socket, commands).await,
        Open::Legacy(req) => req,
        Open::Manage { .. } => unreachable!(),
    };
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
