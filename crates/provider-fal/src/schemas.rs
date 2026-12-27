//! fal endpoint input schema extraction and compaction (D293).
//!
//! The expanded catalog (`GET /v1/models?limit=10&expand=openapi-3.0`) carries each
//! endpoint's Queue OpenAPI document. The input schema is
//! `openapi.paths["/<endpoint_id>"].post.requestBody.content["application/json"].schema`
//! with `$ref`s inlined from `components.schemas`, the pinned `endpoint_id` field removed
//! and the result compacted to the D293 keyword allowlist (descriptions truncated to 160
//! scalar values, 16 KiB cap with the fallback ladder).

use serde_json::{Map, Value};

/// Host per-entry input schema cap (D293/D297).
pub(crate) const MAX_INPUT_SCHEMA_BYTES: usize = 16 * 1024;
/// Descriptions are truncated to this many Unicode scalar values (D293).
pub(crate) const MAX_SCHEMA_DESCRIPTION_CHARS: usize = 160;
/// Pinned target field removed from every object level (D293).
const PINNED_FIELD: &str = "endpoint_id";

/// Allowed JSON Schema keywords after compaction (D293).
fn keyword_allowed(keyword: &str) -> bool {
    matches!(
        keyword,
        "type"
            | "properties"
            | "required"
            | "enum"
            | "items"
            | "additionalProperties"
            | "minimum"
            | "maximum"
            | "minLength"
            | "maxLength"
            | "minItems"
            | "maxItems"
            | "default"
            | "anyOf"
            | "oneOf"
            | "allOf"
            | "const"
            | "nullable"
            | "format"
            | "pattern"
            | "description"
    )
}

/// Step 3 of the D293 ladder drops these keywords on top of `description`.
fn minimal_keyword_allowed(keyword: &str) -> bool {
    matches!(
        keyword,
        "type"
            | "properties"
            | "required"
            | "enum"
            | "items"
            | "additionalProperties"
            | "anyOf"
            | "oneOf"
            | "allOf"
            | "const"
    )
}

/// Compaction mode: 0 = descriptions ≤160 chars; 1 = drop descriptions; 2 = structural
/// keywords only (D293 ladder steps 1–3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompactionMode {
    WithDescriptions,
    NoDescriptions,
    Minimal,
}

/// The outcome of extracting one endpoint's input schema from its expanded OpenAPI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SchemaExtraction {
    /// A compacted input schema (≤16 KiB) ready for `manifest.input_schema`.
    Schema(String),
    /// The endpoint has an OpenAPI document but no POST request body (7 realtime endpoints):
    /// generic schema + `realtime` + `schema_unavailable`.
    NoPost,
    /// `openapi.error` or a malformed document: generic schema + `schema_unavailable`.
    Unavailable,
    /// The compaction ladder could not fit 16 KiB: generic schema + `schema_unavailable`.
    Oversize,
    /// A `$ref` could not be resolved: generic schema + `schema_unavailable`.
    UnresolvedRef,
}

/// The provider generic object input schema naming the pinned endpoint (D293 step 4).
pub(crate) fn generic_input_schema(endpoint_id: &str) -> String {
    let mut object = Map::new();
    object.insert("type".to_string(), Value::String("object".to_string()));
    object.insert("additionalProperties".to_string(), Value::Bool(true));
    object.insert(
        "description".to_string(),
        Value::String(format!(
            "Generic object input for fal endpoint {endpoint_id}; call fal_schema with this endpoint_id for the raw Queue OpenAPI schema."
        )),
    );
    Value::Object(object).to_string()
}

