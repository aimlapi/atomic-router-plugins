//! fal.ai provider module (`fal`) for atomic-router (D126, D290–D296, D304).
//!
//! Every fal model is a per-model `Entry` (`kind` `media` or `tool`, name
//! `fal_<slug(endpoint_id)>`, own compacted Queue OpenAPI input schema, unit price from
//! `/v1/models/pricing` with `usd:1/1`) synced into `/data/catalog.json` (`schema_version:
//! 2`). Two helpers are always present: `fal_schema` (raw Queue OpenAPI, free) and
//! `fal_request_get` (free read of a queued request, supersedes `video_get`). Invocation
//! uses the fal Queue API (`POST {base_url}/{endpoint_id}` → poll `status_url` → GET
//! `response_url`) inside the entry deadline (`timeout_ms − 30 s` poll budget, D295).
//! `describe()` is offline: the snapshot entries or the 2-helper baseline when the
//! snapshot is absent/v1/malformed.

mod catalog;
mod opaque;
mod schemas;

use std::collections::BTreeSet;

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Value, json};

struct Component;

const CONTRACT: &str = "atomic-router:provider@0.4.0";
const CATALOG_TTL_S: u32 = 86400;
const DEFAULT_BASE_URL: &str = "https://queue.fal.run";
pub(crate) const DEFAULT_API_BASE_URL: &str = "https://api.fal.ai";
pub(crate) const DEFAULT_FAL_BASE_URL: &str = "https://fal.ai";
pub(crate) const FAL_SCHEMA_NAME: &str = "fal_schema";
const FAL_SCHEMA_INPUT_SCHEMA: &str = r###"{"type":"object","properties":{"endpoint_id":{"type":"string","description":"fal endpoint id, e.g. testorg/model-one"}},"required":["endpoint_id"],"additionalProperties":true}"###;
const OPAQUE_REQUEST_SCHEMA: &str = "atomic-router.opaque.request/v1";
const OPAQUE_RESPONSE_SCHEMA: &str = "atomic-router.opaque.response/v1";
const DEFAULT_START_TIMEOUT_S: f64 = 30.0;
const MAX_START_TIMEOUT_S: f64 = 3600.0;
const DEFAULT_POLL_MS: f64 = 1000.0;
const MIN_POLL_MS: f64 = 50.0;
const MAX_POLL_MS: f64 = 10_000.0;
const MAX_SYNC_ENTRIES: usize = 8192;

