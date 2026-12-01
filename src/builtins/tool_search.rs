use crate::plugin::{
    ModelTool, ModelToolDescriptor, ModelToolOutput, ModelToolRegistry, ToolCatalogEntry,
};
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock, Weak};

const MAX_SEARCH_HITS: usize = 10;

#[derive(Clone)]
pub(crate) struct ToolSearchTool {
    tools: Arc<OnceLock<Weak<ModelToolRegistry>>>,
}

impl ToolSearchTool {
    pub(crate) fn new() -> Self {
        Self {
            tools: Arc::new(OnceLock::new()),
        }
    }

    pub(crate) fn bind(&self, tools: Weak<ModelToolRegistry>) {
        let _ = self.tools.set(tools);
    }

    pub(crate) async fn search(&self, query: &str) -> Result<String> {
        let registry = self
            .tools
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| anyhow::anyhow!("tool registry is not ready"))?;
        let entries = registry.catalog_entries().await?;
        search_catalog(&entries, query)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolSearchArguments {
    query: String,
}

#[async_trait]
impl ModelTool for ToolSearchTool {
    fn descriptor(&self) -> ModelToolDescriptor {
        ModelToolDescriptor {
            name: "tool_search".to_string(),
            description: "Find tool and MCP call signatures. An exact name returns its signature, a module name lists its functions, keywords search names and descriptions, and an empty string lists every module. MCP functions are called only inside code_exec.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Exact tool or MCP name, module name, keywords, or an empty string for the complete module index."}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let arguments: ToolSearchArguments = serde_json::from_value(arguments.clone())
            .map_err(|error| anyhow::anyhow!("invalid tool_search arguments: {error}"))?;
        Ok(self.search(arguments.query.trim()).await?.into())
    }
}

pub(crate) fn search_catalog(entries: &[ToolCatalogEntry], query: &str) -> Result<String> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(module_index(entries));
    }
    if let Some(entry) = entries.iter().find(|entry| entry.name == query) {
        return Ok(render_entry(entry));
    }
    let modules = entries
        .iter()
        .map(|entry| entry.module.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if modules.contains(query) {
        let members = entries
            .iter()
            .filter(|entry| entry.module == query)
            .collect::<Vec<_>>();
        let mut lines = vec![format!("{query}:")];
        lines.extend(
            members
                .iter()
                .map(|entry| format!("- {}: {}", entry.name, entry.description)),
        );
        lines.push("Use tool_search(\"<name>\") for a full signature.".to_string());
        return Ok(lines.join("\n"));
    }
    if query.contains(['.', ':']) {
        let owner = query
            .rsplit_once("::")
            .or_else(|| query.rsplit_once('.'))
            .map_or(query, |(owner, _)| owner);
        let available = entries
            .iter()
            .filter(|entry| entry.module == owner)
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>();
        if !available.is_empty() {
            bail!(
                "tool_search: {query:?} is not in module {owner:?}; available names: {}",
                available.join(", ")
            );
        }
        bail!("tool_search: unknown tool or module {query:?}; use an empty query to list modules");
    }
    let needle = query.to_lowercase();
    let mut hits = entries
        .iter()
        .filter_map(|entry| {
            let name = entry.name.to_lowercase();
            let description = entry.description.to_lowercase();
            let score = if name == needle {
                1000
            } else if name.contains(&needle) {
                500
            } else if description.contains(&needle) {
                100
            } else {
                return None;
            };
            Some((score, entry))
        })
        .collect::<Vec<_>>();
    hits.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.name.cmp(&right.1.name))
    });
    if hits.is_empty() {
        bail!(
            "tool_search: no tool or module matches {query:?}; use an empty query to list modules"
        );
    }
    let mut lines = hits
        .iter()
        .take(MAX_SEARCH_HITS)
        .map(|(_, entry)| render_entry(entry))
        .collect::<Vec<_>>();
    if hits.len() > MAX_SEARCH_HITS {
        lines.push(format!(
            "{} more matches; narrow the query.",
            hits.len() - MAX_SEARCH_HITS
        ));
    }
    Ok(lines.join("\n\n"))
}