/// Extracts the compacted input schema from an expanded model's `openapi` document.
pub(crate) fn extract_input_schema(endpoint_id: &str, openapi: &Value) -> SchemaExtraction {
    let Some(document) = openapi.as_object() else {
        return SchemaExtraction::Unavailable;
    };
    if document.get("error").is_some_and(|error| !error.is_null()) {
        return SchemaExtraction::Unavailable;
    }
    let empty = Map::new();
    let paths = document
        .get("paths")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let path = format!("/{endpoint_id}");
    let Some(post) = paths
        .get(&path)
        .and_then(Value::as_object)
        .and_then(|item| item.get("post"))
        .and_then(Value::as_object)
    else {
        return SchemaExtraction::NoPost;
    };
    let Some(schema) = post
        .get("requestBody")
        .and_then(Value::as_object)
        .and_then(|body| body.get("content"))
        .and_then(Value::as_object)
        .and_then(|content| content.get("application/json"))
        .and_then(Value::as_object)
        .and_then(|media| media.get("schema"))
    else {
        return SchemaExtraction::NoPost;
    };
    let components = document
        .get("components")
        .and_then(Value::as_object)
        .and_then(|components| components.get("schemas"))
        .and_then(Value::as_object);
    let mut stack: Vec<String> = Vec::new();
    let inlined = match inline_refs(schema, components, &mut stack) {
        Ok(value) => value,
        Err(()) => return SchemaExtraction::UnresolvedRef,
    };
    let stripped = strip_pinned_field(&inlined);
    let Some(mut root) = stripped.as_object().cloned() else {
        return SchemaExtraction::Unavailable;
    };
    if !root.contains_key("type") && root.contains_key("properties") {
        root.insert("type".to_string(), Value::String("object".to_string()));
    }
    if root.get("type").and_then(Value::as_str) != Some("object") {
        return SchemaExtraction::Unavailable;
    }
    let root_value = Value::Object(root);
    for mode in [
        CompactionMode::WithDescriptions,
        CompactionMode::NoDescriptions,
        CompactionMode::Minimal,
    ] {
        let compacted = compact_schema(&root_value, mode);
        if let Ok(text) = serde_json::to_string(&compacted)
            && text.len() <= MAX_INPUT_SCHEMA_BYTES
        {
            return SchemaExtraction::Schema(text);
        }
    }
    SchemaExtraction::Oversize
}

/// Resolves every `$ref` against `components.schemas`. An unresolvable ref is an error; a
/// recursive ref is replaced by a permissive object schema.
fn inline_refs(
    node: &Value,
    components: Option<&Map<String, Value>>,
    stack: &mut Vec<String>,
) -> Result<Value, ()> {
    match node {
        Value::Object(object) => {
            if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
                let name = reference.strip_prefix("#/components/schemas/").ok_or(())?;
                let target = components.and_then(|schemas| schemas.get(name)).ok_or(())?;
                if stack.iter().any(|seen| seen == name) {
                    return Ok(serde_json::json!({
                        "type": "object",
                        "additionalProperties": true
                    }));
                }
                stack.push(name.to_string());
                let resolved = inline_refs(target, components, stack);
                stack.pop();
                let mut resolved = resolved?;
                // OpenAPI 3.1 allows sibling keywords next to `$ref`; they override.
                let siblings: Vec<(&String, &Value)> = object
                    .iter()
                    .filter(|(key, _)| key.as_str() != "$ref")
                    .collect();
                if !siblings.is_empty()
                    && let Some(resolved_object) = resolved.as_object_mut()
                {
                    for (key, value) in siblings {
                        resolved_object.insert(key.clone(), inline_refs(value, components, stack)?);
                    }
                }
                return Ok(resolved);
            }
            let mut out = Map::new();
            for (key, value) in object {
                out.insert(key.clone(), inline_refs(value, components, stack)?);
            }
            Ok(Value::Object(out))
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(inline_refs(item, components, stack)?);
            }
            Ok(Value::Array(out))
        }
        other => Ok(other.clone()),
    }
}