fn price_rules(rules: &[(&str, f64, f64)]) -> Price {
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

fn setting(
    name: &str,
    kind: SettingKind,
    required: bool,
    default: Option<&str>,
    description: &str,
) -> Setting {
    Setting {
        name: name.to_string(),
        kind,
        required,
        default: default.map(str::to_string),
        description: Some(description.to_string()),
    }
}

fn fal_schema_entry() -> Entry {
    Entry {
        kind: EntryKind::Tool,
        manifest: Manifest {
            name: FAL_SCHEMA_NAME.to_string(),
            description: "Fetch the raw fal Queue OpenAPI document (input and output JSON Schemas, 7–40 KB) for a fal endpoint id such as testorg/model-one; every fal_<endpoint> entry already carries its compacted input schema, use this for the output schema or the full document. Free: calls 0.".to_string(),
            input_schema: FAL_SCHEMA_INPUT_SCHEMA.to_string(),
            output_schema: None,
            tags: vec!["fal".to_string(), "schema".to_string(), "openapi".to_string()],
            price: price_rules(&[("calls", 0.0, 1.0)]),
            timeout_ms: None,
        },
    }
}

fn fal_request_get_entry() -> Entry {
    Entry {
        kind: EntryKind::Tool,
        manifest: Manifest {
            name: opaque::FAL_REQUEST_GET_NAME.to_string(),
            description: "Read a queued fal request by endpoint_id + request_id (or status_url/response_url): GET status_url, then response_url when COMPLETED; a pending request returns the queue status JSON. Use the request_id/status_url/response_url named in a 504 timeout error to resume. Free read: calls 0, no usd.".to_string(),
            input_schema: opaque::FAL_REQUEST_GET_INPUT_SCHEMA.to_string(),
            output_schema: None,
            tags: vec![
                "fal".to_string(),
                "tools".to_string(),
                "request".to_string(),
                "resume".to_string(),
            ],
            price: price_rules(&[("calls", 0.0, 1.0)]),
            timeout_ms: None,
        },
    }
}

/// The helper entries present in both the baseline and the full descriptor.
fn static_entries() -> Vec<Entry> {
    vec![fal_schema_entry(), fal_request_get_entry()]
}

fn entries_with_snapshot(snapshot: Vec<Entry>) -> Vec<Entry> {
    let mut entries = static_entries();
    let mut seen: BTreeSet<String> = entries
        .iter()
        .map(|entry| entry.manifest.name.clone())
        .collect();
    for entry in snapshot {
        if entries.len() >= MAX_SYNC_ENTRIES {
            break;
        }
        if seen.insert(entry.manifest.name.clone()) {
            entries.push(entry);
        }
    }
    entries
}

fn describe_entries() -> Vec<Entry> {
    entries_with_snapshot(catalog::snapshot_entries())
}

fn descriptor() -> Descriptor {
    Descriptor {
        contract: CONTRACT.to_string(),
        models: vec![],
        entries: describe_entries(),
        skills: vec![],
        settings: vec![
            setting(
                "api_key",
                SettingKind::Secret,
                true,
                None,
                "fal.ai API key (Authorization: Key <key>)",
            ),
            setting(
                "base_url",
                SettingKind::Url,
                false,
                Some(DEFAULT_BASE_URL),
                "fal queue base URL (POST {base_url}/{endpoint_id})",
            ),
            setting(
                "start_timeout_s",
                SettingKind::Number,
                false,
                Some("30"),
                "X-Fal-Request-Start-Timeout header in seconds (> 0, at most 3600)",
            ),
            setting(
                "poll_ms",
                SettingKind::Number,
                false,
                Some("1000"),
                "Initial queue status poll delay in milliseconds (50-10000; at least 2000 is used; backs off x1.5 to 10000 ms)",
            ),
            setting(
                "api_base_url",
                SettingKind::Url,
                false,
                Some(DEFAULT_API_BASE_URL),
                "fal model listing, OpenAPI and pricing API base URL (sync)",
            ),
            setting(
                "fal_base_url",
                SettingKind::Url,
                false,
                Some(DEFAULT_FAL_BASE_URL),
                "fal.ai OpenAPI base URL (fal_schema)",
            ),
        ],
        hosts: vec![
            "queue.fal.run".to_string(),
            "api.fal.ai".to_string(),
            "fal.ai".to_string(),
        ],
        dependencies: vec![],
        catalog_ttl_s: CATALOG_TTL_S,
        oauth: None,
    }
}

pub(crate) fn should_sync_with(api_key: Option<&str>) -> Option<String> {
    api_key
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
}

fn fal_schema_call(call: &Invocation) -> Result<CallResult, ProviderError> {
    let entry = call.entry.as_deref().unwrap_or("");
    if entry != FAL_SCHEMA_NAME {
        return Err(provider_error(
            400,
            "invalid_request",
            format!("unknown tool entry `{entry}`"),
        ));
    }
    let request = parse_envelope(&call.payload, OPAQUE_REQUEST_SCHEMA, "tool")?;
    let args = match request.get("arguments") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(object)) => object.clone(),
        Some(_) => {
            return Err(provider_error(
                400,
                "invalid_request",
                "opaque payload arguments must be a JSON object",
            ));
        }
    };
    let endpoint_id = args
        .get("endpoint_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            provider_error(400, "invalid_request", "fal_schema requires `endpoint_id`")
        })?;
    let fal_base = setting_base_url("fal_base_url", DEFAULT_FAL_BASE_URL);
    let url = format!(
        "{fal_base}/api/openapi/queue/openapi.json?endpoint_id={}",
        percent_encode(endpoint_id)
    );
    let response = fetch(host_api::HttpRequest {
        method: "GET".to_string(),
        url,
        headers: vec![("accept".to_string(), "application/json".to_string())],
        body: None,
    })?;
    if !(200..300).contains(&response.status) {
        return Err(upstream_http_error(response.status, &response.body));
    }
    let _: Value = parse_json_body(&response.body)?;
    let text = String::from_utf8_lossy(&response.body).to_string();
    let out = json!({
        "schema": OPAQUE_RESPONSE_SCHEMA,
        "content": [{"type": "text", "text": text}],
        "is_error": false,
        "usage": {"measures": {"calls": 1}},
    });
    let bytes = serde_json::to_vec(&out)
        .map_err(|error| provider_error(500, "internal", format!("serialize response: {error}")))?;
    Ok(CallResult::Complete(bytes))
}

