//! AnyAPI catalog sync: `GET /catalog` (622 SKUs) + per-SKU `GET /catalog/{sku}` (input
//! schema, pricing) into the `/data/catalog.json` snapshot; `describe()` merges one pinned
//! `anyapi_<sku>` entry per SKU with the six static tools.

use std::collections::BTreeSet;
use std::path::Path;

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Value, json};

use crate::{price_rules, provider_error, truncate};

pub(crate) const CATALOG_TTL_S: u32 = 86_400;
const SNAPSHOT_PATH: &str = "/data/catalog.json";
const SNAPSHOT_TMP_PATH: &str = "/data/catalog.json.tmp";
const SNAPSHOT_SCHEMA_VERSION: u64 = 1;
pub(crate) const MAX_SCHEMA_BYTES: usize = 16 * 1024;
const MAX_DESCRIPTION_CHARS: usize = 1200;
const MAX_TAGS: usize = 12;

pub(crate) fn entry_name(slug: &str) -> String {
    let mut out = String::from("anyapi_");
    for ch in slug.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('_');
        }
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

fn get_json(url: &str, what: &str) -> Result<Value, ProviderError> {
    let response = http_get(url)?;
    if response.status >= 400 {
        return Err(provider_error(
            response.status,
            "upstream_error",
            format!("{what}: HTTP {}", response.status),
        ));
    }
    serde_json::from_slice(&response.body).map_err(|error| {
        provider_error(
            502,
            "upstream_error",
            format!("{what}: invalid JSON: {error}"),
        )
    })
}

fn schema_is_valid(schema: &Value) -> bool {
    schema.is_object() && schema.get("type").and_then(Value::as_str) == Some("object")
}

fn generic_input() -> String {
    r#"{"type":"object","additionalProperties":true,"description":"Input matching the AnyAPI SKU schema; call anyapi_describe with the sku for the full inputSchema."}"#.to_string()
}

fn price_text(api: &Value) -> String {
    let from = api
        .get("pricing")
        .and_then(|pricing| pricing.get("from"))
        .and_then(|from| from.get("maxUsd"))
        .and_then(Value::as_f64);
    match from {
        Some(value) => format!("from ${value:.4} per call"),
        None => "price varies".to_string(),
    }
}

fn write_atomic(path: &str, tmp: &str, bytes: &[u8]) -> Result<(), ProviderError> {
    std::fs::write(tmp, bytes)
        .map_err(|error| provider_error(500, "io_error", format!("write {tmp}: {error}")))?;
    std::fs::rename(tmp, path)
        .map_err(|error| provider_error(500, "io_error", format!("rename {tmp}: {error}")))
}

pub(crate) fn sync(base_url: &str) -> Result<SyncReport, ProviderError> {
    let base = base_url.trim_end_matches('/');
    let catalog = get_json(&format!("{base}/catalog"), "anyapi catalog")?;
    let apis = catalog
        .get("apis")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut entries = Vec::with_capacity(apis.len());
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for api in &apis {
        let Some(slug) = api.get("slug").and_then(Value::as_str) else {
            continue;
        };
        let base_name = entry_name(slug);
        let mut name = base_name.clone();
        let mut suffix = 2;
        while !seen.insert(name.clone()) {
            name = format!("{base_name}_{suffix}");
            suffix += 1;
        }
        let detail = get_json(&format!("{base}/catalog/{slug}"), "anyapi sku").ok();
        let input_schema = detail
            .as_ref()
            .and_then(|detail| detail.get("inputSchema"))
            .filter(|schema| schema_is_valid(schema))
            .map(Value::to_string)
            .filter(|schema| schema.len() <= MAX_SCHEMA_BYTES)
            .unwrap_or_else(generic_input);
        let title = api.get("name").and_then(Value::as_str).unwrap_or(slug);
        let summary = api.get("description").and_then(Value::as_str).unwrap_or("");
        let description = truncate(
            &format!(
                "{title}: {summary} (AnyAPI SKU `{slug}`, {}).",
                price_text(api)
            ),
            MAX_DESCRIPTION_CHARS,
        );
        let mut tags = vec!["anyapi".to_string()];
        if let Some(category) = api.get("category").and_then(Value::as_str)
            && !category.is_empty()
        {
            tags.push(category.to_string());
        }
        if let Some(platform) = slug.split('.').next()
            && platform != slug
        {
            tags.push(platform.to_string());
        }
        tags.truncate(MAX_TAGS);
        entries.push(json!({
            "name": name,
            "sku": slug,
            "description": description,
            "input_schema": input_schema,
            "tags": tags,
        }));
    }
    let snapshot = json!({
        "schema_version": SNAPSHOT_SCHEMA_VERSION,
        "entries": entries,
    });
    let bytes = serde_json::to_vec(&snapshot)
        .map_err(|error| provider_error(500, "internal", format!("serialize snapshot: {error}")))?;
    write_atomic(SNAPSHOT_PATH, SNAPSHOT_TMP_PATH, &bytes)?;
    Ok(SyncReport {
        message: Some(format!("anyapi catalog: {} entries", seen.len())),
    })
}

fn read_snapshot() -> Option<String> {
    std::fs::read_to_string(Path::new(SNAPSHOT_PATH)).ok()
}

pub(crate) fn snapshot_entries() -> Vec<Entry> {
    read_snapshot()
        .map(|contents| entries_from_snapshot(&contents))
        .unwrap_or_default()
}

fn entries_from_snapshot(contents: &str) -> Vec<Entry> {
    let Ok(root) = serde_json::from_str::<Value>(contents) else {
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

pub(crate) fn sku_for_entry(name: &str) -> Option<String> {
    let contents = read_snapshot()?;
    let root: Value = serde_json::from_str(&contents).ok()?;
    let items = root.get("entries")?.as_array()?;
    items
        .iter()
        .find(|item| item.get("name").and_then(Value::as_str) == Some(name))
        .and_then(|item| item.get("sku").and_then(Value::as_str).map(str::to_string))
}