/// Removes the pinned target field (`endpoint_id`) from every `properties` object and
/// every `required` array, recursively (D293).
fn strip_pinned_field(node: &Value) -> Value {
    match node {
        Value::Object(object) => {
            let mut out = Map::new();
            for (key, value) in object {
                match (key.as_str(), value) {
                    ("properties", Value::Object(properties)) => {
                        let mut filtered = Map::new();
                        for (name, schema) in properties {
                            if name != PINNED_FIELD {
                                filtered.insert(name.clone(), strip_pinned_field(schema));
                            }
                        }
                        out.insert(key.clone(), Value::Object(filtered));
                    }
                    ("required", Value::Array(items)) => {
                        let filtered: Vec<Value> = items
                            .iter()
                            .filter(|item| item.as_str() != Some(PINNED_FIELD))
                            .map(strip_pinned_field)
                            .collect();
                        out.insert(key.clone(), Value::Array(filtered));
                    }
                    _ => {
                        out.insert(key.clone(), strip_pinned_field(value));
                    }
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(strip_pinned_field).collect()),
        other => other.clone(),
    }
}

/// Compacts a schema to the D293 allowlist at the given ladder step.
pub(crate) fn compact_schema(node: &Value, mode: CompactionMode) -> Value {
    let Value::Object(object) = node else {
        return node.clone();
    };
    let mut out = Map::new();
    for (key, value) in object {
        if !keyword_allowed(key) {
            continue;
        }
        if mode == CompactionMode::Minimal && !minimal_keyword_allowed(key) {
            continue;
        }
        if key == "description" {
            if mode != CompactionMode::WithDescriptions {
                continue;
            }
            if let Some(text) = value.as_str() {
                let truncated: String = text.chars().take(MAX_SCHEMA_DESCRIPTION_CHARS).collect();
                out.insert(key.clone(), Value::String(truncated));
            }
            continue;
        }
        let compacted = match (key.as_str(), value) {
            ("properties", Value::Object(properties)) => {
                let mut mapped = Map::new();
                for (name, child) in properties {
                    mapped.insert(name.clone(), compact_schema(child, mode));
                }
                Value::Object(mapped)
            }
            ("anyOf" | "oneOf" | "allOf", Value::Array(items)) => Value::Array(
                items
                    .iter()
                    .map(|item| compact_schema(item, mode))
                    .collect(),
            ),
            ("items" | "additionalProperties", Value::Object(_)) => compact_schema(value, mode),
            _ => value.clone(),
        };
        out.insert(key.clone(), compacted);
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn extraction(value: &Value) -> SchemaExtraction {
        extract_input_schema("acme/model", value)
    }

    #[test]
    fn inlines_refs_strips_pinned_field_and_allowlists_keywords() {
        let document = json!({
            "paths": {
                "/acme/model": {
                    "post": {
                        "requestBody": {
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/Input"}
                                }
                            }
                        }
                    }
                }
            },
            "components": {
                "schemas": {
                    "Input": {
                        "type": "object",
                        "title": "Input",
                        "x-fal-order-properties": ["prompt"],
                        "required": ["prompt", "endpoint_id"],
                        "properties": {
                            "prompt": {
                                "type": "string",
                                "title": "Prompt",
                                "description": "x".repeat(300),
                                "examples": ["hi"]
                            },
                            "endpoint_id": {"type": "string"},
                            "nested": {"$ref": "#/components/schemas/Nested"}
                        }
                    },
                    "Nested": {
                        "type": "object",
                        "required": ["endpoint_id", "width"],
                        "properties": {
                            "endpoint_id": {"type": "string"},
                            "width": {"type": "integer", "minimum": 1, "maximum": 10}
                        }
                    }
                }
            }
        });
        let SchemaExtraction::Schema(text) = extraction(&document) else {
            panic!("expected schema, got {:?}", extraction(&document));
        };
        assert!(text.len() <= MAX_INPUT_SCHEMA_BYTES);
        let schema: Value = serde_json::from_str(&text).expect("schema JSON");
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], json!(["prompt"]));
        assert!(schema["properties"].get("endpoint_id").is_none());
        assert_eq!(schema["properties"]["prompt"]["type"], "string");
        assert!(
            schema["properties"]["prompt"]["description"]
                .as_str()
                .expect("description")
                .chars()
                .count()
                == 160
        );
        assert!(schema["properties"]["prompt"].get("title").is_none());
        assert!(schema["properties"]["prompt"].get("examples").is_none());
        assert!(schema.get("title").is_none());
        assert!(schema.get("x-fal-order-properties").is_none());
        let nested = &schema["properties"]["nested"];
        assert_eq!(nested["required"], json!(["width"]));
        assert!(nested["properties"].get("endpoint_id").is_none());
        assert_eq!(nested["properties"]["width"]["minimum"], 1);
    }

    #[test]
    fn classifies_openapi_errors_missing_post_unresolved_refs_and_non_objects() {
        assert_eq!(
            extraction(&json!({"error": {"code": "expansion_failed"}})),
            SchemaExtraction::Unavailable
        );
        assert_eq!(extraction(&json!({"paths": {}})), SchemaExtraction::NoPost);
        assert_eq!(
            extraction(&json!({
                "paths": {"/acme/model": {"post": {"responses": {}}}}
            })),
            SchemaExtraction::NoPost
        );
        assert_eq!(
            extraction(&json!({
                "paths": {"/acme/model": {"post": {"requestBody": {"content": {
                    "application/json": {"schema": {"$ref": "#/components/schemas/Missing"}}
                }}}}}
            })),
            SchemaExtraction::UnresolvedRef
        );
        assert_eq!(
            extraction(&json!({
                "paths": {"/acme/model": {"post": {"requestBody": {"content": {
                    "application/json": {"schema": {"type": "array"}}
                }}}}}
            })),
            SchemaExtraction::Unavailable
        );
        assert_eq!(extraction(&json!(null)), SchemaExtraction::Unavailable);
    }

    #[test]
    fn recursive_refs_become_permissive_objects() {
        let document = json!({
            "paths": {"/acme/model": {"post": {"requestBody": {"content": {
                "application/json": {"schema": {"$ref": "#/components/schemas/Node"}}
            }}}}},
            "components": {"schemas": {"Node": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "children": {
                        "type": "array",
                        "items": {"$ref": "#/components/schemas/Node"}
                    }
                }
            }}}
        });
        let SchemaExtraction::Schema(text) = extraction(&document) else {
            panic!("expected schema");
        };
        let schema: Value = serde_json::from_str(&text).expect("schema");
        assert_eq!(
            schema["properties"]["children"]["items"],
            json!({"type": "object", "additionalProperties": true})
        );
    }

    #[test]
    fn fallback_ladder_drops_descriptions_then_constraints_then_generic() {
        let tail = "y".repeat(200);
        let mut properties = Map::new();
        for index in 0..70 {
            properties.insert(
                format!("field_{index}"),
                json!({
                    "type": "string",
                    "description": tail.clone(),
                    "default": "a-default-value-that-is-fairly-long",
                    "minLength": 0,
                    "maxLength": 100,
                    "pattern": "^[a-z]+$"
                }),
            );
        }
        let schema = json!({
            "type": "object",
            "description": tail.clone(),
            "properties": properties
        });
        let with_desc = compact_schema(&schema, CompactionMode::WithDescriptions);
        let no_desc = compact_schema(&schema, CompactionMode::NoDescriptions);
        let minimal = compact_schema(&schema, CompactionMode::Minimal);
        let size = |value: &Value| serde_json::to_string(value).expect("json").len();
        assert!(size(&with_desc) > MAX_INPUT_SCHEMA_BYTES);
        assert!(size(&no_desc) < size(&with_desc));
        assert!(size(&minimal) < size(&no_desc));
        assert!(
            no_desc["properties"]["field_0"]
                .get("description")
                .is_none()
        );
        assert_eq!(
            no_desc["properties"]["field_0"]["default"],
            "a-default-value-that-is-fairly-long"
        );
        assert!(minimal["properties"]["field_0"].get("default").is_none());
        assert!(minimal["properties"]["field_0"].get("pattern").is_none());
        assert_eq!(minimal["properties"]["field_0"]["minLength"], Value::Null);

        // Step 2 (no descriptions) fits the synthetic schema.
        let document = json!({
            "paths": {"/acme/model": {"post": {"requestBody": {"content": {
                "application/json": {"schema": schema.clone()}
            }}}}}
        });
        let SchemaExtraction::Schema(text) = extraction(&document) else {
            panic!("expected schema");
        };
        assert!(text.len() <= MAX_INPUT_SCHEMA_BYTES);
        let emitted: Value = serde_json::from_str(&text).expect("schema");
        assert!(
            emitted["properties"]["field_0"]
                .get("description")
                .is_none()
        );
    }

    #[test]
    fn oversized_schema_after_the_ladder_is_oversize_and_generic_names_endpoint() {
        let mut properties = Map::new();
        for index in 0..400 {
            properties.insert(
                format!("field_{index}"),
                json!({
                    "type": "string",
                    "enum": (0..20).map(|n| format!("value-{n}-{index}")).collect::<Vec<_>>(),
                    "description": "z".repeat(200),
                    "minimum": 1,
                    "maximum": 10
                }),
            );
        }
        let document = json!({
            "paths": {"/acme/model": {"post": {"requestBody": {"content": {
                "application/json": {"schema": {"type": "object", "properties": properties}}
            }}}}}
        });
        assert_eq!(extraction(&document), SchemaExtraction::Oversize);

        let generic = generic_input_schema("acme/model");
        let value: Value = serde_json::from_str(&generic).expect("generic JSON");
        assert_eq!(value["type"], "object");
        assert_eq!(value["additionalProperties"], true);
        assert!(
            value["description"]
                .as_str()
                .expect("description")
                .contains("acme/model")
        );
        assert!(generic.len() <= MAX_INPUT_SCHEMA_BYTES);
    }
}
