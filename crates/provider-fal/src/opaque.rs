//! Per-model fal entry invocation over the fal Queue API (D295, D296, D304).
//!
//! Every `fal_<slug(endpoint_id)>` entry (media or tool) submits to
//! `POST {base_url}/{endpoint_id}`, polls `status_url` with a 2 s → 10 s (×1.5) backoff
//! until `COMPLETED` within `entry timeout_ms − 30 s`, then fetches `response_url` and
//! returns the output JSON as text content. The response envelope is
//! `atomic-router.opaque.response/v1` with `calls: 1`, the unit measures known from the
//! output/input/status (`images`, `megapixels`, `seconds`, `characters`, `tokens`,
//! `compute_seconds`) and `usd` (`output.usage.cost` when the model returns it, else the
//! listed estimate). On timeout the 504 message names `request_id`, `status_url` and
//! `response_url`; `fal_request_get` resumes a queued request and is a free read.

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Map, Value, json};

use crate::catalog::{CatalogEntry, snapshot_entry_named};
use crate::{
    CallResult, Invocation, OPAQUE_REQUEST_SCHEMA, OPAQUE_RESPONSE_SCHEMA, ProviderError,
    http_get_json, json_bytes, parse_envelope, parse_json_body, percent_encode, provider_error,
    sleep_ms, truncate, upstream_http_error,
};

/// Poll backoff: 2 s → 10 s (×1.5), capped at 10 s (D295).
const MIN_POLL_DELAY_MS: u64 = 2_000;
const MAX_POLL_DELAY_MS: u64 = 10_000;
/// Safety margin subtracted from the entry deadline for the poll budget (D295).
const POLL_SAFETY_MARGIN_MS: u64 = 30_000;
/// Effective deadline when an entry sets `timeout_ms: 0` (no deadline, D248).
const NO_DEADLINE_MS: u64 = 86_400_000;
const DEFAULT_TOOL_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_MEDIA_TIMEOUT_MS: u64 = 300_000;

pub(crate) const FAL_REQUEST_GET_NAME: &str = "fal_request_get";
pub(crate) const FAL_REQUEST_GET_INPUT_SCHEMA: &str = r###"{"type":"object","properties":{"request_id":{"type":"string","description":"fal queue request id returned by a fal_* entry (or named in its timeout error)."},"id":{"type":"string","description":"Alias for request_id."},"endpoint_id":{"type":"string","description":"fal endpoint id whose first two path segments name the owner/app used to derive the queue URL when status_url is omitted."},"status_url":{"type":"string","description":"Queue status_url returned by fal (verbatim); when omitted it is derived from endpoint_id + request_id."},"response_url":{"type":"string","description":"Queue response_url returned by fal (verbatim); when omitted the status body's response_url (or status_url without /status) is used."}},"additionalProperties":true}"###;

#[derive(Debug, Clone, Copy)]
pub(crate) struct QueueSettings {
    pub(crate) start_timeout_s: f64,
    pub(crate) poll_ms: u64,
}

#[derive(Debug)]
pub(crate) struct Outcome {
    content: Vec<Value>,
    is_error: bool,
    measures: Map<String, Value>,
}

#[derive(Debug)]
struct QueueState {
    status: String,
    request_id: String,
    status_url: Option<String>,
    response_url: Option<String>,
    raw: Value,
}

#[derive(Debug)]
enum PollOutcome {
    Completed(QueueState),
    Pending(QueueState),
}

/// The free-read helper `fal_request_get` (supersedes `video_get`, D291/D295).
pub(crate) fn request_get_call(
    call: &Invocation,
    api_key: &str,
    base_url: &str,
) -> Result<CallResult, ProviderError> {
    let entry = call.entry.as_deref().unwrap_or("");
    if entry != FAL_REQUEST_GET_NAME {
        return Err(provider_error(
            400,
            "invalid_request",
            format!("unknown tool entry `{entry}`"),
        ));
    }
    let request = parse_envelope(&call.payload, OPAQUE_REQUEST_SCHEMA, "tool")?;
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
    let outcome = request_get(&args, api_key, base_url)?;
    Ok(CallResult::Complete(opaque_bytes(&outcome)?))
}

/// Invokes a snapshot-backed fal entry (tool or media surface).
pub(crate) async fn invoke_entry(
    call: &Invocation,
    api_key: &str,
    base_url: &str,
    settings: &QueueSettings,
) -> Result<CallResult, ProviderError> {
    let (args, entry_name) = parse_opaque_call(call)?;
    let Some(entry) = snapshot_entry_named(&entry_name) else {
        return Err(provider_error(
            400,
            "invalid_request",
            format!("unknown opaque entry `{entry_name}`"),
        ));
    };
    let outcome = generate(&entry, &args, api_key, base_url, settings).await?;
    Ok(CallResult::Complete(opaque_bytes(&outcome)?))
}

fn parse_opaque_call(call: &Invocation) -> Result<(Map<String, Value>, String), ProviderError> {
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
        .ok_or_else(|| provider_error(400, "invalid_request", "opaque invocation has no entry"))?;
    Ok((args, entry.to_string()))
}

fn opaque_bytes(outcome: &Outcome) -> Result<Vec<u8>, ProviderError> {
    let mut measures = outcome.measures.clone();
    measures
        .entry("calls".to_string())
        .or_insert_with(|| json!(1));
    let out = json!({
        "schema": OPAQUE_RESPONSE_SCHEMA,
        "content": outcome.content,
        "is_error": outcome.is_error,
        "usage": {"measures": Value::Object(measures)},
    });
    json_bytes(&out)
}

fn text_block(value: &Value) -> Value {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    json!({"type": "text", "text": text})
}

fn optional_string<'a>(
    args: &'a Map<String, Value>,
    key: &str,
    entry: &str,
) -> Result<Option<&'a str>, ProviderError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => Err(provider_error(
            400,
            "invalid_request",
            format!("{entry} `{key}` must not be empty"),
        )),
        Some(Value::String(text)) => Ok(Some(text.trim())),
        Some(_) => Err(provider_error(
            400,
            "invalid_request",
            format!("{entry} `{key}` must be a string"),
        )),
    }
}

// ---------------------------------------------------------------------------------------
// Queue API request/response shapes
// ---------------------------------------------------------------------------------------

