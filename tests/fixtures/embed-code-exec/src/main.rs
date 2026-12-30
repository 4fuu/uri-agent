use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::sync::Arc;
use uat_core::code_exec::CodeExecRunner;
use uat_core::plugin::{
    ModelTool, ModelToolDescriptor, ModelToolOutput, ToolCatalogCall, ToolCatalogEntry,
    ToolCatalogSource,
};

struct ShoutTool;

#[async_trait::async_trait]
impl ModelTool for ShoutTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "shout".to_string(),
            description: "Uppercase a string.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let text = arguments["text"].as_str().context("missing string text")?;
        Ok(ModelToolOutput::new(text.to_ascii_uppercase()))
    }
}

struct AcmeCatalog;

#[async_trait::async_trait]
impl ToolCatalogSource for AcmeCatalog {
    async fn catalog_entries(&self) -> Result<Vec<ToolCatalogEntry>> {
        Ok(vec![ToolCatalogEntry {
            name: "acme.shout".to_string(),
            description: "Uppercase a string.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            }),
            output_schema: None,
            module: "acme".to_string(),
            module_description: "Acme string helpers.".to_string(),
            examples: vec!["acme.shout({ text: \"hi\" })".to_string()],
            script_only: true,
            call: ToolCatalogCall::Builtin {
                tool: "shout".to_string(),
                call: "acme.shout".to_string(),
            },
        }])
    }
}

async fn exercise(runtime_label: &str) -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("note.txt"), "alpha\nbeta\n")?;

    let runner = CodeExecRunner::builder()
        .workspace_tools(dir.path())
        .tool(ShoutTool)
        .catalog_source(Arc::new(AcmeCatalog))
        .build()
        .await?;

    let output = runner
        .run(
            r#"
            const content = read("note.txt");
            const shouted = acme.shout({ text: content.trim() });
            const desc = tool_describe("acme.shout");
            const search = tool_search("shout");
            text(JSON.stringify({ shouted, hasDesc: desc.includes("acme.shout"), searchHasShout: search.includes("shout") }));
            "#,
        )
        .await?;

    let parsed: Value = serde_json::from_str(output.trim())
        .with_context(|| format!("expected JSON output, got: {output}"))?;
    let shouted_ok = parsed["shouted"]
        .as_str()
        .is_some_and(|text| text.contains("ALPHA\nBETA"));
    if !shouted_ok
        || parsed["hasDesc"] != Value::Bool(true)
        || parsed["searchHasShout"] != Value::Bool(true)
    {
        bail!("unexpected script result on {runtime_label}: {parsed}");
    }

    let listed = runner
        .run(r#"const out = bash("cat note.txt", undefined, 5000); text(out);"#)
        .await?;
    if !listed.contains("alpha") {
        bail!("unexpected bash output on {runtime_label}: {listed}");
    }

    runner.shutdown().await?;
    println!("embed-code-exec OK ({runtime_label})");
    Ok(())
}

fn main() -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(exercise("current_thread"))?;
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(exercise("multi_thread"))?;
    Ok(())
}
