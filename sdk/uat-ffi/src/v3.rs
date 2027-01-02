use super::*;
use uat_core::types::{AgentPrompt, PromptContent, SystemPromptSelection};

/// # Safety
/// Requires a readable UTF-8 request and two disjoint writable output slots.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_manage(
    request: *const c_char,
    bytes: *mut *mut u8,
    len: *mut usize,
) -> i32 {
    boundary(|| unsafe {
        if bytes.is_null() || len.is_null() {
            return Err(INVALID);
        }
        bytes.write(ptr::null_mut());
        len.write(0);
        let manage: Management = serde_json::from_str(&text(request)?).map_err(|_| INVALID)?;
        if [&manage.cwd, &manage.data]
            .iter()
            .any(|path| !Path::new(path).is_absolute() || path.contains('\0'))
        {
            return Err(INVALID);
        }
        match &manage.command {
            SessionCommand::List { limit, .. } | SessionCommand::History { limit, .. }
                if !(1..=100).contains(&limit.unwrap_or(50)) =>
            {
                return Err(INVALID);
            }
            _ => {}
        }
        let frame = encode(&Open::Manage { manage }).map_err(|_| INVALID)?;
        let (mut worker, deadline) = Turn::connect(true).map_err(|_| FAILED)?;
        worker.socket.send(frame, deadline).map_err(|_| UNKNOWN)?;
        let reply: Result<serde_json::Value, i32> = decode(Reader {
            session: &worker,
            deadline: Some(deadline),
        })
        .map_err(|_| UNKNOWN)?;
        let child = worker
            .child
            .get_mut()
            .map_err(|_| UNKNOWN)?
            .as_mut()
            .ok_or(UNKNOWN)?;
        if !exited(child, deadline).map_err(|_| UNKNOWN)? {
            return Err(UNKNOWN);
        }
        let result = serde_json::to_vec(&reply?)
            .map_err(|_| UNKNOWN)?
            .into_boxed_slice();
        len.write(result.len());
        bytes.write(Box::into_raw(result).cast());
        Ok(())
    })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    mode: Option<uat_core::types::SubmitKind>,
    content: Vec<PromptContent>,
    output_schema: Option<serde_json::Map<String, serde_json::Value>>,
    budget: Option<serde_json::Map<String, serde_json::Value>>,
}

#[repr(C)]
pub struct Frame {
    input_id: u64,
    kind: u32,
    status: i32,
    token: [u8; 32],
    bytes: *mut u8,
    len: usize,
}

/// # Safety
/// Requires readable UTF-8 JSON and disjoint writable output slots.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_open(
    options: *const c_char,
    out: *mut *mut Turn,
    id: *mut *const c_char,
) -> i32 {
    boundary(|| unsafe {
        if out.is_null() || id.is_null() {
            return Err(INVALID);
        }
        out.write(ptr::null_mut());
        id.write(ptr::null());
        let opts: Box<AgentOptions> = serde_json::from_str(&text(options)?).map_err(|_| INVALID)?;
        let mut seen = std::collections::HashSet::new();
        let mut custom = std::collections::HashSet::new();
        for tool in &opts.custom_tools {
            if !custom.insert(&tool.name)
                || tool.name.starts_with("context_")
                || tool.name.starts_with("session_")
                || matches!(tool.name.as_str(), "write_binary" | "code_exec" | "mcp")
            {
                return Err(INVALID);
            }
        }
        if [
            &opts.model,
            &opts.endpoint,
            &opts.key,
            &opts.cwd,
            &opts.data,
        ]
        .into_iter()
        .chain(opts.provider.iter())
        .chain(opts.resume.iter())
        .any(|s| s.trim().is_empty() || s.contains('\0'))
            || !Path::new(&opts.cwd).is_absolute()
            || !Path::new(&opts.data).is_absolute()
            || opts.reconcile_only && (!opts.queue || opts.resume.is_none())
            || opts.context_window == Some(0)
            || opts.max_output_tokens == Some(0)
            || opts.api.as_deref().is_some_and(|api| {
                !matches!(
                    api,
                    "openai-completions"
                        | "openai-responses"
                        | "anthropic-messages"
                        | "google-generative-ai"
                )
            })
            || matches!(&opts.system_prompt, SystemPromptSelection::Append(s) | SystemPromptSelection::Replace(s) if s.trim().is_empty())
            || opts.tools.iter().any(|name| {
                (!matches!(
                    name.as_str(),
                    "read" | "write" | "edit" | "bash" | "grep" | "apply_patch"
                ) && !(name == "code_exec" && opts.explicit_mcp.is_some())
                    && !custom.contains(name))
                    || !seen.insert(name)
            })
        {
            return Err(INVALID);
        }
        let req = Open::Agent { v3: opts };
        let bytes = encode(&req).map_err(|_| INVALID)?;
        let session = Box::new(Turn::start(req, bytes).map_err(|_| FAILED)?);
        id.write(session.session_id.as_ptr());
        out.write(Box::into_raw(session));
        Ok(())
    })
}