pub(crate) fn provider_error(status: u16, code: &str, message: impl Into<String>) -> ProviderError {
    ProviderError {
        status,
        code: code.to_string(),
        message: message.into(),
    }
}

pub(crate) fn setting_nonempty(name: &str) -> Option<String> {
    host_api::get_setting(name)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub(crate) fn setting_base_url(name: &str, default: &str) -> String {
    setting_nonempty(name)
        .unwrap_or_else(|| default.to_string())
        .trim_end_matches('/')
        .to_string()
}

fn validate_optional_url(name: &str, value: Option<&str>) -> Result<(), ProviderError> {
    if let Some(value) = value {
        let trimmed = value.trim();
        if trimmed.is_empty() || !valid_http_url(trimmed) {
            return Err(provider_error(
                400,
                "invalid_setting",
                format!("{name} must be an http(s) URL"),
            ));
        }
    }
    Ok(())
}

fn valid_http_url(value: &str) -> bool {
    let Some(rest) = value
        .strip_prefix("http://")
        .or_else(|| value.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.chars().any(char::is_whitespace) {
        return false;
    }
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    if hostport.is_empty() {
        return false;
    }
    let host = if let Some(stripped) = hostport.strip_prefix('[') {
        match stripped.split_once(']') {
            Some((host, _)) => host,
            None => return false,
        }
    } else if let Some((host, port)) = hostport.rsplit_once(':') {
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        host
    } else {
        hostport
    };
    !host.is_empty()
}

pub(crate) fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

/// Parses a present numeric setting; absent or blank is `None`.
fn parse_number_setting(name: &str, raw: Option<&str>) -> Result<Option<f64>, ProviderError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let value: f64 = trimmed
        .parse()
        .map_err(|_| provider_error(400, "invalid_setting", format!("{name} must be a number")))?;
    if !value.is_finite() {
        return Err(provider_error(
            400,
            "invalid_setting",
            format!("{name} must be a finite number"),
        ));
    }
    Ok(Some(value))
}

/// Validates the settings `install()` sees. Absent values are tolerated (D87); a present
/// empty `api_key`, a non-http(s) `base_url`, or an out-of-range `start_timeout_s` /
/// `poll_ms` is `invalid_setting`.
fn validate_settings(
    api_key: Option<&str>,
    base_url: Option<&str>,
    start_timeout_s: Option<&str>,
    poll_ms: Option<&str>,
) -> Result<(), ProviderError> {
    if let Some(api_key) = api_key
        && api_key.trim().is_empty()
    {
        return Err(provider_error(
            400,
            "invalid_setting",
            "api_key must not be empty",
        ));
    }
    if let Some(base_url) = base_url {
        let trimmed = base_url.trim();
        if trimmed.is_empty() || !valid_http_url(trimmed) {
            return Err(provider_error(
                400,
                "invalid_setting",
                "base_url must be an http(s) URL",
            ));
        }
    }
    if let Some(value) = parse_number_setting("start_timeout_s", start_timeout_s)?
        && !(value > 0.0 && value <= MAX_START_TIMEOUT_S)
    {
        return Err(provider_error(
            400,
            "invalid_setting",
            "start_timeout_s must be greater than 0 and at most 3600",
        ));
    }
    if let Some(value) = parse_number_setting("poll_ms", poll_ms)?
        && !(MIN_POLL_MS..=MAX_POLL_MS).contains(&value)
    {
        return Err(provider_error(
            400,
            "invalid_setting",
            "poll_ms must be between 50 and 10000",
        ));
    }
    Ok(())
}

fn invoke_number_setting(
    name: &str,
    default: f64,
    valid: impl Fn(f64) -> bool,
    rule: &str,
) -> Result<f64, ProviderError> {
    let raw = host_api::get_setting(name);
    let value = parse_number_setting(name, raw.as_deref())?.unwrap_or(default);
    if !valid(value) {
        return Err(provider_error(
            400,
            "invalid_setting",
            format!("{name} must be {rule}"),
        ));
    }
    Ok(value)
}

/// Formats a seconds value for `X-Fal-Request-Start-Timeout` (`30`, `1.5`).
pub(crate) fn format_seconds(value: f64) -> String {
    if value.fract() == 0.0 {
        return format!("{}", value as u64);
    }
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

pub(crate) fn request_headers(
    api_key: &str,
    accept: &str,
    content_type: Option<&str>,
    start_timeout_s: Option<f64>,
) -> Vec<(String, String)> {
    let mut headers = vec![
        ("authorization".to_string(), format!("Key {api_key}")),
        ("accept".to_string(), accept.to_string()),
    ];
    if let Some(content_type) = content_type {
        headers.push(("content-type".to_string(), content_type.to_string()));
    }
    if let Some(seconds) = start_timeout_s {
        headers.push((
            "x-fal-request-start-timeout".to_string(),
            format_seconds(seconds),
        ));
    }
    headers
}

fn fetch(request: host_api::HttpRequest) -> Result<host_api::HttpResponse, ProviderError> {
    host_api::http_fetch(&request).map_err(|error| provider_error(502, "upstream_error", error))
}

pub(crate) fn http_get_json(
    url: &str,
    api_key: &str,
) -> Result<host_api::HttpResponse, ProviderError> {
    fetch(host_api::HttpRequest {
        method: "GET".to_string(),
        url: url.to_string(),
        headers: request_headers(api_key, "application/json", None, None),
        body: None,
    })
}

pub(crate) fn parse_envelope(
    payload: &[u8],
    schema: &str,
    surface: &str,
) -> Result<serde_json::Map<String, Value>, ProviderError> {
    let value: Value = serde_json::from_slice(payload).map_err(|error| {
        provider_error(
            400,
            "invalid_request",
            format!("invalid {surface} payload: {error}"),
        )
    })?;
    let request = value.as_object().ok_or_else(|| {
        provider_error(
            400,
            "invalid_request",
            format!("{surface} payload must be a JSON object"),
        )
    })?;
    match request.get("schema").and_then(Value::as_str) {
        Some(found) if found == schema => Ok(request.clone()),
        Some(other) => Err(provider_error(
            400,
            "invalid_request",
            format!("{surface} payload schema is `{other}`"),
        )),
        None => Err(provider_error(
            400,
            "invalid_request",
            format!("{surface} payload has no schema"),
        )),
    }
}

pub(crate) fn parse_json_body(body: &[u8]) -> Result<Value, ProviderError> {
    serde_json::from_slice(body).map_err(|error| {
        provider_error(
            502,
            "upstream_error",
            format!("upstream returned invalid JSON: {error}"),
        )
    })
}

pub(crate) fn json_bytes(value: &Value) -> Result<Vec<u8>, ProviderError> {
    serde_json::to_vec(value)
        .map_err(|error| provider_error(500, "internal", format!("serialize response: {error}")))
}

/// Percent-encodes a URL query/path segment (unreserved `[A-Za-z0-9-._~]` kept).
pub(crate) fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let c = byte as char;
        if c.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(c);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) async fn sleep_ms(ms: u64) {
    atomic_router_provider_sdk::wasi::clocks::monotonic_clock::wait_for(
        ms.saturating_mul(1_000_000),
    )
    .await;
}

fn extract_error(value: &Value) -> (String, String) {
    let mut code = "upstream_error".to_string();
    let mut message = String::new();
    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        match error {
            Value::Object(object) => {
                if let Some(found) = object
                    .get("code")
                    .and_then(Value::as_str)
                    .filter(|code| !code.is_empty())
                {
                    code = found.to_string();
                } else if let Some(found) = object
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|kind| !kind.is_empty())
                {
                    code = found.to_string();
                }
                if let Some(found) = object
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|message| !message.is_empty())
                {
                    message = found.to_string();
                } else if let Some(found) = object
                    .get("detail")
                    .and_then(Value::as_str)
                    .filter(|detail| !detail.is_empty())
                {
                    message = found.to_string();
                }
            }
            Value::String(text) if !text.is_empty() => message = text.clone(),
            _ => {}
        }
    }
    if let Some(found) = value
        .get("error_type")
        .and_then(Value::as_str)
        .filter(|kind| !kind.is_empty())
    {
        code = found.to_string();
    }
    if message.is_empty() {
        match value.get("detail") {
            Some(Value::String(text)) if !text.is_empty() => message = text.clone(),
            Some(Value::Array(items)) => {
                let parts: Vec<String> = items
                    .iter()
                    .filter_map(|item| {
                        item.get("msg")
                            .and_then(Value::as_str)
                            .or_else(|| item.get("detail").and_then(Value::as_str))
                            .or_else(|| item.as_str())
                    })
                    .map(str::to_string)
                    .collect();
                if !parts.is_empty() {
                    message = parts.join("; ");
                }
                if code == "upstream_error"
                    && let Some(found) = items
                        .first()
                        .and_then(|item| item.get("type"))
                        .and_then(Value::as_str)
                        .filter(|kind| !kind.is_empty())
                {
                    code = found.to_string();
                }
            }
            _ => {}
        }
    }
    if message.is_empty()
        && let Some(found) = value
            .get("message")
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
    {
        message = found.to_string();
    }
    if value.get("status").and_then(Value::as_str) == Some("NOT_FOUND") {
        if code == "upstream_error" {
            code = "not_found".to_string();
        }
        if message.is_empty() {
            message = "fal request not found".to_string();
        }
    }
    if message.is_empty() {
        message = "upstream error".to_string();
    }
    (code, truncate(&message, 500))
}

