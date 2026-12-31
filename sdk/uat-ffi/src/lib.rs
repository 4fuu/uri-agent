mod protocol;

use protocol::*;
use std::ffi::{CStr, CString, OsStr, c_char};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::{ffi::OsStrExt, net::UnixStream, process::CommandExt};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const OK: i32 = 0;
const INVALID: i32 = 1;
const BUSY: i32 = 4;
const UNKNOWN: i32 = 5;
const GRACE: Duration = Duration::from_secs(3);
const TICK: Duration = Duration::from_millis(100);

#[repr(C)]
pub struct Options {
    model: *const c_char,
    endpoint: *const c_char,
    key: *const c_char,
    cwd: *const c_char,
    data: *const c_char,
    prompt: *const c_char,
    tools: u32,
}

#[repr(C)]
pub struct SessionOptions {
    model: *const c_char,
    endpoint: *const c_char,
    key: *const c_char,
    cwd: *const c_char,
    data: *const c_char,
    resume: *const c_char,
    tools: u32,
}

#[derive(Default)]
struct State {
    id: u64,
    active: bool,
    waiting: bool,
    broken: bool,
}

pub struct Turn {
    child: Mutex<Option<Child>>,
    socket: UnixStream,
    session_id: CString,
    state: Mutex<State>,
    cancelled: AtomicBool,
    answer: OnceLock<String>,
}

struct Reader<'a> {
    session: &'a Turn,
    deadline: Option<Instant>,
}

