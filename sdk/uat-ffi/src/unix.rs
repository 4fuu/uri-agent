use super::{TICK, remaining};
use std::ffi::{CStr, OsStr};
use std::io::{self, Read, Write};
use std::os::unix::{ffi::OsStrExt, net::UnixStream};
use std::path::Path;
use std::ptr;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
pub use std::process::Child;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::Child;
#[cfg(target_os = "macos")]
use macos::launch;

const ENV: [&str; 3] = ["HOME", "SSL_CERT_FILE", "SSL_CERT_DIR"];
const AGENT_PATH: &str = "/usr/bin:/bin:/usr/local/bin";

pub struct Socket(pub UnixStream);

impl Socket {
    pub fn read(
        &self,
        bytes: &mut [u8],
        check: impl FnMut() -> io::Result<Duration>,
    ) -> io::Result<usize> {
        transfer(check, || (&self.0).read(bytes))
    }

    pub fn send(&self, frame: Vec<u8>, deadline: Instant) -> io::Result<()> {
        let mut bytes = frame.as_slice();
        while !bytes.is_empty() {
            let n = transfer(|| remaining(Some(deadline)), || (&self.0).write(bytes))?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[n..];
        }
        Ok(())
    }
}

fn transfer(
    mut check: impl FnMut() -> io::Result<Duration>,
    mut op: impl FnMut() -> io::Result<usize>,
) -> io::Result<usize> {
    loop {
        check()?;
        match op() {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            result => return result,
        }
    }
}

pub fn spawn(v3: bool) -> io::Result<(Child, Socket)> {
    static ANCHOR: u8 = 0;
    let mut info = std::mem::MaybeUninit::uninit();
    // Resolve our own image, never the host executable, cwd or PATH.
    let name = unsafe {
        if libc::dladdr(ptr::addr_of!(ANCHOR).cast(), info.as_mut_ptr()) == 0 {
            return Err(io::ErrorKind::NotFound.into());
        }
        let name = info.assume_init().dli_fname;
        if name.is_null() {
            return Err(io::ErrorKind::NotFound.into());
        }
        CStr::from_ptr(name)
    };
    let library = Path::new(OsStr::from_bytes(name.to_bytes()));
    if !library.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let worker = library.canonicalize()?.with_file_name("uat-worker");
    let (socket, peer) = UnixStream::pair()?;
    // The embedding application may have the default SIGPIPE disposition.
    // Darwin socketpair sockets don't automatically get SO_NOSIGPIPE.
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let on = 1i32;
        if unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&raw const on).cast(),
                size_of_val(&on) as libc::socklen_t,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    socket.set_read_timeout(Some(TICK))?;
    socket.set_write_timeout(Some(TICK))?;
    Ok((launch(&worker, peer, v3)?, Socket(socket)))
}

#[cfg(target_os = "linux")]
fn launch(worker: &Path, peer: UnixStream, v3: bool) -> io::Result<Child> {
    use std::os::{fd::OwnedFd, unix::process::CommandExt};
    use std::process::{Command, Stdio};
    let mut command = Command::new(worker);
    command
        .env_clear()
        .stdin(OwnedFd::from(peer))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    if v3 {
        command.env("PATH", AGENT_PATH);
    }
    for key in ENV {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    // Only async-signal-safe operations are allowed between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}
