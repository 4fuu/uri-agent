use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::{LibraryLoader::*, Pipes::*, Threading::*};

pub struct Child(OwnedHandle);

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Child {
    pub fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        let handle = self.0.as_raw_handle();
        unsafe {
            match WaitForSingleObject(handle, 0) {
                WAIT_TIMEOUT => Ok(None),
                WAIT_OBJECT_0 => {
                    let mut code = 0;
                    check(GetExitCodeProcess(handle, &mut code))?;
                    Ok(Some(ExitStatus::from_raw(code)))
                }
                _ => Err(io::Error::last_os_error()),
            }
        }
    }

    pub fn kill(&self) -> io::Result<()> {
        check(unsafe { TerminateProcess(self.0.as_raw_handle(), 1) })
    }
}

// After connecting, use synchronous pipes. Each direction has one I/O thread
// and at most one outstanding operation. Only owned data crosses threads, so
// timeouts can return immediately and killing the peer releases blocked I/O.
struct Pipe<T, R>(SyncSender<(T, SyncSender<io::Result<R>>)>);

impl<T: Send + 'static, R: Send + 'static> Pipe<T, R> {
    fn new(mut op: impl FnMut(T) -> io::Result<R> + Send + 'static) -> io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(1);
        let pipe = Self(tx);
        std::thread::Builder::new().spawn(move || {
            for (arg, reply) in rx {
                if reply.send(op(arg)).is_err() {
                    break;
                }
            }
        })?;
        Ok(pipe)
    }

    fn run(&self, arg: T, mut check: impl FnMut() -> io::Result<Duration>) -> io::Result<R> {
        let (tx, rx) = mpsc::sync_channel(1);
        check()?;
        self.0
            .try_send((arg, tx))
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        loop {
            match rx.recv_timeout(check()?) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err(io::ErrorKind::BrokenPipe.into()),
            }
        }
    }
}

struct Channels {
    input: Pipe<usize, Vec<u8>>,
    output: Pipe<Vec<u8>, ()>,
}

pub struct Socket {
    servers: [File; 2],
    pid: u32,
    channels: OnceLock<Channels>,
}

