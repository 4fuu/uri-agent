use std::io;
#[cfg(feature = "model")]
use std::process::ExitStatus;
#[cfg(unix)]
use std::sync::atomic::{AtomicI32, Ordering};
use tokio::process::{Child, Command};

#[allow(dead_code)]
pub(crate) const PWSH_STDIN_BOOTSTRAP: &str = "$__uat_source = [System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String([Console]::In.ReadToEnd())); & ([ScriptBlock]::Create($__uat_source))";

pub(crate) fn sanitize_command_environment(command: &mut Command) {
    command.env_clear();
    for name in SAFE_ENVIRONMENT {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
}

#[cfg(unix)]
const SAFE_ENVIRONMENT: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR", "TERM",
];

#[cfg(windows)]
const SAFE_ENVIRONMENT: &[&str] = &[
    "PATH",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
];

/// Owns the platform execution boundary around a root child. Dropping the
/// owner terminates processes that remain in that boundary.
pub(crate) struct ProcessTree {
    #[cfg(unix)]
    process_group: AtomicI32,
    #[cfg(windows)]
    job: std::os::windows::io::OwnedHandle,
}

impl ProcessTree {
    pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, Self)> {
        Self::spawn_with(command, false)
    }

    /// Spawns a tree whose root can receive and trap interrupts. POSIX keeps
    /// an inherited ignored SIGINT across exec, and a signal that starts
    /// ignored cannot be trapped, so the child resets it to the default
    /// disposition before exec.
    #[allow(dead_code)]
    pub(crate) fn spawn_interruptible(command: &mut Command) -> io::Result<(Child, Self)> {
        Self::spawn_with(command, true)
    }

    fn spawn_with(command: &mut Command, interruptible: bool) -> io::Result<(Child, Self)> {
        configure_command(command, interruptible);
        let child = command.kill_on_drop(true).spawn()?;

        #[cfg(unix)]
        let tree = {
            let pid = child
                .id()
                .and_then(|pid| i32::try_from(pid).ok())
                .ok_or_else(|| io::Error::other("failed to get child process group ID"))?;
            Self {
                process_group: AtomicI32::new(pid),
            }
        };

        #[cfg(windows)]
        let tree = match windows_job::assign(&child) {
            Ok(job) => Self { job },
            Err(error) => {
                let mut child = child;
                let _ = child.start_kill();
                return Err(error);
            }
        };

        #[cfg(not(any(unix, windows)))]
        let tree = Self {};

        Ok((child, tree))
    }

    pub(crate) fn terminate(&self) {
        #[cfg(unix)]
        {
            let process_group = self.process_group.swap(0, Ordering::AcqRel);
            if process_group == 0 {
                return;
            }
            // SAFETY: the stored ID is the child's PID. setsid() makes that PID
            // the process-group ID before exec. A negative PID targets that
            // group; the positive PID covers the window before setsid() runs
            // and cannot match another live group (a new PID is not an
            // existing leader).
            let _ = unsafe { libc::kill(-process_group, libc::SIGKILL) };
            let _ = unsafe { libc::kill(process_group, libc::SIGKILL) };
        }

        #[cfg(windows)]
        windows_job::terminate(&self.job);
    }

    /// Interrupts the tree without the finality of termination: on Unix this
    /// delivers SIGINT to the process group so interactive programs can trap
    /// and clean up, while `terminate` stays available afterwards. Windows has
    /// no group signal, so interruption terminates the tree exactly like
    /// [`ProcessTree::terminate`].
    #[allow(dead_code)]
    pub(crate) fn interrupt(&self) {
        #[cfg(unix)]
        {
            let process_group = self.process_group.load(Ordering::Acquire);
            if process_group == 0 {
                return;
            }
            // SAFETY: see terminate(). The positive PID covers the pre-setsid
            // window; afterwards it signals the group leader as well.
            let _ = unsafe { libc::kill(-process_group, libc::SIGINT) };
            let _ = unsafe { libc::kill(process_group, libc::SIGINT) };
        }

        #[cfg(not(unix))]
        self.terminate();
    }

    #[cfg(feature = "model")]
    pub(crate) async fn terminate_and_wait(&self, child: &mut Child) -> io::Result<ExitStatus> {
        self.terminate();
        // This is a fallback for platforms without a tree primitive and for a
        // root process that escaped before the platform boundary was attached.
        let _ = child.start_kill();
        child.wait().await
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[cfg(unix)]
pub(crate) fn configure_command(command: &mut Command, interruptible: bool) {
    use std::os::unix::process::CommandExt;

    // setsid() creates the process group (pgid == pid) and drops the
    // controlling terminal. Command::process_group() cannot be combined with
    // it: that setpgid runs before pre_exec and makes the child a group
    // leader, so setsid() then fails with EPERM. Without a controlling
    // terminal, descendants cannot open /dev/tty and paint over the TUI the
    // way a shared console would on Windows (see CREATE_NO_WINDOW below).
    let max_descriptor = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    let max_descriptor = if max_descriptor > 3 {
        max_descriptor.min(i32::MAX.into()) as i32
    } else {
        1024
    };
    // SAFETY: setsid, the optional SIGINT reset, and descriptor setup run in
    // the post-fork child. The closure calls only async-signal-safe syscalls
    // and does not allocate.
    unsafe {
        command.as_std_mut().pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            if interruptible {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
            }
            mark_extra_descriptors_close_on_exec(max_descriptor)
        });
    }
}

