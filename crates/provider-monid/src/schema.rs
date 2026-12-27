//! Monid inspect input schema flattening and compaction (D293, D296).
//!
//! `POST /v1/inspect` returns `input: {body?, queryParams?, pathParams?, bodyType}` where
//! each location is a JSON Schema. A single-location endpoint is flattened to a top-level
//! object schema; 2–3 locations keep a composite `{body?, queryParams?, pathParams?}`;
//! every schema always carries the runtime controls `max_cost_usd`, `tag`, `wait_ms`.
//! Compaction keeps only the D293 allowlist, removes the pinned `provider`/`endpoint`
//! fields at every object level and truncates `description` to 160 chars. The 16 KiB cap
//! walks the D293 fallback ladder: (1) allowlist + descriptions, (2) drop descriptions,
//! (3) drop default/format/pattern/min*/max*, (4) generic composite schema + tag
//! `schema_unavailable`.

use serde_json::{Map, Value, json};

use crate::catalog::{ENDPOINT_INPUT_SCHEMA, MAX_SCHEMA_BYTES};

/// Upper bound of `wait_ms` on pinned entries (D295): media poll window 290 s.
pub(super) const MAX_WAIT_MS: u64 = 290_000;
const MAX_DESCRIPTION_CHARS: usize = 160;

/// How pinned entry arguments map back into Monid's `input` composite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shape {
    /// Generic composite schema: arguments carry `input: {body?, queryParams?, pathParams?}`.
    Generic,
    SingleBody,
    SingleQuery,
    SinglePath,
    /// 2–3 locations at top level: `{body?, queryParams?, pathParams?}`.
    Multi,
    /// Inspect returned no input locations; only controls are accepted.
    Empty,
}

impl Shape {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Shape::Generic => "generic",
            Shape::SingleBody => "single_body",
            Shape::SingleQuery => "single_query",
            Shape::SinglePath => "single_path",
            Shape::Multi => "multi",
            Shape::Empty => "empty",
        }
    }

    pub(super) fn parse(value: &str) -> Option<Self> {
        match value {
            "generic" => Some(Shape::Generic),
            "single_body" => Some(Shape::SingleBody),
            "single_query" => Some(Shape::SingleQuery),
            "single_path" => Some(Shape::SinglePath),
            "multi" => Some(Shape::Multi),
            "empty" => Some(Shape::Empty),
            _ => None,
        }
    }
}

/// One location key of a Monid `input` composite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Location {
    Body,
    QueryParams,
    PathParams,
}

impl Location {
    pub(super) fn key(self) -> &'static str {
        match self {
            Location::Body => "body",
            Location::QueryParams => "queryParams",
            Location::PathParams => "pathParams",
        }
    }
}

const LOCATIONS: [Location; 3] = [Location::Body, Location::QueryParams, Location::PathParams];

/// Result of compacting one inspect response (`None` schema → generic fallback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompactedSchema {
    pub(super) shape: Shape,
    pub(super) schema: Option<String>,
}