impl Read for Reader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.session
            .transfer(&mut self.deadline, || (&self.session.socket).read(bytes))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn exited(child: &mut Child, deadline: Instant) -> io::Result<bool> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.success());
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Turn {
    fn terminate(&self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            if exited(&mut child, Instant::now() + Duration::from_secs(1)).is_err() {
                // SIGKILL cannot wake uninterruptible kernel I/O. Never block the host on it.
                let _ = std::thread::Builder::new().spawn(move || {
                    let _ = child.wait();
                });
            }
        }
    }

    fn start(request: Request) -> io::Result<Self> {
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
        socket.set_read_timeout(Some(TICK))?;
        socket.set_write_timeout(Some(TICK))?;
        let mut command = Command::new(worker);
        command
            .env_clear()
            .stdin(OwnedFd::from(peer))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        for key in ["HOME", "SSL_CERT_FILE", "SSL_CERT_DIR"] {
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
        let bytes = encode(&request)?;
        let child = command.spawn()?;
        drop(command);
        let mut turn = Turn {
            child: Mutex::new(Some(child)),
            socket,
            session_id: CString::default(),
            state: Mutex::default(),
            cancelled: AtomicBool::new(false),
            answer: OnceLock::new(),
        };
        let deadline = Some(Instant::now() + GRACE);
        let mut input = Reader {
            session: &turn,
            deadline,
        };
        let mut hello = [0; HELLO.len()];
        input.read_exact(&mut hello)?;
        if hello != HELLO {
            return Err(io::ErrorKind::InvalidData.into());
        }
        turn.send(&bytes, deadline)?;
        let Reply::Ready(id) = decode(input)? else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        if id.is_empty() || request.resume.is_some_and(|expected| expected != id) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        turn.session_id = CString::new(id)?;
        Ok(turn)
    }

    fn send(&self, mut bytes: &[u8], mut deadline: Option<Instant>) -> io::Result<()> {
        while !bytes.is_empty() {
            let n = self.transfer(&mut deadline, || (&self.socket).write(bytes))?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[n..];
        }
        Ok(())
    }

    fn transfer(
        &self,
        deadline: &mut Option<Instant>,
        mut op: impl FnMut() -> io::Result<usize>,
    ) -> io::Result<usize> {
        loop {
            if deadline.is_none() && self.cancelled.load(Ordering::Acquire) {
                *deadline = Some(Instant::now() + GRACE);
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                self.terminate();
                return Err(io::ErrorKind::TimedOut.into());
            }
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

    fn submit(&self, prompt: String) -> Result<u64, i32> {
        let mut state = self.state.lock().map_err(|_| FAILED)?;
        if state.broken {
            return Err(UNKNOWN);
        }
        if state.active {
            return Err(BUSY);
        }
        let id = state.id.checked_add(1).ok_or(FAILED)?;
        let bytes = encode(&Control::Submit { id, prompt }).map_err(|_| INVALID)?;
        self.cancelled.store(false, Ordering::Release);
        if self.send(&bytes, Some(Instant::now() + GRACE)).is_err() {
            state.broken = true;
            self.terminate();
            return Err(UNKNOWN);
        }
        state.id = id;
        state.active = true;
        Ok(id)
    }

    fn cancel(&self, id: u64) -> Result<(), i32> {
        let state = self.state.lock().map_err(|_| FAILED)?;
        if state.id != id || !state.active {
            return Err(INVALID);
        }
        if !self.cancelled.swap(true, Ordering::AcqRel) {
            let bytes = encode(&Control::Cancel(id)).map_err(|_| FAILED)?;
            if (&self.socket).write_all(&bytes).is_err() {
                let _ = self.socket.shutdown(std::net::Shutdown::Both);
            }
        }
        Ok(())
    }

    fn receive(&self, id: u64, deadline: Option<Instant>) -> Result<String, i32> {
        match decode(Reader {
            session: self,
            deadline,
        }) {
            Ok(Reply::Settled { id: actual, result })
                if actual == id && matches!(result, Ok(_) | Err(FAILED | CANCELLED)) =>
            {
                result
            }
            _ => {
                self.terminate();
                Err(UNKNOWN)
            }
        }
    }

    fn wait(&self, id: u64) -> Result<String, i32> {
        {
            let mut state = self.state.lock().map_err(|_| FAILED)?;
            if state.id != id || !state.active || state.waiting {
                return Err(INVALID);
            }
            state.waiting = true;
        }
        let result = self.receive(id, None);
        let mut state = self.state.lock().map_err(|_| FAILED)?;
        state.broken = result == Err(UNKNOWN);
        state.waiting = false;
        state.active = false;
        result
    }

    fn close(&mut self) -> Result<(), i32> {
        let deadline = Instant::now() + GRACE;
        let state = self.state.lock().map_err(|_| FAILED)?;
        if state.broken {
            return Err(UNKNOWN);
        }
        self.send(
            &encode(&Control::Close).map_err(|_| FAILED)?,
            Some(deadline),
        )
        .map_err(|_| UNKNOWN)?;
        let outcome = if state.active {
            self.receive(state.id, Some(deadline)).map(|_| ())
        } else {
            Ok(())
        };
        if !matches!(
            decode(Reader {
                session: self,
                deadline: Some(deadline)
            }),
            Ok(Reply::Closed)
        ) {
            return Err(UNKNOWN);
        }
        let child = self
            .child
            .get_mut()
            .map_err(|_| FAILED)?
            .as_mut()
            .ok_or(UNKNOWN)?;
        if !exited(child, deadline).map_err(|_| UNKNOWN)? {
            return Err(UNKNOWN);
        }
        match outcome {
            Err(CANCELLED) => Ok(()),
            other => other,
        }
    }
}

fn boundary(f: impl FnOnce() -> Result<(), i32>) -> i32 {
    catch_unwind(AssertUnwindSafe(f))
        .unwrap_or(Err(FAILED))
        .err()
        .unwrap_or(OK)
}

unsafe fn text(p: *const c_char) -> Result<String, i32> {
    if p.is_null() {
        return Err(INVALID);
    }
    let s = unsafe { CStr::from_ptr(p) }.to_str().map_err(|_| INVALID)?;
    if s.len() > MAX_FRAME || s.trim().is_empty() {
        return Err(INVALID);
    }
    Ok(s.to_owned())
}

unsafe fn open(options: &SessionOptions, persistent: bool) -> Result<Turn, i32> {
    let request = unsafe {
        Request {
            persistent,
            model: text(options.model)?,
            endpoint: text(options.endpoint)?,
            key: text(options.key)?,
            cwd: text(options.cwd)?,
            data: text(options.data)?,
            resume: if options.resume.is_null() {
                None
            } else {
                Some(text(options.resume)?)
            },
            read: match options.tools {
                0 => false,
                1 => true,
                _ => return Err(INVALID),
            },
        }
    };
    if !Path::new(&request.cwd).is_absolute() || !Path::new(&request.data).is_absolute() {
        return Err(INVALID);
    }
    Turn::start(request).map_err(|_| FAILED)
}

fn legacy(code: i32) -> i32 {
    if code == UNKNOWN { FAILED } else { code }
}

/// # Safety
/// Options and its strings must be readable for this call. `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v1_start(options: *const Options, out: *mut *mut Turn) -> i32 {
    boundary(|| {
        if out.is_null() {
            return Err(INVALID);
        }
        unsafe { out.write(ptr::null_mut()) };
        let options = unsafe { options.as_ref() }.ok_or(INVALID)?;
        let prompt = unsafe { text(options.prompt)? };
        let turn = unsafe {
            open(
                &SessionOptions {
                    model: options.model,
                    endpoint: options.endpoint,
                    key: options.key,
                    cwd: options.cwd,
                    data: options.data,
                    resume: ptr::null(),
                    tools: options.tools,
                },
                false,
            )?
        };
        turn.submit(prompt).map_err(legacy)?;
        unsafe { out.write(Box::into_raw(Box::new(turn))) };
        Ok(())
    })
}

/// # Safety
/// `turn` must be a live handle. May overlap wait, never close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v1_cancel(turn: *const Turn) -> i32 {
    boundary(|| {
        let turn = unsafe { turn.as_ref() }.ok_or(INVALID)?;
        match turn.cancel(1) {
            Err(INVALID) => Ok(()),
            other => other,
        }
    })
}

