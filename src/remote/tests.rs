use crate::plugin::{ModelTool, ModelToolDescriptor, ModelToolOutput};
use crate::remote::executor;
use crate::remote::protocol::AllocationMode;
use crate::remote::server::{SocketState, executor_ws};
use crate::remote::store::ControlPlane;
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

#[tokio::test]
async fn executor_roundtrip_reads_the_remote_workspace() {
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
    let workspace = control
        .create_workspace(None, None, json!({}))
        .await
        .unwrap();
    let executor = control
        .register_executor("executor-token", None, AllocationMode::Direct, vec![])
        .await
        .unwrap();
    control
        .bind_session("session-1", &executor.id, &workspace.id)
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
    let executor_workspace = workspace.id.clone();
    let executor_root = workspace_root.clone();
    let reconnect_url = executor_url.clone();
    let reconnect_workspace = executor_workspace.clone();
    let reconnect_root = executor_root.clone();
    let executor_task = tokio::spawn(async move {
        executor::run(
            &executor_url,
            "executor-token",
            &executor_workspace,
            &executor_root,
            AllocationMode::Direct,
            None,
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(5), async {
        while !control.hub.executor_online(&executor.id).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let tool = RemoteTool::new(Arc::new(LocalRead), "session-1", control.clone());
    let remote = tool.execute(&json!({"path": "hello.txt"})).await.unwrap();
    assert!(remote.text().contains("hello remote"));

    executor_task.abort();
    tokio::time::timeout(Duration::from_secs(5), async {
        while control.hub.executor_online(&executor.id).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let reconnect = tokio::spawn(async move {
        executor::run(
            &reconnect_url,
            "executor-token",
            &reconnect_workspace,
            &reconnect_root,
            AllocationMode::Direct,
            None,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !control.hub.executor_online(&executor.id).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    reconnect.abort();
    tokio::time::timeout(Duration::from_secs(5), async {
        while control.hub.executor_online(&executor.id).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    control.unbind_session("session-1").await.unwrap();
    let local = tool.execute(&json!({"path": "hello.txt"})).await.unwrap();
    assert_eq!(local.text(), "local");

    executor_task.abort();
    server.abort();
}
