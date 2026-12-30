use crate::plugin::{
    ModelTool, ModelToolDescriptor, ModelToolOutput, ToolCatalog, ToolCatalogCall, ToolCatalogEntry,
};
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

const MAX_SEARCH_HITS: usize = 10;

#[derive(Clone)]
pub struct ToolSearchTool {
    catalog: Arc<ToolCatalog>,
}

impl ToolSearchTool {
    pub fn new(catalog: Arc<ToolCatalog>) -> Self {
        Self { catalog }
    }

    pub(crate) async fn search(&self, query: &str) -> Result<String> {
        search_catalog(&self.catalog, query)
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
            description: "Find tool and module-function call signatures. An exact name returns its full description, TypeScript-style signature, and any examples; a module name lists its functions; keywords search names and descriptions; an empty string lists script modules. Module functions are called inside code_exec as module.function(args).".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Exact tool or module-function name, module name, keywords, or an empty string for the complete module index."}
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

pub(crate) fn search_catalog(catalog: &ToolCatalog, query: &str) -> Result<String> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(module_index(catalog));
    }
    if let Some(entry) = find_entry(catalog, query) {
        return Ok(render_detail(entry));
    }
    if let Some((module, description)) = find_module(catalog, query) {
        return Ok(module_answer(catalog, &module, &description));
    }
    if query.contains(['.', ':']) {
        let owner = query
            .rsplit_once("::")
            .or_else(|| query.rsplit_once('.'))
            .map_or(query, |(owner, _)| owner);
        let available = catalog
            .entries
            .iter()
            .filter(|entry| entry_belongs_to(entry, owner))
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>();
        if !available.is_empty() {
            bail!(
                "tool_search: {query:?} is not in module {owner:?}; available names: {}",
                available.join(", ")
            );
        }
        bail!(
            "tool_search: unknown tool or module {query:?}\n\n{}",
            module_index(catalog)
        );
    }
    let needle = query.to_lowercase();
    let mut hits = catalog
        .entries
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
            "tool_search: no tool or module matches {query:?}\n\n{}",
            module_index(catalog)
        );
    }
    let mut lines = hits
        .iter()
        .take(MAX_SEARCH_HITS)
        .map(|(_, entry)| render_compact(entry))
        .collect::<Vec<_>>();
    if hits.len() > MAX_SEARCH_HITS {
        lines.push(format!(
            "{} more matches; narrow the query.",
            hits.len() - MAX_SEARCH_HITS
        ));
    }
    Ok(lines.join("\n\n"))
}

#[cfg(any(test, feature = "code-exec"))]
pub(crate) fn describe_catalog(catalog: &ToolCatalog, name: &str) -> Result<String> {
    let name = name.trim();
    if let Some(entry) = find_entry(catalog, name) {
        return Ok(render_detail(entry));
    }
    bail!(
        "Unknown tool module or function {name:?}.\n\n{}",
        module_index(catalog)
    )
}

fn find_entry<'a>(catalog: &'a ToolCatalog, name: &str) -> Option<&'a ToolCatalogEntry> {
    catalog.entries.iter().find(|entry| {
        entry.name == name
            || matches!(
                &entry.call,
                ToolCatalogCall::McpTool { server, tool, .. }
                    if name == format!("{server}.{tool}")
            )
    })
}

fn find_module(catalog: &ToolCatalog, name: &str) -> Option<(String, String)> {
    if let Some(module) = catalog
        .script_modules()
        .into_iter()
        .find(|module| module.name == name)
    {
        return Some((module.name, module.description));
    }
    let entry = catalog.entries.iter().find(
        |entry| matches!(&entry.call, ToolCatalogCall::McpTool { server, .. } if server == name),
    )?;
    Some((entry.module.clone(), entry.module_description.clone()))
}

fn entry_belongs_to(entry: &ToolCatalogEntry, owner: &str) -> bool {
    entry.module == owner
        || matches!(&entry.call, ToolCatalogCall::McpTool { server, .. } if server == owner)
}

fn module_index(catalog: &ToolCatalog) -> String {
    let mut lines = vec!["Available script modules:".to_string()];
    for module in catalog.script_modules() {
        let members = catalog
            .entries
            .iter()
            .filter(|entry| entry.script_only && entry.module == module.name)
            .map(member_name)
            .collect::<Vec<_>>();
        lines.push(format!("- {}: {}", module.name, members.join(", ")));
    }
    lines.push(
        "Call module functions as module.function(args). Use tool_search(\"module.function\") or tool_describe(\"module.function\") for details."
            .to_string(),
    );
    lines.join("\n")
}

