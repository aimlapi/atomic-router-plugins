//! `surface = embedding` for Monid's 9 embedding model rows (D290, D306).
//!
//! The snapshot's 3 embedding endpoints (`perplexity /embeddings`, `perplexity
//! /contextualized-embeddings`, `octen /embedding`) expose a `model` selector whose
//! variants become `Model` rows (`declared_name` = the variant model id, price
//! `input_tokens` + `usd`). An `atomic-router.embedding.request/v1` call runs
//! `POST /v1/run` with `input.body = {model, input, …}` pinned to the model's endpoint,
//! polls the run (2 s → 10 s backoff, 25 s budget inside `embedding_ms` 30 s) and
//! normalises the output to `atomic-router.embedding.response/v1`:
//!
//! - octen: `output.data.results[].embedding` float arrays, `output.meta.usage.input_tokens`.
//! - perplexity `/embeddings`: `output.data[].embedding` base64 signed-int8 bytes (1024
//!   dims; decoded to floats by `/127`, scale-invariant for cosine), `output.usage.prompt_tokens`.
//! - perplexity `/contextualized-embeddings`: `output.data[].data[].embedding` (one vector
//!   per chunk, in order), `output.usage.prompt_tokens`.

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Map, Value, json};

use crate::catalog;
use crate::opaque::{
    RunDefaults, RunReply, api_base, classify_run_value, get_request, json_post_request,
    next_delay, parse_poll_response, parse_run_or_error, round_cost, run_cost_usd, run_is_error,
    run_poll_url, sleep_ms,
};
use crate::{ProviderError, provider_error};

const EMBEDDING_REQUEST_SCHEMA: &str = "atomic-router.embedding.request/v1";
const EMBEDDING_RESPONSE_SCHEMA: &str = "atomic-router.embedding.response/v1";
/// Poll window inside the host `embedding_ms` 30 s deadline (5 s safety margin).
const EMBEDDING_WAIT_MS: u64 = 25_000;
const POLL_START_MS: u64 = 2_000;
const POLL_MAX_MS: u64 = 10_000;
/// Perplexity int8 embedding vectors are quantised by 127, so `/127` is unit-scale and
/// cosine-invariant.
const INT8_SCALE: f64 = 127.0;

pub(super) async fn embedding(
    call: &Invocation,
    api_key: &str,
    base_url: &str,
    defaults: &RunDefaults,
) -> Result<CallResult, ProviderError> {
    let request = crate::parse_envelope(&call.payload, EMBEDDING_REQUEST_SCHEMA, "embedding")?;
    let model = call
        .model
        .as_deref()
        .filter(|model| !model.is_empty())
        .ok_or_else(|| provider_error(400, "invalid_request", "embedding invocation has no model"))?
        .to_string();
    let Some((provider, endpoint)) = catalog::embedding_target(&model) else {
        return Err(provider_error(
            400,
            "invalid_request",
            format!("unknown Monid embedding model `{model}`"),
        ));
    };
    let input = normalized_input(&request)?;
    let dimensions = request.get("dimensions").filter(|value| !value.is_null());
    let extensions = request.get("extensions").and_then(Value::as_object);
    let endpoint_body = build_endpoint_body(&model, &endpoint, &input, dimensions, extensions)?;
    let mut body = Map::new();
    body.insert("provider".to_string(), json!(provider));
    body.insert("endpoint".to_string(), json!(endpoint));
    body.insert(
        "input".to_string(),
        json!({"body": endpoint_body, "bodyType": "json"}),
    );
    body.insert(
        "maxCost".to_string(),
        json!(round_cost(defaults.max_cost_usd)),
    );
    if let Some(tag) = &defaults.tag {
        body.insert("tag".to_string(), json!(tag));
    }
    let request = json_post_request(
        format!("{}/v1/run", api_base(base_url)),
        api_key,
        &Value::Object(body),
    )?;
    let started = host_api::now_ms();
    let response = crate::http_fetch(request)?;
    let mut last = parse_run_or_error(&response)?;
    match classify_run_value(&last)? {
        RunReply::Terminal(value) => return complete_embedding(value),
        RunReply::Pending(value) => last = value,
    }
    let run_id = last
        .get("runId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if run_id.is_empty() {
        return Err(provider_error(
            502,
            "upstream_error",
            "Monid embedding run response has no runId",
        ));
    }
    let mut delay = POLL_START_MS;
    loop {
        let elapsed = host_api::now_ms().saturating_sub(started);
        if elapsed >= EMBEDDING_WAIT_MS {
            let status = last
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending");
            return Err(provider_error(
                504,
                "upstream_timeout",
                format!(
                    "Monid embedding run {run_id} is still {status}; read it with monid_run_get (run_id `{run_id}`)"
                ),
            ));
        }
        let remaining = EMBEDDING_WAIT_MS - elapsed;
        sleep_ms(delay.min(remaining)).await;
        let poll = crate::http_fetch(get_request(run_poll_url(base_url, &run_id), api_key))?;
        last = parse_poll_response(&poll)?;
        match classify_run_value(&last)? {
            RunReply::Terminal(value) => return complete_embedding(value),
            RunReply::Pending(value) => {
                last = value;
                delay = next_delay(delay, POLL_MAX_MS);
            }
        }
    }
}