/// # Safety
/// Requires a live session, readable JSON and disjoint writable output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_submit(
    session: *const Turn,
    input: *const c_char,
    id: *mut u64,
) -> i32 {
    boundary(|| unsafe {
        if id.is_null() {
            return Err(INVALID);
        }
        id.write(0);
        let session = session.as_ref().filter(|s| s.v3).ok_or(INVALID)?;
        let input: Input = serde_json::from_str(&text(input)?).map_err(|_| INVALID)?;
        if session.reconcile_only || (!session.queue && input.mode.is_some()) {
            return Err(INVALID);
        }
        let budget = input
            .budget
            .map(|fields| serde_json::from_value::<Budget>(fields.into()))
            .transpose()
            .map_err(|_| INVALID)?;
        if let Some(budget) = &budget {
            budget.task().map_err(|_| INVALID)?;
        }
        if !session.image_input
            && input
                .content
                .iter()
                .any(|p| matches!(p, PromptContent::Image { .. }))
        {
            return Err(INVALID);
        }
        let prompt = AgentPrompt::from_content(input.content);
        prompt.validate().map_err(|_| INVALID)?;
        id.write(session.submit(|id| {
            Control::Input {
                id,
                mode: input.mode,
                content: prompt.content,
                budget,
                output_schema: input
                    .output_schema
                    .map(|schema| serde_json::Value::Object(schema).to_string()),
            }
        })?);
        Ok(())
    })
}

/// # Safety
/// Requires a live session and disjoint writable frame. Never overlap close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_next(session: *const Turn, out: *mut Frame) -> i32 {
    unsafe { next(session, out, ptr::null_mut()) }
}

/// # Safety
/// Requires a live queue handle and two disjoint writable outputs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_next_ex(
    session: *const Turn,
    out: *mut Frame,
    op_id: *mut u64,
) -> i32 {
    if op_id.is_null() {
        return INVALID;
    }
    unsafe {
        op_id.write(0);
        next(session, out, op_id)
    }
}

/// # Safety
/// Requires a live queue handle, UTF-8 JSON and disjoint writable output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_command(
    session: *const Turn,
    json: *const c_char,
    op_id: *mut u64,
) -> i32 {
    boundary(|| unsafe {
        if op_id.is_null() {
            return Err(INVALID);
        }
        op_id.write(0);
        let session = session.as_ref().filter(|s| s.queue).ok_or(INVALID)?;
        let command: Command = serde_json::from_str(&text(json)?).map_err(|_| INVALID)?;
        match &command {
            Command::List {
                limit: Some(limit), ..
            } if !(1..=100).contains(limit) => return Err(INVALID),
            Command::Cancel { op_id, input_id }
                if session.reconcile_only || op_id.is_some() == input_id.is_some() =>
            {
                return Err(INVALID);
            }
            Command::Reconcile {} if !session.reconcile_only => return Err(INVALID),
            Command::Context(cmd) if session.reconcile_only && cmd.is_write() => {
                return Err(INVALID);
            }
            Command::Context(
                uat_core::runtime::HostContextCommand::NotesAdd { content, .. }
                | uat_core::runtime::HostContextCommand::NotesReplace { content, .. },
            ) if content.len() > MAX_FRAME / 8 => return Err(INVALID),
            _ => {}
        }
        op_id.write(session.submit(|id| Control::Command { id, command })?);
        Ok(())
    })
}