fn build_submit_request_for(
    endpoint_id: &str,
    args: &Map<String, Value>,
    api_key: &str,
    base_url: &str,
    start_timeout_s: f64,
) -> Result<host_api::HttpRequest, ProviderError> {
    let body = Value::Object(args.clone());
    let bytes = serde_json::to_vec(&body)
        .map_err(|error| provider_error(500, "internal", format!("serialize request: {error}")))?;
    Ok(host_api::HttpRequest {
        method: "POST".to_string(),
        url: format!("{}/{}", base_url.trim_end_matches('/'), endpoint_id),
        headers: crate::request_headers(
            api_key,
            "application/json",
            Some("application/json"),
            Some(start_timeout_s),
        ),
        body: Some(bytes),
    })
}

fn parse_queue_state(body: &[u8]) -> Result<QueueState, ProviderError> {
    let raw = parse_json_body(body)?;
    let status = raw
        .get("status")
        .and_then(Value::as_str)
        .filter(|status| !status.is_empty())
        .ok_or_else(|| provider_error(502, "upstream_error", "fal queue response has no status"))?
        .to_string();
    let nonempty = |key: &str| {
        raw.get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    Ok(QueueState {
        status,
        request_id: nonempty("request_id").unwrap_or_default(),
        status_url: nonempty("status_url"),
        response_url: nonempty("response_url"),
        raw,
    })
}

fn queue_status_from_submit(
    response: &host_api::HttpResponse,
) -> Result<QueueState, ProviderError> {
    if !(200..300).contains(&response.status) {
        return Err(upstream_http_error(response.status, &response.body));
    }
    let state = parse_queue_state(&response.body)?;
    if state.request_id.is_empty() {
        return Err(provider_error(
            502,
            "upstream_error",
            "fal queue response has no request_id",
        ));
    }
    if state.status_url.is_none() {
        return Err(provider_error(
            502,
            "upstream_error",
            "fal queue response has no status_url",
        ));
    }
    if state.response_url.is_none() {
        return Err(provider_error(
            502,
            "upstream_error",
            "fal queue response has no response_url",
        ));
    }
    Ok(state)
}

/// A COMPLETED queue status carrying `error` / `error_type` is a failed generation
/// (failure status is 502; `code` is `error_type` when present, else `generation_error`).
fn queue_failure(value: &Value) -> Option<ProviderError> {
    let error_type = value
        .get("error_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|kind| !kind.is_empty());
    let error_message = match value.get("error").filter(|error| !error.is_null()) {
        None => None,
        Some(Value::String(text)) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_string())
        }
        Some(Value::Object(object)) => object
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| object.get("detail").and_then(Value::as_str))
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(str::to_string),
        Some(other) => Some(other.to_string()),
    };
    if error_type.is_none() && error_message.is_none() {
        return None;
    }
    let code = error_type.unwrap_or("generation_error");
    let message = error_message.unwrap_or_else(|| "fal generation failed".to_string());
    Some(provider_error(502, code, truncate(&message, 500)))
}

fn not_found_error(body: &[u8]) -> ProviderError {
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("detail")
                .and_then(Value::as_str)
                .or_else(|| value.get("error").and_then(Value::as_str))
                .map(str::trim)
                .filter(|message| !message.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "fal request not found or result expired".to_string());
    provider_error(404, "not_found", truncate(&message, 500))
}

fn classify_status_response(
    response: &host_api::HttpResponse,
) -> Result<PollOutcome, ProviderError> {
    match response.status {
        200 => {
            let state = parse_queue_state(&response.body)?;
            match state.status.as_str() {
                "COMPLETED" => {
                    if let Some(error) = queue_failure(&state.raw) {
                        return Err(error);
                    }
                    Ok(PollOutcome::Completed(state))
                }
                "IN_QUEUE" | "IN_PROGRESS" => Ok(PollOutcome::Pending(state)),
                other => {
                    if let Some(error) = queue_failure(&state.raw) {
                        Err(error)
                    } else {
                        Err(provider_error(
                            502,
                            "upstream_error",
                            format!("unexpected fal queue status `{other}`"),
                        ))
                    }
                }
            }
        }
        202 => Ok(PollOutcome::Pending(parse_queue_state(&response.body)?)),
        404 => Err(not_found_error(&response.body)),
        status => Err(upstream_http_error(status, &response.body)),
    }
}

fn parse_output_response(response: &host_api::HttpResponse) -> Result<Value, ProviderError> {
    match response.status {
        200 => parse_json_body(&response.body),
        404 => Err(not_found_error(&response.body)),
        status => Err(upstream_http_error(status, &response.body)),
    }
}

/// Poll backoff: ×1.5 capped (D295).
fn next_delay(delay: u64, cap: u64) -> u64 {
    (delay.saturating_mul(3) / 2).min(cap)
}

fn initial_poll_delay(poll_ms: u64) -> u64 {
    poll_ms.clamp(MIN_POLL_DELAY_MS, MAX_POLL_DELAY_MS)
}

/// The poll budget derived from the entry deadline minus the 30 s fal safety margin
/// (D295). `0` means no deadline (D248).
pub(crate) fn poll_budget_ms(timeout_ms: Option<u64>, kind: EntryKind) -> u64 {
    let deadline = match timeout_ms {
        Some(0) => NO_DEADLINE_MS,
        Some(value) => value,
        None => match kind {
            EntryKind::Tool => DEFAULT_TOOL_TIMEOUT_MS,
            EntryKind::Media => DEFAULT_MEDIA_TIMEOUT_MS,
        },
    };
    deadline.saturating_sub(POLL_SAFETY_MARGIN_MS).max(1_000)
}

fn timeout_error(
    request_id: &str,
    status_url: &str,
    response_url: &str,
    budget_ms: u64,
) -> ProviderError {
    provider_error(
        504,
        "upstream_timeout",
        format!(
            "fal request `{request_id}` did not finish within {budget_ms} ms; request_id {request_id}; status_url {status_url}; response_url {response_url}; call fal_request_get with endpoint_id and request_id to resume"
        ),
    )
}

async fn poll_until_completed(
    api_key: &str,
    state: &QueueState,
    poll_ms: u64,
    budget_ms: u64,
    started: u64,
) -> Result<QueueState, ProviderError> {
    let status_url = state.status_url.clone().unwrap_or_default();
    let response_url = state
        .response_url
        .clone()
        .or_else(|| response_url_from_status(&status_url))
        .unwrap_or_default();
    let request_id = state.request_id.clone();
    let mut delay = initial_poll_delay(poll_ms);
    let cap = MAX_POLL_DELAY_MS.max(delay);
    loop {
        let elapsed = host_api::now_ms().saturating_sub(started);
        if elapsed >= budget_ms {
            return Err(timeout_error(
                &request_id,
                &status_url,
                &response_url,
                budget_ms,
            ));
        }
        let remaining = budget_ms - elapsed;
        sleep_ms(delay.min(remaining)).await;
        let response = http_get_json(&status_url, api_key)?;
        match classify_status_response(&response)? {
            PollOutcome::Completed(done) => return Ok(done),
            PollOutcome::Pending(_) => {
                delay = next_delay(delay, cap);
            }
        }
    }
}