fn normalized_input(request: &Map<String, Value>) -> Result<Value, ProviderError> {
    match request.get("input") {
        Some(Value::String(text)) => Ok(json!([text])),
        Some(Value::Array(items)) if !items.is_empty() => {
            for item in items {
                let valid = match item {
                    Value::String(text) => !text.is_empty(),
                    Value::Array(chunks) => !chunks.is_empty(),
                    _ => false,
                };
                if !valid {
                    return Err(provider_error(
                        400,
                        "invalid_request",
                        "embedding `input` items must be non-empty strings or non-empty string arrays",
                    ));
                }
            }
            Ok(Value::Array(items.clone()))
        }
        Some(Value::Array(_)) => Err(provider_error(
            400,
            "invalid_request",
            "embedding `input` must not be empty",
        )),
        _ => Err(provider_error(
            400,
            "invalid_request",
            "embedding payload has no `input` string or array",
        )),
    }
}

fn build_endpoint_body(
    model: &str,
    endpoint: &str,
    input: &Value,
    dimensions: Option<&Value>,
    extensions: Option<&Map<String, Value>>,
) -> Result<Value, ProviderError> {
    let mut body = Map::new();
    body.insert("model".to_string(), json!(model));
    let input = if endpoint == "/contextualized-embeddings" {
        // One document = an array of its chunk texts; a top-level string array becomes
        // one single-chunk document per item.
        match input {
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| {
                        if item.is_string() {
                            json!([item])
                        } else {
                            item.clone()
                        }
                    })
                    .collect(),
            ),
            other => other.clone(),
        }
    } else {
        input.clone()
    };
    body.insert("input".to_string(), input);
    match endpoint {
        "/embedding" => {
            if let Some(dimension) = dimensions {
                body.insert("dimension".to_string(), dimension.clone());
            }
        }
        _ => {
            if let Some(dimensions) = dimensions {
                body.insert("dimensions".to_string(), dimensions.clone());
            }
        }
    }
    let input_type = extensions
        .and_then(|extensions| extensions.get("input_type"))
        .filter(|value| value.is_string())
        .cloned();
    match endpoint {
        "/embeddings" => {
            if let Some(input_type) = input_type {
                body.insert("input_type".to_string(), input_type);
            } else if model.starts_with("pplx-embed-v2-") {
                // The v2 Perplexity models require input_type; `query` is the neutral
                // default (clients pass extensions.input_type for documents).
                body.insert("input_type".to_string(), json!("query"));
            }
            body.insert("encoding_format".to_string(), json!("base64_int8"));
        }
        "/contextualized-embeddings" => {
            body.insert("encoding_format".to_string(), json!("base64_int8"));
        }
        "/embedding" => {
            if let Some(input_type) = input_type {
                body.insert("input_type".to_string(), input_type);
            }
        }
        _ => {}
    }
    Ok(Value::Object(body))
}

