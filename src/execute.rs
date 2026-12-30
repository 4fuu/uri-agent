//! Non-interactive execute mode.
//!
//! `uat -x "<prompt>"` runs exactly one prompt turn without the
//! line REPL, prints the final assistant reply to stdout, and
//! exits. Brief progress — tool calls starting and finishing, task changes,
//! model retries, notices, and errors — goes to stderr one line per event
//! with no ANSI escapes, so the reply stays pipeable while the run stays
//! observable. The turn commits to the session like any other, so
//! `--continue-session` can reopen it later.
//!
//! New execute sessions freeze an execute-mode system prompt fragment
//! ([`crate::prompts::EXECUTE_MODE_PROMPT`]) that tells the model no one can
//! answer questions, so it states assumptions instead of asking and leaves
//! approval-requiring actions undone and reported.

use crate::agent::{AgentHandle, AgentHost, AgentPrompt, AgentSpec, PromptContent};
use crate::config::Config;
use crate::prompts;
use crate::runtime::{AgentRuntime, TurnOutcome, TurnResult};
use crate::session::{EventKind, SessionChoice, SessionUpdate};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs;
use tokio::io::AsyncReadExt;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Progress lines stay readable anywhere: event payloads collapse onto one
/// line bounded well inside a wide terminal row.
const PROGRESS_LINE_LIMIT: usize = 200;

/// Read the execute prompt according to the `-x`/`--execute` argument.
///
/// Returns `None` when execute mode was not requested. `-x "<prompt>"`
/// keeps that text as the prompt and appends piped stdin when stdin is not a
/// terminal; `-x` without a value reads the whole prompt from stdin. An empty
/// text prompt is allowed when the caller also supplies images.
pub async fn read_prompt(argument: Option<&str>, has_images: bool) -> Result<Option<String>> {
    let Some(argument) = argument else {
        return Ok(None);
    };
    let terminal = std::io::stdin().is_terminal();
    let stdin = if !terminal || (argument.trim().is_empty() && !has_images) {
        read_stdin().await?
    } else {
        String::new()
    };
    Ok(Some(assemble_prompt_with_images(
        Some(argument),
        &stdin,
        has_images,
    )?))
}

async fn read_stdin() -> Result<String> {
    let mut text = String::new();
    tokio::io::stdin().read_to_string(&mut text).await?;
    Ok(text)
}

/// Combine the `-x`/`--execute` argument with piped stdin text into the one
/// prompt submitted for the run.
///
/// A non-empty argument is the prompt and piped stdin follows it after a
/// blank line, so `cat file | uat -x "explain this"` asks about the
/// piped content. An argument-less run uses stdin alone. Whitespace-only
/// input is rejected unless images accompany it.
pub fn assemble_prompt(argument: Option<&str>, stdin: &str) -> Result<String> {
    assemble_prompt_with_images(argument, stdin, false)
}

fn assemble_prompt_with_images(
    argument: Option<&str>,
    stdin: &str,
    has_images: bool,
) -> Result<String> {
    let argument = argument.unwrap_or_default().trim();
    let stdin = stdin.trim();
    let prompt = match (argument.is_empty(), stdin.is_empty()) {
        (true, true) => String::new(),
        (true, false) => stdin.to_string(),
        (false, true) => argument.to_string(),
        (false, false) => format!("{argument}\n\n{stdin}"),
    };
    if prompt.is_empty() && !has_images {
        bail!("the execute prompt is empty: pass -x \"<prompt>\" or pipe text through stdin");
    }
    Ok(prompt)
}

/// Read `--image` files into ordered inline image blocks.
pub async fn read_images(paths: &[PathBuf]) -> Result<Vec<PromptContent>> {
    let mut images = Vec::with_capacity(paths.len());
    for path in paths {
        let bytes = fs::read(path)
            .await
            .with_context(|| format!("cannot read image {}", path.display()))?;
        let mime_type = image_mime_type(path, &bytes).with_context(|| {
            format!(
                "cannot determine image type for {}; use a PNG, JPEG, GIF, WebP, HEIC, HEIF, or SVG file",
                path.display()
            )
        })?;
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        images.push(PromptContent::Image {
            data,
            mime_type: mime_type.to_string(),
        });
    }
    Ok(images)
}

/// Build the prompt content sent by execute mode. Text comes first, followed
/// by images in the order they were passed on the command line.
pub fn prompt_with_images(text: String, images: Vec<PromptContent>) -> AgentPrompt {
    let mut content = Vec::with_capacity(images.len() + 1);
    if !text.trim().is_empty() {
        content.push(PromptContent::Text { text });
    }
    content.extend(images);
    AgentPrompt::from_content(content)
}

