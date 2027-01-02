use super::{FAILED, MAX_FRAME, Management, SessionCommand, encode, lock, read};
use serde_json::{Value, json};
use std::path::Path;
use uat_core::session::OfflineSessionManager;

const OWNERS: &[&str] = &["uat-ffi/2", "uat-ffi/3", "uat-ffi/3/queue"];

pub(super) async fn run(request: &Management) -> Result<Value, i32> {
    let cwd = Path::new(&request.cwd);
    let data = Path::new(&request.data);
    if !cwd.is_dir() || !data.join("sessions.db").is_file() {
        return Err(FAILED);
    }
    let _ownership = lock(data).map_err(|_| FAILED)?;
    read::check_private(data, None).map_err(|_| FAILED)?;
    let store = OfflineSessionManager::for_data_directory(data);
    match &request.command {
        SessionCommand::List { after, limit } => {
            let rows = store.list(cwd, OWNERS).await.map_err(|_| FAILED)?;
            let start = match after {
                None => 0,
                Some(id) => rows.iter().position(|row| row.id == *id).ok_or(FAILED)? + 1,
            };
            let mut end = rows.len().min(start + limit.unwrap_or(50));
            loop {
                let next = (end < rows.len()).then(|| &rows[end - 1].id);
                let page = json!({"sessions": &rows[start..end], "next_after": next, "has_more":next.is_some()});
                if encode(&Ok::<_, i32>(&page)).is_ok() {
                    return Ok(page);
                }
                if end <= start + 1 {
                    return Err(FAILED);
                }
                end = start + (end - start) / 2;
            }
        }
        SessionCommand::History {
            session_id,
            after,
            limit,
        } => {
            let mut cursor = after
                .as_deref()
                .map(|s| {
                    s.parse::<u64>()
                        .ok()
                        .filter(|n| n.to_string() == s)
                        .ok_or(FAILED)
                })
                .transpose()?;
            let mut events = Vec::new();
            let mut more = false;
            let mut remaining = MAX_FRAME
                - encode(&Ok::<_, i32>(json!({
                    "events": [], "next_after": u64::MAX.to_string(), "has_more": false
                })))
                .map_err(|_| FAILED)?
                .len();
            for _ in 0..limit.unwrap_or(50) {
                let page = store
                    .history_page(cwd, session_id, OWNERS, cursor, 1)
                    .await
                    .map_err(|_| FAILED)?
                    .ok_or(FAILED)?;
                let Some(event) = page.events.into_iter().next() else {
                    break;
                };
                let size = serde_json::to_vec(&event).map_err(|_| FAILED)?.len() + 1;
                if size > remaining {
                    if events.is_empty() {
                        return Err(FAILED);
                    }
                    break;
                }
                remaining -= size;
                cursor = Some(event.sequence);
                events.push(event);
                more = page.has_more;
                if !more {
                    break;
                }
            }
            Ok(
                json!({"events": events, "has_more": more, "next_after": cursor.filter(|_| more).map(|n| n.to_string())}),
            )
        }
        SessionCommand::Fork { session_id, through } => {
            let id = store
                .fork(cwd, session_id, OWNERS, through.0)
                .await
                .map_err(|_| FAILED)?
                .ok_or(FAILED)?;
            Ok(json!({"session_id":id, "source_session_id":session_id, "through":through}))
        }
        SessionCommand::Rename { session_id, name } => {
            let name = store
                .rename(cwd, session_id, OWNERS, name)
                .await
                .map_err(|_| FAILED)?
                .ok_or(FAILED)?;
            Ok(json!({"name":name}))
        }
        SessionCommand::Archive { session_id } | SessionCommand::Restore { session_id } => {
            let archived = matches!(&request.command, SessionCommand::Archive { .. });
            let archived = store
                .set_archived(cwd, session_id, OWNERS, archived)
                .await
                .map_err(|_| FAILED)?
                .ok_or(FAILED)?;
            Ok(json!({"archived":archived}))
        }
    }
}