fn module_answer(catalog: &ToolCatalog, module: &str, description: &str) -> String {
    let mut lines = vec![format!("{module}: {description}")];
    for entry in catalog
        .entries
        .iter()
        .filter(|entry| entry.script_only && entry.module == module)
    {
        lines.push(format!(
            "- {}: {}",
            member_name(entry),
            entry.description.trim()
        ));
    }
    lines.push(format!(
        "Use tool_search(\"{module}.<function>\") or tool_describe(\"{module}.<function>\") for a full signature."
    ));
    lines.join("\n")
}

fn member_name(entry: &ToolCatalogEntry) -> &str {
    entry
        .call
        .call()
        .strip_prefix(&format!("{}.", entry.module))
        .unwrap_or(entry.name.as_str())
}

fn render_compact(entry: &ToolCatalogEntry) -> String {
    format!(
        "{}: {}\n{}",
        entry.call.call(),
        truncate(entry.description.trim(), 160),
        truncate(&signature(entry, false), 240)
    )
}

fn render_detail(entry: &ToolCatalogEntry) -> String {
    let mut lines = vec![
        "/**".to_string(),
        format!(" * {}", entry.description.trim()),
    ];
    if let Some(properties) = entry
        .parameters
        .get("properties")
        .and_then(Value::as_object)
    {
        for (name, schema) in properties {
            if let Some(description) = schema.get("description").and_then(Value::as_str) {
                lines.push(format!(" * @param {name} {description}"));
            }
        }
    }
    lines.push(" */".to_string());
    lines.push(signature(entry, true));
    for example in &entry.examples {
        lines.push(format!("Example: {example}"));
    }
    lines.join("\n")
}

fn signature(entry: &ToolCatalogEntry, detailed: bool) -> String {
    let call = entry.call.call();
    if matches!(&entry.call, ToolCatalogCall::McpOperation { .. }) {
        return format!("{call}: unknown");
    }
    let properties = entry
        .parameters
        .get("properties")
        .and_then(Value::as_object);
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
    let direct = !entry.script_only;
    let mut parameters = Vec::new();
    if let Some(properties) = properties {
        // ACP enables serde_json's insertion order; without it properties are alphabetical.
        #[cfg(not(feature = "acp"))]
        let properties = {
            let mut fields = properties.iter().collect::<Vec<_>>();
            if direct {
                fields.sort_by_key(|(name, _)| {
                    #[cfg(feature = "code-exec")]
                    if let Some(index) = super::traditional::argument_position(call, name) {
                        return index;
                    }
                    required
                        .iter()
                        .position(|key| *key == name.as_str())
                        .unwrap_or(usize::MAX)
                });
            }
            fields
        };
        for (name, schema) in properties {
            let optional = !required.contains(&name.as_str());
            if direct {
                parameters.push(format!(
                    "{name}{}: {}",
                    if optional { "?" } else { "" },
                    schema_type(schema, detailed, 0)
                ));
            } else {
                parameters.push(format!(
                    "{name}{}: {}",
                    if optional { "?" } else { "" },
                    schema_type(schema, detailed, 1)
                ));
            }
        }
    }
    let return_type = match &entry.call {
        ToolCatalogCall::McpTool { .. } => match &entry.output_schema {
            Some(schema) => format!(
                "{{ untrusted: boolean; server: string; tool: string; result: {}; outputSchemaValidation?: object }}",
                schema_type(schema, detailed, 0)
            ),
            None => "unknown".to_string(),
        },
        _ => match &entry.output_schema {
            Some(schema) => schema_type(schema, detailed, 0),
            None if entry.script_only => "unknown".to_string(),
            None => "string".to_string(),
        },
    };
    if direct {
        format!("{call}({}): {return_type}", parameters.join(", "))
    } else if parameters.is_empty() && !schema_allows_arguments(&entry.parameters) {
        format!("{call}(): {return_type}")
    } else if parameters.is_empty() {
        format!("{call}(args?: object): {return_type}")
    } else {
        let object = if detailed {
            format!("{{\n{}\n}}", parameters.join("\n"))
        } else {
            format!("{{ {} }}", parameters.join("; "))
        };
        let optional = required.is_empty();
        format!(
            "{call}({}: {object}): {return_type}",
            if optional { "args?" } else { "args" },
        )
    }
}