fn pipe_name() -> io::Result<String> {
    let mut nonce = [0u8; 16];
    if unsafe {
        BCryptGenRandom(
            null_mut(),
            nonce.as_mut_ptr(),
            nonce.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    } != 0
    {
        return Err(io::Error::other("failed to generate pipe name"));
    }
    Ok(format!(
        "uat-{}-{:032x}",
        std::process::id(),
        u128::from_le_bytes(nonce)
    ))
}

fn server(name: &str) -> io::Result<File> {
    let path: Vec<_> = format!(r"\\.\pipe\{name}")
        .encode_utf16()
        .chain([0])
        .collect();
    // A null security attributes pointer makes this handle non-inheritable.
    // Never toggle inheritance, even transiently during CreateProcessW.
    let handle = unsafe {
        CreateNamedPipeW(
            path.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_REJECT_REMOTE_CLIENTS | PIPE_NOWAIT,
            1,
            65536,
            65536,
            0,
            null(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

impl Socket {
    // The hello is the first read, before the handle becomes shared. Include
    // both connections in its deadline and verify both peers before any I/O.
    fn connect(&self, mut tick: impl FnMut() -> io::Result<Duration>) -> io::Result<()> {
        for server in &self.servers {
            let handle = server.as_raw_handle();
            loop {
                let left = tick()?;
                if unsafe { ConnectNamedPipe(handle, null_mut()) } == 0 {
                    let err = io::Error::last_os_error();
                    match err.raw_os_error().map(|n| n as u32) {
                        Some(ERROR_PIPE_CONNECTED) => break,
                        Some(ERROR_PIPE_LISTENING) => (),
                        _ => return Err(err),
                    }
                }
                std::thread::sleep(left.min(Duration::from_millis(5)));
            }
            let mut actual = 0;
            check(unsafe { GetNamedPipeClientProcessId(handle, &mut actual) })?;
            if actual != self.pid {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            check(unsafe { SetNamedPipeHandleState(handle, &PIPE_WAIT, null(), null()) })?;
        }
        let mut recv = self.servers[0].try_clone()?;
        let mut send = self.servers[1].try_clone()?;
        let channels = Channels {
            input: Pipe::new(move |len| {
                let mut bytes = vec![0; len];
                let n = recv.read(&mut bytes)?;
                bytes.truncate(n);
                Ok(bytes)
            })?,
            output: Pipe::new(move |bytes: Vec<u8>| send.write_all(&bytes))?,
        };
        self.channels
            .set(channels)
            .map_err(|_| io::ErrorKind::AlreadyExists.into())
    }

    pub fn read(
        &self,
        bytes: &mut [u8],
        mut check: impl FnMut() -> io::Result<Duration>,
    ) -> io::Result<usize> {
        if self.channels.get().is_none() {
            self.connect(&mut check)?;
        }
        let data = self
            .channels
            .get()
            .unwrap()
            .input
            .run(bytes.len().min(65536), check)?;
        bytes[..data.len()].copy_from_slice(&data);
        Ok(data.len())
    }

    pub fn send(&self, bytes: Vec<u8>, deadline: Instant) -> io::Result<()> {
        self.channels
            .get()
            .ok_or(io::ErrorKind::NotConnected)?
            .output
            .run(bytes, || super::remaining(Some(deadline)))
    }
}

fn worker() -> io::Result<PathBuf> {
    static ANCHOR: u8 = 0;
    let mut module = null_mut();
    let mut path = vec![0u16; 32768];
    let len = unsafe {
        check(GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            (&raw const ANCHOR).cast(),
            &mut module,
        ))?;
        GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) as usize
    };
    if len == 0 || len >= path.len() {
        return Err(io::Error::last_os_error());
    }
    let library = PathBuf::from(OsString::from_wide(&path[..len]));
    if !library.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(library.canonicalize()?.with_file_name("uat-worker.exe"))
}

pub fn spawn(v3: bool) -> io::Result<(Child, Socket)> {
    let path = worker()?;
    let exe: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let cwd: Vec<_> = path
        .parent()
        .unwrap()
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let name = pipe_name()?;
    let servers = [
        server(&format!("{name}-reply"))?,
        server(&format!("{name}-request"))?,
    ];
    let mut env = Vec::new();
    for key in [
        "HOME",
        "PATH",
        "SSL_CERT_DIR",
        "SSL_CERT_FILE",
        "SystemRoot",
        "TEMP",
        "TMP",
        "UAT_WORKER_PIPE",
        "USERPROFILE",
    ] {
        let value = match key {
            "PATH" if v3 => Some(
                std::env::join_paths([path.parent().unwrap()])
                    .map_err(|_| io::ErrorKind::InvalidInput)?,
            ),
            "PATH" => None,
            "UAT_WORKER_PIPE" => Some(OsString::from(&name)),
            _ => std::env::var_os(key),
        };
        if let Some(value) = value {
            env.extend(
                key.encode_utf16()
                    .chain(['=' as u16])
                    .chain(value.encode_wide())
                    .chain([0]),
            );
        }
    }
    env.push(0);
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    unsafe {
        check(CreateProcessW(
            exe.as_ptr(),
            null_mut(),
            null(),
            null(),
            0,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP,
            env.as_ptr().cast(),
            cwd.as_ptr(),
            &startup,
            &mut process,
        ))?;
        drop(OwnedHandle::from_raw_handle(process.hThread));
        Ok((
            Child(OwnedHandle::from_raw_handle(process.hProcess)),
            Socket {
                servers,
                pid: process.dwProcessId,
                channels: OnceLock::new(),
            },
        ))
    }
}

#[test]
fn endpoints_are_private_and_reject_an_unrelated_client() {
    let name = pipe_name().unwrap();
    let socket = Socket {
        servers: [
            server(&name).unwrap(),
            server(&pipe_name().unwrap()).unwrap(),
        ],
        pid: std::process::id().wrapping_add(1),
        channels: OnceLock::new(),
    };
    // Even an unrelated CreateProcessW with unrestricted inheritance must
    // not be able to pick up either endpoint while the worker is starting.
    for file in &socket.servers {
        let mut flags = 0;
        check(unsafe { GetHandleInformation(file.as_raw_handle(), &mut flags) }).unwrap();
        assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
    }
    let mut impostor = File::options()
        .write(true)
        .open(format!(r"\\.\pipe\{name}"))
        .unwrap();
    impostor.write_all(super::HELLO).unwrap();
    let mut bytes = [0; super::HELLO.len()];
    let deadline = Instant::now() + super::GRACE;
    let error = socket
        .read(&mut bytes, || super::remaining(Some(deadline)))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(bytes, [0; super::HELLO.len()]);
    assert_eq!(
        socket.send(vec![1], deadline).unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
}

#[test]
fn missing_client_expires_with_the_hello_deadline() {
    let socket = Socket {
        servers: [
            server(&pipe_name().unwrap()).unwrap(),
            server(&pipe_name().unwrap()).unwrap(),
        ],
        pid: std::process::id(),
        channels: OnceLock::new(),
    };
    let deadline = Instant::now() + super::TICK;
    let error = socket
        .read(&mut [0], || super::remaining(Some(deadline)))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
}

#[test]
fn stalled_pipe_write_respects_deadline() {
    let (reader, mut writer) = io::pipe().unwrap();
    let pipe = Pipe::new(move |bytes: Vec<u8>| writer.write_all(&bytes)).unwrap();
    // Close the reader independently so an unbounded write fails the test
    // instead of hanging the test process.
    let (release, rescue) = mpsc::channel::<()>();
    let guard = std::thread::spawn(move || {
        let _ = rescue.recv_timeout(Duration::from_secs(5));
        drop(reader);
    });
    let deadline = Instant::now() + super::TICK;
    let error = pipe
        .run(vec![0; super::MAX_FRAME], || {
            super::remaining(Some(deadline))
        })
        .unwrap_err();
    drop(release);
    guard.join().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
}
