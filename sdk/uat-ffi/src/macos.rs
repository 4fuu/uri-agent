use super::ENV;
use std::ffi::CString;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::{ffi::OsStrExt, net::UnixStream, process::ExitStatusExt};
use std::path::Path;
use std::process::ExitStatus;
use std::ptr;

// Command doesn't expose Darwin's POSIX_SPAWN_CLOEXEC_DEFAULT. Use the
// native spawn API to avoid both descriptor enumeration and post-fork code.
pub struct Child {
    pid: libc::pid_t,
    status: Option<ExitStatus>,
}

impl Child {
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.poll(libc::WNOHANG)
    }

    pub fn wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.poll(0)
    }

    fn poll(&mut self, flags: i32) -> io::Result<Option<ExitStatus>> {
        if self.pid == 0 {
            return Err(io::Error::from_raw_os_error(libc::ECHILD));
        }
        while self.status.is_none() {
            let mut raw = 0;
            match unsafe { libc::waitpid(self.pid, &mut raw, flags) } {
                0 => break,
                -1 => {
                    let e = io::Error::last_os_error();
                    if e.kind() != io::ErrorKind::Interrupted {
                        if e.raw_os_error() == Some(libc::ECHILD) {
                            self.pid = 0;
                        }
                        return Err(e);
                    }
                }
                _ => self.status = Some(ExitStatus::from_raw(raw)),
            }
        }
        Ok(self.status)
    }

    pub fn kill(&mut self) -> io::Result<()> {
        if self.pid > 0
            && self.status.is_none()
            && unsafe { libc::kill(self.pid, libc::SIGKILL) } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn check(code: i32) -> io::Result<()> {
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code));
    }
    Ok(())
}

pub fn launch(worker: &Path, peer: UnixStream, v3: bool) -> io::Result<Child> {
    let path = CString::new(worker.as_os_str().as_bytes())?;
    let argv = [path.as_ptr().cast_mut(), ptr::null_mut()];
    let mut env = ENV
        .into_iter()
        .filter_map(|key| {
            let mut entry = format!("{key}=").into_bytes();
            entry.extend_from_slice(std::env::var_os(key)?.as_bytes());
            Some(CString::new(entry))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if v3 {
        env.push(CString::new(format!("PATH={}", super::AGENT_PATH))?);
    }
    let mut envp: Vec<_> = env.iter().map(|v| v.as_ptr().cast_mut()).collect();
    envp.push(ptr::null_mut());

    let mut pid = 0;
    let mut attr = ptr::null_mut();
    let mut actions = ptr::null_mut();
    unsafe {
        check(libc::posix_spawnattr_init(&mut attr))?;
        let result = (|| {
            let flags = libc::POSIX_SPAWN_CLOEXEC_DEFAULT | libc::POSIX_SPAWN_SETPGROUP;
            check(libc::posix_spawnattr_setflags(&mut attr, flags as i16))?;
            check(libc::posix_spawnattr_setpgroup(&mut attr, 0))?;
            check(libc::posix_spawn_file_actions_init(&mut actions))?;
            let result = (|| {
                check(libc::posix_spawn_file_actions_adddup2(
                    &mut actions,
                    peer.as_raw_fd(),
                    0,
                ))?;
                for fd in [1, 2] {
                    check(libc::posix_spawn_file_actions_addopen(
                        &mut actions,
                        fd,
                        c"/dev/null".as_ptr(),
                        libc::O_WRONLY,
                        0,
                    ))?;
                }
                check(libc::posix_spawn(
                    &mut pid,
                    path.as_ptr(),
                    &actions,
                    &attr,
                    argv.as_ptr(),
                    envp.as_ptr(),
                ))
            })();
            libc::posix_spawn_file_actions_destroy(&mut actions);
            result
        })();
        libc::posix_spawnattr_destroy(&mut attr);
        result?;
    }
    Ok(Child { pid, status: None })
}