fn complete_embedding(run: Value) -> Result<CallResult, ProviderError> {
    if run_is_error(&run) {
        let status = run
            .pointer("/providerResponse/httpStatus")
            .and_then(Value::as_u64)
            .unwrap_or(502);
        let message = run
            .pointer("/error/message")
            .or_else(|| run.get("reason"))
            .or_else(|| run.get("message"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!(
                    "Monid embedding run {} ended {} (provider HTTP {status})",
                    run.get("runId").and_then(Value::as_str).unwrap_or(""),
                    run.get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("failed")
                )
            });
        return Err(provider_error(502, "upstream_error", message));
    }
    let output = run.get("output").cloned().unwrap_or(Value::Null);
    let embeddings = extract_embeddings(&output)?;
    if embeddings.is_empty() {
        return Err(provider_error(
            502,
            "upstream_error",
            "Monid embedding output has no embeddings",
        ));
    }
    let input_tokens = extract_input_tokens(&output);
    let mut measures = Map::new();
    if let Some(usd) = run_cost_usd(&run).filter(|usd| usd.is_finite() && *usd >= 0.0) {
        measures.insert("usd".to_string(), json!(usd));
    }
    let response = json!({
        "schema": EMBEDDING_RESPONSE_SCHEMA,
        "embeddings": embeddings,
        "usage": {
            "input_tokens": input_tokens,
            "output_tokens": 0,
            "cached_input_tokens": 0,
            "measures": Value::Object(measures),
        },
    });
    Ok(CallResult::Complete(crate::json_bytes(&response)?))
}

fn embedding_items(output: &Value) -> Option<&Vec<Value>> {
    match output.get("data") {
        Some(Value::Array(items)) if !items.is_empty() && items[0].get("results").is_some() => {
            items[0].get("results").and_then(Value::as_array)
        }
        Some(Value::Array(items)) => Some(items),
        Some(Value::Object(object)) => object.get("results").and_then(Value::as_array),
        _ => output.get("results").and_then(Value::as_array),
    }
}

fn sorted_by_index(items: &[Value]) -> Vec<&Value> {
    let mut indexed: Vec<(u64, &Value)> = items
        .iter()
        .enumerate()
        .map(|(position, item)| {
            (
                item.get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(position as u64),
                item,
            )
        })
        .collect();
    indexed.sort_by_key(|(index, _)| *index);
    indexed.into_iter().map(|(_, item)| item).collect()
}

fn extract_embeddings(output: &Value) -> Result<Vec<Vec<f64>>, ProviderError> {
    let Some(items) = embedding_items(output) else {
        return Ok(vec![]);
    };
    let mut embeddings = Vec::new();
    for item in sorted_by_index(items) {
        if let Some(embedding) = item.get("embedding") {
            embeddings.push(vector_from_value(embedding)?);
        } else if let Some(nested) = item.get("data").and_then(Value::as_array) {
            for chunk in sorted_by_index(nested) {
                let Some(embedding) = chunk.get("embedding") else {
                    return Err(provider_error(
                        502,
                        "upstream_error",
                        "Monid embedding chunk has no embedding",
                    ));
                };
                embeddings.push(vector_from_value(embedding)?);
            }
        } else {
            return Err(provider_error(
                502,
                "upstream_error",
                "Monid embedding item has no embedding",
            ));
        }
    }
    Ok(embeddings)
}

fn vector_from_value(value: &Value) -> Result<Vec<f64>, ProviderError> {
    match value {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let number = item.as_f64().ok_or_else(|| {
                    provider_error(
                        502,
                        "upstream_error",
                        "Monid embedding vector contains a non-number",
                    )
                })?;
                out.push(number);
            }
            Ok(out)
        }
        Value::String(encoded) => {
            let bytes = decode_base64(encoded).ok_or_else(|| {
                provider_error(
                    502,
                    "upstream_error",
                    "Monid embedding vector is not valid base64",
                )
            })?;
            if bytes.is_empty() {
                return Err(provider_error(
                    502,
                    "upstream_error",
                    "Monid embedding vector is empty",
                ));
            }
            Ok(bytes
                .iter()
                .map(|byte| f64::from(*byte as i8) / INT8_SCALE)
                .collect())
        }
        _ => Err(provider_error(
            502,
            "upstream_error",
            "Monid embedding vector must be an array of numbers or base64",
        )),
    }
}

