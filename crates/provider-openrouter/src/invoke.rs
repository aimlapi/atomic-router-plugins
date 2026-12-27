//! Surface invocation for openrouter (D294–D296, D305): decision, audio_tts, audio_stt and
//! the opaque tool/media envelopes (image, video submit+poll, 3D submit+poll, rerank,
//! server tools through `/responses`, `or_video_get`). Every response reports the upstream
//! `usage.cost` as `measures.usd`; media/tool entries also report `calls: 1` and the unit
//! measures (`images`, `image_output_tokens`, `web_search`) when known.

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Map, Value, json};

use crate::catalog;
use crate::entries::{DEFAULT_TOOL_MODEL, EntryMeta};
use crate::{
    Attribution, CallResult, Invocation, ProviderError, apply_extensions, extract_error,
    http_request, json_bytes, normalize_usage, parse_envelope, parse_json_body, provider_error,
    truncate, upstream_http_error,
};

const DECISION_REQUEST_SCHEMA: &str = "atomic-router.decision.request/v1";
const DECISION_RESPONSE_SCHEMA: &str = "atomic-router.decision.response/v1";
const TTS_REQUEST_SCHEMA: &str = "atomic-router.audio_tts.request/v1";
const TTS_RESPONSE_SCHEMA: &str = "atomic-router.audio_tts.response/v1";
const STT_REQUEST_SCHEMA: &str = "atomic-router.audio_stt.request/v1";
const STT_RESPONSE_SCHEMA: &str = "atomic-router.audio_stt.response/v1";
const OPAQUE_REQUEST_SCHEMA: &str = "atomic-router.opaque.request/v1";
const OPAQUE_RESPONSE_SCHEMA: &str = "atomic-router.opaque.response/v1";

const POLL_START_MS: u64 = 2_000;
const POLL_MAX_MS: u64 = 10_000;
const POLL_SAFETY_MS: u64 = 15_000;
const IMAGE_TIMEOUT_MS: u64 = 300_000;
const VIDEO_TIMEOUT_MS: u64 = 1_800_000;
const THREED_TIMEOUT_MS: u64 = 1_800_000;
const TOOL_TIMEOUT_MS: u64 = 60_000;

pub(crate) async fn sleep_ms(ms: u64) {
    atomic_router_provider_sdk::wasi::clocks::monotonic_clock::wait_for(
        ms.saturating_mul(1_000_000),
    )
    .await;
}

fn json_error(value: &Value) -> Option<ProviderError> {
    if value.get("error").is_some_and(|error| !error.is_null()) {
        let (code, message) = extract_error(value);
        return Some(ProviderError {
            status: 502,
            code,
            message,
        });
    }
    None
}

fn header_value<'a>(response: &'a host_api::HttpResponse, name: &str) -> Option<&'a str> {
    response
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn check_status(response: &host_api::HttpResponse) -> Result<(), ProviderError> {
    if (200..300).contains(&response.status) {
        Ok(())
    } else {
        Err(upstream_http_error(response.status, &response.body))
    }
}

fn post_json(
    url: &str,
    api_key: &str,
    attribution: &Attribution,
    accept: &str,
    body: &Value,
) -> Result<host_api::HttpResponse, ProviderError> {
    let bytes = serde_json::to_vec(body)
        .map_err(|error| provider_error(500, "internal", format!("serialize request: {error}")))?;
    http_request(
        "POST",
        url,
        api_key,
        attribution,
        accept,
        Some("application/json"),
        Some(&bytes),
    )
}

fn post_json_json(
    url: &str,
    api_key: &str,
    attribution: &Attribution,
    body: &Value,
) -> Result<Value, ProviderError> {
    let response = post_json(url, api_key, attribution, "application/json", body)?;
    check_status(&response)?;
    let value = parse_json_body(&response.body)?;
    if let Some(error) = json_error(&value) {
        return Err(error);
    }
    Ok(value)
}

fn get_json(url: &str, api_key: &str, attribution: &Attribution) -> Result<Value, ProviderError> {
    let response = http_request(
        "GET",
        url,
        api_key,
        attribution,
        "application/json",
        None,
        None,
    )?;
    check_status(&response)?;
    let value = parse_json_body(&response.body)?;
    if let Some(error) = json_error(&value) {
        return Err(error);
    }
    Ok(value)
}

fn model_from_call(call: &Invocation, surface: &str) -> Result<String, ProviderError> {
    call.model
        .as_deref()
        .filter(|model| !model.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            provider_error(
                400,
                "invalid_request",
                format!("{surface} invocation has no model"),
            )
        })
}

// ---------------------------------------------------------------------------------------
// decision (D150)
// ---------------------------------------------------------------------------------------

fn decision_question(question: &Value) -> Result<Option<(String, Value)>, ProviderError> {
    let Some(object) = question.as_object() else {
        return Err(provider_error(
            400,
            "invalid_request",
            "decision questions must be objects",
        ));
    };
    let Some(id) = object
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Err(provider_error(
            400,
            "invalid_request",
            "decision question has no id",
        ));
    };
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .filter(|kind| !kind.is_empty())
        .unwrap_or("choice");
    let mut mapped = Map::new();
    mapped.insert("type".to_string(), Value::String(kind.to_string()));
    if let Some(prompt) = object.get("prompt").filter(|value| !value.is_null()) {
        mapped.insert("instructions".to_string(), prompt.clone());
    }
    match kind {
        "choice" => {
            let mut criteria = Map::new();
            if let Some(options) = object.get("options").and_then(Value::as_array) {
                for option in options {
                    let Some(value) = option.get("value") else {
                        continue;
                    };
                    let key = match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    };
                    let description = option
                        .get("description")
                        .filter(|value| !value.is_null())
                        .cloned()
                        .unwrap_or(Value::Null);
                    criteria.insert(key, description);
                }
            }
            mapped.insert("criteria".to_string(), Value::Object(criteria));
        }
        "noul" | "score" | "multi_choice" => {
            if let Some(criteria) = object.get("criteria").filter(|value| !value.is_null()) {
                mapped.insert("criteria".to_string(), criteria.clone());
            }
        }
        "box" => {}
        _ => {
            if let Some(criteria) = object.get("criteria").filter(|value| !value.is_null()) {
                mapped.insert("criteria".to_string(), criteria.clone());
            }
        }
    }
    Ok(Some((id.to_string(), Value::Object(mapped))))
}