/// # Safety
/// Requires a live queue handle. Never overlap close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_shutdown(session: *const Turn) -> i32 {
    boundary(|| unsafe {
        let session = session.as_ref().filter(|s| s.queue).ok_or(INVALID)?;
        let mut state = session.state.lock().map_err(|_| FAILED)?;
        if state.broken {
            return Err(UNKNOWN);
        }
        if !state.closing {
            state.closing = true;
            let deadline = Instant::now() + GRACE;
            *session.cancel_deadline.lock().map_err(|_| FAILED)? = Some(deadline);
            if session
                .socket
                .send(encode(&Control::Close).map_err(|_| FAILED)?, deadline)
                .is_err()
            {
                state.broken = true;
                session.terminate();
                return Err(UNKNOWN);
            }
        }
        Ok(())
    })
}

unsafe fn next(session: *const Turn, out: *mut Frame, op_id: *mut u64) -> i32 {
    boundary(|| unsafe {
        if out.is_null() {
            return Err(INVALID);
        }
        out.write(Frame {
            input_id: 0,
            kind: 0,
            status: OK,
            token: [0; 32],
            bytes: ptr::null_mut(),
            len: 0,
        });
        let session = session.as_ref().ok_or(INVALID)?;
        {
            let mut state = session.state.lock().map_err(|_| FAILED)?;
            if state.broken {
                return Err(UNKNOWN);
            }
            if !session.v3
                || session.queue == op_id.is_null()
                || (!session.queue && !state.active)
                || state.waiting
                || state.closed
            {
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
            if let Ok(Reply::Request { id, .. }) = &reply
                && (state.closing
                    || session.cancelled.load(Ordering::Acquire)
                    || state.operations.get(id).is_some_and(|op| op.cancelled))
            {
                continue;
            }
            break (reply, state);
        };
        state.waiting = false;
        let id = match &reply {
            Ok(
                Reply::Accepted { id, .. }
                | Reply::Request { id, .. }
                | Reply::Update { id, .. }
                | Reply::Settled { id, .. }
                | Reply::Task { id, .. }
                | Reply::Result { id, .. },
            ) => *id,
            _ => 0,
        };
        if session.queue {
            op_id.write(id);
        }
        (*out).input_id = state.operations.get(&id).map_or(0, |op| op.input_id);
        let value = match reply {
            Ok(Reply::Closed)
                if state.closing && state.operations.is_empty() && state.commands.is_empty() =>
            {
                state.closed = true;
                (*out).kind = 7;
                return Ok(());
            }
            Ok(Reply::Accepted { input_id, kind, .. })
                if session.queue
                    && input_id != 0
                    && state
                        .operations
                        .get(&id)
                        .is_some_and(|op| op.input_id == 0 && op.pending.is_none()) =>
            {
                let cancelled = state
                    .commands
                    .values()
                    .any(|target| target.is_some_and(|i| i.0 == input_id));
                let op = state.operations.get_mut(&id).unwrap();
                op.input_id = input_id;
                op.cancelled |= cancelled;
                (*out).input_id = input_id;
                (*out).kind = 5;
                serde_json::json!({"input_id":Id(input_id),"kind":kind}).to_string()
            }
            Ok(Reply::Result { result, .. })
                if session.queue && state.commands.remove(&id).is_some() =>
            {
                (*out).kind = 6;
                match result {
                    Ok(json) => json,
                    Err(status) => {
                        (*out).status = status;
                        return Ok(());
                    }
                }
            }
            Ok(Reply::Task { status, json, .. })
                if session.queue && state.operations.remove(&id).is_some() =>
            {
                (*out).status = status;
                let Some(json) = json else { return Ok(()) };
                json
            }
            Ok(Reply::Update { json, .. })
                if (*out).input_id != 0 || (session.queue && id == 0) =>
            {
                (*out).kind = 1;
                json
            }
            Ok(Reply::Request {
                request,
                kind,
                json,
                ..
            }) if state.operations.get(&id).is_some_and(|op| {
                op.pending.is_none() && (op.input_id != 0 || kind == RequestKind::Hook)
            }) =>
            {
                let mut token = [0; 32];
                if getrandom::fill(&mut token).is_err() {
                    state.broken = true;
                    session.terminate();
                    return Err(UNKNOWN);
                }
                state.operations.get_mut(&id).unwrap().pending = Some((request, kind, token));
                (*out).kind = kind as u32;
                (*out).token = token;
                json
            }
            Ok(Reply::Settled { result, .. })
                if !session.queue
                    && id == state.id
                    && matches!(
                        result,
                        Ok(_)
                            | Err(FAILED
                                | CANCELLED
                                | INVALID_OUTPUT
                                | INVALID_SCHEMA
                                | BUDGET_EXCEEDED
                                | HOOK_DENIED
                                | HOOK_TIMEOUT)
                    ) =>
            {
                state.active = false;
                state.operations.remove(&id);
                match result {
                    Ok(text) => text,
                    Err(status) => {
                        (*out).status = status;
                        return Ok(());
                    }
                }
            }
            _ => {
                state.broken = true;
                state.active = false;
                state.operations.clear();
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
/// Requires a live session and 32 readable token bytes. Never overlap close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_decide(
    session: *const Turn,
    id: u64,
    token: *const [u8; 32],
    allow: u32,
) -> i32 {
    boundary(|| unsafe {
        if allow > 1 {
            return Err(INVALID);
        }
        answer(
            session.as_ref().ok_or(INVALID)?,
            id,
            token.as_ref().ok_or(INVALID)?,
            Answer::Decision(allow == 1),
        )
    })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    ok: bool,
    content: Option<String>,
    images: Option<Vec<Image>>,
    message: Option<String>,
}

/// # Safety
/// Requires a live session, 32 readable token bytes and UTF-8 JSON. Never overlap close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_respond(
    session: *const Turn,
    id: u64,
    token: *const [u8; 32],
    response: *const c_char,
) -> i32 {
    boundary(|| unsafe {
        let session = session.as_ref().ok_or(INVALID)?;
        let response: Response = serde_json::from_str(&text(response)?).map_err(|_| INVALID)?;
        let result = match (
            response.ok,
            response.content,
            response.images,
            response.message,
        ) {
            (true, Some(content), images, None) => {
                let images = images.unwrap_or_default();
                if !images.is_empty() {
                    if !session.image_input
                        || images.iter().any(|image| {
                            !matches!(
                                image.mime_type.as_str(),
                                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                            )
                        })
                    {
                        return Err(INVALID);
                    }
                    AgentPrompt::from_content(
                        images
                            .iter()
                            .map(|image| PromptContent::Image {
                                data: image.data.clone(),
                                mime_type: image.mime_type.clone(),
                            })
                            .collect(),
                    )
                    .validate()
                    .map_err(|_| INVALID)?;
                }
                Answer::Success { content, images }
            }
            (false, None, None, Some(message)) if !message.trim().is_empty() => {
                Answer::Error(message)
            }
            _ => return Err(INVALID),
        };
        answer(session, id, token.as_ref().ok_or(INVALID)?, result)
    })
}

fn answer(session: &Turn, id: u64, token: &[u8; 32], answer: Answer) -> Result<(), i32> {
    let mut state = session.state.lock().map_err(|_| FAILED)?;
    if state.closing || state.broken {
        return Err(INVALID);
    }
    let op = state
        .operations
        .get_mut(&id)
        .filter(|op| !op.cancelled)
        .ok_or(INVALID)?;
    let (request, kind, expected) = op.pending.ok_or(INVALID)?;
    if token != &expected
        || session.cancelled.load(Ordering::Acquire)
        || matches!(kind, RequestKind::Approval | RequestKind::Hook)
            != matches!(answer, Answer::Decision(_))
    {
        return Err(INVALID);
    }
    let frame = encode(&Control::Answer {
        id,
        request,
        answer,
    })
    .map_err(|_| INVALID)?;
    op.pending = None;
    if session.socket.send(frame, Instant::now() + GRACE).is_err() {
        state.broken = true;
        session.terminate();
        return Err(UNKNOWN);
    }
    Ok(())
}

/// # Safety
/// Requires a live session. Never overlap close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_cancel(session: *const Turn, id: u64) -> i32 {
    boundary(|| unsafe { session.as_ref().filter(|s| s.v3).ok_or(INVALID)?.cancel(id) })
}

/// # Safety
/// Pass the exact pointer and length from a successful v3 read once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_free(bytes: *mut u8, len: usize) {
    unsafe { uat_v2_free(bytes, len) }
}

/// # Safety
/// Consumes the live session exclusively, invalidating its borrowed ID.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uat_v3_close(session: *mut Turn) -> i32 {
    unsafe { uat_v2_close(session) }
}