fn schema_allows_arguments(schema: &Value) -> bool {
    schema
        .get("additionalProperties")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn schema_type(schema: &Value, detailed: bool, indent: usize) -> String {
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        return values
            .iter()
            .map(|value| value.to_string())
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
            .map(|variant| schema_type(variant, detailed, indent))
            .collect::<Vec<_>>()
            .join(" | ");
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("array") => format!(
            "{}[]",
            schema_type(
                schema.get("items").unwrap_or(&Value::Null),
                detailed,
                indent
            )
        ),
        Some("object") => {
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                return "object".to_string();
            };
            let required = schema
                .get("required")
                .and_then(Value::as_array)
                .map(|required| {
                    required
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let fields = properties
                .iter()
                .map(|(name, property)| {
                    let optional = !required.contains(&name.as_str());
                    format!(
                        "{}{}: {}",
                        name,
                        if optional { "?" } else { "" },
                        schema_type(property, detailed, indent + 1)
                    )
                })
                .collect::<Vec<_>>();
            if detailed {
                let padding = "  ".repeat(indent + 1);
                format!(
                    "{{\n{}{}\n{}}}",
                    padding,
                    fields.join(&format!("\n{padding}")),
                    "  ".repeat(indent)
                )
            } else {
                format!("{{ {} }}", fields.join("; "))
            }
        }
        Some("integer") | Some("number") => "number".to_string(),
        Some(kind) => kind.to_string(),
        None => "unknown".to_string(),
    }
}

fn truncate(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_string();
    }
    let mut truncated = value.chars().take(limit).collect::<String>();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        name: &str,
        module: &str,
        description: &str,
        script_only: bool,
        call: ToolCatalogCall,
    ) -> ToolCatalogEntry {
        ToolCatalogEntry {
            name: name.to_string(),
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
            output_schema: None,
            module: module.to_string(),
            module_description: format!("{module} module."),
            examples: Vec::new(),
            script_only,
            call,
        }
    }

    fn builtin(name: &str, description: &str) -> ToolCatalogEntry {
        entry(
            name,
            "tools",
            description,
            false,
            ToolCatalogCall::Builtin {
                tool: name.to_string(),
                call: name.to_string(),
            },
        )
    }

    fn mcp_tool(name: &str, module: &str, description: &str) -> ToolCatalogEntry {
        let mut entry = entry(
            name,
            module,
            description,
            true,
            ToolCatalogCall::McpTool {
                server: module.to_string(),
                tool: name
                    .split_once('.')
                    .map_or(name, |(_, tool)| tool)
                    .to_string(),
                call: name.to_string(),
            },
        );
        entry.examples.push(format!("{name}({{\"path\":\"...\"}})"));
        entry
    }

    #[test]
    fn search_supports_exact_module_keyword_and_empty_queries() {
        let catalog = ToolCatalog::new(vec![
            builtin("read", "Read a text file."),
            mcp_tool("weather.forecast", "weather", "Read the forecast."),
        ]);
        let detail = search_catalog(&catalog, "read").unwrap();
        assert!(detail.contains("read(path: string, limit?: number"));
        assert!(detail.contains("): string"));
        assert!(!detail.contains("weather.forecast"));

        let module = search_catalog(&catalog, "weather").unwrap();
        assert!(module.contains("weather: weather module."));
        assert!(module.contains("- forecast: Read the forecast."));
        assert!(module.contains("tool_search(\"weather.<function>\")"));

        let hits = search_catalog(&catalog, "forecast").unwrap();
        assert!(hits.contains("weather.forecast"));
        assert!(hits.contains("weather.forecast(args: {"));

        let index = search_catalog(&catalog, "").unwrap();
        assert!(index.contains("- weather: forecast"));
        assert!(!index.contains("- tools:"));
        assert!(!index.contains("read"));

        assert_eq!(
            search_catalog(&catalog, "read").unwrap(),
            describe_catalog(&catalog, "read").unwrap()
        );
        assert!(
            search_catalog(&catalog, "missing")
                .unwrap_err()
                .to_string()
                .contains("no tool or module matches")
        );
        assert!(
            search_catalog(&catalog, "weather.missing")
                .unwrap_err()
                .to_string()
                .contains("available names")
        );

        let mut freeform = mcp_tool("weather.custom", "weather", "Call a custom operation.");
        freeform.parameters = json!({"type": "object", "additionalProperties": true});
        let catalog = ToolCatalog::new(vec![freeform]);
        assert!(
            search_catalog(&catalog, "weather.custom")
                .unwrap()
                .contains("weather.custom(args?: object): unknown")
        );
    }

    #[test]
    fn search_accepts_original_mcp_names_and_renders_output_schema() {
        let mut forecast = mcp_tool("my_server.search_issues", "my_server", "Search issues.");
        forecast.call = ToolCatalogCall::McpTool {
            server: "my-server".to_string(),
            tool: "search-issues".to_string(),
            call: "my_server.search_issues".to_string(),
        };
        forecast.output_schema = Some(json!({
            "type": "object",
            "properties": {"total": {"type": "integer"}},
            "required": ["total"],
            "additionalProperties": false
        }));
        let catalog = ToolCatalog::new(vec![forecast]);

        let detail = search_catalog(&catalog, "my-server.search-issues").unwrap();
        assert!(detail.contains("my_server.search_issues(args: {"));
        assert!(detail.contains("): {"));
        assert!(detail.contains("untrusted: boolean"));
        assert!(detail.contains("total: number"));
        assert!(detail.contains("Example: my_server.search_issues({\"path\":\"...\"})"));
        assert!(
            search_catalog(&catalog, "my-server")
                .unwrap()
                .contains("- search_issues:")
        );
    }
}
