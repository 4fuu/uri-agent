use crate::plugin::{ModelTool, ModelToolDescriptor, ModelToolOutput};
use crate::remote::executor;
use crate::remote::server::{SocketState, executor_ws};
use crate::remote::store::{AllocatedExecutorCommand, ControlPlane};
use crate::remote::tools::RemoteTool;
use anyhow::Result;
use async_trait::async_trait;
use axum::{Router, routing::get};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

struct LocalRead;

#[async_trait]
impl ModelTool for LocalRead {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "read".to_string(),
            description: "Local test read.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, _arguments: &Value) -> Result<ModelToolOutput> {
        Ok("local".to_string().into())
    }
}

async fn wait_for_online(control: &ControlPlane, executor_id: &str, online: bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while control.hub.executor_online(executor_id).await != online {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn executor_roundtrip_reads_the_allocated_cwd() {
    let temp = tempfile::tempdir().unwrap();
    let workspace_root = temp.path().join("workspace");
    tokio::fs::create_dir_all(&workspace_root).await.unwrap();
    tokio::fs::write(workspace_root.join("hello.txt"), "hello remote\n")
        .await
        .unwrap();
    let control = Arc::new(
        ControlPlane::open_at(&temp.path().join("control.db"))
            .await
            .unwrap(),
    );
    let allocator = control
        .register_allocator(Some("test"), "allocator-token", vec![])
        .await
        .unwrap();
    let command_id = "command-1";
    let executor_id = "executor-1";
    let token_hash = control.executor_token_hash(command_id, executor_id);
    let cwd_path = workspace_root.canonicalize().unwrap();
    let cwd = cwd_path.to_string_lossy().into_owned();
    let (command, _) = control
        .create_allocated_executor_command(AllocatedExecutorCommand {
            allocator_id: &allocator.id,
            command_id,
            executor_id,
            session_id: "session-1",
            idempotency_key: "session-1",
            payload: json!({
                "session": {"id": "session-1"},
                "executor": {"id": executor_id, "control_url": "http://test"}
            }),
            token_hash: &token_hash,
            capabilities: vec!["read".to_string()],
        })
        .await
        .unwrap();
    control.mark_command_sending(&command.id).await.unwrap();
    control
        .finish_command(
            &allocator.id,
            &command.id,
            true,
            Some(json!({"executor_id": executor_id, "cwd": cwd})),
            None,
        )
        .await
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/v1/executor/ws", get(executor_ws))
        .with_state(SocketState {
            control: control.clone(),
        });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let executor_url = format!("http://{address}");
    let executor_root = cwd_path.clone();
    let token = control.executor_enrollment_token(command_id, executor_id);
    let first_url = executor_url.clone();
    let first_token = token.clone();
    let executor_task =
        tokio::spawn(async move { executor::run(&first_url, &first_token, &executor_root).await });

    wait_for_online(&control, executor_id, true).await;

    let tool = RemoteTool::new(Arc::new(LocalRead), "session-1", control.clone());
    let remote = tool.execute(&json!({"path": "hello.txt"})).await.unwrap();
    assert!(remote.text().contains("hello remote"));

    image::RgbImage::from_pixel(2, 2, image::Rgb([255, 0, 0]))
        .save(workspace_root.join("pixel.png"))
        .unwrap();
    let image = tool.execute(&json!({"path": "pixel.png"})).await.unwrap();
    assert_eq!(image.images().len(), 1);
    assert_eq!(image.images()[0].mime_type, "image/png");

    let mut hidden = crate::plugin::ModelToolRegistry::new();
    crate::builtins::register_hidden_tools(&mut hidden, temp.path()).unwrap();
    let write = RemoteTool::new(
        hidden.tool("write_binary").unwrap(),
        "session-1",
        control.clone(),
    );
    hidden.replace(write).unwrap();
    hidden.authorization = Some((
        "session-1".into(),
        Arc::new(|call| Box::pin(async move { Ok(call.arguments["data"] == "AAEC") })),
    ));
    let path = "downloads/blob.bin";
    let denied = hidden
        .dispatch_internal("write_binary", &json!({"path": path, "data": "AQID"}))
        .await
        .unwrap_err();
    assert!(denied.to_string().contains("authorization denied"));
    assert!(!temp.path().join(path).exists());
    assert!(!workspace_root.join(path).exists());
    hidden
        .dispatch_internal("write_binary", &json!({"path": path, "data": "AAEC"}))
        .await
        .unwrap();
    assert!(!temp.path().join(path).exists());
    assert_eq!(
        tokio::fs::read(workspace_root.join(path)).await.unwrap(),
        vec![0, 1, 2]
    );

    executor_task.abort();
    wait_for_online(&control, executor_id, false).await;

    let reconnect =
        tokio::spawn(async move { executor::run(&executor_url, &token, &cwd_path).await });
    wait_for_online(&control, executor_id, true).await;
    reconnect.abort();
    wait_for_online(&control, executor_id, false).await;

    let local = RemoteTool::new(Arc::new(LocalRead), "session-local", control.clone());
    let local = local.execute(&json!({"path": "hello.txt"})).await.unwrap();
    assert_eq!(local.text(), "local");

    server.abort();
}

#[tokio::test]
async fn executor_rejects_the_filesystem_root() {
    let root = std::env::current_dir()
        .unwrap()
        .ancestors()
        .last()
        .unwrap()
        .to_path_buf();
    let error = executor::run("http://127.0.0.1:1", "token", &root)
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("not a usable executor cwd"));
}
