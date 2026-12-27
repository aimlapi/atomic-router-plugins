//! Per-model `Entry` rows for openrouter (D291, D293, D294, D295, D296): naming, schema
//! builders + compaction (16 KiB cap ladder), and listed prices for the 70 image, 37 video,
//! 1 3D, 13 rerank, 11 server-tool entries and the free `or_video_get` resume helper.

use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub(crate) const DEFAULT_TOOL_MODEL: &str = "meta-llama/llama-3.1-8b-instruct";
pub(crate) const MAX_SCHEMA_BYTES: usize = 16 * 1024;
const MAX_SCHEMA_DESCRIPTION_CHARS: usize = 160;
const MAX_NAME_CHARS: usize = 100;

/// Provider-private invocation metadata persisted per entry in snapshot v2 (D292).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EntryMeta {
    /// `image`, `video`, `3d`, `rerank`, `server_tool` or `video_get`.
    pub entry_type: String,
    /// Pinned upstream model id (image/video/3d/rerank) or server tool id (e.g.
    /// `openrouter:web_search`); empty for `or_video_get`.
    pub upstream: String,
}

/// An entry under construction, before it is turned into a descriptor `Entry`.
#[derive(Clone, Debug)]
pub(crate) struct DraftEntry {
    pub kind: EntryKind,
    pub name: String,
    pub description: String,
    pub input_schema: String,
    pub output_schema: Option<String>,
    pub tags: Vec<String>,
    pub price: Price,
    pub timeout_ms: Option<u64>,
    pub meta: EntryMeta,
}

