use super::*;
use sha2::{Digest, Sha256};

#[repr(C)]
pub struct Frame {
    kind: u32,
    token: [u8; 32],
    bytes: *mut u8,
    len: usize,
}

/// # Safety
/// Requires readable options and strings, and a disjoint writable handle slot.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_open(options: *const SessionOptions, out: *mut *mut Turn) -> i32 {
    boundary(|| unsafe {
        if out.is_null() {
            return Err(INVALID);
        }
        out.write(ptr::null_mut());
        let options = options.as_ref().ok_or(INVALID)?;
        if options.tools != 0 || !options.resume.is_null() {
            return Err(INVALID);
        }
        let mut req = request(options, true)?;
        req.sample = true;
        out.write(Box::into_raw(Box::new(
            Turn::start(req).map_err(|_| FAILED)?,
        )));
        Ok(())
    })
}

/// # Safety
/// Requires a live sample session and disjoint writable frame. Never overlap close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_next(session: *const Turn, id: u64, out: *mut Frame) -> i32 {
    boundary(|| unsafe {
        if out.is_null() {
            return Err(INVALID);
        }
        out.write(Frame {
            kind: 0,
            token: [0; 32],
            bytes: ptr::null_mut(),
            len: 0,
        });
        let session = session.as_ref().ok_or(INVALID)?;
        {
            let mut state = session.state.lock().map_err(|_| FAILED)?;
            if !session.sample || state.id != id || !state.active || state.waiting {
                return Err(INVALID);
            }
            state.waiting = true;
        }
        let mut reader = Reader {
            session,
            deadline: None,
        };
        let (reply, mut state) = loop {
            let reply = decode(&mut reader);
            let state = session.state.lock().map_err(|_| FAILED)?;
            if session.cancelled.load(Ordering::Acquire)
                && matches!(reply, Ok(Reply::Approval { id: target, .. }) if target == id)
            {
                continue;
            }
            break (reply, state);
        };
        state.waiting = false;
        let value = match reply {
            Ok(Reply::Update { id: target, json }) if target == id => {
                (*out).kind = 1;
                json
            }
            Ok(Reply::Approval {
                id: target,
                request,
                json,
            }) if target == id && state.pending.is_none() => {
                let token = Sha256::new()
                    .chain_update(session.session_id.as_bytes())
                    .chain_update(id.to_be_bytes())
                    .chain_update(request.to_be_bytes())
                    .finalize()
                    .into();
                state.pending = Some((request, token));
                (*out).kind = 2;
                (*out).token = token;
                json
            }
            Ok(Reply::Settled { id: target, result })
                if target == id && matches!(result, Ok(_) | Err(FAILED | CANCELLED)) =>
            {
                state.active = false;
                state.pending = None;
                result?
            }
            _ => {
                state.broken = true;
                state.active = false;
                state.pending = None;
                session.terminate();
                return Err(UNKNOWN);
            }
        };
        let bytes = value.into_bytes().into_boxed_slice();
        (*out).len = bytes.len();
        (*out).bytes = Box::into_raw(bytes).cast();
        Ok(())
    })
}

/// # Safety
/// Requires a live sample session and 32 readable token bytes. Never overlap close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_decide(
    session: *const Turn,
    id: u64,
    token: *const [u8; 32],
    allow: u32,
) -> i32 {
    boundary(|| unsafe {
        let session = session.as_ref().ok_or(INVALID)?;
        let token = token.as_ref().ok_or(INVALID)?;
        let mut state = session.state.lock().map_err(|_| FAILED)?;
        let (request, expected) = state.pending.ok_or(INVALID)?;
        if state.id != id
            || token != &expected
            || allow > 1
            || session.cancelled.load(Ordering::Acquire)
        {
            return Err(INVALID);
        }
        let frame = encode(&Control::Decide {
            id,
            request,
            allow: allow == 1,
        })
        .map_err(|_| FAILED)?;
        state.pending = None;
        if session.socket.send(frame, Instant::now() + TICK).is_err() {
            state.broken = true;
            session.terminate();
            return Err(UNKNOWN);
        }
        Ok(())
    })
}