#[cfg(unix)]
fn mark_extra_descriptors_close_on_exec(max_descriptor: i32) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // CLOEXEC preserves Rust's exec-error pipe until exec while closing all
        // inherited non-stdio descriptors in the executed program.
        let result = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3_u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        };
        if result == 0 {
            return Ok(());
        }
    }

    for descriptor in 3..max_descriptor {
        let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
        if flags < 0 {
            continue;
        }
        if unsafe { libc::fcntl(descriptor, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn configure_command(command: &mut Command, _interruptible: bool) {
    // Give each spawned process tree its own hidden console. Without this the
    // child would share the terminal's console, letting native programs read
    // or clobber console input and corrupt the TUI. DETACHED_PROCESS is not
    // an option: pwsh requires a console and crashes during startup without
    // one (NullReferenceException in ConsoleHost.Start). With a hidden
    // console, programs that block waiting for console input cannot be
    // satisfied; the task timeout or auto-background promotion bounds the
    // wait while the TUI stays interactive. Redirected stdio handles are
    // unaffected by the console mode.
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
}

#[cfg(not(any(unix, windows)))]
fn configure_command(_command: &mut Command, _interruptible: bool) {}

#[cfg(windows)]
mod windows_job {
    use std::ffi::c_void;
    use std::io;
    use std::mem::size_of;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr;
    use tokio::process::Child;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    pub(super) fn assign(child: &Child) -> io::Result<OwnedHandle> {
        let raw_job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if raw_job.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateJobObjectW returned a new owned handle.
        let job = unsafe { OwnedHandle::from_raw_handle(raw_job.cast()) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let configured = unsafe {
            SetInformationJobObject(
                job.as_raw_handle().cast(),
                JobObjectExtendedLimitInformation,
                ptr::from_ref(&limits).cast::<c_void>(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if configured == 0 {
            return Err(io::Error::last_os_error());
        }
        let process = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("failed to get child process handle"))?;
        let assigned = unsafe {
            AssignProcessToJobObject(job.as_raw_handle().cast::<c_void>(), process.cast())
        };
        if assigned == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    pub(super) fn terminate(job: &OwnedHandle) {
        let handle: HANDLE = job.as_raw_handle().cast();
        let _ = unsafe { TerminateJobObject(handle, 1) };
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{ProcessTree, sanitize_command_environment};
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use tokio::process::Command;

    #[test]
    fn sanitized_environment_drops_credentials() {
        let mut command = Command::new("uat-test");
        command.env("UAT_CONTROL_TOKEN", "secret");
        command.env("OPENAI_API_KEY", "secret");
        sanitize_command_environment(&mut command);
        let environments = command.as_std().get_envs().collect::<Vec<_>>();
        assert!(
            !environments
                .iter()
                .any(|(name, _)| name.to_str() == Some("UAT_CONTROL_TOKEN"))
        );
        assert!(
            !environments
                .iter()
                .any(|(name, _)| name.to_str() == Some("OPENAI_API_KEY"))
        );
    }

    #[tokio::test]
    async fn spawned_process_cannot_write_the_controlling_terminal() {
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("if (echo leak >/dev/tty) 2>/dev/null; then echo OPEN; else echo CLOSED; fi")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let (mut child, tree) = ProcessTree::spawn(&mut command).unwrap();
        let mut stdout = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .await
            .unwrap();
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("child timed out")
            .unwrap();
        drop(tree);
        assert!(status.success(), "{status:?}");
        assert_eq!(stdout.trim(), "CLOSED");
    }

    #[tokio::test]
    async fn terminate_kills_the_spawned_group() {
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("sleep 30 & wait")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (mut child, tree) = ProcessTree::spawn(&mut command).unwrap();
        tree.terminate();
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("child timed out")
            .unwrap();
        assert!(
            !status.success(),
            "expected the group to be killed, got {status:?}"
        );
    }
}
