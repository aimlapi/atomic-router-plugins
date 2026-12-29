//! Apollo catalog sync: reads the published OpenAPI 3 document
//! (`https://docs.apollo.io/openapi/apollo-rest-api.json`) and writes one pinned
//! `apollo_<operation>` tool entry per operation into the `/data/catalog.json` snapshot
//! (input schema from its parameters and JSON request body, plus method, path and the
//! query/path/body split used by dispatch).

use std::collections::BTreeSet;
use std::path::Path;

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Map, Value, json};

use crate::{price_rules, provider_error, truncate};

pub(crate) const CATALOG_TTL_S: u32 = 86_400;
const SNAPSHOT_PATH: &str = "/data/catalog.json";
const SNAPSHOT_TMP_PATH: &str = "/data/catalog.json.tmp";
const SNAPSHOT_SCHEMA_VERSION: u64 = 1;
const MAX_DESCRIPTION_CHARS: usize = 1200;
const MAX_PROPERTY_DESCRIPTION_CHARS: usize = 400;

/// `apollo_` + the operation id (or `METHOD path`) normalized to `[a-z0-9_]`.
pub(crate) fn entry_name(operation: &str) -> String {
    let mut out = String::from("apollo_");
    let mut pending_underscore = false;
    for ch in operation.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_underscore && out.len() > "apollo_".len() {
                out.push('_');
            }
            pending_underscore = false;
            out.push(ch.to_ascii_lowercase());
        } else {
            pending_underscore = true;
        }
    }
    if out.len() <= "apollo_".len() {
        out.push_str("entry");
    }
    out
}

fn http_get(url: &str) -> Result<host_api::HttpResponse, ProviderError> {
    let request = host_api::HttpRequest {
        method: "GET".to_string(),
        url: url.to_string(),
        headers: vec![("accept".to_string(), "application/json".to_string())],
        body: None,
    };
    host_api::http_fetch(&request)
        .map_err(|message| provider_error(502, "upstream_error", truncate(&message, 512)))
}

fn write_atomic(path: &str, tmp: &str, bytes: &[u8]) -> Result<(), ProviderError> {
    std::fs::write(tmp, bytes)
        .map_err(|error| provider_error(500, "io_error", format!("write {tmp}: {error}")))?;
    std::fs::rename(tmp, path)
        .map_err(|error| provider_error(500, "io_error", format!("rename {tmp}: {error}")))
}

/// Follows `$ref` into `components.schemas` (a few hops at most).
fn resolve<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
    let mut current = schema;
    for _ in 0..4 {
        let Some(reference) = current.get("$ref").and_then(Value::as_str) else {
            break;
        };
        let Some(name) = reference.rsplit('/').next() else {
            break;
        };
        let Some(target) = root
            .get("components")
            .and_then(|components| components.get("schemas"))
            .and_then(|schemas| schemas.get(name))
        else {
            break;
        };
        current = target;
    }
    current
}