fn module_index(entries: &[ToolCatalogEntry]) -> String {
    let mut modules = BTreeMap::<&str, Vec<&str>>::new();
    for entry in entries {
        modules.entry(&entry.module).or_default().push(&entry.name);
    }
    let mut lines = vec!["Modules and tools (call from code_exec):".to_string()];
    for (module, names) in modules {
        lines.push(format!("- {module}: {}", names.join(", ")));
    }
    lines.push("Use tool_search(\"<name>\") for a full signature.".to_string());
    lines.join("\n")
}

fn render_entry(entry: &ToolCatalogEntry) -> String {
    format!(
        "{}: {}\n{}",
        entry.name,
        entry.description.trim(),
        signature(entry)
    )
}

fn signature(entry: &ToolCatalogEntry) -> String {
    let mut parameters = entry
        .parameters
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| {
            let required = entry
                .parameters
                .get("required")
                .and_then(Value::as_array)
                .map(|required| {
                    required
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            properties
                .iter()
                .map(|(name, schema)| {
                    format!(
                        "{name}{}: {}",
                        if required.contains(&name.as_str()) {
                            ""
                        } else {
                            "?"
                        },
                        schema_type(schema)
                    )
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .join(", ");
    if parameters.is_empty() {
        parameters = "arguments: object".to_string();
    }
    let call = entry
        .invocation
        .clone()
        .unwrap_or_else(|| format!("tool(\"{}\", {{{parameters}}})", entry.name));
    format!("{call}: string\nSchema: {}", entry.parameters)
}

fn schema_type(schema: &Value) -> String {
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        return values
            .iter()
            .filter_map(Value::as_str)
            .map(|value| format!("\"{value}\""))
            .collect::<Vec<_>>()
            .join(" | ");
    }
    if let Some(variants) = schema
        .get("anyOf")
        .or_else(|| schema.get("oneOf"))
        .and_then(Value::as_array)
    {
        return variants
            .iter()
            .map(schema_type)
            .collect::<Vec<_>>()
            .join(" | ");
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("array") => format!(
            "array<{}>",
            schema
                .get("items")
                .map_or_else(|| "value".to_string(), schema_type)
        ),
        Some(kind) if kind != "null" => kind.to_string(),
        _ => "value".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, module: &str, description: &str) -> ToolCatalogEntry {
        ToolCatalogEntry {
            name: name.to_string(),
            module: module.to_string(),
            description: description.to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "limit": {"type": "integer"},
                    "mode": {"type": "string", "enum": ["exact", "semantic"]}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            invocation: None,
        }
    }

    #[test]
    fn search_supports_exact_module_keyword_and_empty_queries() {
        let entries = vec![
            entry("read", "tools", "Read a text file."),
            entry("mcp.list_tools", "mcp", "List tools on one MCP server."),
            entry("mcp.weather.forecast", "mcp.weather", "Read the forecast."),
        ];
        assert!(
            search_catalog(&entries, "read")
                .unwrap()
                .contains("path: string")
        );
        assert!(
            search_catalog(&entries, "mcp.weather")
                .unwrap()
                .contains("forecast: Read")
        );
        assert!(
            search_catalog(&entries, "forecast")
                .unwrap()
                .contains("mcp.weather.forecast")
        );
        let index = search_catalog(&entries, "").unwrap();
        assert!(index.contains("- tools: read"));
        assert!(index.contains("- mcp.weather: mcp.weather.forecast"));
        assert!(
            search_catalog(&entries, "missing")
                .unwrap_err()
                .to_string()
                .contains("no tool or module matches")
        );
        assert!(
            search_catalog(&entries, "mcp.weather.missing")
                .unwrap_err()
                .to_string()
                .contains("available names")
        );
    }
}
