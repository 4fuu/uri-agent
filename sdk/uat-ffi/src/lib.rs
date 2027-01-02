mod protocol;
#[cfg(unix)]
#[path = "unix.rs"]
mod transport;
#[cfg(windows)]
#[path = "windows.rs"]
mod transport;
mod v3;

use protocol::*;
use std::ffi::{CStr, CString, c_char};
use std::io::{self, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use transport::{Child, Socket};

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
struct Operation {
    input_id: u64,
    cancelled: bool,
    pending: Option<(u64, RequestKind, [u8; 32])>,
}

#[derive(Default)]
struct State {
    id: u64,
    active: bool,
    waiting: bool,
    broken: bool,
    operations: std::collections::HashMap<u64, Operation>,
    commands: std::collections::HashMap<u64, Option<Id>>,
    closing: bool,
    closed: bool,
}

pub struct Turn {
    child: Mutex<Option<Child>>,
    socket: Socket,
    session_id: CString,
    state: Mutex<State>,
    cancelled: AtomicBool,
    answer: OnceLock<String>,
    v3: bool,
    queue: bool,
    reconcile_only: bool,
    image_input: bool,
    cancel_deadline: Mutex<Option<Instant>>,
}

struct Reader<'a> {
    session: &'a Turn,
    deadline: Option<Instant>,
}

impl Read for Reader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.session.socket.read(bytes, || {
            if self.session.v3 && self.deadline.is_none() {
                return remaining(*self.session.cancel_deadline.lock().unwrap());
            }
            if self.deadline.is_none() && self.session.cancelled.load(Ordering::Acquire) {
                self.deadline = Some(Instant::now() + GRACE);
            }
            remaining(self.deadline)
        })
    }
}