fn image_mime_type(path: &Path, bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        if matches!(brand, b"heic" | b"heix" | b"mif1" | b"msf1") {
            return Some(if brand == b"mif1" || brand == b"msf1" {
                "image/heif"
            } else {
                "image/heic"
            });
        }
    }
    let text = std::str::from_utf8(bytes).ok()?.trim_start();
    if text.starts_with("<svg") || (text.starts_with("<?xml") && text.contains("<svg")) {
        return Some("image/svg+xml");
    }
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        Some("heic") => Some("image/heic"),
        Some("heif") => Some("image/heif"),
        Some("svg") => Some("image/svg+xml"),
        _ => None,
    }
}

/// Run one non-interactive prompt turn and print the final reply to stdout, or
/// every persisted event as JSON Lines when `jsonl` is set.
///
/// The run uses the simple tool set (`read`, `write`, `edit`, `bash`, `grep`,
/// `semantic_search`, the `notes_*` tools, the script-only `sessions` and
/// `context` modules, `code_exec`, and `apply_patch`).
pub async fn run(
    host: &AgentHost,
    config: &Config,
    prompt: &AgentPrompt,
    jsonl: bool,
) -> Result<()> {
    let requested = match &config.session {
        SessionChoice::New => None,
        SessionChoice::Latest => Some("latest"),
        SessionChoice::Existing(id) => Some(id.as_str()),
    };
    let mut initial = config.manager.current().await;
    if requested.is_none() {
        if !initial.model_configured() {
            bail!(
                "no model is configured: pass --model <provider>/<id>; `uat models` lists \
runnable IDs"
            );
        }
        // A model discovered after the cached catalog was written is found by
        // one refresh; anything still missing cannot run.
        if initial.catalog_model(&config.catalog).await.is_none() {
            if let Some(warning) = config.refresh_catalog_for_cli().await {
                eprintln!("warning: {warning}");
            }
            initial = config.manager.current().await;
            if initial.catalog_model(&config.catalog).await.is_none() {
                bail!(
                    "model {}/{} is not in the model catalog; `uat models` lists runnable \
IDs",
                    initial.provider,
                    initial.model
                );
            }
        }
    }
    let spec = simple_spec(
        &initial.provider,
        &initial.model,
        initial.thinking,
        &config.cwd,
        true,
    );
    let agent = host.open_root(requested, spec).await?;
    let result = run_agent(&agent, prompt, jsonl).await;
    agent.close().await;
    result
}

/// Build the tool-only session used by `uat -x`, `uat serve`, and the line
/// REPL.
pub(crate) fn simple_spec(
    provider: &str,
    model: &str,
    thinking: crate::catalog::ThinkingLevel,
    cwd: &std::path::Path,
    non_interactive: bool,
) -> AgentSpec {
    let spec = AgentSpec::root(provider, model, thinking, cwd).with_tools([
        "read",
        "write",
        "edit",
        "bash",
        "grep",
        #[cfg(feature = "retrieval")]
        "semantic_search",
        "notes_list",
        "notes_read",
        "notes_add",
        "notes_replace",
        "notes_delete",
        "apply_patch",
        #[cfg(feature = "code-exec")]
        "code_exec",
        "tool_search",
    ]);
    if non_interactive {
        spec.append_system_prompt(prompts::EXECUTE_MODE_PROMPT)
    } else {
        spec
    }
}

async fn run_agent(agent: &AgentHandle, prompt: &AgentPrompt, jsonl: bool) -> Result<()> {
    let runtime = agent.services().runtime.clone();
    eprintln!("session {}", agent.session_id());
    let mut updates = runtime.session().subscribe();
    runtime.prepare_context().await?;
    runtime.refresh_context_estimate().await;
    // A resumed session may replay recovered pending input as a turn first;
    // let it settle so this run's prompt owns one exclusive turn.
    if runtime.turn_running().await {
        eprintln!("waiting for recovered input to settle");
    }
    let idle = runtime.wait_until_idle();
    tokio::pin!(idle);
    loop {
        tokio::select! {
            _ = &mut idle => break,
            Ok(update) = updates.recv() => report_update(update, &mut stderr_line),
        }
    }
    drain_updates(&mut updates);
    let after = runtime.session().latest_sequence().await?.unwrap_or(0);
    let cancellation = CancellationToken::new();
    let interrupt = cancellation.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            interrupt.cancel();
        }
    });
    let result =
        run_turn_prompt(&runtime, prompt.clone(), updates, stderr_line, cancellation).await;
    if jsonl {
        for event in runtime.session().events_since(after).await? {
            println!("{}", serde_json::to_string(&event)?);
        }
    }
    let answer = result?;
    if !jsonl && let Some(answer) = answer {
        println!("{answer}");
    }
    Ok(())
}