fn response_url_or(
    status_response_url: Option<String>,
    fallback: Option<String>,
) -> Result<String, ProviderError> {
    status_response_url.or(fallback).ok_or_else(|| {
        provider_error(
            502,
            "upstream_error",
            "fal queue status has no response_url",
        )
    })
}

// ---------------------------------------------------------------------------------------
// Measures and `usd`
// ---------------------------------------------------------------------------------------

fn find_number(value: &Value, keys: &[&str], depth: usize) -> Option<f64> {
    if depth == 0 {
        return None;
    }
    match value {
        Value::Object(object) => {
            for key in keys {
                if let Some(found) = object
                    .get(*key)
                    .and_then(Value::as_f64)
                    .filter(|value| value.is_finite() && *value >= 0.0)
                {
                    return Some(found);
                }
            }
            object
                .values()
                .find_map(|child| find_number(child, keys, depth - 1))
        }
        Value::Array(items) => items
            .iter()
            .find_map(|child| find_number(child, keys, depth - 1)),
        _ => None,
    }
}

fn count_images(output: &Value) -> Option<f64> {
    if let Some(images) = output.get("images") {
        match images {
            Value::Array(items) if !items.is_empty() => return Some(items.len() as f64),
            Value::Object(_) => return Some(1.0),
            _ => {}
        }
    }
    match output.get("image") {
        Some(Value::Object(_)) | Some(Value::String(_)) => Some(1.0),
        _ => None,
    }
}

fn dimension_pairs(output: &Value) -> Vec<(f64, f64)> {
    let mut pairs = Vec::new();
    let mut push_from = |value: &Value| {
        if let Some(width) = value.get("width").and_then(Value::as_f64)
            && let Some(height) = value.get("height").and_then(Value::as_f64)
            && width > 0.0
            && height > 0.0
        {
            pairs.push((width, height));
        }
    };
    if let Some(images) = output.get("images").and_then(Value::as_array) {
        for image in images {
            push_from(image);
        }
    }
    if let Some(image) = output.get("image") {
        push_from(image);
    }
    pairs
}

fn preset_megapixels(preset: &str) -> Option<f64> {
    let (width, height) = match preset {
        "square_hd" => (1024.0, 1024.0),
        "square" => (512.0, 512.0),
        "portrait_4_3" => (768.0, 1024.0),
        "portrait_16_9" => (576.0, 1024.0),
        "landscape_4_3" => (1024.0, 768.0),
        "landscape_16_9" => (1024.0, 576.0),
        _ => return None,
    };
    Some(width * height / 1_000_000.0)
}

fn megapixels(output: &Value, args: &Map<String, Value>) -> Option<f64> {
    let pairs = dimension_pairs(output);
    if !pairs.is_empty() {
        return Some(pairs.iter().map(|(w, h)| w * h / 1_000_000.0).sum());
    }
    match args.get("image_size") {
        Some(Value::Object(object)) => {
            let width = object.get("width").and_then(Value::as_f64)?;
            let height = object.get("height").and_then(Value::as_f64)?;
            if width > 0.0 && height > 0.0 {
                Some(width * height / 1_000_000.0)
            } else {
                None
            }
        }
        Some(Value::String(preset)) => preset_megapixels(preset),
        _ => None,
    }
}

/// The largest `end` timestamp in a transcription's `words`/`segments` array (the
/// reported media duration when an STT model returns word timings).
fn max_segment_end(output: &Value) -> Option<f64> {
    let mut max_end: Option<f64> = None;
    for key in ["words", "segments"] {
        if let Some(items) = output.get(key).and_then(Value::as_array) {
            for item in items {
                if let Some(end) = item
                    .get("end")
                    .and_then(Value::as_f64)
                    .filter(|value| value.is_finite() && *value > 0.0)
                {
                    max_end = Some(max_end.map_or(end, |current: f64| current.max(end)));
                }
            }
        }
    }
    max_end
}

fn seconds_quantity(output: &Value, args: &Map<String, Value>) -> Option<f64> {
    if let Some(found) = find_number(
        output,
        &[
            "duration",
            "audio_duration",
            "video_duration",
            "output_duration",
            "media_duration",
            "total_duration",
        ],
        3,
    ) {
        return Some(found);
    }
    if let Some(found) = max_segment_end(output) {
        return Some(found);
    }
    args.get("duration")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
}

fn characters_quantity(price: &Price, args: &Map<String, Value>) -> Option<f64> {
    if !price.rules.iter().any(|rule| rule.measure == "characters") {
        return None;
    }
    for key in ["text", "prompt", "script", "transcript"] {
        if let Some(text) = args.get(key).and_then(Value::as_str)
            && !text.is_empty()
        {
            return Some(text.chars().count() as f64);
        }
    }
    None
}

fn tokens_quantity(output: &Value) -> Option<f64> {
    let usage = output.get("usage").unwrap_or(output);
    for key in ["total_tokens", "tokens"] {
        if let Some(found) = usage
            .get(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value > 0.0)
        {
            return Some(found);
        }
    }
    let input = ["input_tokens", "prompt_tokens"]
        .iter()
        .find_map(|key| usage.get(*key).and_then(Value::as_f64));
    let output_tokens = ["output_tokens", "completion_tokens"]
        .iter()
        .find_map(|key| usage.get(*key).and_then(Value::as_f64));
    match (input, output_tokens) {
        (Some(input), Some(output)) if input + output > 0.0 => Some(input + output),
        (Some(input), None) if input > 0.0 => Some(input),
        (None, Some(output)) if output > 0.0 => Some(output),
        _ => None,
    }
}

fn inference_time(output: &Value, state_raw: Option<&Value>) -> Option<f64> {
    state_raw
        .and_then(|raw| raw.get("metrics"))
        .and_then(|metrics| metrics.get("inference_time"))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .or_else(|| find_number(output, &["inference_time"], 2))
}

fn estimate_usd(price: &Price, measures: &Map<String, Value>) -> Option<f64> {
    let rules: Vec<&PriceRule> = price
        .rules
        .iter()
        .filter(|rule| rule.measure != "usd")
        .collect();
    if rules.is_empty() {
        return None;
    }
    let mut total = 0.0;
    for rule in rules {
        let quantity = measures
            .get(&rule.measure)
            .and_then(Value::as_f64)
            .unwrap_or(1.0);
        total += quantity * rule.rate / rule.per;
    }
    (total.is_finite() && total >= 0.0).then_some(total)
}