pub(crate) fn upstream_http_error(status: u16, body: &[u8]) -> ProviderError {
    let mut code = "upstream_error".to_string();
    let mut message = String::new();
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        let (found_code, found_message) = extract_error(&value);
        if found_code != "upstream_error" {
            code = found_code;
        }
        if found_message != "upstream error" {
            message = found_message;
        }
    }
    if message.is_empty() {
        let text = String::from_utf8_lossy(body).trim().to_string();
        message = if text.is_empty() {
            format!("upstream returned HTTP {status}")
        } else {
            truncate(&text, 500)
        };
    }
    ProviderError {
        status,
        code,
        message,
    }
}

impl atomic_router_provider_sdk::exports::atomic_router::provider::provider::Guest for Component {
    fn describe() -> Result<Descriptor, ProviderError> {
        Ok(descriptor())
    }

    fn install() -> Result<InstallReport, ProviderError> {
        let api_key = host_api::get_setting("api_key");
        let base_url = host_api::get_setting("base_url");
        let start_timeout_s = host_api::get_setting("start_timeout_s");
        let poll_ms = host_api::get_setting("poll_ms");
        let api_base_url = host_api::get_setting("api_base_url");
        let fal_base_url = host_api::get_setting("fal_base_url");
        validate_settings(
            api_key.as_deref(),
            base_url.as_deref(),
            start_timeout_s.as_deref(),
            poll_ms.as_deref(),
        )?;
        validate_optional_url("api_base_url", api_base_url.as_deref())?;
        validate_optional_url("fal_base_url", fal_base_url.as_deref())?;
        if api_key.is_none() {
            host_api::log(
                host_api::LogLevel::Warn,
                "fal: api_key is not set; set it before invoking",
            );
        }
        Ok(InstallReport { message: None })
    }