fn stderr_line(line: String) {
    eprintln!("{line}");
}

/// Print one progress line per still-queued session update.
fn drain_updates(updates: &mut broadcast::Receiver<SessionUpdate>) {
    while let Ok(update) = updates.try_recv() {
        report_update(update, &mut stderr_line);
    }
}

/// Hand one session update to the progress sink as a single line, if it
/// carries execute-mode progress.
fn report_update(update: SessionUpdate, progress: &mut impl FnMut(String)) {
    if let Some(line) = progress_line(&update) {
        progress(line);
    }
}

/// Submit `prompt` as the run's single turn and return the final assistant
/// reply.
///
/// The turn is submitted exclusively, like ACP prompts, so the completion
/// watched here belongs to this submission. `updates` must be subscribed
/// before the turn starts; `progress` receives one line per tool call, task
/// change, model retry, notice, or error. `cancellation` interrupts the turn;
/// the runner then keeps waiting until the interrupted turn settles, so
/// cancelled process trees are reaped before it returns a failure.
#[cfg(feature = "cli")]
pub(crate) async fn run_turn(
    runtime: &Arc<AgentRuntime>,
    prompt: &str,
    updates: broadcast::Receiver<SessionUpdate>,
    progress: impl FnMut(String),
    cancellation: CancellationToken,
) -> Result<Option<String>> {
    run_turn_prompt(
        runtime,
        AgentPrompt::text(prompt),
        updates,
        progress,
        cancellation,
    )
    .await
}

pub(crate) async fn run_turn_prompt(
    runtime: &Arc<AgentRuntime>,
    prompt: AgentPrompt,
    updates: broadcast::Receiver<SessionUpdate>,
    progress: impl FnMut(String),
    cancellation: CancellationToken,
) -> Result<Option<String>> {
    Ok(drive_turn(runtime, prompt, updates, progress, cancellation)
        .await?
        .text)
}

pub(crate) async fn drive_turn(
    runtime: &Arc<AgentRuntime>,
    prompt: AgentPrompt,
    mut updates: broadcast::Receiver<SessionUpdate>,
    mut progress: impl FnMut(String),
    cancellation: CancellationToken,
) -> Result<TurnResult> {
    let mutation = runtime.session_mutation_lock().await;
    let session = runtime.session().clone();
    let mut completions = runtime.subscribe_turn_completions();
    let submission = runtime.submit_prompt_exclusive(prompt).await?;
    drop(mutation);
    let submission_id = submission.id;
    let mut cancelling = false;
    loop {
        tokio::select! {
            update = updates.recv() => match update {
                Ok(update) => report_update(update, &mut progress),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    progress("progress lines lagged; continuing".to_string());
                }
                Err(broadcast::error::RecvError::Closed) => {}
            },
            completion = completions.recv() => {
                let completion = match completion {
                    Ok(completion) => completion,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        bail!("cannot watch the turn: completion stream lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        bail!("cannot watch the turn: completion stream closed");
                    }
                };
                if completion.submission_id != submission_id {
                    continue;
                }
                // The transcript commits before the completion publishes, but
                // this loop may observe the completion first; drain anything
                // still queued so the last progress lines are not lost.
                while let Ok(update) = updates.try_recv() {
                    report_update(update, &mut progress);
                }
                if cancelling {
                    bail!("the turn was cancelled");
                }
                let text = match completion.outcome {
                    TurnOutcome::Completed => Some(
                        session.last_assistant_text().await.ok_or_else(|| {
                            anyhow!("the turn finished without an assistant answer")
                        })?,
                    ),
                    TurnOutcome::Archived => None,
                    TurnOutcome::Cancelled => bail!("the turn was cancelled"),
                    TurnOutcome::Failed(error) => bail!("{error}"),
                };
                return Ok(TurnResult {
                    submission_id,
                    session_id: session.id().to_owned(),
                    outcome: completion.outcome,
                    text,
                });
            }
            _ = cancellation.cancelled(), if !cancelling => {
                cancelling = true;
                let _ = runtime.interrupt_submission(submission_id).await;
            }
        }
    }
}