/// Builds the `usage.measures` block for a completed generation: `calls: 1`, the unit
/// measures known from the output/input/status, and `usd` (`output.usage.cost` when the
/// model returns it, else the listed estimate; omitted for unpriced entries without an
/// upstream cost).
pub(crate) fn compute_measures(
    price: &Price,
    args: &Map<String, Value>,
    output: &Value,
    inference_time_s: Option<f64>,
) -> Map<String, Value> {
    let mut measures = Map::new();
    measures.insert("calls".to_string(), json!(1));
    if let Some(images) = count_images(output) {
        measures.insert("images".to_string(), json!(images));
    }
    if let Some(megapixels) = megapixels(output, args) {
        measures.insert("megapixels".to_string(), json!(megapixels));
    }
    if let Some(seconds) = seconds_quantity(output, args) {
        measures.insert("seconds".to_string(), json!(seconds));
    }
    if let Some(characters) = characters_quantity(price, args) {
        measures.insert("characters".to_string(), json!(characters));
    }
    if let Some(tokens) = tokens_quantity(output) {
        measures.insert("tokens".to_string(), json!(tokens));
    }
    if price
        .rules
        .iter()
        .any(|rule| rule.measure == "compute_seconds")
        && let Some(seconds) = inference_time_s.filter(|value| value.is_finite() && *value >= 0.0)
    {
        measures.insert("compute_seconds".to_string(), json!(seconds));
    }
    let actual = output
        .get("usage")
        .and_then(|usage| usage.get("cost"))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0);
    let usd = actual.or_else(|| estimate_usd(price, &measures));
    if let Some(usd) = usd {
        measures.insert("usd".to_string(), json!(usd));
    }
    measures
}

// ---------------------------------------------------------------------------------------
// Generate flow
// ---------------------------------------------------------------------------------------

async fn generate(
    entry: &CatalogEntry,
    args: &Map<String, Value>,
    api_key: &str,
    base_url: &str,
    settings: &QueueSettings,
) -> Result<Outcome, ProviderError> {
    let request = build_submit_request_for(
        &entry.endpoint_id,
        args,
        api_key,
        base_url,
        settings.start_timeout_s,
    )?;
    let started = host_api::now_ms();
    let response = fetch(request)?;
    let submitted = queue_status_from_submit(&response)?;
    let submitted_response_url = submitted.response_url.clone();
    let budget_ms = poll_budget_ms(Some(entry.timeout_ms), entry.kind);
    let done = match submitted.status.as_str() {
        "COMPLETED" => {
            if let Some(error) = queue_failure(&submitted.raw) {
                return Err(error);
            }
            submitted
        }
        "IN_QUEUE" | "IN_PROGRESS" => {
            poll_until_completed(api_key, &submitted, settings.poll_ms, budget_ms, started).await?
        }
        other => {
            return Err(provider_error(
                502,
                "upstream_error",
                format!("unexpected fal queue status `{other}`"),
            ));
        }
    };
    let response_url = response_url_or(done.response_url.clone(), submitted_response_url)?;
    let result = http_get_json(&response_url, api_key)?;
    let output = parse_output_response(&result)?;
    let inference = inference_time(&output, Some(&done.raw));
    let measures = compute_measures(&entry.price, args, &output, inference);
    Ok(Outcome {
        content: vec![text_block(&output)],
        is_error: false,
        measures,
    })
}

// ---------------------------------------------------------------------------------------
// `fal_request_get` (free read)
// ---------------------------------------------------------------------------------------

/// Derived queue URLs for `endpoint_id` + request id: the owner/app are the first two
/// path segments (`fal-ai/pixverse/v6/text-to-video` -> `fal-ai/pixverse`).
fn queue_urls(
    base_url: &str,
    endpoint_id: &str,
    id: &str,
) -> Result<(String, String), ProviderError> {
    let mut parts = endpoint_id.split('/').filter(|part| !part.is_empty());
    let (Some(owner), Some(app)) = (parts.next(), parts.next()) else {
        return Err(provider_error(
            400,
            "invalid_request",
            "fal_request_get `endpoint_id` must have at least two path segments",
        ));
    };
    let base = base_url.trim_end_matches('/');
    let id = percent_encode(id);
    Ok((
        format!("{base}/{owner}/{app}/requests/{id}/status"),
        format!("{base}/{owner}/{app}/requests/{id}"),
    ))
}

/// Derives the result URL from an explicit `status_url`: drops fragment/query and a
/// trailing `/`, then strips the `/status` suffix.
fn response_url_from_status(status_url: &str) -> Option<String> {
    let no_fragment = status_url.split('#').next().unwrap_or(status_url);
    let no_query = no_fragment.split('?').next().unwrap_or(no_fragment);
    no_query
        .trim_end_matches('/')
        .strip_suffix("/status")
        .map(str::to_string)
}

fn resolve_request_get_urls(
    args: &Map<String, Value>,
    base_url: &str,
) -> Result<(String, Option<String>), ProviderError> {
    let request_id = match optional_string(args, "request_id", FAL_REQUEST_GET_NAME)? {
        Some(id) => Some(id.to_string()),
        None => optional_string(args, "id", FAL_REQUEST_GET_NAME)?.map(str::to_string),
    };
    let status_url = optional_string(args, "status_url", FAL_REQUEST_GET_NAME)?.map(str::to_string);
    let response_url =
        optional_string(args, "response_url", FAL_REQUEST_GET_NAME)?.map(str::to_string);
    match status_url {
        Some(status_url) => {
            let fallback = response_url.or_else(|| response_url_from_status(&status_url));
            Ok((status_url, fallback))
        }
        None => {
            let request_id = request_id.ok_or_else(|| {
                provider_error(
                    400,
                    "invalid_request",
                    "fal_request_get requires `request_id` (or `id`) or `status_url`",
                )
            })?;
            let endpoint_id = optional_string(args, "endpoint_id", FAL_REQUEST_GET_NAME)?
                .ok_or_else(|| {
                    provider_error(
                        400,
                        "invalid_request",
                        "fal_request_get requires `endpoint_id` when `status_url` is omitted",
                    )
                })?
                .to_string();
            let (status_url, derived_response) = queue_urls(base_url, &endpoint_id, &request_id)?;
            Ok((status_url, response_url.or(Some(derived_response))))
        }
    }
}