fn asset_format(mime: &str) -> (String, String) {
    let mime = mime.to_ascii_lowercase();
    let format = match mime.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpeg",
        "image/webp" => "webp",
        "application/pdf" => "pdf",
        other => other
            .split_once('/')
            .map(|(_, subtype)| subtype)
            .unwrap_or("png"),
    };
    let kind = if format == "pdf" { "document" } else { "image" };
    (kind.to_string(), format.to_string())
}

fn strip_data_uri(data: &str) -> &str {
    match data.strip_prefix("data:") {
        Some(rest) => rest.split_once(',').map(|(_, data)| data).unwrap_or(data),
        None => data,
    }
}

pub(crate) fn build_decision_request(
    request: &Map<String, Value>,
    model: &str,
) -> Result<Value, ProviderError> {
    let state = request
        .get("state")
        .filter(|value| !value.is_null())
        .cloned()
        .ok_or_else(|| provider_error(400, "invalid_request", "decision payload has no state"))?;
    let questions = request
        .get("questions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            provider_error(400, "invalid_request", "decision payload has no questions")
        })?;
    let mut mapped_questions = Map::new();
    for question in questions {
        if let Some((id, mapped)) = decision_question(question)? {
            mapped_questions.insert(id, mapped);
        }
    }
    let mut body = Map::new();
    body.insert("model".to_string(), Value::String(model.to_string()));
    body.insert("state".to_string(), state);
    body.insert("questions".to_string(), Value::Object(mapped_questions));
    if let Some(assets) = request.get("assets").and_then(Value::as_object) {
        let mut mapped_assets = Map::new();
        for (key, asset) in assets {
            let mime = asset
                .get("mime")
                .and_then(Value::as_str)
                .filter(|mime| !mime.is_empty())
                .unwrap_or("image/png");
            let Some(data) = asset.get("data_base64").and_then(Value::as_str) else {
                continue;
            };
            let (kind, format) = asset_format(mime);
            mapped_assets.insert(
                key.clone(),
                json!({
                    "type": kind,
                    "format": format,
                    "data_base64": strip_data_uri(data),
                }),
            );
        }
        if !mapped_assets.is_empty() {
            body.insert("assets".to_string(), Value::Object(mapped_assets));
        }
    }
    apply_extensions(&mut body, request);
    Ok(Value::Object(body))
}

pub(crate) fn decision_response(body: &[u8]) -> Result<Vec<u8>, ProviderError> {
    let value = parse_json_body(body)?;
    if let Some(error) = json_error(&value) {
        return Err(error);
    }
    let answers = value
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(|| provider_error(502, "upstream_error", "decision response has no answers"))?;
    let mut mapped = Vec::new();
    for (question_id, answer) in answers {
        let mut entry = Map::new();
        entry.insert(
            "question_id".to_string(),
            Value::String(question_id.clone()),
        );
        if let Some(object) = answer.as_object() {
            for (key, item) in object {
                entry.insert(key.clone(), item.clone());
            }
        }
        if !entry.contains_key("type") {
            entry.insert("type".to_string(), Value::String("choice".to_string()));
        }
        mapped.push(Value::Object(entry));
    }
    let mut usage = normalize_usage(value.get("usage").unwrap_or(&Value::Null));
    if let Some(measures) = usage.get_mut("measures").and_then(Value::as_object_mut) {
        measures.insert("requests".to_string(), json!(1));
    }
    let response = json!({
        "schema": DECISION_RESPONSE_SCHEMA,
        "answers": mapped,
        "usage": usage,
    });
    json_bytes(&response)
}

pub(crate) fn decision(
    call: &Invocation,
    api_key: &str,
    base_url: &str,
    attribution: &Attribution,
) -> Result<CallResult, ProviderError> {
    let request = parse_envelope(&call.payload, DECISION_REQUEST_SCHEMA, "decision")?;
    let model = model_from_call(call, "decision")?;
    let body = build_decision_request(&request, &model)?;
    let response = post_json_json(
        &format!("{base_url}/decisions"),
        api_key,
        attribution,
        &body,
    )?;
    let bytes = json_bytes(&response)?;
    Ok(CallResult::Complete(decision_response(&bytes)?))
}

// ---------------------------------------------------------------------------------------
// audio_tts
// ---------------------------------------------------------------------------------------

fn mime_for_format(format: &str) -> &'static str {
    match format {
        "mp3" => "audio/mpeg",
        "pcm" => "audio/pcm",
        "wav" => "audio/wav",
        "opus" => "audio/opus",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        _ => "audio/mpeg",
    }
}

fn base_mime(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn content_type_param(content_type: &str, name: &str) -> Option<u32> {
    content_type.split(';').skip(1).find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        if key.trim().eq_ignore_ascii_case(name) {
            value.trim().parse::<u32>().ok()
        } else {
            None
        }
    })
}

fn input_char_count(input: &Value) -> usize {
    match input {
        Value::String(text) => text.chars().count(),
        Value::Array(turns) => turns
            .iter()
            .map(|turn| {
                turn.get("text")
                    .and_then(Value::as_str)
                    .map(|text| text.chars().count())
                    .unwrap_or(0)
            })
            .sum(),
        _ => 0,
    }
}

fn tts_request_body(
    request: &Map<String, Value>,
    model: &str,
) -> Result<(Value, usize), ProviderError> {
    let input = request
        .get("input")
        .filter(|value| value.is_string() || value.is_array())
        .cloned()
        .ok_or_else(|| provider_error(400, "invalid_request", "audio_tts payload has no input"))?;
    let chars = input_char_count(&input);
    let mut body = Map::new();
    body.insert("model".to_string(), Value::String(model.to_string()));
    body.insert("input".to_string(), input);
    if let Some(voice) = request.get("voice").filter(|value| !value.is_null()) {
        body.insert("voice".to_string(), voice.clone());
    }
    let format = request
        .get("format")
        .and_then(Value::as_str)
        .filter(|format| !format.is_empty());
    if let Some(format) = format {
        body.insert("response_format".to_string(), json!(format));
    }
    if let Some(speed) = request.get("speed").filter(|value| !value.is_null()) {
        body.insert("speed".to_string(), speed.clone());
    }
    apply_extensions(&mut body, request);
    Ok((Value::Object(body), chars))
}

