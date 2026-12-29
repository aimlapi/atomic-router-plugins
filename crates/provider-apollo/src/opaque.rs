//! Opaque `tool` entries for Apollo: the pinned `apollo_<operation>` entries from the
//! synced OpenAPI catalog (no static entries).

use std::collections::BTreeSet;

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Map, Value, json};

use crate::{
    CallResult, Invocation, OPAQUE_REQUEST_SCHEMA, OPAQUE_RESPONSE_SCHEMA, ProviderError,
    Transport, catalog, json_bytes, parse_envelope, percent_encode, provider_error, text_block,
    truncate,
};

/// No static entries: the whole Apollo API surface comes from the synced OpenAPI catalog
/// (`apollo_<operation>` entries in the `/data/catalog.json` snapshot).
pub(crate) fn entries() -> Vec<Entry> {
    Vec::new()
}

struct Outcome {
    content: Vec<Value>,
}

fn opaque_bytes(outcome: &Outcome) -> Result<Vec<u8>, ProviderError> {
    let mut measures = Map::new();
    measures.insert("calls".to_string(), json!(1));
    let out = json!({
        "schema": OPAQUE_RESPONSE_SCHEMA,
        "content": outcome.content,
        "is_error": false,
        "usage": {"measures": Value::Object(measures)},
    });
    json_bytes(&out)
}

fn opaque_call(call: &Invocation) -> Result<(Map<String, Value>, String), ProviderError> {
    let request = parse_envelope(&call.payload, OPAQUE_REQUEST_SCHEMA, "opaque")?;
    let args = match request.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(object)) => object.clone(),
        Some(_) => {
            return Err(provider_error(
                400,
                "invalid_request",
                "opaque payload arguments must be a JSON object",
            ));
        }
    };
    let entry = call
        .entry
        .as_deref()
        .filter(|entry| !entry.is_empty())
        .ok_or_else(|| provider_error(400, "invalid_request", "opaque invocation has no entry"))?
        .to_string();
    Ok((args, entry))
}

fn base_headers(api_key: &str) -> Vec<(String, String)> {
    vec![
        ("x-api-key".to_string(), api_key.to_string()),
        ("accept".to_string(), "application/json".to_string()),
    ]
}

fn scalar(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn push_query(query: &mut Vec<(String, String)>, key: &str, value: &Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                query.push((key.to_string(), scalar(item)));
            }
        }
        other => query.push((key.to_string(), scalar(other))),
    }
}

fn encode_query(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn build_request(
    runtime: &catalog::Runtime,
    args: &Map<String, Value>,
    api_key: &str,
    base_url: &str,
) -> Result<host_api::HttpRequest, ProviderError> {
    let mut path = runtime.path.clone();
    let mut used: BTreeSet<String> = BTreeSet::new();
    for param in &runtime.path_params {
        let Some(value) = args.get(param) else {
            return Err(provider_error(
                400,
                "invalid_request",
                format!("`{param}` path parameter is required"),
            ));
        };
        path = path.replace(&format!("{{{param}}}"), &percent_encode(&scalar(value)));
        used.insert(param.clone());
    }
    let mut query: Vec<(String, String)> = Vec::new();
    let mut body = Map::new();
    for (key, value) in args {
        if used.contains(key) || value.is_null() {
            continue;
        }
        if runtime.query_params.iter().any(|name| name == key) {
            push_query(&mut query, key, value);
        } else if runtime.has_body {
            body.insert(key.clone(), value.clone());
        } else {
            push_query(&mut query, key, value);
        }
    }
    let mut url = format!("{base_url}{path}");
    if !query.is_empty() {
        url.push('?');
        url.push_str(&encode_query(&query));
    }
    let mut headers = base_headers(api_key);
    let method_needs_body = matches!(runtime.method.as_str(), "POST" | "PUT" | "PATCH");
    let mut bytes = None;
    if runtime.has_body || !body.is_empty() || method_needs_body {
        headers.push(("content-type".to_string(), "application/json".to_string()));
        bytes = Some(serde_json::to_vec(&Value::Object(body)).map_err(|error| {
            provider_error(400, "invalid_request", format!("serialize body: {error}"))
        })?);
    }
    Ok(host_api::HttpRequest {
        method: runtime.method.clone(),
        url,
        headers,
        body: bytes,
    })
}

pub(crate) async fn opaque_with<T: Transport>(
    transport: &mut T,
    call: &Invocation,
    api_key: &str,
    base_url: &str,
) -> Result<CallResult, ProviderError> {
    let (args, entry) = opaque_call(call)?;
    let runtime = catalog::runtime_for(&entry).ok_or_else(|| {
        provider_error(
            400,
            "invalid_request",
            format!("unknown opaque entry `{entry}`"),
        )
    })?;
    let request = build_request(&runtime, &args, api_key, base_url)?;
    let response = transport.fetch(request)?;
    let value: Value = serde_json::from_slice(&response.body)
        .unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(&response.body).to_string()}));
    if response.status >= 400 {
        let code = value
            .get("error_code")
            .and_then(Value::as_str)
            .or_else(|| value.get("code").and_then(Value::as_str))
            .unwrap_or("upstream_error")
            .to_string();
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| value.get("error").and_then(Value::as_str))
            .map(str::to_string)
            .unwrap_or_else(|| truncate(&value.to_string(), 512));
        return Err(provider_error(response.status, &code, message));
    }
    let outcome = Outcome {
        content: vec![text_block(&value)],
    };
    Ok(CallResult::Complete(opaque_bytes(&outcome)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_encoding_handles_arrays() {
        let mut query = Vec::new();
        push_query(&mut query, "person_titles[]", &json!(["a", "b"]));
        assert_eq!(
            encode_query(&query),
            "person_titles%5B%5D=a&person_titles%5B%5D=b"
        );
    }
}