    fn sync() -> Result<SyncReport, ProviderError> {
        catalog::sync_catalog()
    }

    async fn invoke(call: Invocation) -> Result<CallResult, ProviderError> {
        let entry = call.entry.as_deref().unwrap_or("");
        match call.surface {
            Surface::Tool if entry == FAL_SCHEMA_NAME => return fal_schema_call(&call),
            Surface::Tool | Surface::Media => {}
            _ => {
                return Err(provider_error(
                    400,
                    "unsupported_surface",
                    "fal supports entry invocations (media and tool) plus fal_schema and fal_request_get",
                ));
            }
        }
        let api_key = setting_nonempty("api_key")
            .ok_or_else(|| provider_error(400, "missing_setting", "api_key"))?;
        let base_url = setting_nonempty("base_url")
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
            .trim_end_matches('/')
            .to_string();
        if entry == opaque::FAL_REQUEST_GET_NAME {
            return opaque::request_get_call(&call, &api_key, &base_url);
        }
        let start_timeout_s = invoke_number_setting(
            "start_timeout_s",
            DEFAULT_START_TIMEOUT_S,
            |value| value > 0.0 && value <= MAX_START_TIMEOUT_S,
            "greater than 0 and at most 3600",
        )?;
        let poll_ms = invoke_number_setting(
            "poll_ms",
            DEFAULT_POLL_MS,
            |value| (MIN_POLL_MS..=MAX_POLL_MS).contains(&value),
            "between 50 and 10000",
        )?
        .round() as u64;
        let settings = opaque::QueueSettings {
            start_timeout_s,
            poll_ms,
        };
        opaque::invoke_entry(&call, &api_key, &base_url, &settings).await
    }
}