fn tts_response(
    response: &host_api::HttpResponse,
    model: &str,
    input_chars: usize,
) -> Result<Vec<u8>, ProviderError> {
    let content_type = header_value(response, "content-type")
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut audio_base64 = String::new();
    let mut mime: String;
    let mut seconds: Option<f64> = None;
    let mut input_characters = input_chars as u64;
    let mut upstream_usage = Value::Null;
    if content_type.starts_with("application/json") || content_type.starts_with("text/") {
        let value = parse_json_body(&response.body)?;
        if let Some(error) = json_error(&value) {
            return Err(error);
        }
        mime = value
            .get("media_type")
            .and_then(Value::as_str)
            .map(base_mime)
            .unwrap_or_default();
        if let Some(audio) = value.get("audio").and_then(Value::as_str) {
            audio_base64 = strip_data_uri(audio).to_string();
        }
        if audio_base64.is_empty()
            && let Some(url) = value
                .get("url")
                .or_else(|| value.get("audio_url"))
                .and_then(Value::as_str)
                .filter(|url| url.starts_with("http"))
        {
            let fetched = http_request("GET", url, "", &Attribution::default(), "*/*", None, None)?;
            if !(200..300).contains(&fetched.status) {
                return Err(upstream_http_error(fetched.status, &fetched.body));
            }
            audio_base64 = BASE64.encode(&fetched.body);
        }
        if let Some(usage) = value.get("usage") {
            upstream_usage = usage.clone();
            if let Some(chars) = usage.get("input_characters").and_then(Value::as_u64) {
                input_characters = chars;
            }
            seconds = usage.get("seconds").and_then(Value::as_f64);
        }
    } else {
        audio_base64 = BASE64.encode(&response.body);
        mime = base_mime(&content_type);
        if mime == "audio/pcm" || mime == "audio/l16" {
            let rate = content_type_param(&content_type, "rate").unwrap_or(24_000) as f64;
            let channels = content_type_param(&content_type, "channels").unwrap_or(1) as f64;
            if rate > 0.0 && channels > 0.0 {
                seconds = Some(response.body.len() as f64 / (rate * channels * 2.0));
            }
        }
    }
    if mime.is_empty() {
        mime = "audio/mpeg".to_string();
    }
    if audio_base64.is_empty() {
        return Err(provider_error(
            502,
            "upstream_error",
            format!("openrouter TTS response for `{model}` carried no audio"),
        ));
    }
    let seconds = seconds.unwrap_or_else(|| input_chars as f64 / 15.0);
    // Carry upstream token usage (`prompt_tokens`/`input_tokens`, `completion_tokens`/
    // `output_tokens`) and `usage.cost` (as `measures.usd`) through `normalize_usage`, so
    // token-priced TTS models bill actual tokens or the authoritative upstream cost.
    let mut usage = normalize_usage(&upstream_usage);
    if let Some(measures) = usage.get_mut("measures").and_then(Value::as_object_mut) {
        measures.insert("seconds".to_string(), json!(seconds));
        measures.insert("input_characters".to_string(), json!(input_characters));
    }
    let out = json!({
        "schema": TTS_RESPONSE_SCHEMA,
        "audio_base64": audio_base64,
        "mime": mime,
        "usage": usage,
    });
    json_bytes(&out)
}

pub(crate) fn audio_tts(
    call: &Invocation,
    api_key: &str,
    base_url: &str,
    attribution: &Attribution,
) -> Result<CallResult, ProviderError> {
    let request = parse_envelope(&call.payload, TTS_REQUEST_SCHEMA, "audio_tts")?;
    let model = model_from_call(call, "audio_tts")?;
    let (body, chars) = tts_request_body(&request, &model)?;
    let default_mime = request
        .get("format")
        .and_then(Value::as_str)
        .map(mime_for_format)
        .unwrap_or("audio/mpeg");
    let response = post_json(
        &format!("{base_url}/audio/speech"),
        api_key,
        attribution,
        default_mime,
        &body,
    )?;
    check_status(&response)?;
    let bytes = tts_response(&response, &model, chars)?;
    Ok(CallResult::Complete(bytes))
}

// ---------------------------------------------------------------------------------------
// audio_stt
// ---------------------------------------------------------------------------------------

fn stt_format(mime: &str) -> String {
    let mime = mime.to_ascii_lowercase();
    match mime.as_str() {
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav".to_string(),
        "audio/mpeg" | "audio/mp3" => "mp3".to_string(),
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => "m4a".to_string(),
        "audio/ogg" | "audio/opus" => "ogg".to_string(),
        "audio/webm" => "webm".to_string(),
        "audio/flac" | "audio/x-flac" => "flac".to_string(),
        "audio/pcm" | "audio/l16" => "pcm".to_string(),
        other => other
            .split_once('/')
            .map(|(_, subtype)| subtype.trim_start_matches("x-").to_string())
            .unwrap_or_else(|| "wav".to_string()),
    }
}

fn wav_seconds(base64: &str) -> Option<f64> {
    let bytes = BASE64.decode(base64.trim()).ok()?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut byte_rate = 0u32;
    let mut offset = 12usize;
    while offset + 8 <= bytes.len() {
        let chunk = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        if chunk == b"fmt " && offset + 16 <= bytes.len() {
            byte_rate = u32::from_le_bytes([
                bytes[offset + 16],
                bytes[offset + 17],
                bytes[offset + 18],
                bytes[offset + 19],
            ]);
        }
        if chunk == b"data" && byte_rate > 0 {
            let data_len = size.min(bytes.len().saturating_sub(offset + 8));
            return Some(data_len as f64 / byte_rate as f64);
        }
        offset = offset.saturating_add(8).saturating_add(size);
        if size == 0 {
            break;
        }
    }
    None
}

pub(crate) fn build_stt_request(
    request: &Map<String, Value>,
    model: &str,
) -> Result<(Value, String), ProviderError> {
    let audio = request
        .get("audio_base64")
        .and_then(Value::as_str)
        .filter(|audio| !audio.is_empty())
        .ok_or_else(|| {
            provider_error(
                400,
                "invalid_request",
                "audio_stt payload has no audio_base64",
            )
        })?;
    let mime = request
        .get("mime")
        .and_then(Value::as_str)
        .filter(|mime| !mime.is_empty())
        .unwrap_or("audio/wav");
    let mut body = Map::new();
    body.insert("model".to_string(), Value::String(model.to_string()));
    body.insert(
        "input_audio".to_string(),
        json!({"data": strip_data_uri(audio), "format": stt_format(mime)}),
    );
    if let Some(language) = request.get("language").filter(|value| !value.is_null()) {
        body.insert("language".to_string(), language.clone());
    }
    if let Some(prompt) = request.get("prompt").filter(|value| !value.is_null()) {
        body.insert("prompt".to_string(), prompt.clone());
    }
    apply_extensions(&mut body, request);
    Ok((Value::Object(body), audio.to_string()))
}