/// # Safety
/// Requires a live handle and disjoint writable outputs. May overlap cancel only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v1_wait(
    turn: *const Turn,
    bytes: *mut *const u8,
    len: *mut usize,
) -> i32 {
    boundary(|| {
        if bytes.is_null() || len.is_null() {
            return Err(INVALID);
        }
        unsafe {
            bytes.write(ptr::null());
            len.write(0);
        }
        let turn = unsafe { turn.as_ref() }.ok_or(INVALID)?;
        let value = turn.wait(1).map_err(legacy)?;
        let answer = turn.answer.get_or_init(|| value);
        unsafe {
            bytes.write(answer.as_ptr());
            len.write(answer.len());
        }
        Ok(())
    })
}

/// # Safety
/// Consumes the live handle exclusively, invalidating all borrowed output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v1_close(turn: *mut Turn) -> i32 {
    legacy(unsafe { uat_v2_close(turn) })
}

/// # Safety
/// Options and strings must be readable. Outputs must be writable and disjoint.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v2_open(
    options: *const SessionOptions,
    out: *mut *mut Turn,
    id: *mut *const c_char,
) -> i32 {
    boundary(|| unsafe {
        if out.is_null() || id.is_null() {
            return Err(INVALID);
        }
        out.write(ptr::null_mut());
        id.write(ptr::null());
        let session = Box::new(open(options.as_ref().ok_or(INVALID)?, true)?);
        id.write(session.session_id.as_ptr());
        out.write(Box::into_raw(session));
        Ok(())
    })
}

/// # Safety
/// Requires a live session, readable C string and disjoint writable output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v2_submit(
    session: *const Turn,
    prompt: *const c_char,
    id: *mut u64,
) -> i32 {
    boundary(|| unsafe {
        if id.is_null() {
            return Err(INVALID);
        }
        id.write(0);
        id.write(session.as_ref().ok_or(INVALID)?.submit(text(prompt)?)?);
        Ok(())
    })
}

/// # Safety
/// Requires a live session. May overlap wait, never close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v2_cancel(session: *const Turn, id: u64) -> i32 {
    boundary(|| unsafe { session.as_ref().ok_or(INVALID)?.cancel(id) })
}

/// # Safety
/// Requires a live session and disjoint writable outputs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v2_wait(
    session: *const Turn,
    id: u64,
    bytes: *mut *mut u8,
    len: *mut usize,
) -> i32 {
    boundary(|| unsafe {
        if bytes.is_null() || len.is_null() {
            return Err(INVALID);
        }
        bytes.write(ptr::null_mut());
        len.write(0);
        let answer = session
            .as_ref()
            .ok_or(INVALID)?
            .wait(id)?
            .into_bytes()
            .into_boxed_slice();
        len.write(answer.len());
        bytes.write(Box::into_raw(answer).cast());
        Ok(())
    })
}

/// # Safety
/// Pass the exact pointer and length from a successful v2 wait once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v2_free(bytes: *mut u8, len: usize) {
    if !bytes.is_null() {
        unsafe { drop(Box::from_raw(ptr::slice_from_raw_parts_mut(bytes, len))) };
    }
}

/// # Safety
/// Consumes the live session exclusively, invalidating its borrowed ID.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v2_close(turn: *mut Turn) -> i32 {
    boundary(|| {
        if turn.is_null() {
            return Err(INVALID);
        }
        unsafe { Box::from_raw(turn) }.close()
    })
}