fn request_get(
    args: &Map<String, Value>,
    api_key: &str,
    base_url: &str,
) -> Result<Outcome, ProviderError> {
    let (status_url, fallback_response_url) = resolve_request_get_urls(args, base_url)?;
    let response = http_get_json(&status_url, api_key)?;
    let mut measures = Map::new();
    measures.insert("calls".to_string(), json!(1));
    match classify_status_response(&response)? {
        PollOutcome::Completed(state) => {
            let response_url = state
                .response_url
                .or(fallback_response_url)
                .ok_or_else(|| {
                    provider_error(
                        502,
                        "upstream_error",
                        "fal queue status has no response_url",
                    )
                })?;
            let result = http_get_json(&response_url, api_key)?;
            let output = parse_output_response(&result)?;
            // A read is free: the generation was charged once by the fal_* entry call.
            Ok(Outcome {
                content: vec![text_block(&output)],
                is_error: false,
                measures,
            })
        }
        PollOutcome::Pending(state) => Ok(Outcome {
            content: vec![text_block(&state.raw)],
            is_error: false,
            measures,
        }),
    }
}

fn fetch(request: host_api::HttpRequest) -> Result<host_api::HttpResponse, ProviderError> {
    host_api::http_fetch(&request).map_err(|error| provider_error(502, "upstream_error", error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{PricingRow, empty_price, map_endpoint, price_from_pricing};
    use crate::price_rules;
    use crate::schemas::SchemaExtraction;

    fn args(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("object")
    }

    fn http_response(status: u16, body: Value) -> host_api::HttpResponse {
        host_api::HttpResponse {
            status,
            headers: vec![],
            body: body.to_string().into_bytes(),
        }
    }

    #[test]
    fn submit_request_builds_queue_post_with_auth_and_start_timeout() {
        let request = build_submit_request_for(
            "fal-ai/flux/schnell",
            &args(json!({"prompt": "a red fox"})),
            "secret",
            "https://queue.fal.run/",
            30.0,
        )
        .expect("request");
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, "https://queue.fal.run/fal-ai/flux/schnell");
        assert!(
            request
                .headers
                .contains(&("authorization".to_string(), "Key secret".to_string()))
        );
        assert!(
            request
                .headers
                .contains(&("x-fal-request-start-timeout".to_string(), "30".to_string()))
        );
        assert!(
            request
                .headers
                .contains(&("content-type".to_string(), "application/json".to_string()))
        );
        let body: Value =
            serde_json::from_slice(request.body.as_deref().expect("body")).expect("JSON");
        assert_eq!(body, json!({"prompt": "a red fox"}));
    }

    #[test]
    fn queue_status_from_submit_requires_status_and_urls() {
        let response = http_response(
            200,
            json!({
                "status": "IN_QUEUE",
                "request_id": "req1",
                "status_url": "https://queue.fal.run/fal-ai/flux/requests/req1/status",
                "response_url": "https://queue.fal.run/fal-ai/flux/requests/req1"
            }),
        );
        let state = queue_status_from_submit(&response).expect("state");
        assert_eq!(state.status, "IN_QUEUE");
        assert_eq!(state.request_id, "req1");

        let missing_status_url = http_response(
            200,
            json!({
                "status": "IN_QUEUE",
                "request_id": "req1",
                "response_url": "https://queue.fal.run/fal-ai/flux/requests/req1"
            }),
        );
        assert_eq!(
            queue_status_from_submit(&missing_status_url)
                .expect_err("no status_url")
                .code,
            "upstream_error"
        );

        let missing_response_url = http_response(
            200,
            json!({"status": "IN_QUEUE", "request_id": "req1", "status_url": "https://x/s"}),
        );
        assert_eq!(
            queue_status_from_submit(&missing_response_url)
                .expect_err("no response_url")
                .code,
            "upstream_error"
        );

        let missing_request_id = http_response(
            200,
            json!({
                "status": "IN_QUEUE",
                "status_url": "https://x/s",
                "response_url": "https://x/r"
            }),
        );
        assert_eq!(
            queue_status_from_submit(&missing_request_id)
                .expect_err("no request_id")
                .code,
            "upstream_error"
        );

        let unauthorized = http_response(401, json!({"detail": "Invalid API key"}));
        let error = queue_status_from_submit(&unauthorized).expect_err("401");
        assert_eq!(error.status, 401);
        assert_eq!(error.message, "Invalid API key");
    }

    #[test]
    fn classify_status_response_handles_202_completed_error_and_404() {
        let pending = http_response(202, json!({"status": "IN_PROGRESS", "request_id": "r"}));
        assert!(matches!(
            classify_status_response(&pending).expect("pending"),
            PollOutcome::Pending(_)
        ));

        let queued = http_response(200, json!({"status": "IN_QUEUE", "request_id": "r"}));
        assert!(matches!(
            classify_status_response(&queued).expect("queued"),
            PollOutcome::Pending(_)
        ));

        let completed = http_response(
            200,
            json!({
                "status": "COMPLETED",
                "request_id": "r",
                "metrics": {"inference_time": 0.4}
            }),
        );
        match classify_status_response(&completed).expect("completed") {
            PollOutcome::Completed(state) => assert_eq!(state.request_id, "r"),
            PollOutcome::Pending(_) => panic!("completed expected"),
        }

        let failed = http_response(
            200,
            json!({
                "status": "COMPLETED",
                "request_id": "r",
                "error": "runner crashed",
                "error_type": "runner_server_error"
            }),
        );
        let error = classify_status_response(&failed).expect_err("failed");
        assert_eq!(error.status, 502);
        assert_eq!(error.code, "runner_server_error");
        assert_eq!(error.message, "runner crashed");

        let odd = http_response(200, json!({"status": "WEIRD", "request_id": "r"}));
        assert_eq!(
            classify_status_response(&odd).expect_err("odd").code,
            "upstream_error"
        );

        let not_found = http_response(404, json!({"status": "NOT_FOUND"}));
        let error = classify_status_response(&not_found).expect_err("404");
        assert_eq!(error.status, 404);
        assert_eq!(error.code, "not_found");

        let server = http_response(
            500,
            json!({"detail": "boom", "error_type": "internal_error"}),
        );
        let error = classify_status_response(&server).expect_err("500");
        assert_eq!(error.status, 500);
        assert_eq!(error.code, "internal_error");
    }

    #[test]
    fn poll_budget_is_derived_from_the_entry_deadline_minus_30s() {
        assert_eq!(poll_budget_ms(Some(60_000), EntryKind::Tool), 30_000);
        assert_eq!(poll_budget_ms(Some(120_000), EntryKind::Media), 90_000);
        assert_eq!(poll_budget_ms(Some(180_000), EntryKind::Media), 150_000);
        assert_eq!(poll_budget_ms(Some(300_000), EntryKind::Media), 270_000);
        assert_eq!(poll_budget_ms(Some(900_000), EntryKind::Media), 870_000);
        assert_eq!(poll_budget_ms(None, EntryKind::Tool), 30_000);
        assert_eq!(poll_budget_ms(None, EntryKind::Media), 270_000);
        assert_eq!(
            poll_budget_ms(Some(0), EntryKind::Media),
            NO_DEADLINE_MS - 30_000
        );
        // Short deadlines never collapse below one second.
        assert_eq!(poll_budget_ms(Some(20_000), EntryKind::Tool), 1_000);
    }

    #[test]
    fn timeout_error_carries_request_id_status_url_and_response_url() {
        let error = timeout_error(
            "req-1",
            "https://queue.fal.run/fal-ai/flux/requests/req-1/status",
            "https://queue.fal.run/fal-ai/flux/requests/req-1",
            150_000,
        );
        assert_eq!(error.status, 504);
        assert_eq!(error.code, "upstream_timeout");
        assert!(error.message.contains("req-1"));
        assert!(error.message.contains("150000"));
        assert!(error.message.contains("requests/req-1/status"));
        assert!(
            error
                .message
                .contains("response_url https://queue.fal.run/fal-ai/flux/requests/req-1")
        );
        assert!(error.message.contains("fal_request_get"));
    }

    #[test]
    fn backoff_starts_at_2s_and_caps_at_10s() {
        assert_eq!(initial_poll_delay(1000), 2_000);
        assert_eq!(initial_poll_delay(50), 2_000);
        assert_eq!(initial_poll_delay(5_000), 5_000);
        assert_eq!(initial_poll_delay(10_000), 10_000);
        let mut delay = initial_poll_delay(1000);
        let cap = MAX_POLL_DELAY_MS;
        let mut seen = vec![delay];
        for _ in 0..8 {
            delay = next_delay(delay, cap);
            seen.push(delay);
        }
        assert_eq!(
            seen,
            vec![
                2_000, 3_000, 4_500, 6_750, 10_000, 10_000, 10_000, 10_000, 10_000
            ]
        );
    }

    #[test]
    fn measures_report_calls_unit_measures_and_listed_or_actual_usd() {
        // Image model priced per megapixel: flux-schnell shape.
        let price = price_from_pricing(&PricingRow {
            unit_price: Some(0.003),
            unit: "megapixels".to_string(),
        })
        .expect("price");
        let output = json!({
            "images": [{"url": "https://v3b.fal.media/x.jpg", "width": 1024, "height": 1024}],
            "seed": 1,
            "timings": {"inference": 1.2}
        });
        let measures = compute_measures(&price, &args(json!({"prompt": "x"})), &output, None);
        assert_eq!(measures["calls"], 1);
        assert_eq!(measures["images"], 1.0);
        let megapixels = measures["megapixels"].as_f64().unwrap();
        assert!((megapixels - 1.048576).abs() < 1e-9);
        let usd = measures["usd"].as_f64().unwrap();
        assert!((usd - 0.003 * megapixels).abs() < 1e-12);
        assert!(measures.get("seconds").is_none());
        assert!(measures.get("compute_seconds").is_none());

        // `usage.cost` wins over the listed estimate.
        let costed = json!({
            "images": [{"url": "u", "width": 512, "height": 512}],
            "usage": {"cost": 0.123, "total_tokens": 10}
        });
        let measures = compute_measures(&price, &args(json!({})), &costed, None);
        assert_eq!(measures["usd"], 0.123);
        assert_eq!(measures["tokens"], 10.0);
        // `image_size` preset estimates megapixels when output lacks dimensions.
        let measures = compute_measures(
            &price,
            &args(json!({"image_size": "square"})),
            &json!({"images": [{"url": "u"}]}),
            None,
        );
        let megapixels = measures["megapixels"].as_f64().unwrap();
        assert!((megapixels - 0.262144).abs() < 1e-9);

        // Compute-second pricing reports compute_seconds from metrics.inference_time.
        let compute = price_from_pricing(&PricingRow {
            unit_price: Some(0.000575),
            unit: "compute seconds".to_string(),
        })
        .expect("price");
        let measures = compute_measures(
            &compute,
            &args(json!({"image_url": "u"})),
            &json!({"image": {"url": "out", "width": 100, "height": 100}}),
            Some(2.0),
        );
        assert_eq!(measures["compute_seconds"], 2.0);
        let usd = measures["usd"].as_f64().unwrap();
        assert!((usd - 0.00115).abs() < 1e-12);

        // Per-second pricing reports seconds from output duration or input duration.
        let seconds = price_from_pricing(&PricingRow {
            unit_price: Some(0.0002),
            unit: "seconds".to_string(),
        })
        .expect("price");
        let measures = compute_measures(
            &seconds,
            &args(json!({})),
            &json!({"audio": {"url": "u"}, "duration": 5.0}),
            None,
        );
        assert_eq!(measures["seconds"], 5.0);
        assert!((measures["usd"].as_f64().unwrap() - 0.001).abs() < 1e-12);
        let measures = compute_measures(
            &seconds,
            &args(json!({"duration": 3})),
            &json!({"video": {"url": "u"}}),
            None,
        );
        assert_eq!(measures["seconds"], 3.0);

        // STT word timings give the media duration (and therefore the per-second estimate).
        let stt = price_from_pricing(&PricingRow {
            unit_price: Some(0.008),
            unit: "minutes".to_string(),
        })
        .expect("price");
        let measures = compute_measures(
            &stt,
            &args(json!({"audio_url": "https://x/a.mp3"})),
            &json!({"text": "hi", "words": [{"start": 0.0, "end": 1.2}, {"start": 1.2, "end": 5.72}]}),
            None,
        );
        assert_eq!(measures["seconds"], 5.72);
        let usd = measures["usd"].as_f64().unwrap();
        assert!((usd - 5.72 * 0.008 / 60.0).abs() < 1e-12);

        // Per-1000-characters TTS pricing reports characters from the input text.
        let characters = price_from_pricing(&PricingRow {
            unit_price: Some(0.004),
            unit: "1000 characters".to_string(),
        })
        .expect("price");
        let measures = compute_measures(
            &characters,
            &args(json!({"text": "hello world"})),
            &json!({"audio": {"url": "u"}, "duration": 1.2}),
            None,
        );
        assert_eq!(measures["characters"], 11.0);
        assert!((measures["usd"].as_f64().unwrap() - 0.004 * 11.0 / 1000.0).abs() < 1e-12);

        // Per-call opaque units use the listed unit price as the estimate.
        let calls = price_from_pricing(&PricingRow {
            unit_price: Some(0.01),
            unit: "units".to_string(),
        })
        .expect("price");
        let measures = compute_measures(&calls, &args(json!({})), &json!({"ok": true}), None);
        assert_eq!(measures["usd"], 0.01);

        // Unpriced entries omit usd unless upstream reports usage.cost.
        let measures =
            compute_measures(&empty_price(), &args(json!({})), &json!({"ok": true}), None);
        assert_eq!(measures["calls"], 1);
        assert!(measures.get("usd").is_none());
        let measures = compute_measures(
            &empty_price(),
            &args(json!({})),
            &json!({"usage": {"cost": 0.0}}),
            None,
        );
        assert_eq!(measures["usd"], 0.0);
    }

    #[test]
    fn outcome_envelope_reports_measures_with_calls() {
        let mut measures = Map::new();
        measures.insert("calls".to_string(), json!(1));
        measures.insert("usd".to_string(), json!(0.003));
        let outcome = Outcome {
            content: vec![json!({"type": "text", "text": "{}"})],
            is_error: false,
            measures,
        };
        let out: Value =
            serde_json::from_slice(&opaque_bytes(&outcome).expect("bytes")).expect("JSON");
        assert_eq!(out["schema"], OPAQUE_RESPONSE_SCHEMA);
        assert_eq!(out["is_error"], false);
        assert_eq!(out["usage"]["measures"]["calls"], 1);
        assert_eq!(out["usage"]["measures"]["usd"], 0.003);

        let read = Outcome {
            content: vec![json!({"type": "text", "text": "{}"})],
            is_error: false,
            measures: Map::new(),
        };
        let out: Value =
            serde_json::from_slice(&opaque_bytes(&read).expect("bytes")).expect("JSON");
        assert_eq!(out["usage"]["measures"]["calls"], 1);
        assert!(out["usage"]["measures"].get("usd").is_none());
    }

    #[test]
    fn request_get_urls_derive_from_owner_app_or_use_explicit_urls() {
        assert_eq!(
            queue_urls(
                "https://queue.fal.run/",
                "fal-ai/pixverse/v6/text-to-video",
                "req-1"
            )
            .expect("urls"),
            (
                "https://queue.fal.run/fal-ai/pixverse/requests/req-1/status".to_string(),
                "https://queue.fal.run/fal-ai/pixverse/requests/req-1".to_string()
            )
        );
        assert_eq!(
            queue_urls("https://queue.fal.run", "pixverse/v7/text-to-video", "a/b")
                .expect("urls")
                .0,
            "https://queue.fal.run/pixverse/v7/requests/a%2Fb/status"
        );
        assert_eq!(
            queue_urls("https://queue.fal.run", "fal-ai", "x")
                .expect_err("one segment")
                .code,
            "invalid_request"
        );

        let (status_url, response_url) = resolve_request_get_urls(
            &args(json!({"endpoint_id": "fal-ai/flux/schnell", "request_id": "req-1"})),
            "https://queue.fal.run",
        )
        .expect("derived");
        assert_eq!(
            status_url,
            "https://queue.fal.run/fal-ai/flux/requests/req-1/status"
        );
        assert_eq!(
            response_url.as_deref(),
            Some("https://queue.fal.run/fal-ai/flux/requests/req-1")
        );

        let (status_url, _) = resolve_request_get_urls(
            &args(json!({"endpoint_id": "ideogram/v4.6/edit", "id": "r"})),
            "https://queue.fal.run",
        )
        .expect("id alias");
        assert_eq!(
            status_url,
            "https://queue.fal.run/ideogram/v4.6/requests/r/status"
        );

        let (status_url, response_url) = resolve_request_get_urls(
            &args(json!({"request_id": "r", "status_url": "https://queue.fal.run/fal-ai/flux/requests/r/status"})),
            "https://queue.fal.run",
        )
        .expect("explicit status url");
        assert_eq!(
            status_url,
            "https://queue.fal.run/fal-ai/flux/requests/r/status"
        );
        assert_eq!(
            response_url.as_deref(),
            Some("https://queue.fal.run/fal-ai/flux/requests/r")
        );

        let (_, response_url) = resolve_request_get_urls(
            &args(json!({
                "request_id": "r",
                "status_url": "https://queue.fal.run/fal-ai/flux/requests/r/status",
                "response_url": "https://queue.fal.run/fal-ai/flux/requests/r/out"
            })),
            "https://queue.fal.run",
        )
        .expect("explicit response url");
        assert_eq!(
            response_url.as_deref(),
            Some("https://queue.fal.run/fal-ai/flux/requests/r/out")
        );

        assert_eq!(
            resolve_request_get_urls(&args(json!({})), "https://queue.fal.run")
                .expect_err("missing id")
                .code,
            "invalid_request"
        );
        assert_eq!(
            resolve_request_get_urls(&args(json!({"request_id": "r"})), "https://queue.fal.run")
                .expect_err("missing endpoint_id")
                .code,
            "invalid_request"
        );
        assert_eq!(
            resolve_request_get_urls(
                &args(json!({"request_id": "r", "status_url": "  "})),
                "https://queue.fal.run"
            )
            .expect_err("blank status_url")
            .code,
            "invalid_request"
        );
    }

    #[test]
    fn response_url_falls_back_and_handles_query_status_urls() {
        assert_eq!(
            response_url_or(
                Some("https://queue.fal.run/fal-ai/flux/requests/r".to_string()),
                Some("https://other".to_string())
            )
            .expect("direct"),
            "https://queue.fal.run/fal-ai/flux/requests/r"
        );
        assert_eq!(
            response_url_or(
                None,
                Some("https://queue.fal.run/fal-ai/flux/requests/r".to_string())
            )
            .expect("fallback"),
            "https://queue.fal.run/fal-ai/flux/requests/r"
        );
        assert_eq!(
            response_url_or(None, None).expect_err("missing").code,
            "upstream_error"
        );
        assert_eq!(
            response_url_from_status("https://queue.fal.run/fal-ai/flux/requests/r/status?logs=1"),
            Some("https://queue.fal.run/fal-ai/flux/requests/r".to_string())
        );
        assert_eq!(
            response_url_from_status("https://queue.fal.run/fal-ai/flux/requests/r/status/#frag"),
            Some("https://queue.fal.run/fal-ai/flux/requests/r".to_string())
        );
        assert_eq!(
            response_url_from_status("https://queue.fal.run/fal-ai/flux/requests/r"),
            None
        );
    }

    fn invocation(surface: Surface, entry: Option<&str>, payload: &[u8]) -> Invocation {
        Invocation {
            surface,
            model: None,
            entry: entry.map(str::to_string),
            payload: payload.to_vec(),
            inbound: None,
        }
    }

    #[test]
    fn parse_opaque_call_parses_arguments_and_rejects_missing_entry_or_bad_envelope() {
        let (parsed, entry) = parse_opaque_call(&invocation(
            Surface::Media,
            Some("fal_acme_model"),
            br#"{"schema":"atomic-router.opaque.request/v1","arguments":{"prompt":"x"}}"#,
        ))
        .expect("parses");
        assert_eq!(entry, "fal_acme_model");
        assert_eq!(parsed["prompt"], "x");

        assert_eq!(
            parse_opaque_call(&invocation(
                Surface::Media,
                Some("fal_acme_model"),
                br#"{"schema":"atomic-router.opaque.request/v1","arguments":[]}"#
            ))
            .expect_err("bad args")
            .code,
            "invalid_request"
        );
        assert_eq!(
            parse_opaque_call(&invocation(
                Surface::Media,
                None,
                br#"{"schema":"atomic-router.opaque.request/v1","arguments":{}}"#
            ))
            .expect_err("no entry")
            .code,
            "invalid_request"
        );
        assert_eq!(
            parse_opaque_call(&invocation(
                Surface::Media,
                Some("fal_acme_model"),
                br#"{"schema":"wrong","arguments":{}}"#
            ))
            .expect_err("bad schema")
            .code,
            "invalid_request"
        );
    }

    #[test]
    fn request_get_call_rejects_other_tool_entries() {
        let call = invocation(
            Surface::Tool,
            Some("fal_schema"),
            br#"{"schema":"atomic-router.opaque.request/v1","arguments":{}}"#,
        );
        assert_eq!(
            request_get_call(&call, "key", "https://queue.fal.run")
                .expect_err("wrong entry")
                .code,
            "invalid_request"
        );
    }

    #[test]
    fn map_endpoint_kinds_timeouts_tags_and_descriptions() {
        let endpoint = json!({
            "endpoint_id": "fal-ai/flux/schnell",
            "metadata": {
                "display_name": "FLUX.1 [schnell]",
                "description": "Generate images fast.",
                "category": "text-to-image",
                "tags": ["image", "fast"]
            }
        });
        let schema = SchemaExtraction::Schema("{\"type\":\"object\"}".to_string());
        let price = price_rules(&[("megapixels", 0.003, 1.0), ("usd", 1.0, 1.0)]);
        let entry =
            map_endpoint(&endpoint, Some(&schema), price, Some("megapixels")).expect("entry");
        assert_eq!(entry.kind, EntryKind::Media);
        assert_eq!(entry.name, "fal_fal-ai_flux_schnell");
        assert_eq!(entry.timeout_ms, 180_000);
        assert!(
            entry
                .description
                .contains("fal endpoint fal-ai/flux/schnell")
        );
        assert!(entry.description.contains("$0.003 per megapixel"));
        assert_eq!(entry.tags[0], "fal");
        assert_eq!(entry.tags[1], "media");
        assert!(entry.tags.contains(&"image".to_string()));
        assert!(entry.tags.contains(&"fal-ai".to_string()));
        assert!(entry.tags.contains(&"text-to-image".to_string()));

        // Tool category: kind tool, 60 s deadline, tools tag.
        let llm = json!({
            "endpoint_id": "fal-ai/bytedance/seed/v2/mini",
            "metadata": {"display_name": "Seed", "description": "LLM.", "category": "llm"}
        });
        let entry = map_endpoint(&llm, Some(&schema), empty_price(), None).expect("entry");
        assert_eq!(entry.kind, EntryKind::Tool);
        assert_eq!(entry.timeout_ms, 60_000);
        assert_eq!(entry.tags[1], "tools");
        assert!(entry.description.contains("no listed price"));

        // Video: 900 s; training: 900 s + training tag; no-POST realtime: 120 s + tags.
        let video = json!({
            "endpoint_id": "fal-ai/pixverse/v6/text-to-video",
            "metadata": {"category": "text-to-video", "description": "Video."}
        });
        assert_eq!(
            map_endpoint(&video, Some(&schema), empty_price(), None)
                .expect("entry")
                .timeout_ms,
            900_000
        );
        let training = json!({
            "endpoint_id": "acme/trainer",
            "metadata": {"category": "training", "description": "Train."}
        });
        let entry = map_endpoint(&training, Some(&schema), empty_price(), None).expect("entry");
        assert_eq!(entry.timeout_ms, 900_000);
        assert!(entry.tags.contains(&"training".to_string()));

        let realtime = json!({
            "endpoint_id": "xai/grok-voice/realtime",
            "metadata": {"category": "speech-to-speech", "description": "Realtime."}
        });
        let entry = map_endpoint(
            &realtime,
            Some(&SchemaExtraction::NoPost),
            empty_price(),
            None,
        )
        .expect("entry");
        assert_eq!(entry.timeout_ms, 120_000);
        assert!(entry.tags.contains(&"realtime".to_string()));
        assert!(entry.tags.contains(&"schema_unavailable".to_string()));
        assert!(entry.input_schema.contains("xai/grok-voice/realtime"));

        // Retiring: tag + replacement in the description.
        let retiring = json!({
            "endpoint_id": "acme/old",
            "metadata": {"category": "text-to-image", "description": "Old model."},
            "retires_at": "2027-02-01T08:00:00.000Z",
            "replacement": "acme/new"
        });
        let entry = map_endpoint(&retiring, Some(&schema), empty_price(), None).expect("entry");
        assert!(entry.tags.contains(&"retiring".to_string()));
        assert!(
            entry
                .description
                .contains("retires_at 2027-02-01T08:00:00.000Z")
        );
        assert!(entry.description.contains("replacement acme/new"));

        // Free price gets the `free` tag; opaque units mention the billing unit.
        let free = price_rules(&[("calls", 0.0, 1.0), ("usd", 1.0, 1.0)]);
        let entry = map_endpoint(&retiring, Some(&schema), free, Some("units")).expect("entry");
        assert!(entry.tags.contains(&"free".to_string()));
    }
}