pub(crate) fn stt_response(body: &[u8], audio_base64: &str) -> Result<Vec<u8>, ProviderError> {
    let value = parse_json_body(body)?;
    if let Some(error) = json_error(&value) {
        return Err(error);
    }
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let upstream_usage = value.get("usage").cloned().unwrap_or(Value::Null);
    let mut usage = normalize_usage(&upstream_usage);
    let seconds = upstream_usage
        .get("seconds")
        .and_then(Value::as_f64)
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .or_else(|| wav_seconds(audio_base64))
        .unwrap_or(0.0);
    if let Some(measures) = usage.get_mut("measures").and_then(Value::as_object_mut) {
        measures.insert("seconds".to_string(), json!(seconds));
        if upstream_usage.get("cost").is_none()
            && let Some(usd) = upstream_usage.get("usd").and_then(Value::as_f64)
        {
            measures.insert("usd".to_string(), json!(usd));
        }
    }
    let out = json!({
        "schema": STT_RESPONSE_SCHEMA,
        "text": text,
        "usage": usage,
    });
    json_bytes(&out)
}

pub(crate) fn audio_stt(
    call: &Invocation,
    api_key: &str,
    base_url: &str,
    attribution: &Attribution,
) -> Result<CallResult, ProviderError> {
    let request = parse_envelope(&call.payload, STT_REQUEST_SCHEMA, "audio_stt")?;
    let model = model_from_call(call, "audio_stt")?;
    let (body, audio) = build_stt_request(&request, &model)?;
    let response = post_json_json(
        &format!("{base_url}/audio/transcriptions"),
        api_key,
        attribution,
        &body,
    )?;
    let bytes = json_bytes(&response)?;
    Ok(CallResult::Complete(stt_response(&bytes, &audio)?))
}

// ---------------------------------------------------------------------------------------
// Opaque tool/media entries (D295, D296)
// ---------------------------------------------------------------------------------------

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
        .ok_or_else(|| provider_error(400, "invalid_request", "opaque invocation has no entry"))?;
    Ok((args, entry.to_string()))
}

fn text_block(value: &Value) -> Value {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    json!({"type": "text", "text": text})
}

fn opaque_result(
    content: Vec<Value>,
    usd: Option<f64>,
    extra: &[(&str, Value)],
) -> Result<CallResult, ProviderError> {
    let mut measures = Map::new();
    measures.insert("calls".to_string(), json!(1));
    if let Some(usd) = usd.filter(|usd| usd.is_finite() && *usd >= 0.0) {
        measures.insert("usd".to_string(), json!(usd));
    }
    for (key, value) in extra {
        measures.insert((*key).to_string(), value.clone());
    }
    let out = json!({
        "schema": OPAQUE_RESPONSE_SCHEMA,
        "content": content,
        "is_error": false,
        "usage": {"measures": Value::Object(measures)},
    });
    Ok(CallResult::Complete(json_bytes(&out)?))
}

fn upstream_usd(value: &Value) -> Option<f64> {
    value
        .pointer("/usage/cost")
        .or_else(|| value.pointer("/usage/usd"))
        .or_else(|| value.pointer("/usage/usage_cost"))
        .and_then(Value::as_f64)
        .filter(|usd| usd.is_finite() && *usd >= 0.0)
}

fn non_null_args(args: &Map<String, Value>) -> Map<String, Value> {
    let mut body = args.clone();
    body.retain(|_, value| !value.is_null());
    body
}

fn has_text(args: &Map<String, Value>, key: &str) -> bool {
    args.get(key)
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
}

pub(crate) async fn opaque(
    call: &Invocation,
    api_key: &str,
    base_url: &str,
    attribution: &Attribution,
) -> Result<CallResult, ProviderError> {
    let (args, entry) = opaque_call(call)?;
    let meta = catalog::entry_meta_for(&entry).ok_or_else(|| {
        provider_error(
            400,
            "invalid_request",
            format!("unknown openrouter entry `{entry}`"),
        )
    })?;
    let origin = catalog::api_origin(base_url);
    match meta.entry_type.as_str() {
        "image" => image_entry(&args, &meta, api_key, base_url, attribution),
        "video" => video_entry(&args, &meta, api_key, base_url, attribution).await,
        "3d" => threed_entry(&args, &meta, api_key, &origin, attribution).await,
        "rerank" => rerank_entry(&args, &meta, api_key, base_url, attribution),
        "server_tool" => server_tool_entry(&args, &meta, api_key, base_url, attribution),
        "video_get" => video_get_entry(&args, api_key, base_url, attribution),
        other => Err(provider_error(
            400,
            "invalid_request",
            format!("unknown openrouter entry type `{other}` for `{entry}`"),
        )),
    }
}

// --- image -----------------------------------------------------------------------------

fn image_entry(
    args: &Map<String, Value>,
    meta: &EntryMeta,
    api_key: &str,
    base_url: &str,
    attribution: &Attribution,
) -> Result<CallResult, ProviderError> {
    if !has_text(args, "prompt")
        && args
            .get("input_references")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
    {
        return Err(provider_error(
            400,
            "invalid_request",
            format!("{} requires `prompt`", meta.upstream),
        ));
    }
    let mut body = non_null_args(args);
    body.insert("model".to_string(), json!(meta.upstream));
    if !body.contains_key("response_format") {
        body.insert("response_format".to_string(), json!("url"));
    }
    let value = post_json_json(
        &format!("{base_url}/images"),
        api_key,
        attribution,
        &Value::Object(body),
    )?;
    let data = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| provider_error(502, "upstream_error", "image response has no data"))?;
    let images = data.len();
    let mut content = vec![text_block(&value)];
    for item in data {
        if let Some(encoded) = item
            .get("b64_json")
            .and_then(Value::as_str)
            .filter(|encoded| !encoded.is_empty())
        {
            let mime = item
                .get("media_type")
                .and_then(Value::as_str)
                .unwrap_or("image/png");
            content.push(json!({"type": "image", "data": encoded, "mimeType": mime}));
        }
    }
    let mut extra = vec![("images", json!(images))];
    if let Some(tokens) = value
        .pointer("/usage/completion_tokens_details/image_tokens")
        .and_then(Value::as_u64)
        .filter(|tokens| *tokens > 0)
    {
        extra.push(("image_output_tokens", json!(tokens)));
    }
    opaque_result(content, upstream_usd(&value), &extra)
}