fn extract_input_tokens(output: &Value) -> u64 {
    output
        .pointer("/meta/usage/input_tokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            output
                .pointer("/usage/prompt_tokens")
                .and_then(Value::as_u64)
        })
        .or_else(|| {
            output
                .pointer("/usage/input_tokens")
                .and_then(Value::as_u64)
        })
        .or_else(|| {
            output
                .pointer("/usage/total_tokens")
                .and_then(Value::as_u64)
        })
        .unwrap_or(0)
}

/// Standard base64 decoder (padding and whitespace ignored).
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut values: Vec<u8> = Vec::with_capacity(input.len());
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return None,
        };
        values.push(value);
    }
    if values.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(values.len() / 4 * 3 + 2);
    for chunk in values.chunks(4) {
        let length = chunk.len();
        if length >= 2 {
            out.push((chunk[0] << 2) | (chunk[1] >> 4));
        }
        if length >= 3 {
            out.push((chunk[1] << 4) | (chunk[2] >> 2));
        }
        if length == 4 {
            out.push((chunk[2] << 6) | chunk[3]);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trips_and_rejects_garbage() {
        // "hello world" -> aGVsbG8gd29ybGQ=
        assert_eq!(
            decode_base64("aGVsbG8gd29ybGQ=").expect("decode"),
            b"hello world"
        );
        assert_eq!(
            decode_base64("aGVsbG8gd29ybGQ").expect("unpadded"),
            b"hello world"
        );
        assert!(decode_base64("!!!").is_none());
        assert!(decode_base64("a").is_none());
    }

    #[test]
    fn octen_output_normalizes_to_embedding_envelope() {
        let run = json!({
            "runId": "r1",
            "status": "COMPLETED",
            "providerResponse": {"httpStatus": 200},
            "cost": {"value": 0.0, "currency": "USD"},
            "price": {"type": "PER_UNIT_MATRIX", "amount": {"value": 0.01, "currency": "USD"}},
            "output": {
                "data": {"results": [{"index": 0, "embedding": [0.5, -1.0, 0.25]}], "model": "octen-embedding-0.6b"},
                "meta": {"usage": {"input_tokens": 3}}
            }
        });
        let CallResult::Complete(bytes) = complete_embedding(run).expect("complete") else {
            panic!("expected complete");
        };
        let value: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(value["schema"], EMBEDDING_RESPONSE_SCHEMA);
        assert_eq!(value["embeddings"], json!([[0.5, -1.0, 0.25]]));
        assert_eq!(value["usage"]["input_tokens"], json!(3));
        assert_eq!(value["usage"]["output_tokens"], json!(0));
        assert_eq!(value["usage"]["measures"]["usd"], json!(0.0));
    }

    #[test]
    fn perplexity_base64_int8_output_decodes_to_scaled_floats() {
        // f4EA = 0x7f 0x81 0x00: 127 -> 1.0, -127 -> -1.0, 0 -> 0.0
        let run = json!({
            "runId": "r2",
            "status": "COMPLETED",
            "providerResponse": {"httpStatus": 200},
            "cost": {"value": 0.00001, "currency": "USD"},
            "output": {
                "data": [{"embedding": "f4EA", "index": 0, "object": "embedding"}],
                "usage": {"prompt_tokens": 2, "total_tokens": 2}
            }
        });
        let CallResult::Complete(bytes) = complete_embedding(run).expect("complete") else {
            panic!("expected complete");
        };
        let value: Value = serde_json::from_slice(&bytes).expect("json");
        let vector: Vec<f64> = value["embeddings"][0]
            .as_array()
            .expect("vector")
            .iter()
            .map(|item| item.as_f64().expect("number"))
            .collect();
        assert_eq!(vector.len(), 3);
        assert!((vector[0] - 1.0).abs() < 1e-9);
        assert!((vector[1] + 1.0).abs() < 1e-9);
        assert!(vector[2].abs() < 1e-9);
        assert_eq!(value["usage"]["input_tokens"], json!(2));
        assert_eq!(value["usage"]["measures"]["usd"], json!(0.00001));
    }

    #[test]
    fn contextualized_output_flattens_chunk_vectors_in_order() {
        let output = json!({
            "data": [
                {"index": 0, "data": [
                    {"index": 1, "embedding": [0.2]},
                    {"index": 0, "embedding": [0.1]}
                ]},
                {"index": 1, "data": [{"index": 0, "embedding": [0.3]}]}
            ],
            "usage": {"prompt_tokens": 7}
        });
        let embeddings = extract_embeddings(&output).expect("embeddings");
        assert_eq!(embeddings, vec![vec![0.1], vec![0.2], vec![0.3]]);
        assert_eq!(extract_input_tokens(&output), 7);
    }

    #[test]
    fn failed_run_maps_to_upstream_error() {
        let run = json!({
            "runId": "r3",
            "status": "COMPLETED",
            "providerResponse": {"httpStatus": 422},
            "output": {"error": "bad input"}
        });
        let error = complete_embedding(run).expect_err("error");
        assert_eq!(error.status, 502);
        assert!(error.message.contains("422"), "{}", error.message);

        let run = json!({
            "runId": "r4",
            "status": "FAILED",
            "reason": "provider timeout",
            "output": null
        });
        let error = complete_embedding(run).expect_err("error");
        assert_eq!(error.message, "provider timeout");

        let run = json!({"runId": "r5", "status": "COMPLETED", "output": {"data": []}});
        let error = complete_embedding(run).expect_err("empty");
        assert!(error.message.contains("no embeddings"), "{}", error.message);
    }

    #[test]
    fn endpoint_bodies_match_each_provider_schema() {
        let octen = build_endpoint_body(
            "octen-embedding-0.6b",
            "/embedding",
            &json!(["hello"]),
            Some(&json!(256)),
            None,
        )
        .expect("octen body");
        assert_eq!(octen["model"], "octen-embedding-0.6b");
        assert_eq!(octen["input"], json!(["hello"]));
        assert_eq!(octen["dimension"], 256);
        assert!(octen.get("dimensions").is_none());
        assert!(octen.get("encoding_format").is_none());

        let mut extensions = Map::new();
        extensions.insert("input_type".to_string(), json!("document"));
        let pplx = build_endpoint_body(
            "pplx-embed-v2-context-0.6b",
            "/embeddings",
            &json!(["hello"]),
            Some(&json!(512)),
            Some(&extensions),
        )
        .expect("pplx body");
        assert_eq!(pplx["input_type"], "document");
        assert_eq!(pplx["dimensions"], 512);
        assert_eq!(pplx["encoding_format"], "base64_int8");

        let v2_default = build_endpoint_body(
            "pplx-embed-v2-context-0.6b",
            "/embeddings",
            &json!(["hello"]),
            None,
            None,
        )
        .expect("pplx v2 default");
        assert_eq!(v2_default["input_type"], "query");

        let v1 = build_endpoint_body(
            "pplx-embed-v1-0.6b",
            "/embeddings",
            &json!(["hello"]),
            None,
            None,
        )
        .expect("pplx v1");
        assert!(v1.get("input_type").is_none());

        let contextual = build_endpoint_body(
            "pplx-embed-context-v1-0.6b",
            "/contextualized-embeddings",
            &json!(["doc one", "doc two"]),
            None,
            None,
        )
        .expect("contextual body");
        assert_eq!(contextual["input"], json!([["doc one"], ["doc two"]]));
        assert_eq!(contextual["encoding_format"], "base64_int8");
        assert!(contextual.get("input_type").is_none());
    }

    #[test]
    fn normalized_input_accepts_strings_and_rejects_bad_shapes() {
        let request = |value: Value| value.as_object().cloned().expect("object");
        assert_eq!(
            normalized_input(&request(json!({"input": "hello"}))).expect("string"),
            json!(["hello"])
        );
        assert_eq!(
            normalized_input(&request(json!({"input": ["a"]}))).expect("array"),
            json!(["a"])
        );
        assert_eq!(
            normalized_input(&request(json!({"input": [["a", "b"]]}))).expect("chunks"),
            json!([["a", "b"]])
        );
        assert_eq!(
            normalized_input(&request(json!({"input": []})))
                .expect_err("empty")
                .code,
            "invalid_request"
        );
        assert_eq!(
            normalized_input(&request(json!({"input": [""]})))
                .expect_err("blank")
                .code,
            "invalid_request"
        );
        assert_eq!(
            normalized_input(&request(json!({"dimensions": 5})))
                .expect_err("missing")
                .code,
            "invalid_request"
        );
    }
}