fn property_from(root: &Value, schema: &Value, description: Option<&str>) -> Value {
    let resolved = resolve(root, schema);
    let mut out = Map::new();
    if let Some(kind) = resolved.get("type") {
        out.insert("type".to_string(), kind.clone());
    } else if let Some(variants) = resolved.get("anyOf").or_else(|| resolved.get("oneOf")) {
        out.insert("anyOf".to_string(), variants.clone());
    }
    if let Some(items) = resolved.get("items") {
        let item = resolve(root, items);
        let mut item_schema = Map::new();
        if let Some(kind) = item.get("type") {
            item_schema.insert("type".to_string(), kind.clone());
        } else {
            item_schema.insert("type".to_string(), json!("string"));
        }
        out.insert("items".to_string(), Value::Object(item_schema));
    }
    if let Some(values) = resolved.get("enum") {
        out.insert("enum".to_string(), values.clone());
    }
    if let Some(default) = resolved.get("default") {
        out.insert("default".to_string(), default.clone());
    }
    let desc = description.map(str::to_string).or_else(|| {
        resolved
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    if let Some(desc) = desc
        && !desc.trim().is_empty()
    {
        out.insert(
            "description".to_string(),
            json!(truncate(desc.trim(), MAX_PROPERTY_DESCRIPTION_CHARS)),
        );
    }
    Value::Object(out)
}

struct OperationParts {
    schema: Value,
    path_params: Vec<Value>,
    query_params: Vec<Value>,
    has_body: bool,
}

fn operation_parts(root: &Value, operation: &Value) -> OperationParts {
    let mut properties = Map::new();
    let mut required: Vec<Value> = Vec::new();
    let mut path_params: Vec<Value> = Vec::new();
    let mut query_params: Vec<Value> = Vec::new();
    if let Some(params) = operation.get("parameters").and_then(Value::as_array) {
        for param in params {
            let Some(name) = param.get("name").and_then(Value::as_str) else {
                continue;
            };
            let schema = param.get("schema").cloned().unwrap_or_else(|| json!({}));
            let property = property_from(
                root,
                &schema,
                param.get("description").and_then(Value::as_str),
            );
            properties.insert(name.to_string(), property);
            if param.get("required").and_then(Value::as_bool) == Some(true)
                && !required.iter().any(|item| item.as_str() == Some(name))
            {
                required.push(json!(name));
            }
            match param.get("in").and_then(Value::as_str) {
                Some("path") => path_params.push(json!(name)),
                Some("query") => query_params.push(json!(name)),
                _ => {}
            }
        }
    }
    let mut has_body = false;
    if let Some(body) = operation
        .get("requestBody")
        .and_then(|body| body.get("content"))
        .and_then(|content| content.get("application/json"))
        .and_then(|media| media.get("schema"))
    {
        has_body = true;
        let resolved = resolve(root, body);
        if let Some(props) = resolved.get("properties").and_then(Value::as_object) {
            for (name, schema) in props {
                if properties.contains_key(name) {
                    continue;
                }
                properties.insert(name.clone(), property_from(root, schema, None));
            }
        }
        if let Some(items) = resolved.get("required").and_then(Value::as_array) {
            for item in items {
                if let Some(name) = item.as_str()
                    && !required
                        .iter()
                        .any(|existing| existing.as_str() == Some(name))
                {
                    required.push(json!(name));
                }
            }
        }
    }
    OperationParts {
        schema: json!({
            "type": "object",
            "properties": Value::Object(properties),
            "required": required,
        }),
        path_params,
        query_params,
        has_body,
    }
}

pub(crate) fn sync(openapi_url: &str) -> Result<SyncReport, ProviderError> {
    let response = http_get(openapi_url)?;
    if response.status >= 400 {
        return Err(provider_error(
            response.status,
            "upstream_error",
            format!("apollo openapi: HTTP {}", response.status),
        ));
    }
    let spec: Value = serde_json::from_slice(&response.body).map_err(|error| {
        provider_error(
            502,
            "upstream_error",
            format!("apollo openapi: invalid JSON: {error}"),
        )
    })?;
    let paths = spec
        .get("paths")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut entries = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (path, item) in &paths {
        let Some(operations) = item.as_object() else {
            continue;
        };
        for (method, operation) in operations {
            let method_lower = method.to_ascii_lowercase();
            if !matches!(
                method_lower.as_str(),
                "get" | "post" | "put" | "patch" | "delete"
            ) {
                continue;
            }
            let operation_id = operation
                .get("operationId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let source = if operation_id.is_empty() {
                format!("{method_lower} {path}")
            } else {
                operation_id.to_string()
            };
            let base_name = entry_name(&source);
            let mut name = base_name.clone();
            let mut suffix = 2;
            while !seen.insert(name.clone()) {
                name = format!("{base_name}_{suffix}");
                suffix += 1;
            }
            let summary = operation
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let detail = operation
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let text = if detail.is_empty() {
                summary.to_string()
            } else if summary.is_empty() {
                detail.to_string()
            } else {
                format!("{summary} — {detail}")
            };
            let description = truncate(
                &format!(
                    "{} (Apollo {} {path})",
                    text.trim(),
                    method_lower.to_ascii_uppercase()
                ),
                MAX_DESCRIPTION_CHARS,
            );
            let parts = operation_parts(&spec, operation);
            let mut tags = vec!["apollo".to_string()];
            if let Some(segment) = path.trim_start_matches('/').split('/').next()
                && !segment.is_empty()
            {
                tags.push(segment.to_string());
            }
            entries.push(json!({
                "name": name,
                "description": description,
                "input_schema": parts.schema.to_string(),
                "method": method_lower.to_ascii_uppercase(),
                "path": path,
                "path_params": parts.path_params,
                "query_params": parts.query_params,
                "has_body": parts.has_body,
                "tags": tags,
            }));
        }
    }
    let snapshot = json!({
        "schema_version": SNAPSHOT_SCHEMA_VERSION,
        "entries": entries,
    });
    let bytes = serde_json::to_vec(&snapshot)
        .map_err(|error| provider_error(500, "internal", format!("serialize snapshot: {error}")))?;
    write_atomic(SNAPSHOT_PATH, SNAPSHOT_TMP_PATH, &bytes)?;
    Ok(SyncReport {
        message: Some(format!("apollo catalog: {} entries", seen.len())),
    })
}

fn read_snapshot() -> Option<String> {
    std::fs::read_to_string(Path::new(SNAPSHOT_PATH)).ok()
}

pub(crate) fn snapshot_entries() -> Vec<Entry> {
    let Some(contents) = read_snapshot() else {
        return vec![];
    };
    let Ok(root) = serde_json::from_str::<Value>(&contents) else {
        return vec![];
    };
    if root.get("schema_version").and_then(Value::as_u64) != Some(SNAPSHOT_SCHEMA_VERSION) {
        return vec![];
    }
    let Some(items) = root.get("entries").and_then(Value::as_array) else {
        return vec![];
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(input_schema) = item.get("input_schema").and_then(Value::as_str) else {
            continue;
        };
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let tags = item
            .get("tags")
            .and_then(Value::as_array)
            .map(|tags| {
                tags.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        out.push(Entry {
            kind: EntryKind::Tool,
            manifest: Manifest {
                name: name.to_string(),
                description,
                input_schema: input_schema.to_string(),
                output_schema: None,
                tags,
                price: price_rules(&[("calls", 0.0, 1.0), ("usd", 1.0, 1.0)]),
                timeout_ms: None,
            },
        });
    }
    out
}

pub(crate) struct Runtime {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) path_params: Vec<String>,
    pub(crate) query_params: Vec<String>,
    pub(crate) has_body: bool,
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn runtime_for(name: &str) -> Option<Runtime> {
    let contents = read_snapshot()?;
    let root: Value = serde_json::from_str(&contents).ok()?;
    if root.get("schema_version").and_then(Value::as_u64) != Some(SNAPSHOT_SCHEMA_VERSION) {
        return None;
    }
    let items = root.get("entries")?.as_array()?;
    let item = items
        .iter()
        .find(|item| item.get("name").and_then(Value::as_str) == Some(name))?;
    Some(Runtime {
        method: item.get("method")?.as_str()?.to_string(),
        path: item.get("path")?.as_str()?.to_string(),
        path_params: string_list(item.get("path_params")),
        query_params: string_list(item.get("query_params")),
        has_body: item
            .get("has_body")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}