fn remaining(deadline: Option<Instant>) -> io::Result<Duration> {
    match deadline {
        Some(end) => end
            .checked_duration_since(Instant::now())
            .map(|left| left.min(TICK))
            .ok_or(io::ErrorKind::TimedOut.into()),
        None => Ok(TICK),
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
        #[cfg(unix)]
        let _ = self.socket.0.shutdown(std::net::Shutdown::Both);
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            if exited(&mut child, Instant::now() + Duration::from_secs(1)).is_err() {
                // Only Unix needs to reap a child after the host stops waiting.
                #[cfg(unix)]
                let _ = std::thread::Builder::new().spawn(move || {
                    let _ = child.wait();
                });
            }
        }
    }

    fn connect(v3: bool) -> io::Result<(Self, Instant)> {
        let (child, socket) = transport::spawn(v3)?;
        let turn = Turn {
            child: Mutex::new(Some(child)),
            socket,
            session_id: CString::default(),
            state: Mutex::default(),
            cancelled: AtomicBool::new(false),
            answer: OnceLock::new(),
            v3,
            queue: false,
            reconcile_only: false,
            image_input: false,
            cancel_deadline: Mutex::default(),
        };
        let deadline = Instant::now()
            + if cfg!(windows) {
                Duration::from_secs(10)
            } else {
                GRACE
            };
        let mut input = Reader {
            session: &turn,
            deadline: Some(deadline),
        };
        let mut hello = [0; HELLO.len()];
        input.read_exact(&mut hello)?;
        if hello != HELLO {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((turn, deadline))
    }

    fn start(request: Open, bytes: Vec<u8>) -> io::Result<Self> {
        let v3 = matches!(request, Open::Agent { .. });
        let (mut turn, deadline) = Self::connect(v3)?;
        let resume = match request {
            Open::Legacy(req) => req.resume,
            Open::Agent { v3 } => {
                turn.image_input = v3.image_input;
                turn.queue = v3.queue;
                turn.reconcile_only = v3.reconcile_only;
                v3.resume
            }
            Open::Manage { .. } => return Err(io::ErrorKind::InvalidInput.into()),
        };
        turn.socket.send(bytes, deadline)?;
        let input = Reader {
            session: &turn,
            deadline: Some(deadline),
        };
        let id = match decode(input)? {
            Reply::ReadyV3(id) if v3 => id,
            Reply::Ready(id) if !v3 => id,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        if id.is_empty() || resume.is_some_and(|expected| expected != id) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        turn.session_id = CString::new(id)?;
        Ok(turn)
    }

    fn submit(&self, command: impl FnOnce(u64) -> Control) -> Result<u64, i32> {
        let mut state = self.state.lock().map_err(|_| FAILED)?;
        if state.broken {
            return Err(UNKNOWN);
        }
        if state.closing {
            return Err(INVALID);
        }
        if state.active && !self.queue {
            return Err(BUSY);
        }
        let id = state.id.checked_add(1).ok_or(FAILED)?;
        let command = command(id);
        let bytes = encode(&command).map_err(|_| INVALID)?;
        if let Control::Command { command, .. } = command {
            let mut target = None;
            if let Command::Cancel { op_id, input_id } = command {
                target = input_id;
                let op = match op_id {
                    Some(Id(key)) => Some(state.operations.get_mut(&key).ok_or(INVALID)?),
                    None => state
                        .operations
                        .values_mut()
                        .find(|op| input_id.is_some_and(|i| op.input_id == i.0)),
                };
                if let Some(op) = op {
                    op.cancelled = true;
                    op.pending = None;
                }
            }
            state.commands.insert(id, target);
        } else if self.v3 {
            state.operations.insert(
                id,
                Operation {
                    input_id: if self.queue { 0 } else { id },
                    ..Default::default()
                },
            );
        }
        if self.v3 && !self.queue {
            *self.cancel_deadline.lock().map_err(|_| FAILED)? = None;
        }
        self.cancelled.store(false, Ordering::Release);
        if self.socket.send(bytes, Instant::now() + GRACE).is_err() {
            state.broken = true;
            self.terminate();
            return Err(UNKNOWN);
        }
        state.id = id;
        state.active = !self.queue;
        Ok(id)
    }

    fn cancel(&self, id: u64) -> Result<(), i32> {
        let state = self.state.lock().map_err(|_| FAILED)?;
        if self.queue || state.id != id || !state.active {
            return Err(INVALID);
        }
        if !self.cancelled.swap(true, Ordering::AcqRel) {
            if self.v3 {
                *self.cancel_deadline.lock().map_err(|_| FAILED)? = Some(Instant::now() + GRACE);
            }
            let bytes = encode(&Control::Cancel(id)).map_err(|_| FAILED)?;
            if self.socket.send(bytes, Instant::now() + TICK).is_err() {
                self.terminate();
            }
        }
        Ok(())
    }

    fn receive(&self, id: u64, deadline: Option<Instant>) -> Result<String, i32> {
        let mut reader = Reader {
            session: self,
            deadline,
        };
        let mut reply = decode(&mut reader);
        while self.v3
            && matches!(reply, Ok(Reply::Update { id: actual, .. } | Reply::Request { id: actual, .. }) if actual == id)
        {
            reply = decode(&mut reader);
        }
        match reply {
            Ok(Reply::Settled {
                id: actual,
                result:
                    Err(
                        INVALID_OUTPUT | INVALID_SCHEMA | BUDGET_EXCEEDED | HOOK_DENIED
                        | HOOK_TIMEOUT,
                    ),
            }) if self.v3 && actual == id => Err(FAILED),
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
        if self.v3 {
            return Err(INVALID);
        }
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
        if !state.closing {
            self.socket
                .send(encode(&Control::Close).map_err(|_| FAILED)?, deadline)
                .map_err(|_| UNKNOWN)?;
        }
        let outcome = if state.active {
            self.receive(state.id, Some(deadline)).map(|_| ())
        } else {
            Ok(())
        };
        if !state.closed {
            let mut reader = Reader {
                session: self,
                deadline: Some(deadline),
            };
            loop {
                match decode(&mut reader) {
                    Ok(Reply::Closed) => break,
                    Ok(_) if self.queue => continue,
                    _ => return Err(UNKNOWN),
                }
            }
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
    let bytes = encode(&request).map_err(|_| FAILED)?;
    Turn::start(Open::Legacy(request), bytes).map_err(|_| FAILED)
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
        turn.submit(|id| Control::Submit { id, prompt })
            .map_err(legacy)?;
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
        let session = session.as_ref().ok_or(INVALID)?;
        if session.v3 {
            return Err(INVALID);
        }
        let prompt = text(prompt)?;
        id.write(session.submit(|id| Control::Submit { id, prompt })?);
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