// --- video -----------------------------------------------------------------------------

fn job_status(value: &Value) -> &str {
    value.get("status").and_then(Value::as_str).unwrap_or("")
}

/// Polls an OpenRouter async job with 2 s → 10 s (×1.5) backoff within `budget_ms`.
async fn poll_openrouter_job(
    api_key: &str,
    attribution: &Attribution,
    started: u64,
    budget_ms: u64,
    id: &str,
    poll_url: &str,
    resume_hint: &str,
) -> Result<Value, ProviderError> {
    let mut delay = POLL_START_MS;
    loop {
        if host_api::now_ms().saturating_sub(started) >= budget_ms {
            return Err(provider_error(
                504,
                "upstream_timeout",
                format!(
                    "{resume_hint} timed out after {budget_ms} ms; job id `{id}` — {resume_hint}"
                ),
            ));
        }
        sleep_ms(delay).await;
        delay = (delay * 3 / 2).min(POLL_MAX_MS);
        let response = http_request(
            "GET",
            poll_url,
            api_key,
            attribution,
            "application/json",
            None,
            None,
        )?;
        if response.status >= 500 {
            continue;
        }
        check_status(&response)?;
        let value = parse_json_body(&response.body)?;
        if let Some(error) = json_error(&value) {
            return Err(error);
        }
        match job_status(&value) {
            "completed" => return Ok(value),
            "failed" | "cancelled" | "expired" => {
                let message = value
                    .get("error")
                    .and_then(Value::as_str)
                    .filter(|message| !message.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("job {id} {}", job_status(&value)));
                return Err(provider_error(
                    502,
                    "generation_error",
                    truncate(&message, 500),
                ));
            }
            _ => {}
        }
    }
}

fn job_content_url(value: &Value) -> Option<String> {
    ["urls", "unsigned_urls"].into_iter().find_map(|key| {
        value
            .get(key)
            .and_then(Value::as_array)?
            .iter()
            .filter_map(Value::as_str)
            .find(|url| url.starts_with("http"))
            .map(str::to_string)
    })
}