impl DraftEntry {
    pub(crate) fn into_entry(self) -> Entry {
        Entry {
            kind: self.kind,
            manifest: Manifest {
                name: self.name,
                description: self.description,
                input_schema: self.input_schema,
                output_schema: self.output_schema,
                tags: self.tags,
                price: self.price,
                timeout_ms: self.timeout_ms,
            },
        }
    }
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub(crate) fn price_rules(rules: &[(&str, f64, f64)]) -> Price {
    Price {
        currency: "USD".to_string(),
        rules: rules
            .iter()
            .map(|(measure, rate, per)| PriceRule {
                measure: (*measure).to_string(),
                rate: *rate,
                per: *per,
            })
            .collect(),
    }
}

fn usd_price() -> (&'static str, f64, f64) {
    ("usd", 1.0, 1.0)
}

fn fallback_entry_price() -> Price {
    price_rules(&[("calls", 0.0, 1.0), usd_price()])
}

fn free_helper_price() -> Price {
    price_rules(&[("calls", 0.0, 1.0), usd_price()])
}

pub(crate) fn usd_text(value: f64) -> String {
    if value == 0.0 {
        return "$0".to_string();
    }
    let text = format!("{value:.10}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    format!("${trimmed}")
}

// ---------------------------------------------------------------------------------------
// Naming (D291)
// ---------------------------------------------------------------------------------------

/// Lowercase, keep `[a-z0-9.-]`, any other char → `_`, collapse runs of `_`, trim `_`.
pub(crate) fn slugify(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_underscore = false;
    for ch in input.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '.' || lower == '-' {
            out.push(lower);
            last_underscore = false;
        } else if !last_underscore {
            out.push('_');
            last_underscore = true;
        }
    }
    out.trim_matches('_').to_string()
}

fn bounded_slug(input: &str, max_len: usize) -> String {
    let slug = slugify(input);
    let truncated: String = slug.chars().take(max_len).collect();
    truncated.trim_end_matches('_').to_string()
}

fn normalize_chars(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The registered MCP name for a local `atomic_router_provider_openrouter.wasm` install,
/// mirroring `shared::naming::mcp_name` (lowercase, chars outside `[a-z0-9_-]` → `_`,
/// > 64 chars truncated to `raw[..55] + "_" + sha256(raw)[..8]`).
pub(crate) fn registered_mcp_name(name: &str) -> String {
    let raw = format!("local_atomic_router_provider_openrouter__{name}");
    let normalized = normalize_chars(&raw);
    if normalized.len() <= 64 {
        return normalized;
    }
    let digest = sha256_hex(normalized.as_bytes());
    format!("{}_{}", &normalized[..55], &digest[..8])
}

#[derive(Default)]
pub(crate) struct NameRegistry {
    local: std::collections::BTreeSet<(String, String)>,
    mcp: std::collections::BTreeSet<String>,
    normalized: std::collections::BTreeSet<String>,
}

impl NameRegistry {
    /// Reserves the deterministic name for `(kind, prefix, upstream_id)`: base slug,
    /// `_<hash8>` fallback on a local or mcp-name collision (re-checked).
    pub(crate) fn reserve(&mut self, kind: EntryKind, prefix: &str, upstream_id: &str) -> String {
        let kind_token = match kind {
            EntryKind::Tool => "tool",
            EntryKind::Media => "media",
        };
        let max_slug = MAX_NAME_CHARS.saturating_sub(prefix.chars().count());
        let base = format!("{prefix}{}", bounded_slug(upstream_id, max_slug));
        let digest = sha256_hex(format!("{kind_token}|{upstream_id}").as_bytes());
        let mut attempt = 0usize;
        loop {
            let candidate = if attempt == 0 {
                base.clone()
            } else {
                let hex_len = (8 * attempt).min(64);
                let suffix = &digest[..hex_len];
                let keep = MAX_NAME_CHARS.saturating_sub(1 + suffix.len());
                format!("{}{}_{suffix}", &base[..base.len().min(keep)], "")
            };
            let mcp = registered_mcp_name(&candidate);
            let normalized = normalize_chars(&candidate);
            let key = (kind_token.to_string(), candidate.clone());
            if !self.local.contains(&key)
                && !self.mcp.contains(&mcp)
                && !self.normalized.contains(&normalized)
            {
                self.local.insert(key);
                self.mcp.insert(mcp);
                self.normalized.insert(normalized);
                return candidate;
            }
            attempt += 1;
            if attempt > 8 {
                // Practically unreachable; fall back to the full digest.
                let suffix = &digest;
                let keep = MAX_NAME_CHARS.saturating_sub(1 + suffix.len());
                let candidate = format!("{}_{suffix}", &base[..base.len().min(keep)]);
                self.local
                    .insert((kind_token.to_string(), candidate.clone()));
                self.mcp.insert(registered_mcp_name(&candidate));
                self.normalized.insert(normalize_chars(&candidate));
                return candidate;
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// Schema compaction (D293)
// ---------------------------------------------------------------------------------------

const ALLOWED_KEYWORDS: &[&str] = &[
    "type",
    "properties",
    "required",
    "enum",
    "items",
    "additionalProperties",
    "minimum",
    "maximum",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "default",
    "anyOf",
    "oneOf",
    "allOf",
    "const",
    "nullable",
    "format",
    "pattern",
    "description",
];

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        text.chars().take(max_chars).collect()
    }
}

#[derive(Clone, Copy)]
enum CompactMode {
    /// Keep descriptions truncated to 160 chars, keep all allowlisted keywords.
    Full,
    /// Drop every `description`.
    NoDescriptions,
    /// Keep only structural keywords (`type`, `properties`, `required`, `enum`, `items`,
    /// `anyOf`, `oneOf`, `allOf`, `const`, `additionalProperties`).
    Structural,
}

fn prune_value(value: &Value, removed: &[&str], mode: CompactMode) -> Value {
    match value {
        Value::Object(object) => {
            let mut out = Map::new();
            for (key, item) in object {
                if removed.contains(&key.as_str()) {
                    continue;
                }
                if key == "properties" {
                    let mut properties = Map::new();
                    if let Value::Object(map) = item {
                        for (name, prop) in map {
                            if removed.contains(&name.as_str()) {
                                continue;
                            }
                            properties.insert(name.clone(), prune_value(prop, removed, mode));
                        }
                    }
                    out.insert(key.clone(), Value::Object(properties));
                    continue;
                }
                if key == "required" {
                    let kept: Vec<Value> = item
                        .as_array()
                        .map(|items| {
                            items
                                .iter()
                                .filter(|name| {
                                    !name.as_str().is_some_and(|name| removed.contains(&name))
                                })
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();
                    if !kept.is_empty() {
                        out.insert(key.clone(), Value::Array(kept));
                    }
                    continue;
                }
                let allowed = match mode {
                    CompactMode::Full | CompactMode::NoDescriptions => {
                        ALLOWED_KEYWORDS.contains(&key.as_str())
                    }
                    CompactMode::Structural => matches!(
                        key.as_str(),
                        "type"
                            | "properties"
                            | "required"
                            | "enum"
                            | "items"
                            | "anyOf"
                            | "oneOf"
                            | "allOf"
                            | "const"
                            | "additionalProperties"
                    ),
                };
                if !allowed {
                    continue;
                }
                match key.as_str() {
                    "description" => {
                        if matches!(mode, CompactMode::Full)
                            && let Some(text) = item.as_str()
                        {
                            out.insert(
                                "description".to_string(),
                                Value::String(truncate_chars(text, MAX_SCHEMA_DESCRIPTION_CHARS)),
                            );
                        }
                    }
                    "items" | "additionalProperties" => {
                        out.insert(key.clone(), prune_value(item, removed, mode));
                    }
                    "anyOf" | "oneOf" | "allOf" => {
                        if let Value::Array(items) = item {
                            out.insert(
                                key.clone(),
                                Value::Array(
                                    items
                                        .iter()
                                        .map(|part| prune_value(part, removed, mode))
                                        .collect(),
                                ),
                            );
                        }
                    }
                    _ => {
                        out.insert(key.clone(), item.clone());
                    }
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn compact(value: &Value, removed: &[&str], mode: CompactMode) -> Value {
    prune_value(value, removed, mode)
}

fn serialized_len(value: &Value) -> usize {
    serde_json::to_string(value)
        .map(|text| text.len())
        .unwrap_or(usize::MAX)
}

fn generic_schema(pinned: &str) -> Value {
    json!({
        "type": "object",
        "additionalProperties": true,
        "description": truncate_chars(&format!("Schema unavailable for {pinned}."), MAX_SCHEMA_DESCRIPTION_CHARS),
    })
}

/// Fits a schema into the 16 KiB cap using the D293 ladder. Returns the serialized schema
/// and whether it degraded to the generic `schema_unavailable` fallback.
pub(crate) fn fit_schema(schema: &Value, removed: &[&str], pinned: &str) -> (String, bool) {
    let root = if schema.is_object() {
        schema.clone()
    } else {
        generic_schema(pinned)
    };
    let candidates = [
        compact(&root, removed, CompactMode::Full),
        compact(&root, removed, CompactMode::NoDescriptions),
        compact(&root, removed, CompactMode::Structural),
    ];
    for candidate in &candidates {
        if candidate.is_object() && serialized_len(candidate) <= MAX_SCHEMA_BYTES {
            return (
                serde_json::to_string(candidate).unwrap_or_else(|_| "{}".to_string()),
                false,
            );
        }
    }
    let fallback = generic_schema(pinned);
    (
        serde_json::to_string(&fallback).unwrap_or_else(|_| "{}".to_string()),
        true,
    )
}

/// Compacts a tool output schema (no pinned-field removal, 16 KiB cap; `None` if the
/// compacted schema still exceeds the cap).
pub(crate) fn compact_output_schema(schema: &Value) -> Option<String> {
    if !schema.is_object() {
        return None;
    }
    let full = compact(schema, &[], CompactMode::Full);
    if serialized_len(&full) <= MAX_SCHEMA_BYTES {
        return serde_json::to_string(&full).ok();
    }
    let structural = compact(schema, &[], CompactMode::Structural);
    if serialized_len(&structural) <= MAX_SCHEMA_BYTES {
        return serde_json::to_string(&structural).ok();
    }
    None
}

// ---------------------------------------------------------------------------------------
// Declared-parameter schema builders (image / video / 3D)
// ---------------------------------------------------------------------------------------

fn infer_enum_type(values: &[Value]) -> Option<&'static str> {
    if !values.is_empty() && values.iter().all(Value::is_string) {
        Some("string")
    } else if !values.is_empty() && values.iter().all(Value::is_i64) {
        Some("integer")
    } else if !values.is_empty() && values.iter().all(Value::is_number) {
        Some("number")
    } else {
        None
    }
}

fn descriptor_schema(descriptor: &Value) -> Value {
    let Some(object) = descriptor.as_object() else {
        return json!({});
    };
    let mut out = Map::new();
    if let Some(description) = object.get("description").and_then(Value::as_str) {
        out.insert(
            "description".to_string(),
            Value::String(truncate_chars(description, MAX_SCHEMA_DESCRIPTION_CHARS)),
        );
    }
    match object.get("type").and_then(Value::as_str).unwrap_or("") {
        "enum" => {
            if let Some(values) = object.get("values").and_then(Value::as_array) {
                if let Some(kind) = infer_enum_type(values) {
                    out.insert("type".to_string(), Value::String(kind.to_string()));
                }
                out.insert("enum".to_string(), Value::Array(values.clone()));
            }
        }
        "range" => {
            let integer = object.get("min").map(Value::is_i64).unwrap_or(false)
                && object.get("max").map(Value::is_i64).unwrap_or(true);
            out.insert(
                "type".to_string(),
                Value::String(if integer { "integer" } else { "number" }.to_string()),
            );
            if let Some(min) = object.get("min").filter(|v| v.is_number()) {
                out.insert("minimum".to_string(), min.clone());
            }
            if let Some(max) = object.get("max").filter(|v| v.is_number()) {
                out.insert("maximum".to_string(), max.clone());
            }
        }
        "boolean" => {
            out.insert("type".to_string(), Value::String("boolean".to_string()));
        }
        "integer" => {
            out.insert("type".to_string(), Value::String("integer".to_string()));
            if let Some(min) = object
                .get("min")
                .or_else(|| object.get("minimum"))
                .filter(|v| v.is_number())
            {
                out.insert("minimum".to_string(), min.clone());
            }
            if let Some(max) = object
                .get("max")
                .or_else(|| object.get("maximum"))
                .filter(|v| v.is_number())
            {
                out.insert("maximum".to_string(), max.clone());
            }
        }
        "number" => {
            out.insert("type".to_string(), Value::String("number".to_string()));
            if let Some(min) = object.get("min").filter(|v| v.is_number()) {
                out.insert("minimum".to_string(), min.clone());
            }
            if let Some(max) = object.get("max").filter(|v| v.is_number()) {
                out.insert("maximum".to_string(), max.clone());
            }
        }
        "string" => {
            out.insert("type".to_string(), Value::String("string".to_string()));
        }
        "array" => {
            out.insert("type".to_string(), Value::String("array".to_string()));
            if let Some(items) = object.get("items") {
                out.insert("items".to_string(), descriptor_schema(items));
            }
        }
        "object" => {
            let mut properties = Map::new();
            if let Some(props) = object.get("properties").and_then(Value::as_object) {
                for (name, descriptor) in props {
                    properties.insert(name.clone(), descriptor_schema(descriptor));
                }
            }
            out.insert("type".to_string(), Value::String("object".to_string()));
            if !properties.is_empty() {
                out.insert("properties".to_string(), Value::Object(properties));
            }
            if let Some(required) = object.get("required").and_then(Value::as_array) {
                out.insert("required".to_string(), Value::Array(required.clone()));
            }
        }
        _ => {}
    }
    if let Some(default) = object.get("default").filter(|value| !value.is_null()) {
        out.insert("default".to_string(), default.clone());
    }
    Value::Object(out)
}

fn object_schema(properties: Map<String, Value>, required: &[&str]) -> Value {
    let mut root = Map::new();
    root.insert("type".to_string(), Value::String("object".to_string()));
    root.insert("properties".to_string(), Value::Object(properties));
    if !required.is_empty() {
        root.insert(
            "required".to_string(),
            Value::Array(required.iter().map(|name| json!(name)).collect()),
        );
    }
    Value::Object(root)
}

pub(crate) fn image_schema(item: &Value) -> Value {
    let mut properties = Map::new();
    properties.insert(
        "prompt".to_string(),
        json!({"type": "string", "description": "Text description of the desired image."}),
    );
    if let Some(params) = item.get("supported_parameters").and_then(Value::as_object) {
        for (name, descriptor) in params {
            if name == "model" || properties.contains_key(name) {
                continue;
            }
            let property = match name.as_str() {
                "input_references" => {
                    let max = descriptor.get("max").and_then(Value::as_u64).unwrap_or(10);
                    json!({
                        "type": "array",
                        "maxItems": max,
                        "items": {"anyOf": [{"type": "string"}, {"type": "object"}]},
                        "description": "Reference images as base64 data URLs or HTTP(S) URLs.",
                    })
                }
                "n" => descriptor_schema(descriptor),
                "seed" => json!({"type": "integer"}),
                "size" => json!({
                    "type": "string",
                    "description": "Output size shorthand (a tier such as 2K/4K or explicit pixels such as 1024x1024).",
                }),
                _ => descriptor_schema(descriptor),
            };
            properties.insert(name.clone(), property);
        }
    }
    object_schema(properties, &["prompt"])
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| match item {
                    Value::String(text) => Some(text.clone()),
                    Value::Number(_) => Some(item.to_string()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn content_part(kind: &str) -> Value {
    let part_type = format!("{kind}_url");
    let mut properties = Map::new();
    properties.insert(
        "type".to_string(),
        json!({"type": "string", "const": part_type}),
    );
    properties.insert(
        part_type.clone(),
        json!({
            "type": "object",
            "properties": {"url": {"type": "string"}},
            "required": ["url"]
        }),
    );
    object_schema(properties, &["type", part_type.as_str()])
}

fn has_input_modality(item: &Value, needle: &str) -> bool {
    item.get("input_modalities")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .any(|modality| modality.get("type").and_then(Value::as_str) == Some(needle))
        })
        .unwrap_or(false)
}

pub(crate) fn video_schema(item: &Value) -> Value {
    let mut properties = Map::new();
    properties.insert(
        "prompt".to_string(),
        json!({"type": "string", "description": "Text prompt describing the video to generate."}),
    );
    let durations = string_list(item.get("supported_durations"));
    if !durations.is_empty() {
        properties.insert(
            "duration".to_string(),
            json!({
                "type": "integer",
                "enum": durations.iter().map(|text| text.parse::<i64>().map(Value::from).unwrap_or_else(|_| json!(text))).collect::<Vec<_>>(),
                "description": "Video duration in seconds (-1 lets the provider choose).",
            }),
        );
    }
    let resolutions = string_list(item.get("supported_resolutions"));
    if !resolutions.is_empty() {
        properties.insert(
            "resolution".to_string(),
            json!({"type": "string", "enum": resolutions}),
        );
    }
    let ratios = string_list(item.get("supported_aspect_ratios"));
    if !ratios.is_empty() {
        properties.insert(
            "aspect_ratio".to_string(),
            json!({"type": "string", "enum": ratios}),
        );
    }
    let qualities = string_list(item.get("supported_qualities"));
    if !qualities.is_empty() {
        properties.insert(
            "quality".to_string(),
            json!({"type": "string", "enum": qualities}),
        );
    }
    let sizes = string_list(item.get("supported_sizes"));
    if !sizes.is_empty() {
        properties.insert("size".to_string(), json!({"type": "string", "enum": sizes}));
    }
    let frames = string_list(item.get("supported_frame_images"));
    if !frames.is_empty() {
        properties.insert(
            "frame_images".to_string(),
            json!({
                "type": "array",
                "maxItems": frames.len(),
                "items": {
                    "type": "object",
                    "properties": {
                        "type": {"type": "string", "const": "image_url"},
                        "image_url": {
                            "type": "object",
                            "properties": {"url": {"type": "string"}},
                            "required": ["url"]
                        },
                        "frame_type": {"type": "string", "enum": frames}
                    },
                    "required": ["type", "image_url", "frame_type"]
                },
                "description": "First and/or last frame images anchoring the video.",
            }),
        );
    }
    if has_input_modality(item, "image")
        || has_input_modality(item, "audio")
        || has_input_modality(item, "video")
    {
        properties.insert(
            "input_references".to_string(),
            json!({
                "type": "array",
                "maxItems": 10,
                "items": {
                    "anyOf": [
                        content_part("image"),
                        content_part("audio"),
                        content_part("video"),
                    ]
                },
                "description": "Reference images, audio or video guiding generation.",
            }),
        );
    }
    if item.get("generate_audio").and_then(Value::as_bool) == Some(true) {
        properties.insert(
            "generate_audio".to_string(),
            json!({"type": "boolean", "description": "Generate audio alongside the video."}),
        );
    }
    if item.get("seed").and_then(Value::as_bool) == Some(true) {
        properties.insert("seed".to_string(), json!({"type": "integer"}));
    }
    if let Some(creativity) = item.get("creativity").and_then(Value::as_array) {
        properties.insert(
            "creativity".to_string(),
            json!({"type": "integer", "enum": creativity}),
        );
    }
    if let Some(upscale) = item.get("upscale_factor").and_then(Value::as_object) {
        let mut property = Map::new();
        property.insert("type".to_string(), Value::String("integer".to_string()));
        if let Some(min) = upscale.get("min").filter(|v| v.is_number()) {
            property.insert("minimum".to_string(), min.clone());
        }
        if let Some(max) = upscale.get("max").filter(|v| v.is_number()) {
            property.insert("maximum".to_string(), max.clone());
        }
        properties.insert("upscale_factor".to_string(), Value::Object(property));
    }
    if let Some(outputs) = item.get("output_modalities").and_then(Value::as_array) {
        for output in outputs {
            if let Some(params) = output
                .get("supported_parameters")
                .and_then(Value::as_object)
            {
                for (name, descriptor) in params {
                    if properties.contains_key(name) || name == "model" {
                        continue;
                    }
                    properties.insert(name.clone(), descriptor_schema(descriptor));
                }
            }
        }
    }
    properties.insert(
        "previous_job_id".to_string(),
        json!({"type": "string", "description": "Completed video job id to edit or extend."}),
    );
    object_schema(properties, &["prompt"])
}

pub(crate) fn threed_schema(item: &Value) -> Value {
    let mut properties = Map::new();
    let max_prompt = item
        .get("max_prompt_characters")
        .and_then(Value::as_u64)
        .unwrap_or(1024);
    properties.insert(
        "prompt".to_string(),
        json!({
            "type": "string",
            "maxLength": max_prompt,
            "description": "Text prompt describing the 3D object (use instead of image_url).",
        }),
    );
    properties.insert(
        "image_url".to_string(),
        json!({
            "type": "string",
            "description": "Primary reference image as a public https URL or base64 data URI (use instead of prompt).",
        }),
    );
    let params = item.get("supported_parameters").and_then(Value::as_object);
    let images_supported =
        params
            .and_then(|params| params.get("images"))
            .is_some_and(|descriptor| {
                descriptor.get("type").and_then(Value::as_str) == Some("boolean")
            });
    if images_supported {
        properties.insert(
            "images".to_string(),
            json!({
                "type": "array",
                "maxItems": 5,
                "items": {
                    "type": "object",
                    "properties": {
                        "url": {"type": "string"},
                        "role": {
                            "type": "string",
                            "enum": ["back_view", "left_view", "right_view", "top_view", "bottom_view"]
                        }
                    },
                    "required": ["url", "role"]
                },
                "description": "Additional viewpoint images (image-to-3D).",
            }),
        );
    }
    if let Some(params) = params {
        for (name, descriptor) in params {
            if name == "images" || name == "model" || properties.contains_key(name) {
                continue;
            }
            properties.insert(name.clone(), descriptor_schema(descriptor));
        }
    }
    properties.insert("seed".to_string(), json!({"type": "integer"}));
    object_schema(properties, &["prompt"])
}

pub(crate) fn rerank_schema() -> Value {
    object_schema(
        Map::from_iter([
            (
                "query".to_string(),
                json!({"type": "string", "description": "Search query."}),
            ),
            (
                "documents".to_string(),
                json!({
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "anyOf": [
                            {"type": "string"},
                            {
                                "type": "object",
                                "properties": {
                                    "text": {"type": "string"},
                                    "image": {"type": "string"}
                                }
                            }
                        ]
                    },
                    "description": "Documents to rank (strings or {text, image} objects).",
                }),
            ),
            (
                "top_n".to_string(),
                json!({"type": "integer", "minimum": 1}),
            ),
            ("return_documents".to_string(), json!({"type": "boolean"})),
        ]),
        &["query", "documents"],
    )
}

pub(crate) fn video_get_schema() -> Value {
    object_schema(
        Map::from_iter([(
            "id".to_string(),
            json!({
                "type": "string",
                "description": "Video job id (gen-vid-…) returned by an or_video_* entry or its timeout error.",
            }),
        )]),
        &["id"],
    )
}

/// Server-tool input schema: the tool's `input_schema` compacted, plus an optional `model`
/// argument (the runner chat model; default [`DEFAULT_TOOL_MODEL`]).
pub(crate) fn server_tool_schema(input_schema: &Value) -> Value {
    let mut root = compact(input_schema, &[], CompactMode::Full);
    if let Some(object) = root.as_object_mut() {
        if object.get("type").and_then(Value::as_str) != Some("object") {
            object.insert("type".to_string(), Value::String("object".to_string()));
        }
        let properties = object
            .entry("properties".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(properties) = properties
            && !properties.contains_key("model")
        {
            properties.insert(
                "model".to_string(),
                json!({
                    "type": "string",
                    "description": format!("Chat model that runs the server tool (default {DEFAULT_TOOL_MODEL})."),
                }),
            );
        }
    }
    root
}

// ---------------------------------------------------------------------------------------
// Entry prices (D294)
// ---------------------------------------------------------------------------------------

fn parse_price_number(value: &Value) -> Option<f64> {
    let number = match value {
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        Value::Number(number) => number.as_f64()?,
        _ => return None,
    };
    if number.is_finite() && number >= 0.0 {
        Some(number)
    } else {
        None
    }
}

pub(crate) struct ImagePrice {
    pub(crate) price: Price,
    pub(crate) price_text: String,
    pub(crate) has_4k: bool,
}

/// Cheapest/default `output_image` pricing line across the model's `/endpoints` (D294).
pub(crate) fn image_price(item: &Value, endpoints_root: Option<&Value>) -> ImagePrice {
    let mut has_4k = item
        .pointer("/supported_parameters/resolution/values")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .any(|value| value.eq_ignore_ascii_case("4K"))
        })
        .unwrap_or(false);
    let mut defaults: Vec<(f64, String)> = Vec::new();
    let mut variants: Vec<(f64, String)> = Vec::new();
    if let Some(endpoints) = endpoints_root
        .and_then(|root| root.get("endpoints"))
        .and_then(Value::as_array)
    {
        for endpoint in endpoints {
            for line in endpoint
                .get("pricing")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if line.get("billable").and_then(Value::as_str) != Some("output_image") {
                    continue;
                }
                let Some(cost) = line.get("cost_usd").and_then(Value::as_f64) else {
                    continue;
                };
                if !cost.is_finite() || cost < 0.0 {
                    continue;
                }
                let unit = line.get("unit").and_then(Value::as_str).unwrap_or("");
                match line.get("variant").and_then(Value::as_str) {
                    Some(variant) => {
                        if variant.to_ascii_lowercase().contains("4k") {
                            has_4k = true;
                        }
                        variants.push((cost, unit.to_string()));
                    }
                    None => defaults.push((cost, unit.to_string())),
                }
            }
        }
    }
    let chosen = defaults
        .iter()
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .or_else(|| variants.iter().min_by(|a, b| a.0.total_cmp(&b.0)));
    let Some((cost, unit)) = chosen.cloned() else {
        return ImagePrice {
            price: fallback_entry_price(),
            price_text: "pricing varies by endpoint (actual USD reported per call)".to_string(),
            has_4k,
        };
    };
    let (rule, text) = match unit.as_str() {
        "image" => (
            ("images", cost, 1.0),
            format!("{} per image", usd_text(cost)),
        ),
        "megapixel" => (
            ("megapixels", cost, 1.0),
            format!("{} per megapixel", usd_text(cost)),
        ),
        "token" => {
            let rate = (cost * 1_000_000.0 * 1e9).round() / 1e9;
            (
                ("image_output_tokens", rate, 1_000_000.0),
                format!("{} per image token", usd_text(cost)),
            )
        }
        "request" => (
            ("calls", cost, 1.0),
            format!("{} per request", usd_text(cost)),
        ),
        "second" => (
            ("seconds", cost, 1.0),
            format!("{} per second", usd_text(cost)),
        ),
        _ => {
            return ImagePrice {
                price: fallback_entry_price(),
                price_text: format!(
                    "{} per {} (actual USD reported per call)",
                    usd_text(cost),
                    unit
                ),
                has_4k,
            };
        }
    };
    ImagePrice {
        price: price_rules(&[rule, usd_price()]),
        price_text: text,
        has_4k,
    }
}

fn resolution_number(resolution: &str) -> f64 {
    let digits: String = resolution
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<f64>().unwrap_or(f64::MAX)
}

/// The default `pricing_skus` seconds rate of a video model (D294): the base length /
/// resolution duration SKU, or the per-second / per-video-second SKU, in USD per second.
pub(crate) fn video_seconds_rate(item: &Value) -> Option<f64> {
    let skus = item.get("pricing_skus")?.as_object()?;
    let lookup = |key: &str| skus.get(key).and_then(parse_price_number);
    let generate_audio = item.get("generate_audio").and_then(Value::as_bool);
    let default_res = item
        .get("default_resolution")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase);
    let mut resolutions: Vec<String> = string_list(item.get("supported_resolutions"))
        .into_iter()
        .map(|resolution| resolution.to_ascii_lowercase())
        .collect();
    resolutions.sort_by(|a, b| resolution_number(a).total_cmp(&resolution_number(b)));
    let res_candidates = |bases: &[&str]| -> Option<f64> {
        if let Some(default_res) = &default_res {
            for base in bases {
                if let Some(value) = lookup(&format!("{base}_{default_res}")) {
                    return Some(value);
                }
            }
        }
        for resolution in &resolutions {
            for base in bases {
                if let Some(value) = lookup(&format!("{base}_{resolution}")) {
                    return Some(value);
                }
            }
        }
        None
    };
    let scan_prefix = |base: &str| -> Option<f64> {
        let prefix = format!("{base}_");
        skus.iter()
            .filter(|(key, _)| {
                key.starts_with(&prefix)
                    && !key.contains("reference")
                    && !key.contains("continuation")
                    && !key.contains("input")
                    && !key.contains("long_")
            })
            .filter_map(|(_, value)| parse_price_number(value))
            .fold(None, |acc: Option<f64>, value| {
                Some(acc.map_or(value, |current| current.min(value)))
            })
    };

    if let Some(value) = lookup("duration_seconds") {
        return Some(value);
    }
    let audio_bases: [&str; 2] = if generate_audio == Some(false) {
        [
            "duration_seconds_without_audio",
            "duration_seconds_with_audio",
        ]
    } else {
        [
            "duration_seconds_with_audio",
            "duration_seconds_without_audio",
        ]
    };
    for base in audio_bases {
        if let Some(value) = lookup(base) {
            return Some(value);
        }
    }
    let mut bases = vec![audio_bases[0], audio_bases[1], "duration_seconds"];
    if let Some(value) = res_candidates(&bases) {
        return Some(value);
    }
    bases = vec![audio_bases[0], audio_bases[1]];
    for base in &bases {
        if let Some(value) = scan_prefix(base) {
            return Some(value);
        }
    }
    if let Some(value) = lookup("cents_per_video_output_second") {
        return Some(value / 100.0);
    }
    if let Some(value) = res_candidates(&["cents_per_video_output_second"]) {
        return Some(value / 100.0);
    }
    if let Some(value) = scan_prefix("cents_per_video_output_second") {
        return Some(value / 100.0);
    }
    if let Some(value) = lookup("video_output_seconds") {
        return Some(value);
    }
    if let Some(value) = res_candidates(&["video_output_seconds"]) {
        return Some(value);
    }
    if let Some(value) = scan_prefix("video_output_seconds") {
        return Some(value);
    }
    if let Some(value) = lookup("cents_per_second_output") {
        return Some(value / 100.0);
    }
    if let Some(value) = res_candidates(&["cents_per_second_output"]) {
        return Some(value / 100.0);
    }
    if let Some(value) = scan_prefix("cents_per_second_output") {
        return Some(value / 100.0);
    }
    None
}

pub(crate) fn video_price(item: &Value) -> (Price, String) {
    match video_seconds_rate(item) {
        Some(rate) => (
            price_rules(&[("seconds", rate, 1.0), usd_price()]),
            format!("{} per second", usd_text(rate)),
        ),
        None => (
            fallback_entry_price(),
            "pricing varies by resolution/options (actual USD reported per call)".to_string(),
        ),
    }
}

pub(crate) fn threed_price(item: &Value) -> (Price, String) {
    let request = item
        .pointer("/pricing/request")
        .and_then(parse_price_number)
        .unwrap_or(0.0);
    let image_request = item
        .pointer("/pricing/image_request")
        .and_then(parse_price_number);
    let text = match image_request {
        Some(image) if image != request => format!(
            "{} per call ({} for image-to-3D)",
            usd_text(request),
            usd_text(image)
        ),
        _ => format!("{} per call", usd_text(request)),
    };
    (price_rules(&[("calls", request, 1.0), usd_price()]), text)
}

/// Rerank: `request` → `calls`/1 (4 models), else `prompt` → `input_tokens`/1e6 (9).
pub(crate) fn rerank_price(item: &Value) -> (Price, String) {
    let pricing = item.get("pricing").cloned().unwrap_or(Value::Null);
    let request = pricing
        .get("request")
        .and_then(parse_price_number)
        .unwrap_or(0.0);
    if request > 0.0 {
        return (
            price_rules(&[("calls", request, 1.0), usd_price()]),
            format!("{} per call", usd_text(request)),
        );
    }
    let prompt = pricing
        .get("prompt")
        .and_then(parse_price_number)
        .unwrap_or(0.0);
    let rate = (prompt * 1_000_000.0 * 1e9).round() / 1e9;
    (
        price_rules(&[("input_tokens", rate, 1_000_000.0), usd_price()]),
        format!("{} per 1M input tokens", usd_text(rate)),
    )
}

/// Server-tool engine headline price (D294): the first engine with a listed price, its
/// default mode (else the mode-less price) mapped to `calls` (request/page/result units;
/// a `second` unit also keeps its `seconds` rule) + `usd 1/1`.
pub(crate) fn server_tool_price(item: &Value) -> (Price, String) {
    let engines = item.get("engines").and_then(Value::as_array);
    if let Some(engines) = engines {
        for engine in engines {
            let pricing = engine
                .get("pricing")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if pricing.is_empty() {
                continue;
            }
            let default_mode = engine.get("default_mode").and_then(Value::as_str);
            let chosen = default_mode
                .and_then(|mode| {
                    pricing
                        .iter()
                        .find(|line| line.get("mode").and_then(Value::as_str) == Some(mode))
                })
                .or_else(|| {
                    pricing
                        .iter()
                        .find(|line| line.get("mode").is_none_or(Value::is_null))
                })
                .or_else(|| pricing.first());
            let Some(line) = chosen else {
                continue;
            };
            let Some(price) = line.get("price").and_then(parse_price_number) else {
                continue;
            };
            let unit = line.get("unit").and_then(Value::as_str).unwrap_or("");
            let (price_rules_value, text) = match unit {
                "second" => (
                    price_rules(&[("calls", price, 1.0), ("seconds", price, 1.0), usd_price()]),
                    format!("{} per second", usd_text(price)),
                ),
                "request" | "page" | "result" | "call" | "" => (
                    price_rules(&[("calls", price, 1.0), usd_price()]),
                    match unit {
                        "page" => format!("{} per page", usd_text(price)),
                        "result" => format!("{} per result", usd_text(price)),
                        _ => format!("{} per request", usd_text(price)),
                    },
                ),
                other => (
                    price_rules(&[("calls", price, 1.0), usd_price()]),
                    format!("{} per {}", usd_text(price), other),
                ),
            };
            return (price_rules_value, text);
        }
    }
    (
        fallback_entry_price(),
        "billed through the referenced model (actual USD reported per call)".to_string(),
    )
}

pub(crate) fn video_get_price() -> Price {
    free_helper_price()
}

// ---------------------------------------------------------------------------------------
// Assembly
// ---------------------------------------------------------------------------------------

fn clean_description(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_with_space(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn media_description(item: &Value, id: &str, price_text: &str) -> String {
    let raw = clean_description(
        item.get("description")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let base = if raw.is_empty() {
        format!("Generate with `{id}`.")
    } else {
        truncate_with_space(&raw, 900)
    };
    format!("{base} (model {id}; {price_text}).")
}

fn tool_description(item: &Value, id: &str, price_text: &str) -> String {
    let raw = clean_description(
        item.get("tool_description")
            .or_else(|| item.get("description"))
            .or_else(|| item.get("summary"))
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let base = if raw.is_empty() {
        format!("Run the OpenRouter server tool `{id}`.")
    } else {
        truncate_with_space(&raw, 1200)
    };
    format!("{base} (server tool {id}; {price_text}).")
}

fn author_slug(id: &str) -> Option<String> {
    let author = id.split('/').next()?.trim();
    if author.is_empty() || author == id {
        return None;
    }
    let slug = slugify(author);
    if slug.is_empty() {
        None
    } else {
        Some(slug.chars().take(24).collect())
    }
}

fn push_tag(tags: &mut Vec<String>, tag: &str) {
    if tag.is_empty() || tags.len() >= 16 {
        return;
    }
    let tag: String = tag.chars().take(64).collect();
    if !tags.iter().any(|existing| existing == &tag) {
        tags.push(tag);
    }
}

pub(crate) struct EntryInputs<'a> {
    pub images: &'a [Value],
    /// `image model id → /endpoints response root` (missing when the fetch failed).
    pub image_endpoints: &'a std::collections::BTreeMap<String, Value>,
    /// Previous snapshot's entry prices keyed by upstream id (per-item price failure
    /// fallback, D292).
    pub previous_image_prices: &'a std::collections::BTreeMap<String, Price>,
    pub videos: &'a [Value],
    pub threed: &'a [Value],
    pub rerank: &'a [Value],
    pub tools: &'a [Value],
}

/// Builds the 133 openrouter entries (D291): 70 image, 37 video, 1 3D, 13 rerank,
/// 11 server tools and `or_video_get`. Returns `(entries, schema_unavailable_count)`.
pub(crate) fn build_entries(inputs: &EntryInputs<'_>) -> (Vec<DraftEntry>, usize) {
    let mut registry = NameRegistry::default();
    let mut entries = Vec::new();
    let mut unavailable = 0usize;

    for item in inputs.images {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let name = registry.reserve(EntryKind::Media, "or_image_", id);
        let endpoint_price = image_price(item, inputs.image_endpoints.get(id));
        let (price, price_text, has_4k) = if inputs.image_endpoints.contains_key(id) {
            (
                endpoint_price.price,
                endpoint_price.price_text,
                endpoint_price.has_4k,
            )
        } else if let Some(previous) = inputs.previous_image_prices.get(id) {
            (
                previous.clone(),
                "price kept from the previous catalog".to_string(),
                endpoint_price.has_4k,
            )
        } else {
            (
                fallback_entry_price(),
                "pricing varies by endpoint (actual USD reported per call)".to_string(),
                endpoint_price.has_4k,
            )
        };
        let schema = image_schema(item);
        let (input_schema, degraded) = fit_schema(&schema, &["model"], id);
        let mut tags = vec![
            "openrouter".to_string(),
            "media".to_string(),
            "image".to_string(),
        ];
        if let Some(author) = author_slug(id) {
            push_tag(&mut tags, &author);
        }
        if id.contains(":free") {
            push_tag(&mut tags, "free");
        }
        if degraded {
            push_tag(&mut tags, "schema_unavailable");
            unavailable += 1;
        }
        entries.push(DraftEntry {
            kind: EntryKind::Media,
            name,
            description: media_description(item, id, &price_text),
            input_schema,
            output_schema: None,
            tags,
            price,
            timeout_ms: Some(if has_4k { 600_000 } else { 300_000 }),
            meta: EntryMeta {
                entry_type: "image".to_string(),
                upstream: id.to_string(),
            },
        });
    }

    for item in inputs.videos {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let name = registry.reserve(EntryKind::Media, "or_video_", id);
        let (price, price_text) = video_price(item);
        let schema = video_schema(item);
        let (input_schema, degraded) = fit_schema(&schema, &["model"], id);
        let mut tags = vec![
            "openrouter".to_string(),
            "media".to_string(),
            "video".to_string(),
        ];
        if let Some(author) = author_slug(id) {
            push_tag(&mut tags, &author);
        }
        if degraded {
            push_tag(&mut tags, "schema_unavailable");
            unavailable += 1;
        }
        entries.push(DraftEntry {
            kind: EntryKind::Media,
            name,
            description: media_description(item, id, &price_text),
            input_schema,
            output_schema: None,
            tags,
            price,
            timeout_ms: Some(1_800_000),
            meta: EntryMeta {
                entry_type: "video".to_string(),
                upstream: id.to_string(),
            },
        });
    }

    for item in inputs.threed {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let name = registry.reserve(EntryKind::Media, "or_3d_", id);
        let (price, price_text) = threed_price(item);
        let schema = threed_schema(item);
        let (input_schema, degraded) = fit_schema(&schema, &["model"], id);
        let mut tags = vec![
            "openrouter".to_string(),
            "media".to_string(),
            "3d".to_string(),
        ];
        if let Some(author) = author_slug(id) {
            push_tag(&mut tags, &author);
        }
        if degraded {
            push_tag(&mut tags, "schema_unavailable");
            unavailable += 1;
        }
        entries.push(DraftEntry {
            kind: EntryKind::Media,
            name,
            description: media_description(item, id, &price_text),
            input_schema,
            output_schema: None,
            tags,
            price,
            timeout_ms: Some(1_800_000),
            meta: EntryMeta {
                entry_type: "3d".to_string(),
                upstream: id.to_string(),
            },
        });
    }

    for item in inputs.rerank {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let name = registry.reserve(EntryKind::Tool, "or_rerank_", id);
        let (price, price_text) = rerank_price(item);
        let (input_schema, degraded) = fit_schema(&rerank_schema(), &[], id);
        let mut tags = vec![
            "openrouter".to_string(),
            "tools".to_string(),
            "rerank".to_string(),
        ];
        if let Some(author) = author_slug(id) {
            push_tag(&mut tags, &author);
        }
        if degraded {
            push_tag(&mut tags, "schema_unavailable");
            unavailable += 1;
        }
        entries.push(DraftEntry {
            kind: EntryKind::Tool,
            name,
            description: media_description(item, id, &price_text),
            input_schema,
            output_schema: None,
            tags,
            price,
            timeout_ms: Some(60_000),
            meta: EntryMeta {
                entry_type: "rerank".to_string(),
                upstream: id.to_string(),
            },
        });
    }

    for item in inputs.tools {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let tool_name = id.strip_prefix("openrouter:").unwrap_or(id);
        let name = registry.reserve(EntryKind::Tool, "or_tool_", tool_name);
        let (price, price_text) = server_tool_price(item);
        let input_schema_value = item
            .get("input_schema")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let schema = server_tool_schema(&input_schema_value);
        let (input_schema, degraded) = fit_schema(&schema, &[], id);
        let output_schema = item
            .get("output_schema")
            .filter(|value| !value.is_null())
            .and_then(compact_output_schema);
        let mut tags = vec![
            "openrouter".to_string(),
            "tools".to_string(),
            "server-tool".to_string(),
        ];
        push_tag(
            &mut tags,
            &slugify(tool_name).chars().take(24).collect::<String>(),
        );
        if degraded {
            push_tag(&mut tags, "schema_unavailable");
            unavailable += 1;
        }
        entries.push(DraftEntry {
            kind: EntryKind::Tool,
            name,
            description: tool_description(item, id, &price_text),
            input_schema,
            output_schema,
            tags,
            price,
            timeout_ms: Some(60_000),
            meta: EntryMeta {
                entry_type: "server_tool".to_string(),
                upstream: id.to_string(),
            },
        });
    }

    entries.push(static_video_get_entry());
    (entries, unavailable)
}

/// The free `or_video_get` resume helper (always present, D291).
pub(crate) fn static_video_get_entry() -> DraftEntry {
    let (input_schema, _) = fit_schema(&video_get_schema(), &[], "or_video_get");
    DraftEntry {
        kind: EntryKind::Tool,
        name: "or_video_get".to_string(),
        description: "Read an OpenRouter video generation job: status, progress, error and output URLs (free). Use it to resume an `or_video_*` entry after a timeout (returns its job id).".to_string(),
        input_schema,
        output_schema: None,
        tags: vec!["openrouter".to_string(), "tools".to_string(), "video".to_string()],
        price: video_get_price(),
        timeout_ms: Some(60_000),
        meta: EntryMeta {
            entry_type: "video_get".to_string(),
            upstream: String::new(),
        },
    }
}

/// Validates the built entries against the contract caps (unique names/mcp names, schema
/// objects ≤ 16 KiB, ≤ 16 tags, name ≤ 128 chars).
pub(crate) fn validate_entries(entries: &[DraftEntry]) -> Result<(), String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut mcp_seen = std::collections::BTreeSet::new();
    for entry in entries {
        if entry.name.is_empty() || entry.name.chars().count() > 128 {
            return Err(format!("entry name out of bounds: `{}`", entry.name));
        }
        let kind = match entry.kind {
            EntryKind::Tool => "tool",
            EntryKind::Media => "media",
        };
        if !seen.insert((kind, entry.name.clone())) {
            return Err(format!("duplicate entry ({kind}, {})", entry.name));
        }
        let mcp = registered_mcp_name(&entry.name);
        if !mcp_seen.insert(mcp.clone()) {
            return Err(format!("duplicate mcp_name {mcp}"));
        }
        let schema: Value = serde_json::from_str(&entry.input_schema)
            .map_err(|error| format!("{}: invalid input_schema JSON: {error}", entry.name))?;
        if !schema.is_object() {
            return Err(format!(
                "{}: input_schema must be a JSON object",
                entry.name
            ));
        }
        if entry.input_schema.len() > MAX_SCHEMA_BYTES {
            return Err(format!(
                "{}: input_schema {} bytes exceeds {MAX_SCHEMA_BYTES}",
                entry.name,
                entry.input_schema.len()
            ));
        }
        if entry.tags.len() > 16 {
            return Err(format!("{}: more than 16 tags", entry.name));
        }
        for tag in &entry.tags {
            if tag.is_empty() || tag.chars().count() > 64 {
                return Err(format!("{}: bad tag `{tag}`", entry.name));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules_of(price: &Price) -> Vec<(String, f64, f64)> {
        price
            .rules
            .iter()
            .map(|rule| (rule.measure.clone(), rule.rate, rule.per))
            .collect()
    }

    #[test]
    fn slug_rules_keep_dots_and_dashes_and_bound_length() {
        assert_eq!(
            slugify("recraft/recraft-v4.1-flash"),
            "recraft_recraft-v4.1-flash"
        );
        assert_eq!(slugify("a//b  c"), "a_b_c");
        assert_eq!(slugify("~vendor/model:free"), "vendor_model_free");
        assert_eq!(
            slugify("google/gemini-3.1-flash-lite-image"),
            "google_gemini-3.1-flash-lite-image"
        );
        let long = "x".repeat(200);
        let name = format!(
            "or_image_{}",
            bounded_slug(&long, MAX_NAME_CHARS - "or_image_".len())
        );
        assert!(name.chars().count() <= 100);
    }

    #[test]
    fn collision_fallback_appends_hash_suffix() {
        let mut registry = NameRegistry::default();
        let first = registry.reserve(EntryKind::Media, "or_image_", "acme/image");
        assert_eq!(first, "or_image_acme_image");
        // Force a local-name collision with a different upstream id slugging identically.
        let second = registry.reserve(EntryKind::Media, "or_image_", "acme/image");
        assert!(second.starts_with("or_image_acme_image_"));
        let digest = sha256_hex(b"media|acme/image");
        assert_eq!(second, format!("or_image_acme_image_{}", &digest[..8]));
        // Same upstream id on a different kind is not a collision.
        let tool = registry.reserve(EntryKind::Tool, "or_rerank_", "acme/image");
        assert_eq!(tool, "or_rerank_acme_image");
    }

    #[test]
    fn fallback_reservation_registers_the_returned_full_digest_name() {
        let mut registry = NameRegistry::default();
        let prefix = "or_image_";
        let upstream = "acme/image";
        let base = format!(
            "{prefix}{}",
            bounded_slug(upstream, MAX_NAME_CHARS - prefix.chars().count())
        );
        let digest = sha256_hex(format!("media|{upstream}").as_bytes());
        // Occupy every suffix attempt 0..=8 so reserve takes the full-digest fallback.
        for attempt in 0..=8 {
            let candidate = if attempt == 0 {
                base.clone()
            } else {
                let hex_len = (8 * attempt).min(64);
                let suffix = &digest[..hex_len];
                let keep = MAX_NAME_CHARS.saturating_sub(1 + suffix.len());
                format!("{}_{suffix}", &base[..base.len().min(keep)])
            };
            registry
                .local
                .insert(("media".to_string(), candidate.clone()));
            registry.mcp.insert(registered_mcp_name(&candidate));
            registry.normalized.insert(normalize_chars(&candidate));
        }
        let fallback = registry.reserve(EntryKind::Media, prefix, upstream);
        let keep = MAX_NAME_CHARS.saturating_sub(1 + digest.len());
        assert_eq!(
            fallback,
            format!("{}_{digest}", &base[..base.len().min(keep)])
        );
        assert!(
            registry
                .local
                .contains(&("media".to_string(), fallback.clone()))
        );
        assert!(registry.mcp.contains(&registered_mcp_name(&fallback)));
        assert!(registry.normalized.contains(&normalize_chars(&fallback)));
    }

    #[test]
    fn registered_mcp_name_mirrors_host_normalization() {
        assert_eq!(
            registered_mcp_name("or_tool_web_search"),
            "local_atomic_router_provider_openrouter__or_tool_web_search"
        );
        let long = format!("or_image_{}", "a".repeat(60));
        let mcp = registered_mcp_name(&long);
        assert_eq!(mcp.len(), 64);
        let raw = format!("local_atomic_router_provider_openrouter__{long}");
        let expected = format!("{}_{}", &raw[..55], &sha256_hex(raw.as_bytes())[..8]);
        assert_eq!(mcp, expected);
        // Two names that differ only by `.` vs `_` normalize to the same mcp name; the
        // NameRegistry collision check appends the hash suffix in that case.
        assert_eq!(
            registered_mcp_name("or_image_a.b"),
            registered_mcp_name("or_image_a_b")
        );
        let mut registry = NameRegistry::default();
        let first = registry.reserve(EntryKind::Media, "or_image_", "acme/a.b");
        let second = registry.reserve(EntryKind::Media, "or_image_", "acme/a_b");
        assert_eq!(first, "or_image_acme_a.b");
        assert_eq!(
            second,
            format!("or_image_acme_a_b_{}", &sha256_hex(b"media|acme/a_b")[..8])
        );
    }

    #[test]
    fn compaction_allowlists_keywords_and_truncates_descriptions() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": "T",
            "type": "object",
            "properties": {
                "model": {"type": "string", "description": "x".repeat(400)},
                "items": {
                    "type": "array",
                    "items": {"type": "string", "examples": ["a"], "description": "y".repeat(300)}
                },
                "nested": {
                    "anyOf": [
                        {"type": "object", "properties": {"model": {"type": "string"}}, "required": ["model"]},
                        {"type": "string"}
                    ]
                }
            },
            "required": ["model", "items"],
            "additionalProperties": false,
            "x-custom": 1
        });
        let (serialized, degraded) = fit_schema(&schema, &["model"], "acme/tool");
        assert!(!degraded);
        let value: Value = serde_json::from_str(&serialized).expect("json");
        assert!(value.get("$schema").is_none());
        assert!(value.get("title").is_none());
        assert!(value.get("x-custom").is_none());
        assert!(value["properties"].get("model").is_none());
        assert_eq!(value["required"], json!(["items"]));
        let description = value["properties"]["items"]["items"]["description"]
            .as_str()
            .expect("description");
        assert_eq!(description.chars().count(), 160);
        assert!(
            value["properties"]["items"]["items"]
                .get("examples")
                .is_none()
        );
        assert!(
            value["properties"]["nested"]["anyOf"][0]
                .get("required")
                .is_none()
        );
        assert!(
            value["properties"]["nested"]["anyOf"][0]["properties"]
                .get("model")
                .is_none()
        );
    }

    #[test]
    fn schema_cap_ladder_falls_back_to_generic_when_oversized() {
        let mut properties = Map::new();
        for index in 0..300 {
            properties.insert(
                format!("property_{index}"),
                json!({
                    "type": "string",
                    "description": "z".repeat(150),
                    "default": "z".repeat(150),
                    "pattern": "^[a-z]+$",
                    "minLength": 1,
                    "maxLength": 100
                }),
            );
        }
        let oversized = object_schema(properties, &[]);
        let (serialized, degraded) = fit_schema(&oversized, &[], "acme/huge");
        assert!(serialized.len() <= MAX_SCHEMA_BYTES);
        // 600 properties with structural keywords still fit, so no generic fallback.
        assert!(!degraded);
        let mut properties = Map::new();
        for index in 0..4000 {
            properties.insert(
                format!("p_{index}"),
                json!({"type": "string", "enum": ["a", "b"]}),
            );
        }
        let (serialized, degraded) = fit_schema(&object_schema(properties, &[]), &[], "acme/huge");
        assert!(degraded);
        assert!(serialized.len() <= MAX_SCHEMA_BYTES);
        let value: Value = serde_json::from_str(&serialized).expect("json");
        assert_eq!(value["type"], "object");
        assert_eq!(value["additionalProperties"], true);
        assert!(value["description"].as_str().unwrap().contains("acme/huge"));
    }

    #[test]
    fn image_schema_builds_from_supported_parameters() {
        let item = json!({
            "id": "acme/image",
            "supported_parameters": {
                "aspect_ratio": {"type": "enum", "values": ["1:1", "16:9"]},
                "resolution": {"type": "enum", "values": ["1K", "4K"]},
                "n": {"type": "range", "min": 1, "max": 4},
                "seed": {"type": "boolean"},
                "input_references": {"type": "range", "min": 0, "max": 10},
                "size": {"type": "boolean"},
                "output_format": {"type": "enum", "values": ["png", "webp"]}
            }
        });
        let schema = image_schema(&item);
        assert_eq!(schema["required"], json!(["prompt"]));
        assert!(schema["properties"].get("model").is_none());
        assert_eq!(
            schema["properties"]["aspect_ratio"]["enum"],
            json!(["1:1", "16:9"])
        );
        assert_eq!(schema["properties"]["n"]["type"], "integer");
        assert_eq!(schema["properties"]["n"]["maximum"], 4);
        assert_eq!(schema["properties"]["seed"]["type"], "integer");
        assert_eq!(schema["properties"]["input_references"]["type"], "array");
        assert_eq!(schema["properties"]["input_references"]["maxItems"], 10);
        assert_eq!(schema["properties"]["size"]["type"], "string");
        assert!(schema["properties"]["prompt"]["type"] == "string");
        let (serialized, degraded) = fit_schema(&schema, &["model"], "acme/image");
        assert!(!degraded);
        assert!(serialized.len() <= MAX_SCHEMA_BYTES);
    }

    #[test]
    fn video_schema_declares_model_limits() {
        let item = json!({
            "id": "acme/video",
            "supported_durations": [4, 8, -1],
            "supported_resolutions": ["720p", "1080p"],
            "supported_aspect_ratios": ["16:9"],
            "supported_frame_images": ["first_frame"],
            "generate_audio": true,
            "seed": true,
            "input_modalities": [{"type": "text"}, {"type": "image"}],
            "output_modalities": [{"type": "video", "supported_parameters": {"quality_hint": {"type": "enum", "values": ["high"]}}}]
        });
        let schema = video_schema(&item);
        assert_eq!(schema["required"], json!(["prompt"]));
        assert_eq!(schema["properties"]["duration"]["enum"], json!([4, 8, -1]));
        assert_eq!(
            schema["properties"]["resolution"]["enum"],
            json!(["720p", "1080p"])
        );
        assert_eq!(
            schema["properties"]["frame_images"]["items"]["properties"]["frame_type"]["enum"],
            json!(["first_frame"])
        );
        assert_eq!(schema["properties"]["generate_audio"]["type"], "boolean");
        assert_eq!(schema["properties"]["seed"]["type"], "integer");
        assert_eq!(schema["properties"]["input_references"]["type"], "array");
        assert_eq!(
            schema["properties"]["quality_hint"]["enum"],
            json!(["high"])
        );
        let reference = &schema["properties"]["input_references"]["items"]["anyOf"][0];
        assert_eq!(reference["required"], json!(["type", "image_url"]));
        assert_eq!(reference["properties"]["type"]["const"], "image_url");
        assert!(reference["properties"].get("image_url_url").is_none());
        assert!(schema["properties"].get("model").is_none());
    }

    #[test]
    fn three_d_schema_and_price() {
        let item = json!({
            "id": "tencent/hy-3d-3.6",
            "max_prompt_characters": 1024,
            "pricing": {"request": "1.4", "image_request": "1.3"},
            "supported_parameters": {
                "output_format": {"type": "enum", "values": ["glb"], "default": "glb"},
                "face_count": {"type": "range", "min": 3000, "max": 1500000},
                "enable_pbr": {"type": "boolean"},
                "images": {"type": "boolean"}
            }
        });
        let schema = threed_schema(&item);
        assert_eq!(schema["properties"]["prompt"]["maxLength"], 1024);
        assert_eq!(schema["properties"]["output_format"]["default"], "glb");
        assert_eq!(schema["properties"]["face_count"]["maximum"], 1500000);
        assert_eq!(schema["properties"]["images"]["type"], "array");
        let (price, text) = threed_price(&item);
        assert_eq!(
            rules_of(&price),
            vec![
                ("calls".to_string(), 1.4, 1.0),
                ("usd".to_string(), 1.0, 1.0)
            ]
        );
        assert!(text.contains("$1.4"));
        assert!(text.contains("$1.3"));
    }

    #[test]
    fn rerank_prices_request_or_prompt() {
        let per_request =
            json!({"pricing": {"prompt": "0", "completion": "0", "request": "0.001"}});
        let (price, text) = rerank_price(&per_request);
        assert_eq!(
            rules_of(&price),
            vec![
                ("calls".to_string(), 0.001, 1.0),
                ("usd".to_string(), 1.0, 1.0)
            ]
        );
        assert!(text.contains("$0.001"));
        let per_prompt = json!({"pricing": {"prompt": "0.0000002", "completion": "0"}});
        let (price, text) = rerank_price(&per_prompt);
        assert_eq!(
            rules_of(&price),
            vec![
                ("input_tokens".to_string(), 0.2, 1_000_000.0),
                ("usd".to_string(), 1.0, 1.0)
            ]
        );
        assert!(text.contains("$0.2"));
    }

    #[test]
    fn server_tool_prices_use_engine_rates() {
        let web_search = json!({"id": "openrouter:web_search", "engines": [
            {"id": "native", "pricing": [], "default_mode": null},
            {"id": "exa", "default_mode": "auto", "pricing": [
                {"mode": "auto", "unit": "request", "price": "0.007"},
                {"mode": "deep", "unit": "request", "price": "0.012"},
                {"mode": null, "unit": "result", "price": "0.001"}
            ]}
        ]});
        let (price, text) = server_tool_price(&web_search);
        assert_eq!(
            rules_of(&price),
            vec![
                ("calls".to_string(), 0.007, 1.0),
                ("usd".to_string(), 1.0, 1.0)
            ]
        );
        assert!(text.contains("$0.007"));
        let web_fetch = json!({"id": "openrouter:web_fetch", "engines": [
            {"id": "exa", "default_mode": null, "pricing": [{"mode": null, "unit": "page", "price": "0.001"}]}
        ]});
        let (price, _) = server_tool_price(&web_fetch);
        assert_eq!(rules_of(&price)[0], ("calls".to_string(), 0.001, 1.0));
        let shell = json!({"id": "openrouter:shell", "engines": [
            {"id": "openrouter", "pricing": [{"mode": null, "unit": "second", "price": "0.0001"}]}
        ]});
        let (price, _) = server_tool_price(&shell);
        assert_eq!(
            rules_of(&price),
            vec![
                ("calls".to_string(), 0.0001, 1.0),
                ("seconds".to_string(), 0.0001, 1.0),
                ("usd".to_string(), 1.0, 1.0)
            ]
        );
        let datetime =
            json!({"id": "openrouter:datetime", "engines": [{"id": null, "pricing": []}]});
        let (price, _) = server_tool_price(&datetime);
        assert_eq!(
            rules_of(&price),
            vec![
                ("calls".to_string(), 0.0, 1.0),
                ("usd".to_string(), 1.0, 1.0)
            ]
        );
    }

    #[test]
    fn image_prices_pick_cheapest_default_output_line() {
        let item = json!({"id": "acme/img", "supported_parameters": {"resolution": {"type": "enum", "values": ["1K", "4K"]}}});
        let endpoints = json!({"endpoints": [
            {"pricing": [{"billable": "input_image", "unit": "image", "cost_usd": 0.001}, {"billable": "output_image", "unit": "image", "cost_usd": 0.05, "variant": "4k"}]},
            {"pricing": [{"billable": "output_image", "unit": "image", "cost_usd": 0.02, "variant": "1k"}, {"billable": "output_image", "unit": "image", "cost_usd": 0.04, "variant": "4k"}]}
        ]});
        let priced = image_price(&item, Some(&endpoints));
        assert_eq!(
            rules_of(&priced.price),
            vec![
                ("images".to_string(), 0.02, 1.0),
                ("usd".to_string(), 1.0, 1.0)
            ]
        );
        assert!(priced.has_4k);

        let token = json!({"endpoints": [{"pricing": [{"billable": "output_image", "unit": "token", "cost_usd": 0.0000016}]}]});
        let priced = image_price(&json!({"id": "acme/img"}), Some(&token));
        let rules = rules_of(&priced.price);
        assert_eq!(rules[0].0, "image_output_tokens");
        assert_eq!(rules[0].2, 1_000_000.0);
        assert!((rules[0].1 - 1.6).abs() < 1e-9);

        let megapixel = json!({"endpoints": [{"pricing": [{"billable": "output_image", "unit": "megapixel", "cost_usd": 0.06}]}]});
        let priced = image_price(&json!({"id": "acme/img"}), Some(&megapixel));
        assert_eq!(
            rules_of(&priced.price)[0],
            ("megapixels".to_string(), 0.06, 1.0)
        );

        let none = image_price(&json!({"id": "acme/img"}), None);
        assert_eq!(
            rules_of(&none.price),
            vec![
                ("calls".to_string(), 0.0, 1.0),
                ("usd".to_string(), 1.0, 1.0)
            ]
        );
    }

    #[test]
    fn video_seconds_rate_covers_sku_shapes() {
        let mischief = json!({"supported_resolutions": ["480p", "720p"], "generate_audio": false, "pricing_skus": {"cents_per_video_output_second_480p": "0.5", "cents_per_video_output_second_720p": "1"}});
        assert_eq!(video_seconds_rate(&mischief), Some(0.005));
        let veo = json!({"supported_resolutions": ["720p", "1080p", "4K"], "generate_audio": true, "pricing_skus": {"duration_seconds_with_audio": "0.40", "duration_seconds_without_audio": "0.20", "duration_seconds_with_audio_4k": "0.60"}});
        assert_eq!(video_seconds_rate(&veo), Some(0.40));
        let mut veo_silent = veo.clone();
        veo_silent["generate_audio"] = json!(false);
        assert_eq!(video_seconds_rate(&veo_silent), Some(0.20));
        let wan = json!({"default_resolution": "1080p", "supported_resolutions": ["480p", "720p", "1080p"], "pricing_skus": {"duration_seconds_480p": "0.05", "duration_seconds_720p": "0.1", "duration_seconds_1080p": "0.2"}});
        assert_eq!(video_seconds_rate(&wan), Some(0.2));
        let seedance = json!({"pricing_skus": {"video_tokens": "0.000007"}});
        assert_eq!(video_seconds_rate(&seedance), None);
        assert_eq!(
            rules_of(&video_price(&seedance).0),
            vec![
                ("calls".to_string(), 0.0, 1.0),
                ("usd".to_string(), 1.0, 1.0)
            ]
        );
        let flux = json!({"supported_resolutions": ["720p", "1080p", "2K", "4K"], "pricing_skus": {"cents_per_second_output_low_720p": "10", "cents_per_second_output_high_720p": "12", "cents_per_second_reference_low_720p": "11"}});
        assert_eq!(video_seconds_rate(&flux), Some(0.1));
        let upscale = json!({"pricing_skus": {"cents_per_megapixel_second_precise": "3.5", "cents_per_megapixel_second_creative": "5"}});
        assert_eq!(video_seconds_rate(&upscale), None);
    }
}