atomic_router_provider_sdk::export!(Component);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{CatalogEntry, parse_snapshot, snapshot_value};
    use crate::schemas::{MAX_INPUT_SCHEMA_BYTES, SchemaExtraction};

    fn sample_catalog_entry(index: usize) -> CatalogEntry {
        CatalogEntry {
            kind: if index.is_multiple_of(24) {
                EntryKind::Tool
            } else {
                EntryKind::Media
            },
            name: format!("fal_acme_model-{index}"),
            endpoint_id: format!("acme/model-{index}"),
            description: "Acme model (fal endpoint acme/model; unit price $0.003 per megapixel)"
                .to_string(),
            input_schema: r#"{"type":"object","properties":{"prompt":{"type":"string"}},"required":["prompt"],"additionalProperties":true}"#.to_string(),
            tags: vec![
                "fal".to_string(),
                "media".to_string(),
                "image".to_string(),
                "acme".to_string(),
                "text-to-image".to_string(),
            ],
            price: price_rules(&[("megapixels", 0.003, 1.0), ("usd", 1.0, 1.0)]),
            timeout_ms: 180_000,
        }
    }

    #[test]
    fn baseline_descriptor_has_two_helpers_and_settings() {
        let descriptor = descriptor();
        assert_eq!(descriptor.contract, CONTRACT);
        assert!(descriptor.models.is_empty());
        assert!(descriptor.skills.is_empty());
        assert_eq!(
            descriptor.hosts,
            vec![
                "queue.fal.run".to_string(),
                "api.fal.ai".to_string(),
                "fal.ai".to_string()
            ]
        );
        assert!(descriptor.dependencies.is_empty());
        assert_eq!(descriptor.catalog_ttl_s, CATALOG_TTL_S);
        assert_eq!(CATALOG_TTL_S, 86400);
        // No snapshot at /data/catalog.json in host-target tests: the 2-helper baseline.
        assert_eq!(descriptor.entries.len(), 2);
        let schema_entry = descriptor
            .entries
            .iter()
            .find(|entry| entry.manifest.name == FAL_SCHEMA_NAME)
            .expect("fal_schema entry");
        assert_eq!(schema_entry.kind, EntryKind::Tool);
        assert_eq!(schema_entry.manifest.price.rules.len(), 1);
        assert_eq!(schema_entry.manifest.price.rules[0].measure, "calls");
        assert_eq!(schema_entry.manifest.price.rules[0].rate, 0.0);
        let get_entry = descriptor
            .entries
            .iter()
            .find(|entry| entry.manifest.name == opaque::FAL_REQUEST_GET_NAME)
            .expect("fal_request_get entry");
        assert_eq!(get_entry.kind, EntryKind::Tool);
        assert_eq!(get_entry.manifest.price.rules[0].rate, 0.0);
        let get_schema: Value =
            serde_json::from_str(&get_entry.manifest.input_schema).expect("json");
        assert_eq!(get_schema["type"], "object");
        assert!(get_schema["properties"]["request_id"].is_object());
        assert!(get_schema["properties"]["status_url"].is_object());
        assert_eq!(descriptor.settings.len(), 6);
        assert_eq!(descriptor.settings[0].name, "api_key");
        assert_eq!(descriptor.settings[0].kind, SettingKind::Secret);
        assert!(descriptor.settings[0].required);
        assert_eq!(descriptor.settings[0].default, None);
        assert_eq!(descriptor.settings[1].name, "base_url");
        assert_eq!(descriptor.settings[1].kind, SettingKind::Url);
        assert!(!descriptor.settings[1].required);
        assert_eq!(
            descriptor.settings[1].default.as_deref(),
            Some(DEFAULT_BASE_URL)
        );
        assert_eq!(descriptor.settings[2].name, "start_timeout_s");
        assert_eq!(descriptor.settings[2].default.as_deref(), Some("30"));
        assert_eq!(descriptor.settings[3].name, "poll_ms");
        assert_eq!(descriptor.settings[3].default.as_deref(), Some("1000"));
        assert_eq!(descriptor.settings[4].name, "api_base_url");
        assert_eq!(
            descriptor.settings[4].default.as_deref(),
            Some(DEFAULT_API_BASE_URL)
        );
        assert_eq!(descriptor.settings[5].name, "fal_base_url");
        assert_eq!(
            descriptor.settings[5].default.as_deref(),
            Some(DEFAULT_FAL_BASE_URL)
        );
    }

    #[test]
    fn settings_validation_accepts_defaults_and_rejects_bad_values() {
        assert!(validate_settings(None, None, None, None).is_ok());
        assert!(
            validate_settings(
                Some("key"),
                Some(DEFAULT_BASE_URL),
                Some("30"),
                Some("1000")
            )
            .is_ok()
        );
        assert!(
            validate_settings(
                Some("key"),
                Some("http://127.0.0.1:8080"),
                Some("1.5"),
                Some("50")
            )
            .is_ok()
        );
        assert!(validate_settings(Some("  "), None, None, None).is_err());
        assert_eq!(
            validate_settings(Some(""), None, None, None)
                .expect_err("empty key")
                .code,
            "invalid_setting"
        );
        for bad in ["", "ftp://x", "https://", "not a url"] {
            assert_eq!(
                validate_settings(None, Some(bad), None, None)
                    .expect_err("bad base")
                    .code,
                "invalid_setting"
            );
        }
        for bad in ["abc", "0", "-1", "3601", "inf"] {
            assert_eq!(
                validate_settings(None, None, Some(bad), None)
                    .expect_err("bad start timeout")
                    .code,
                "invalid_setting",
                "{bad}"
            );
        }
        for bad in ["abc", "49", "10001", "-5"] {
            assert_eq!(
                validate_settings(None, None, None, Some(bad))
                    .expect_err("bad poll")
                    .code,
                "invalid_setting",
                "{bad}"
            );
        }
    }

    #[test]
    fn request_headers_carry_key_and_start_timeout() {
        let headers = request_headers(
            "secret",
            "application/json",
            Some("application/json"),
            Some(30.0),
        );
        assert!(headers.contains(&("authorization".to_string(), "Key secret".to_string())));
        assert!(headers.contains(&("accept".to_string(), "application/json".to_string())));
        assert!(headers.contains(&("content-type".to_string(), "application/json".to_string())));
        assert!(headers.contains(&("x-fal-request-start-timeout".to_string(), "30".to_string())));
        let headers = request_headers("secret", "application/json", None, None);
        assert!(!headers.iter().any(|(name, _)| name == "content-type"));
        assert!(
            !headers
                .iter()
                .any(|(name, _)| name == "x-fal-request-start-timeout")
        );
        assert_eq!(format_seconds(30.0), "30");
        assert_eq!(format_seconds(1.5), "1.5");
        assert_eq!(format_seconds(0.25), "0.25");
    }

    #[test]
    fn http_error_mapping_understands_fal_shapes() {
        let error = upstream_http_error(
            422,
            br#"{"detail":[{"loc":["body","prompt"],"msg":"Field required","type":"missing"}]}"#,
        );
        assert_eq!(error.status, 422);
        assert_eq!(error.code, "missing");
        assert_eq!(error.message, "Field required");

        let error = upstream_http_error(
            500,
            br#"{"detail":"runner failed","error_type":"runner_server_error"}"#,
        );
        assert_eq!(error.status, 500);
        assert_eq!(error.code, "runner_server_error");
        assert_eq!(error.message, "runner failed");

        let error = upstream_http_error(404, br#"{"status":"NOT_FOUND"}"#);
        assert_eq!(error.status, 404);
        assert_eq!(error.code, "not_found");

        let error = upstream_http_error(401, br#"{"detail":"Invalid API key"}"#);
        assert_eq!(error.status, 401);
        assert_eq!(error.code, "upstream_error");
        assert_eq!(error.message, "Invalid API key");

        let error = upstream_http_error(503, b"");
        assert_eq!(error.code, "upstream_error");
        assert!(error.message.contains("503"));
    }

    #[test]
    fn parse_number_setting_handles_absent_blank_and_invalid() {
        assert_eq!(parse_number_setting("poll_ms", None).expect("none"), None);
        assert_eq!(
            parse_number_setting("poll_ms", Some("  ")).expect("blank"),
            None
        );
        assert_eq!(
            parse_number_setting("poll_ms", Some(" 750 ")).expect("number"),
            Some(750.0)
        );
        assert_eq!(
            parse_number_setting("poll_ms", Some("nope"))
                .expect_err("invalid")
                .code,
            "invalid_setting"
        );
        assert_eq!(
            parse_number_setting("poll_ms", Some("NaN"))
                .expect_err("nan")
                .code,
            "invalid_setting"
        );
    }

    #[test]
    fn validates_optional_catalog_base_urls() {
        assert!(validate_optional_url("api_base_url", None).is_ok());
        assert!(validate_optional_url("api_base_url", Some("https://api.fal.ai")).is_ok());
        assert!(validate_optional_url("fal_base_url", Some("http://127.0.0.1:8080")).is_ok());
        for bad in ["", "  ", "ftp://x", "https://", "not a url"] {
            assert_eq!(
                validate_optional_url("fal_base_url", Some(bad))
                    .expect_err("bad url")
                    .code,
                "invalid_setting"
            );
        }
    }

    #[test]
    fn sync_noop_without_key() {
        assert_eq!(should_sync_with(None), None);
        assert_eq!(should_sync_with(Some("  ")), None);
        assert_eq!(should_sync_with(Some(" key ")), Some("key".to_string()));
    }

    #[test]
    fn full_descriptor_with_1497_model_entries_validates_contract_limits() {
        let dynamic: Vec<CatalogEntry> = (0..1497).map(sample_catalog_entry).collect();
        let encoded = snapshot_value(&dynamic, 1_767_000_000_000);
        assert_eq!(encoded["schema_version"], 2);
        let decoded = parse_snapshot(&encoded).expect("snapshot round-trip");
        assert_eq!(decoded.len(), 1497);
        let descriptor_entries = entries_with_snapshot(
            decoded
                .iter()
                .map(crate::catalog::entry_to_descriptor)
                .collect(),
        );
        assert_eq!(descriptor_entries.len(), 1499);
        let tools = descriptor_entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::Tool)
            .count();
        let media = descriptor_entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::Media)
            .count();
        assert_eq!(tools + media, 1499);
        assert_eq!(tools, 2 + 63); // helpers + every 24th index (0, 24, ...)
        let mut names = BTreeSet::new();
        let mut mcp_names = BTreeSet::new();
        for entry in &descriptor_entries {
            let manifest = &entry.manifest;
            assert!(manifest.name.chars().count() <= 128);
            assert!(names.insert(manifest.name.clone()));
            let mcp = format!("local_atomic_router_provider_fal__{}", manifest.name);
            assert!(mcp_names.insert(mcp));
            assert!(manifest.description.chars().count() <= 1200 + 200);
            let schema: Value =
                serde_json::from_str(&manifest.input_schema).expect("input_schema JSON");
            assert!(schema.is_object());
            assert_eq!(schema["type"], "object");
            assert!(manifest.input_schema.len() <= MAX_INPUT_SCHEMA_BYTES);
            assert!(manifest.tags.len() <= 16);
            for tag in &manifest.tags {
                assert!(!tag.is_empty() && tag.chars().count() <= 64);
            }
            assert_eq!(manifest.price.currency, "USD");
            assert!(manifest.price.rules.len() <= 64);
            assert!(manifest.output_schema.is_none());
        }
        // Every per-model entry pins its own deadline; the two helpers inherit the host
        // tool deadline (None).
        let with_timeout = descriptor_entries
            .iter()
            .filter(|entry| entry.manifest.timeout_ms.is_some())
            .count();
        assert_eq!(with_timeout, 1497);
        // Serialized descriptor size stays far below the 64 MiB cap.
        let descriptor_json: Vec<Value> = descriptor_entries
            .iter()
            .map(|entry| {
                json!({
                    "kind": catalog::kind_token(entry.kind),
                    "manifest": {
                        "name": entry.manifest.name,
                        "description": entry.manifest.description,
                        "input_schema": serde_json::from_str::<Value>(&entry.manifest.input_schema).expect("schema"),
                        "tags": entry.manifest.tags,
                        "price": {
                            "currency": entry.manifest.price.currency,
                            "rules": entry.manifest.price.rules.iter().map(|rule| json!({
                                "measure": rule.measure, "rate": rule.rate, "per": rule.per
                            })).collect::<Vec<_>>()
                        },
                        "timeout_ms": entry.manifest.timeout_ms,
                    }
                })
            })
            .collect();
        let descriptor_json = serde_json::to_vec(&descriptor_json).expect("serialize");
        assert!(descriptor_json.len() < 16 * 1024 * 1024);
    }

    #[test]
    fn every_emitted_schema_variant_is_an_object() {
        // Guard against a schema extraction regression: Schema extraction always yields
        // a JSON object, and generic schema is an object.
        let extraction = crate::schemas::extract_input_schema(
            "acme/model",
            &json!({
                "paths": {"/acme/model": {"post": {"requestBody": {"content": {
                    "application/json": {"schema": {"type": "object", "properties": {
                        "prompt": {"type": "string"}
                    }}}
                }}}}}
            }),
        );
        let SchemaExtraction::Schema(text) = extraction else {
            panic!("expected schema");
        };
        let value: Value = serde_json::from_str(&text).expect("json");
        assert!(value.is_object());
        assert_eq!(value["type"], "object");
    }
}