fn controls(media: bool) -> Value {
    let wait_default = if media { 290_000 } else { 55_000 };
    json!({
        "max_cost_usd": {"type": "number", "minimum": 0, "maximum": 1000, "description": "Maximum USD for this run's estimated cost; defaults to the plugin max_cost_usd setting. Monid rejects an estimate above it with MAX_COST_EXCEEDED."},
        "tag": {"type": "string", "description": "Optional label for grouping runs (1-128 printable ASCII, no '#')."},
        "wait_ms": {"type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS, "description": format!("How long to poll a 202 run before returning its runId and status (default {wait_default} for this entry; 0 returns immediately).")},
    })
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    text.chars().take(max).collect()
}

/// Compacts a JSON Schema value at fallback level `level` (1 = full, 2 = no descriptions,
/// 3 = no descriptions/default/format/pattern/min*/max*). Pinned `provider`/`endpoint`
/// properties are removed at every object level.
fn compact_value(value: &Value, level: u8) -> Option<Value> {
    let object = value.as_object()?;
    let mut out = Map::new();
    for (key, item) in object {
        match key.as_str() {
            "type" => {
                if item.is_string() || item.is_array() {
                    out.insert(key.clone(), item.clone());
                }
            }
            "properties" => {
                let props = item.as_object()?;
                let mut kept = Map::new();
                for (name, schema) in props {
                    if name == "provider" || name == "endpoint" {
                        continue;
                    }
                    let Some(compacted) = compact_value(schema, level) else {
                        continue;
                    };
                    kept.insert(name.clone(), compacted);
                }
                out.insert(key.clone(), Value::Object(kept));
            }
            "required" => {
                if let Some(items) = item.as_array() {
                    let kept: Vec<Value> = items
                        .iter()
                        .filter(|name| {
                            name.as_str()
                                .is_some_and(|name| name != "provider" && name != "endpoint")
                        })
                        .cloned()
                        .collect();
                    if !kept.is_empty() {
                        out.insert(key.clone(), Value::Array(kept));
                    }
                }
            }
            "enum" | "const" => {
                out.insert(key.clone(), item.clone());
            }
            "items" => {
                if item.is_array() {
                    let items: Vec<Value> = item
                        .as_array()
                        .expect("array")
                        .iter()
                        .filter_map(|schema| compact_value(schema, level))
                        .collect();
                    out.insert(key.clone(), Value::Array(items));
                } else if let Some(compacted) = compact_value(item, level) {
                    out.insert(key.clone(), compacted);
                }
            }
            "additionalProperties" => {
                if let Some(allowed) = item.as_bool() {
                    out.insert(key.clone(), Value::Bool(allowed));
                } else if let Some(compacted) = compact_value(item, level) {
                    out.insert(key.clone(), compacted);
                }
            }
            "anyOf" | "oneOf" | "allOf" => {
                if let Some(branches) = item.as_array() {
                    let kept: Vec<Value> = branches
                        .iter()
                        .filter_map(|branch| compact_value(branch, level))
                        .collect();
                    if !kept.is_empty() {
                        out.insert(key.clone(), Value::Array(kept));
                    }
                }
            }
            "nullable" => {
                if let Some(allowed) = item.as_bool() {
                    out.insert(key.clone(), Value::Bool(allowed));
                }
            }
            "minimum" | "maximum" | "minLength" | "maxLength" | "minItems" | "maxItems" => {
                if level < 3 && item.is_number() {
                    out.insert(key.clone(), item.clone());
                }
            }
            "default" => {
                if level < 3 {
                    out.insert(key.clone(), item.clone());
                }
            }
            "format" | "pattern" => {
                if level < 3
                    && let Some(text) = item.as_str()
                {
                    out.insert(key.clone(), Value::String(text.to_string()));
                }
            }
            "description" => {
                if level < 2
                    && let Some(text) = item.as_str()
                {
                    out.insert(
                        key.clone(),
                        Value::String(truncate_chars(text, MAX_DESCRIPTION_CHARS)),
                    );
                }
            }
            _ => {}
        }
    }
    Some(Value::Object(out))
}

fn to_compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn with_controls(mut schema: Value, media: bool) -> Option<Value> {
    let object = schema.as_object_mut()?;
    match object.get("type").and_then(Value::as_str) {
        Some("object") | None => {
            if object.get("type").is_none() {
                object.insert("type".to_string(), json!("object"));
            }
        }
        Some(_) => return None,
    }
    let controls = controls(media);
    let controls = controls.as_object().expect("controls object");
    let properties = object
        .entry("properties".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let properties = properties.as_object_mut()?;
    for (name, schema) in controls {
        properties.insert(name.clone(), schema.clone());
    }
    Some(schema)
}

fn locations_of(input: &Map<String, Value>) -> Vec<(Location, Value)> {
    LOCATIONS
        .iter()
        .filter_map(|location| {
            input
                .get(location.key())
                .filter(|value| value.is_object())
                .map(|schema| (*location, schema.clone()))
        })
        .collect()
}

fn build_multi(locations: &[(Location, Value)], media: bool, level: u8) -> Option<Value> {
    let mut properties = Map::new();
    for (location, schema) in locations {
        properties.insert(location.key().to_string(), compact_value(schema, level)?);
    }
    let controls = controls(media);
    for (name, schema) in controls.as_object().expect("controls object") {
        properties.insert(name.clone(), schema.clone());
    }
    Some(json!({
        "type": "object",
        "properties": Value::Object(properties),
        "additionalProperties": false,
    }))
}

/// Compacts and flattens an inspect response's `input` for an entry of kind `media`.
/// Returns `shape` + `schema`; `schema == None` means the 16 KiB ladder degraded to the
/// provider generic schema (`schema_unavailable`).
pub(super) fn compact_inspect(inspect: &Value, media: bool) -> CompactedSchema {
    let Some(input) = inspect.get("input").and_then(Value::as_object) else {
        return CompactedSchema {
            shape: Shape::Generic,
            schema: None,
        };
    };
    let locations = locations_of(input);
    let shape = match locations.as_slice() {
        [] => Shape::Empty,
        [(Location::Body, _)] => Shape::SingleBody,
        [(Location::QueryParams, _)] => Shape::SingleQuery,
        [(Location::PathParams, _)] => Shape::SinglePath,
        _ => Shape::Multi,
    };
    for level in 1..=3u8 {
        let candidate = match shape {
            Shape::Empty => {
                let properties = controls(media).as_object().cloned().unwrap_or_default();
                Some(json!({
                    "type": "object",
                    "properties": Value::Object(properties),
                    "additionalProperties": false,
                }))
            }
            Shape::Multi => build_multi(&locations, media, level),
            _ => locations
                .first()
                .and_then(|(_, schema)| compact_value(schema, level))
                .and_then(|schema| with_controls(schema, media)),
        };
        let Some(candidate) = candidate else {
            continue;
        };
        let encoded = to_compact_json(&candidate);
        if encoded.len() <= MAX_SCHEMA_BYTES {
            return CompactedSchema {
                shape,
                schema: Some(encoded),
            };
        }
    }
    CompactedSchema {
        shape,
        schema: None,
    }
}

/// The generic fallback schema for an entry whose inspect schema is unavailable: the
/// composite `monid_run` schema with a top-level description naming the pinned target.
pub(super) fn unavailable_schema(provider: &str, endpoint: &str) -> String {
    let mut value: Value = serde_json::from_str(ENDPOINT_INPUT_SCHEMA).expect("generic schema");
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "description".to_string(),
            Value::String(format!(
                "Input schema unavailable for Monid {provider} {endpoint}; call monid_inspect for the endpoint schema."
            )),
        );
    }
    to_compact_json(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inspect(input: Value) -> Value {
        json!({"input": input, "method": "POST"})
    }

    #[test]
    fn single_body_location_is_flattened_with_controls() {
        let result = compact_inspect(
            &inspect(json!({
                "body": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "title": "Drop me",
                    "properties": {
                        "provider": {"type": "string"},
                        "query": {"type": "string", "description": "Search text.", "examples": ["x"]},
                        "limit": {"type": "integer", "minimum": 1, "default": 5}
                    },
                    "required": ["provider", "query"],
                    "additionalProperties": false
                },
                "bodyType": "json"
            })),
            false,
        );
        assert_eq!(result.shape, Shape::SingleBody);
        let schema: Value = serde_json::from_str(&result.schema.expect("schema")).expect("json");
        assert_eq!(schema["type"], "object");
        let props = schema["properties"].as_object().expect("props");
        assert!(props.contains_key("query"));
        assert!(props.contains_key("limit"));
        assert!(!props.contains_key("provider"));
        assert!(props.contains_key("max_cost_usd"));
        assert!(props.contains_key("tag"));
        assert!(props.contains_key("wait_ms"));
        assert_eq!(schema["required"], json!(["query"]));
        assert_eq!(props["query"]["description"], "Search text.");
        assert!(props["query"].get("examples").is_none());
        assert!(schema.get("title").is_none());
        assert!(schema.get("$schema").is_none());
    }

    #[test]
    fn query_and_path_single_locations_keep_their_shape() {
        let query = compact_inspect(
            &inspect(
                json!({"queryParams": {"type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]}, "bodyType": "json"}),
            ),
            false,
        );
        assert_eq!(query.shape, Shape::SingleQuery);
        let schema: Value = serde_json::from_str(&query.schema.expect("schema")).expect("json");
        assert_eq!(schema["properties"]["q"]["type"], "string");
        assert_eq!(schema["required"], json!(["q"]));

        let path = compact_inspect(
            &inspect(
                json!({"pathParams": {"type": "object", "properties": {"id": {"type": "string"}}}}),
            ),
            true,
        );
        assert_eq!(path.shape, Shape::SinglePath);
        let schema: Value = serde_json::from_str(&path.schema.expect("schema")).expect("json");
        assert_eq!(schema["properties"]["id"]["type"], "string");
        assert_eq!(
            schema["properties"]["wait_ms"]["maximum"],
            json!(MAX_WAIT_MS)
        );
        assert!(
            schema["properties"]["wait_ms"]["description"]
                .as_str()
                .expect("description")
                .contains("290000")
        );
    }

    #[test]
    fn multiple_locations_keep_the_composite_shape() {
        let result = compact_inspect(
            &inspect(json!({
                "body": {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]},
                "queryParams": {"type": "object", "properties": {"page": {"type": "integer"}}},
                "bodyType": "json"
            })),
            false,
        );
        assert_eq!(result.shape, Shape::Multi);
        let schema: Value = serde_json::from_str(&result.schema.expect("schema")).expect("json");
        let props = schema["properties"].as_object().expect("props");
        assert!(props.contains_key("body"));
        assert!(props.contains_key("queryParams"));
        assert!(!props.contains_key("pathParams"));
        assert!(props.contains_key("max_cost_usd"));
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(props["body"]["properties"]["a"]["type"], "string");
    }

    #[test]
    fn empty_input_is_controls_only() {
        let result = compact_inspect(&inspect(json!({})), true);
        assert_eq!(result.shape, Shape::Empty);
        let schema: Value = serde_json::from_str(&result.schema.expect("schema")).expect("json");
        let props = schema["properties"].as_object().expect("props");
        assert_eq!(props.len(), 3);
        assert!(props.contains_key("max_cost_usd"));
    }

    #[test]
    fn descriptions_truncate_at_160_scalars_and_allowlist_drops_x_fields() {
        let long = "é".repeat(300);
        let result = compact_inspect(
            &inspect(json!({"body": {"type": "object", "properties": {
                "text": {"type": "string", "description": long, "x-custom": 1, "readOnly": true, "deprecated": true}
            }}})),
            false,
        );
        let schema: Value = serde_json::from_str(&result.schema.expect("schema")).expect("json");
        let text = &schema["properties"]["text"];
        assert_eq!(
            text["description"].as_str().expect("desc").chars().count(),
            160
        );
        assert!(text.get("x-custom").is_none());
        assert!(text.get("readOnly").is_none());
        assert!(text.get("deprecated").is_none());
    }

    #[test]
    fn pinned_fields_are_removed_inside_nested_objects_and_anyof() {
        let result = compact_inspect(
            &inspect(json!({"body": {"type": "object", "properties": {
                "nested": {"type": "object", "properties": {"endpoint": {"type": "string"}, "keep": {"type": "string"}}, "required": ["endpoint", "keep"]},
                "choice": {"anyOf": [{"type": "object", "properties": {"provider": {"type": "string"}}}, {"type": "string"}]}
            }}})),
            false,
        );
        let schema: Value = serde_json::from_str(&result.schema.expect("schema")).expect("json");
        let nested = &schema["properties"]["nested"];
        assert!(
            !nested["properties"]
                .as_object()
                .expect("props")
                .contains_key("endpoint")
        );
        assert_eq!(nested["required"], json!(["keep"]));
        let choice = &schema["properties"]["choice"]["anyOf"][0];
        assert!(
            !choice["properties"]
                .as_object()
                .expect("props")
                .contains_key("provider")
        );
        assert_eq!(choice["type"], "object");
    }

    #[test]
    fn cap_ladder_drops_descriptions_then_metadata_then_falls_back_to_generic() {
        // Many long descriptions push the level-1 schema past 16 KiB; level 2 (no
        // descriptions) fits.
        let big = "d".repeat(150);
        let mut described = Map::new();
        for i in 0..120 {
            described.insert(
                format!("field_{i:03}"),
                json!({"type": "string", "description": big}),
            );
        }
        let result = compact_inspect(
            &inspect(json!({"body": {"type": "object", "properties": described}})),
            false,
        );
        assert!(result.shape == Shape::SingleBody);
        let encoded = result.schema.expect("schema");
        assert!(encoded.len() <= MAX_SCHEMA_BYTES);
        let schema: Value = serde_json::from_str(&encoded).expect("json");
        assert!(
            schema["properties"]["field_000"]
                .get("description")
                .is_none()
        );

        // Many metadata-heavy properties force level 3 (default/format/min/max dropped).
        let mut metadata = Map::new();
        for i in 0..300 {
            metadata.insert(
                format!("num_{i:03}"),
                json!({"type": "integer", "default": 1234567890 + i, "minimum": -999999, "maximum": 999999999, "format": "int64"}),
            );
        }
        let result = compact_inspect(
            &inspect(json!({"body": {"type": "object", "properties": metadata}})),
            false,
        );
        assert_eq!(result.shape, Shape::SingleBody);
        let encoded = result.schema.expect("schema");
        assert!(encoded.len() <= MAX_SCHEMA_BYTES);
        let schema: Value = serde_json::from_str(&encoded).expect("json");
        assert!(schema["properties"]["num_000"].get("default").is_none());
        assert!(schema["properties"]["num_000"].get("format").is_none());
        assert!(schema["properties"]["num_000"].get("minimum").is_none());
        assert_eq!(schema["properties"]["num_000"]["type"], "integer");

        // Uncompressible schema (many distinct properties) still > 16 KiB after level 3.
        let mut properties = Map::new();
        for i in 0..600 {
            properties.insert(
                format!("field_{i:04}"),
                json!({"type": "string", "enum": [format!("v{i:04}")]}),
            );
        }
        let result = compact_inspect(
            &inspect(json!({"body": {"type": "object", "properties": properties}})),
            false,
        );
        assert_eq!(result.shape, Shape::SingleBody);
        assert!(result.schema.is_none());

        let generic = unavailable_schema("litescrape", "/greenhouse/jobs");
        assert!(generic.len() <= MAX_SCHEMA_BYTES);
        let value: Value = serde_json::from_str(&generic).expect("generic json");
        assert_eq!(value["type"], "object");
        assert!(
            value["description"]
                .as_str()
                .expect("desc")
                .contains("litescrape /greenhouse/jobs")
        );
        assert!(value["properties"]["input"].is_object());
    }

    #[test]
    fn non_object_location_schema_is_unavailable() {
        let result = compact_inspect(&inspect(json!({"body": {"type": "string"}})), false);
        assert!(result.schema.is_none());
    }
}
