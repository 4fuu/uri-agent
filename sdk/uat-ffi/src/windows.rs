use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::{LibraryLoader::*, Threading::*};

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

// Anonymous Windows pipes are synchronous. Each direction has one I/O thread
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

pub struct Socket {
    input: Pipe<usize, Vec<u8>>,
    output: Pipe<Vec<u8>, ()>,
}

impl Socket {
    pub fn read(
        &self,
        bytes: &mut [u8],
        check: impl FnMut() -> io::Result<Duration>,
    ) -> io::Result<usize> {
        let data = self.input.run(bytes.len().min(65536), check)?;
        bytes[..data.len()].copy_from_slice(&data);
        Ok(data.len())
    }

    pub fn send(&self, bytes: Vec<u8>, deadline: Instant) -> io::Result<()> {
        self.output.run(bytes, || super::remaining(Some(deadline)))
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

pub fn spawn() -> io::Result<(Child, Socket)> {
    let path = worker()?;
    let exe: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let cwd: Vec<_> = path
        .parent()
        .unwrap()
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let mut env = Vec::new();
    for key in [
        "HOME",
        "SSL_CERT_DIR",
        "SSL_CERT_FILE",
        "SystemRoot",
        "TEMP",
        "TMP",
        "USERPROFILE",
    ] {
        if let Some(value) = std::env::var_os(key) {
            env.extend(
                key.encode_utf16()
                    .chain(['=' as u16])
                    .chain(value.encode_wide())
                    .chain([0]),
            );
        }
    }
    env.extend([0, 0]);
    let (stdin, mut send) = io::pipe()?;
    let (mut recv, stdout) = io::pipe()?;
    let stderr = File::options().write(true).open("NUL")?;
    let socket = Socket {
        input: Pipe::new(move |len| {
            let mut bytes = vec![0; len];
            let n = recv.read(&mut bytes)?;
            bytes.truncate(n);
            Ok(bytes)
        })?,
        output: Pipe::new(move |bytes: Vec<u8>| send.write_all(&bytes))?,
    };
    // Restrict inheritance even in a host with other inheritable handles.
    let handles = [
        stdin.as_raw_handle(),
        stdout.as_raw_handle(),
        stderr.as_raw_handle(),
    ];
    let mut process = PROCESS_INFORMATION::default();
    unsafe {
        let mut size = 0;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        check(InitializeProcThreadAttributeList(list, 1, 0, &mut size))?;
        let result = (|| {
            check(UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(&handles),
                null_mut(),
                null(),
            ))?;
            let startup = STARTUPINFOEXW {
                StartupInfo: STARTUPINFOW {
                    cb: size_of::<STARTUPINFOEXW>() as u32,
                    dwFlags: STARTF_USESTDHANDLES,
                    hStdInput: handles[0],
                    hStdOutput: handles[1],
                    hStdError: handles[2],
                    ..Default::default()
                },
                lpAttributeList: list,
            };
            for handle in handles {
                check(SetHandleInformation(
                    handle,
                    HANDLE_FLAG_INHERIT,
                    HANDLE_FLAG_INHERIT,
                ))?;
            }
            check(CreateProcessW(
                exe.as_ptr(),
                null_mut(),
                null(),
                null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT
                    | CREATE_UNICODE_ENVIRONMENT
                    | CREATE_NO_WINDOW
                    | CREATE_NEW_PROCESS_GROUP,
                env.as_ptr().cast(),
                cwd.as_ptr(),
                &startup.StartupInfo,
                &mut process,
            ))
        })();
        DeleteProcThreadAttributeList(list);
        result?;
        drop(OwnedHandle::from_raw_handle(process.hThread));
        Ok((
            Child(OwnedHandle::from_raw_handle(process.hProcess)),
            socket,
        ))
    }
}