async fn video_entry(
    args: &Map<String, Value>,
    meta: &EntryMeta,
    api_key: &str,
    base_url: &str,
    attribution: &Attribution,
) -> Result<CallResult, ProviderError> {
    let has_input = has_text(args, "prompt")
        || has_text(args, "previous_job_id")
        || args
            .get("frame_images")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
        || args
            .get("input_references")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty());
    if !has_input {
        return Err(provider_error(
            400,
            "invalid_request",
            format!(
                "{} requires `prompt` (or frame_images/input_references/previous_job_id)",
                meta.upstream
            ),
        ));
    }
    let mut body = non_null_args(args);
    body.insert("model".to_string(), json!(meta.upstream));
    let started = host_api::now_ms();
    let submitted = post_json_json(
        &format!("{base_url}/videos"),
        api_key,
        attribution,
        &Value::Object(body),
    )?;
    let id = submitted
        .get("id")
        .or_else(|| submitted.get("generation_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| provider_error(502, "upstream_error", "video submit response has no id"))?
        .to_string();
    let budget_ms = VIDEO_TIMEOUT_MS.saturating_sub(POLL_SAFETY_MS);
    let job = match job_status(&submitted) {
        "" | "pending" | "in_progress" | "queued" | "queued_at_provider" | "submitting"
        | "generating" | "finalizing" => {
            let poll_url = format!("{base_url}/videos/{id}");
            let hint = format!("resume with or_video_get {{\"id\":\"{id}\"}}");
            poll_openrouter_job(
                api_key,
                attribution,
                started,
                budget_ms,
                &id,
                &poll_url,
                &hint,
            )
            .await?
        }
        other => {
            let message = submitted
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or(other);
            return Err(provider_error(
                502,
                "generation_error",
                truncate(message, 500),
            ));
        }
    };
    let content_url = format!("{base_url}/videos/{id}/content");
    let output_url = job_content_url(&job);
    let media_url = output_url.clone().unwrap_or_else(|| content_url.clone());
    let mut summary = job.clone();
    if let Some(object) = summary.as_object_mut() {
        object.insert(
            "video".to_string(),
            json!({"url": media_url, "content_type": "video/mp4"}),
        );
        object.insert("content_url".to_string(), json!(content_url));
    }
    let mut extra = Vec::new();
    if let Some(duration) = args.get("duration").and_then(Value::as_u64)
        && duration > 0
    {
        extra.push(("seconds", json!(duration)));
    }
    opaque_result(vec![text_block(&summary)], upstream_usd(&job), &extra)
}

// --- 3D --------------------------------------------------------------------------------

async fn threed_entry(
    args: &Map<String, Value>,
    meta: &EntryMeta,
    api_key: &str,
    origin: &str,
    attribution: &Attribution,
) -> Result<CallResult, ProviderError> {
    let has_prompt = has_text(args, "prompt");
    let has_image = has_text(args, "image_url");
    if has_prompt == has_image {
        return Err(provider_error(
            400,
            "invalid_request",
            format!(
                "{} requires exactly one of `prompt` or `image_url`",
                meta.upstream
            ),
        ));
    }
    let mut body = non_null_args(args);
    body.insert("model".to_string(), json!(meta.upstream));
    let started = host_api::now_ms();
    let submitted = post_json_json(
        &format!("{origin}/api/alpha/3d"),
        api_key,
        attribution,
        &Value::Object(body),
    )?;
    let id = submitted
        .get("id")
        .or_else(|| submitted.get("generation_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| provider_error(502, "upstream_error", "3D submit response has no id"))?
        .to_string();
    let budget_ms = THREED_TIMEOUT_MS.saturating_sub(POLL_SAFETY_MS);
    let poll_url = format!("{origin}/api/alpha/3d/{id}");
    let job = match job_status(&submitted) {
        "completed" => submitted,
        "" | "pending" | "in_progress" | "queued" | "queued_at_provider" | "submitting"
        | "generating" | "finalizing" => {
            let hint = format!("poll GET {poll_url}");
            poll_openrouter_job(
                api_key,
                attribution,
                started,
                budget_ms,
                &id,
                &poll_url,
                &hint,
            )
            .await?
        }
        other => {
            let message = submitted
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or(other);
            return Err(provider_error(
                502,
                "generation_error",
                truncate(message, 500),
            ));
        }
    };
    let output_url = job_content_url(&job);
    let mut summary = job.clone();
    if let Some(object) = summary.as_object_mut()
        && let Some(url) = &output_url
    {
        object.insert(
            "model_glb".to_string(),
            json!({"url": url, "content_type": "model/gltf-binary"}),
        );
        object.insert(
            "files".to_string(),
            json!([{"url": url, "content_type": "model/gltf-binary"}]),
        );
    }
    opaque_result(vec![text_block(&summary)], upstream_usd(&job), &[])
}

// --- rerank ----------------------------------------------------------------------------

fn rerank_entry(
    args: &Map<String, Value>,
    meta: &EntryMeta,
    api_key: &str,
    base_url: &str,
    attribution: &Attribution,
) -> Result<CallResult, ProviderError> {
    if !has_text(args, "query") {
        return Err(provider_error(
            400,
            "invalid_request",
            format!("{} requires `query`", meta.upstream),
        ));
    }
    let documents = args
        .get("documents")
        .and_then(Value::as_array)
        .filter(|documents| !documents.is_empty())
        .ok_or_else(|| {
            provider_error(
                400,
                "invalid_request",
                format!("{} requires a non-empty `documents` array", meta.upstream),
            )
        })?;
    let _ = documents;
    let mut body = non_null_args(args);
    body.insert("model".to_string(), json!(meta.upstream));
    let value = post_json_json(
        &format!("{base_url}/rerank"),
        api_key,
        attribution,
        &Value::Object(body),
    )?;
    opaque_result(vec![text_block(&value)], upstream_usd(&value), &[])
}

// --- server tools ----------------------------------------------------------------------

fn response_text(value: &Value) -> Option<String> {
    let mut out = String::new();
    if let Some(output) = value.get("output").and_then(Value::as_array) {
        for item in output {
            if let Some(content) = item.get("content").and_then(Value::as_array) {
                for part in content {
                    if let Some(text) = part
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                    {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(text);
                    }
                }
            }
        }
    }
    if out.is_empty()
        && let Some(text) = value
            .get("output_text")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    {
        out.push_str(text);
    }
    (!out.is_empty()).then_some(out)
}

fn server_tool_entry(
    args: &Map<String, Value>,
    meta: &EntryMeta,
    api_key: &str,
    base_url: &str,
    attribution: &Attribution,
) -> Result<CallResult, ProviderError> {
    let mut params = non_null_args(args);
    let runner = match params.remove("model") {
        None => DEFAULT_TOOL_MODEL.to_string(),
        Some(Value::String(model)) if !model.is_empty() => model,
        Some(Value::String(_)) => {
            return Err(provider_error(
                400,
                "invalid_request",
                "`model` must not be empty",
            ));
        }
        Some(_) => {
            return Err(provider_error(
                400,
                "invalid_request",
                "`model` must be a string",
            ));
        }
    };
    let tool_name = meta
        .upstream
        .strip_prefix("openrouter:")
        .unwrap_or(&meta.upstream);
    let params_value = Value::Object(params);
    let prompt = if params_value.as_object().is_some_and(Map::is_empty) {
        format!("Use the OpenRouter server tool `{tool_name}` and answer with its result.")
    } else {
        format!(
            "Use the OpenRouter server tool `{tool_name}` with these arguments: {params_value}. Answer with the tool's result."
        )
    };
    let body = json!({
        "model": runner,
        "input": prompt,
        "tools": [{"type": meta.upstream, "parameters": params_value}],
    });
    let value = post_json_json(
        &format!("{base_url}/responses"),
        api_key,
        attribution,
        &body,
    )?;
    let answer = response_text(&value)
        .unwrap_or_else(|| serde_json::to_string(&value).unwrap_or_else(|_| "null".to_string()));
    let web_search = value
        .pointer("/usage/server_tool_use_details/web_search_requests")
        .or_else(|| value.pointer("/usage/server_tool_use/web_search_requests"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut extra = Vec::new();
    if web_search > 0 {
        extra.push(("web_search", json!(web_search)));
    }
    opaque_result(
        vec![json!({"type": "text", "text": answer})],
        upstream_usd(&value),
        &extra,
    )
}

// --- or_video_get ----------------------------------------------------------------------

fn video_get_entry(
    args: &Map<String, Value>,
    api_key: &str,
    base_url: &str,
    attribution: &Attribution,
) -> Result<CallResult, ProviderError> {
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| provider_error(400, "invalid_request", "or_video_get requires `id`"))?;
    let value = get_json(&format!("{base_url}/videos/{id}"), api_key, attribution)?;
    let content_url = format!("{base_url}/videos/{id}/content");
    let mut summary = value.clone();
    if let Some(object) = summary.as_object_mut() {
        object.insert("content_url".to_string(), json!(content_url));
        if job_status(&value) == "completed"
            && let Some(url) = job_content_url(&value)
        {
            object.insert(
                "video".to_string(),
                json!({"url": url, "content_type": "video/mp4"}),
            );
        }
    }
    // Free read: calls 1 only, no `usd` (D122/D291).
    opaque_result(vec![text_block(&summary)], None, &[])
}

const _: (u64, u64) = (IMAGE_TIMEOUT_MS, TOOL_TIMEOUT_MS);

#[cfg(test)]
mod tests {
    use super::*;
    use atomic_router_provider_sdk::atomic_router::provider::types::*;

    fn envelope(payload: Value, model: Option<&str>, entry: Option<&str>) -> Invocation {
        Invocation {
            surface: Surface::Tool,
            model: model.map(str::to_string),
            entry: entry.map(str::to_string),
            payload: serde_json::to_vec(&payload).expect("json"),
            inbound: None,
        }
    }

    #[test]
    fn decision_request_maps_questions_and_assets() {
        let request = json!({
            "schema": "atomic-router.decision.request/v1",
            "state": [{"role": "user", "content": "The sky is blue."}],
            "questions": [
                {"id": "q1", "prompt": "Pick one", "options": [{"value": "a", "description": "first"}, {"value": "b"}]},
                {"id": "q2", "type": "noul", "prompt": "Is it blue?", "criteria": {"true": "blue", "false": "not blue"}},
                {"id": "q3", "type": "score", "prompt": "How true?", "criteria": ["no", "yes"]},
                {"id": "q4", "type": "box", "prompt": "Find the logo"}
            ],
            "assets": {"img": {"mime": "image/png", "data_base64": "AAAA"}},
            "extensions": {"session_id": "s-1"}
        });
        let body =
            build_decision_request(request.as_object().expect("object"), "acme/dec").expect("body");
        assert_eq!(body["model"], "acme/dec");
        assert_eq!(body["state"][0]["content"], "The sky is blue.");
        assert_eq!(body["questions"]["q1"]["type"], "choice");
        assert_eq!(body["questions"]["q1"]["instructions"], "Pick one");
        assert_eq!(body["questions"]["q1"]["criteria"]["a"], "first");
        assert_eq!(body["questions"]["q1"]["criteria"]["b"], Value::Null);
        assert_eq!(body["questions"]["q2"]["type"], "noul");
        assert_eq!(body["questions"]["q2"]["criteria"]["true"], "blue");
        assert_eq!(body["questions"]["q3"]["criteria"], json!(["no", "yes"]));
        assert_eq!(body["questions"]["q4"]["instructions"], "Find the logo");
        assert!(body["questions"]["q4"].get("criteria").is_none());
        assert_eq!(
            body["assets"]["img"],
            json!({"type": "image", "format": "png", "data_base64": "AAAA"})
        );
        assert_eq!(body["session_id"], "s-1");
    }

    #[test]
    fn decision_response_maps_answers_and_usage_with_requests_one() {
        let body = json!({
            "model": "acme/dec",
            "answers": {
                "q1": {"type": "noul", "noul": 0.99},
                "q2": {"type": "choice", "choice": "a", "confidence": 0.8, "probabilities": {"a": 0.8, "b": 0.2}}
            },
            "usage": {"input_tokens": 5, "output_tokens": 0, "cost": 0.000001, "image_tokens": 3}
        });
        let response: Value = serde_json::from_slice(
            &decision_response(body.to_string().as_bytes()).expect("response"),
        )
        .expect("json");
        assert_eq!(response["schema"], DECISION_RESPONSE_SCHEMA);
        let answers = response["answers"].as_array().expect("answers");
        assert_eq!(answers.len(), 2);
        let first = answers
            .iter()
            .find(|a| a["question_id"] == "q1")
            .expect("q1");
        assert_eq!(first["type"], "noul");
        assert_eq!(first["noul"], 0.99);
        assert_eq!(response["usage"]["input_tokens"], 5);
        assert_eq!(response["usage"]["output_tokens"], 0);
        assert_eq!(response["usage"]["measures"]["requests"], 1);
        assert_eq!(response["usage"]["measures"]["image_tokens"], 3);
        assert!((response["usage"]["measures"]["usd"].as_f64().unwrap() - 0.000001).abs() < 1e-12);
    }

    #[test]
    fn tts_request_and_response_shapes() {
        let request = json!({
            "schema": TTS_REQUEST_SCHEMA,
            "input": "Hello world",
            "voice": "nadine",
            "format": "pcm",
            "speed": 1.0,
            "extensions": {"instructions": "cheerful"}
        });
        let (body, chars) =
            tts_request_body(request.as_object().expect("object"), "acme/tts").expect("body");
        assert_eq!(chars, 11);
        assert_eq!(body["model"], "acme/tts");
        assert_eq!(body["response_format"], "pcm");
        assert_eq!(body["voice"], "nadine");
        assert_eq!(body["instructions"], "cheerful");
        assert!(body.get("extensions").is_none());

        let response = host_api::HttpResponse {
            status: 200,
            headers: vec![(
                "content-type".to_string(),
                "audio/pcm;rate=44100;channels=1".to_string(),
            )],
            body: vec![0u8; 44100 * 2],
        };
        let out: Value =
            serde_json::from_slice(&tts_response(&response, "acme/tts", 11).expect("tts"))
                .expect("json");
        assert_eq!(out["schema"], TTS_RESPONSE_SCHEMA);
        assert_eq!(out["mime"], "audio/pcm");
        assert!(!out["audio_base64"].as_str().expect("audio").is_empty());
        assert!((out["usage"]["measures"]["seconds"].as_f64().unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(out["usage"]["measures"]["input_characters"], 11);
        assert!(out["usage"]["measures"].get("usd").is_none());

        let json_response = host_api::HttpResponse {
            status: 200,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: serde_json::to_vec(&json!({
                "audio": "QUJD",
                "media_type": "audio/mpeg",
                "usage": {"cost": 0.0001, "input_characters": 11}
            }))
            .expect("json"),
        };
        let out: Value =
            serde_json::from_slice(&tts_response(&json_response, "acme/tts", 11).expect("tts"))
                .expect("json");
        assert_eq!(out["audio_base64"], "QUJD");
        assert_eq!(out["mime"], "audio/mpeg");
        assert!((out["usage"]["measures"]["usd"].as_f64().unwrap() - 0.0001).abs() < 1e-12);
        assert_eq!(out["usage"]["input_tokens"], 0);
        assert_eq!(out["usage"]["output_tokens"], 0);

        // Token-priced TTS rows: upstream token usage (and cost) land on the response.
        let token_response = host_api::HttpResponse {
            status: 200,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: serde_json::to_vec(&json!({
                "audio": "QUJD",
                "media_type": "audio/mpeg",
                "usage": {
                    "prompt_tokens": 120,
                    "completion_tokens": 300,
                    "cost": 0.00042,
                    "seconds": 2.0
                }
            }))
            .expect("json"),
        };
        let out: Value = serde_json::from_slice(
            &tts_response(&token_response, "qwen/qwen-audio-3.1-tts-flash", 11).expect("tts"),
        )
        .expect("json");
        assert_eq!(out["usage"]["input_tokens"], 120);
        assert_eq!(out["usage"]["output_tokens"], 300);
        assert_eq!(out["usage"]["measures"]["seconds"], 2.0);
        assert!((out["usage"]["measures"]["usd"].as_f64().unwrap() - 0.00042).abs() < 1e-12);

        // Token usage without upstream cost still bills the token rules.
        let token_only = host_api::HttpResponse {
            status: 200,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: serde_json::to_vec(&json!({
                "audio": "QUJD",
                "media_type": "audio/mpeg",
                "usage": {"input_tokens": 40, "output_tokens": 90}
            }))
            .expect("json"),
        };
        let out: Value =
            serde_json::from_slice(&tts_response(&token_only, "acme/tts", 11).expect("tts"))
                .expect("json");
        assert_eq!(out["usage"]["input_tokens"], 40);
        assert_eq!(out["usage"]["output_tokens"], 90);
        assert!(out["usage"]["measures"].get("usd").is_none());
    }

    #[test]
    fn stt_request_and_response_shapes() {
        let request = json!({
            "schema": STT_REQUEST_SCHEMA,
            "audio_base64": "AAAA",
            "mime": "audio/wav",
            "language": "en",
            "prompt": "context",
            "extensions": {"keyterms": ["OpenRouter"]}
        });
        let (body, _) =
            build_stt_request(request.as_object().expect("object"), "acme/stt").expect("body");
        assert_eq!(body["model"], "acme/stt");
        assert_eq!(
            body["input_audio"],
            json!({"data": "AAAA", "format": "wav"})
        );
        assert_eq!(body["language"], "en");
        assert_eq!(body["prompt"], "context");
        assert_eq!(body["keyterms"], json!(["OpenRouter"]));

        let response = json!({
            "text": "hello",
            "usage": {"seconds": 1.0, "input_tokens": 83, "output_tokens": 30, "cost": 0.0005}
        });
        let out: Value = serde_json::from_slice(
            &stt_response(response.to_string().as_bytes(), "AAAA").expect("stt"),
        )
        .expect("json");
        assert_eq!(out["schema"], STT_RESPONSE_SCHEMA);
        assert_eq!(out["text"], "hello");
        assert_eq!(out["usage"]["input_tokens"], 83);
        assert_eq!(out["usage"]["output_tokens"], 30);
        assert_eq!(out["usage"]["measures"]["seconds"], 1.0);
        assert!((out["usage"]["measures"]["usd"].as_f64().unwrap() - 0.0005).abs() < 1e-12);

        // The free STT probe response shape (`cost: 0`, `seconds: 1`).
        let free = json!({"text": "<|speaker:0|> [noise]", "usage": {"seconds": 1, "cost": 0}});
        let out: Value = serde_json::from_slice(
            &stt_response(free.to_string().as_bytes(), "AAAA").expect("stt"),
        )
        .expect("json");
        assert_eq!(out["usage"]["measures"]["seconds"], 1.0);
        assert_eq!(out["usage"]["measures"]["usd"], 0.0);
    }

    #[test]
    fn wav_duration_is_decoded_from_data_chunk() {
        // Minimal 16 kHz mono 16-bit WAV with 1 second of samples.
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + 32000).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&16000u32.to_le_bytes());
        wav.extend_from_slice(&32000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&32000u32.to_le_bytes());
        wav.extend_from_slice(&vec![0u8; 32000]);
        let seconds = wav_seconds(&BASE64.encode(&wav)).expect("seconds");
        assert!((seconds - 1.0).abs() < 1e-9);
        assert!(wav_seconds("AAAA").is_none());
    }

    #[test]
    fn opaque_call_requires_schema_and_arguments_object() {
        let call = envelope(
            json!({"schema": OPAQUE_REQUEST_SCHEMA, "arguments": {"prompt": "hi"}}),
            None,
            Some("or_image_acme_image"),
        );
        let (args, entry) = opaque_call(&call).expect("call");
        assert_eq!(args["prompt"], "hi");
        assert_eq!(entry, "or_image_acme_image");
        let bad = envelope(
            json!({"schema": OPAQUE_REQUEST_SCHEMA, "arguments": []}),
            None,
            Some("x"),
        );
        assert_eq!(opaque_call(&bad).expect_err("args").code, "invalid_request");
        let no_entry = envelope(
            json!({"schema": OPAQUE_REQUEST_SCHEMA, "arguments": {}}),
            None,
            None,
        );
        assert_eq!(
            opaque_call(&no_entry).expect_err("entry").code,
            "invalid_request"
        );
    }

    #[test]
    fn opaque_result_reports_calls_and_usd() {
        let result = opaque_result(
            vec![text_block(&json!({"ok": true}))],
            Some(0.007),
            &[("images", json!(1))],
        )
        .expect("result");
        let CallResult::Complete(bytes) = result else {
            panic!("complete expected");
        };
        let value: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(value["schema"], OPAQUE_RESPONSE_SCHEMA);
        assert_eq!(value["is_error"], false);
        assert_eq!(value["content"][0]["type"], "text");
        assert_eq!(value["usage"]["measures"]["calls"], 1);
        assert_eq!(value["usage"]["measures"]["images"], 1);
        assert_eq!(value["usage"]["measures"]["usd"], 0.007);
        let no_usd = opaque_result(vec![], None, &[]).expect("result");
        let CallResult::Complete(bytes) = no_usd else {
            panic!("complete expected");
        };
        let value: Value = serde_json::from_slice(&bytes).expect("json");
        assert!(value["usage"]["measures"].get("usd").is_none());
    }

    #[test]
    fn job_content_url_prefers_signed_urls() {
        let job = json!({
            "id": "gen-vid-1",
            "status": "completed",
            "urls": ["https://signed.example/video.mp4"],
            "unsigned_urls": ["https://openrouter.ai/api/v1/videos/gen-vid-1/content"]
        });
        assert_eq!(
            job_content_url(&job).as_deref(),
            Some("https://signed.example/video.mp4")
        );
        let only_unsigned =
            json!({"unsigned_urls": ["https://openrouter.ai/api/v1/videos/gen-vid-1/content"]});
        assert_eq!(
            job_content_url(&only_unsigned).as_deref(),
            Some("https://openrouter.ai/api/v1/videos/gen-vid-1/content")
        );
        assert!(job_content_url(&json!({})).is_none());
    }

    #[test]
    fn server_tool_extracts_answer_text_and_web_search_count() {
        let value = json!({
            "output": [
                {"type": "openrouter:web_search", "status": "completed"},
                {"type": "message", "content": [{"type": "output_text", "text": "The date is X."}]}
            ],
            "usage": {"input_tokens": 10, "output_tokens": 5, "cost": 0.00710982, "server_tool_use_details": {"web_search_requests": 1}}
        });
        assert_eq!(response_text(&value).as_deref(), Some("The date is X."));
        assert!((upstream_usd(&value).unwrap() - 0.00710982).abs() < 1e-12);
    }
}