/// One-line summary of a session update for stderr progress, or `None` for
/// events that carry no execute-mode progress.
fn progress_line(update: &SessionUpdate) -> Option<String> {
    let kind = match update {
        SessionUpdate::Persisted(event) => &event.kind,
        SessionUpdate::Transient(kind) => kind,
    };
    match kind {
        EventKind::ToolCall {
            name, arguments, ..
        } => Some(format!(
            "tool {name} started: {}",
            summarize(&serde_json::to_string(arguments).unwrap_or_default())
        )),
        EventKind::ToolResult {
            name,
            failed,
            output,
            ..
        } => {
            if *failed {
                Some(format!("tool {name} failed: {}", summarize(output)))
            } else {
                Some(format!("tool {name} finished"))
            }
        }
        EventKind::ModelRetry {
            attempt,
            max_retries,
            delay_ms,
            reason,
        } => Some(format!(
            "model retry {attempt} of {max_retries} in {delay_ms} ms: {}",
            summarize(reason)
        )),
        EventKind::Task {
            id, status, label, ..
        } => Some(format!(
            "task {id} {}: {}",
            status.as_str(),
            summarize(label)
        )),
        EventKind::Notice { text } => Some(summarize(text)),
        EventKind::Error { text } => Some(format!("error: {}", summarize(text))),
        _ => None,
    }
}

/// Collapse an event payload onto one bounded line.
fn summarize(text: &str) -> String {
    let mut line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.len() > PROGRESS_LINE_LIMIT {
        let mut end = PROGRESS_LINE_LIMIT;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
        line.push_str("...");
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assembled_prompts_combine_argument_and_stdin() {
        assert_eq!(
            assemble_prompt(Some("explain this"), "").unwrap(),
            "explain this"
        );
        assert_eq!(assemble_prompt(Some("  spaced  "), "\n").unwrap(), "spaced");
        assert_eq!(
            assemble_prompt(None, "piped prompt\n").unwrap(),
            "piped prompt"
        );
        assert_eq!(
            assemble_prompt(Some(""), "piped prompt\n").unwrap(),
            "piped prompt"
        );
        assert_eq!(
            assemble_prompt(Some("explain this"), "one\ntwo\n").unwrap(),
            "explain this\n\none\ntwo"
        );
        for (argument, stdin) in [(None, ""), (Some(""), " \n\t"), (Some("   "), "")] {
            let error = assemble_prompt(argument, stdin).unwrap_err();
            assert!(
                error.to_string().contains("the execute prompt is empty"),
                "{argument:?} + {stdin:?}"
            );
        }
    }

    #[test]
    fn detects_image_type_from_bytes_and_extension() {
        assert_eq!(
            image_mime_type(Path::new("unknown"), b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(
            image_mime_type(Path::new("photo.unknown"), b"\xff\xd8\xffrest"),
            Some("image/jpeg")
        );
        assert_eq!(
            image_mime_type(Path::new("icon.svg"), b"<svg></svg>"),
            Some("image/svg+xml")
        );
        assert_eq!(
            image_mime_type(Path::new("photo.webp"), b"RIFF1234WEBP"),
            Some("image/webp")
        );
        assert_eq!(image_mime_type(Path::new("text.txt"), b"hello"), None);
    }

    #[test]
    fn image_only_prompts_use_a_display_placeholder() {
        assert_eq!(
            assemble_prompt_with_images(None, "", true).unwrap(),
            String::new()
        );
        let prompt = prompt_with_images(
            String::new(),
            vec![PromptContent::Image {
                data: "aGVsbG8=".to_string(),
                mime_type: "image/png".to_string(),
            }],
        );
        assert_eq!(prompt.text, "[image]");
        assert_eq!(prompt.content.len(), 1);
    }

    #[tokio::test]
    async fn reads_image_files_into_base64_blocks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("dot.png");
        tokio::fs::write(&path, b"\x89PNG\r\n\x1a\npayload")
            .await
            .unwrap();
        let images = read_images(&[path]).await.unwrap();
        assert!(matches!(
            &images[0],
            PromptContent::Image { data, mime_type }
                if mime_type == "image/png" && !data.is_empty()
        ));
    }

    #[test]
    fn simple_spec_selects_the_text_tools() {
        let spec = simple_spec(
            "provider",
            "model",
            crate::catalog::ThinkingLevel::Medium,
            std::path::Path::new("/work"),
            true,
        );
        let crate::agent::CapabilitySelection::Only(tools) = &spec.tools else {
            panic!("simple mode must select tools explicitly");
        };
        assert_eq!(
            tools,
            &[
                "read",
                "write",
                "edit",
                "bash",
                "grep",
                #[cfg(feature = "retrieval")]
                "semantic_search",
                "notes_list",
                "notes_read",
                "notes_add",
                "notes_replace",
                "notes_delete",
                "apply_patch",
                #[cfg(feature = "code-exec")]
                "code_exec",
                "tool_search"
            ]
        );
        assert!(matches!(
            spec.system_prompt,
            crate::agent::SystemPromptSelection::Append(_)
        ));
    }
}
