//! Realtime surface (D58, D100, D123, D305): OpenAI Realtime relay over the host
//! `ws-connect` to `wss://openrouter.ai/api/alpha/realtime?model=<id>`. `openai_realtime`
//! endpoints relay events verbatim both ways; the native event schemas (`mistral_stt`,
//! `inworld_stt`, `inworld_tts`, `elevenlabs_scribe`, `gpt_live`) are translated
//! best-effort to/from OpenAI Realtime events; any other protocol returns a clear
//! `unsupported_protocol` provider error. The module reports no usage block (host-measured
//! seconds).

use std::rc::Rc;

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Map, Value, json};

use crate::{
    Attribution, CallResult, Invocation, ProviderError, catalog, extract_error, parse_envelope,
    percent_encode, provider_error,
};

const REALTIME_SESSION_SCHEMA: &str = "atomic-router.realtime.session/v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeProtocol {
    MistralStt,
    InworldStt,
    InworldTts,
    ElevenlabsScribe,
    GptLive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
    Verbatim,
    Native(NativeProtocol),
}

fn codec_for(event_schema: &str) -> Option<Codec> {
    match event_schema {
        "openai_realtime" => Some(Codec::Verbatim),
        "mistral_stt" => Some(Codec::Native(NativeProtocol::MistralStt)),
        "inworld_stt" => Some(Codec::Native(NativeProtocol::InworldStt)),
        "inworld_tts" => Some(Codec::Native(NativeProtocol::InworldTts)),
        "elevenlabs_scribe" => Some(Codec::Native(NativeProtocol::ElevenlabsScribe)),
        "gpt_live" => Some(Codec::Native(NativeProtocol::GptLive)),
        _ => None,
    }
}

pub(crate) fn realtime(
    call: Invocation,
    api_key: &str,
    base_url: &str,
    attribution: &Attribution,
) -> Result<CallResult, ProviderError> {
    let payload = parse_envelope(&call.payload, REALTIME_SESSION_SCHEMA, "realtime")?;
    let model = realtime_model(call.model.as_deref(), &payload)?;
    let event_schema =
        catalog::realtime_schema_for(&model).unwrap_or_else(|| "openai_realtime".to_string());
    let Some(codec) = codec_for(&event_schema) else {
        return Err(provider_error(
            400,
            "unsupported_protocol",
            format!(
                "openrouter realtime model `{model}` uses unsupported native protocol `{event_schema}`; \
                 supported event schemas: openai_realtime, mistral_stt, inworld_stt, inworld_tts, \
                 elevenlabs_scribe, gpt_live"
            ),
        ));
    };
    let url = realtime_url(base_url, &model);
    let mut headers = vec![("authorization".to_string(), format!("Bearer {api_key}"))];
    if let Some(referer) = &attribution.http_referer {
        headers.push(("HTTP-Referer".to_string(), referer.clone()));
    }
    if let Some(title) = &attribution.title {
        headers.push(("X-Title".to_string(), title.clone()));
    }
    let handle = Rc::new(host_api::ws_connect(&url, &headers).map_err(ws_connect_error)?);
    let inbound_handle = handle.clone();
    let mut translator = Translator::new(codec);
    if let Some(initial) = translator.initial_upstream()
        && handle
            .send(&host_api::WsMessage {
                text: Some(initial),
                binary: None,
            })
            .is_err()
    {
        handle.close();
        return Err(provider_error(
            502,
            "upstream_error",
            "openrouter realtime socket closed during handshake",
        ));
    }
    let (mut outbound_writer, outbound_reader) =
        atomic_router_provider_sdk::wit_stream::new::<Vec<u8>>();
    // Upstream -> host: relay (OpenAI Realtime events verbatim, or translated native).
    atomic_router_provider_sdk::wit_bindgen::rt::async_support::spawn_local(async move {
        while let Ok(Some(message)) = handle.recv().await {
            let events = match (message.text, message.binary) {
                (Some(text), _) => {
                    if translator.is_verbatim() {
                        vec![text.into_bytes()]
                    } else {
                        let events: Vec<Vec<u8>> = translator
                            .server_text(&text)
                            .into_iter()
                            .filter_map(|event| serde_json::to_vec(&event).ok())
                            .collect();
                        if events.is_empty() {
                            host_api::log(
                                host_api::LogLevel::Debug,
                                &format!(
                                    "openrouter realtime native frame (unmapped): {}",
                                    &text[..text.len().min(240)]
                                ),
                            );
                        }
                        events
                    }
                }
                (None, Some(binary)) => {
                    if translator.is_verbatim() {
                        vec![binary]
                    } else {
                        host_api::log(
                            host_api::LogLevel::Debug,
                            &format!(
                                "openrouter realtime native binary frame: {} bytes",
                                binary.len()
                            ),
                        );
                        Vec::new()
                    }
                }
                (None, None) => continue,
            };
            let mut hung_up = false;
            for bytes in events {
                if bytes.is_empty() {
                    continue;
                }
                if !outbound_writer.write_all(vec![bytes]).await.is_empty() {
                    hung_up = true;
                    break;
                }
            }
            if hung_up {
                break;
            }
        }
        handle.close();
    });
    // Host -> upstream: translate client events coming in through `invocation.inbound`.
    if let Some(mut inbound) = call.inbound {
        atomic_router_provider_sdk::wit_bindgen::rt::async_support::spawn_local(async move {
            let mut translator = Translator::new(codec);
            loop {
                let (_, mut items) = inbound.read(Vec::with_capacity(1)).await;
                let Some(bytes) = items.pop() else { break };
                let text = String::from_utf8_lossy(&bytes).into_owned();
                let outgoing: Vec<String> = if translator.is_verbatim() {
                    vec![text]
                } else {
                    let frames = translator.client_text(&text);
                    host_api::log(
                        host_api::LogLevel::Debug,
                        &format!(
                            "openrouter realtime native client {} -> {} frames: {}",
                            &text[..text.len().min(160)],
                            frames.len(),
                            frames
                                .iter()
                                .map(|frame| &frame[..frame.len().min(160)])
                                .collect::<Vec<_>>()
                                .join(" | ")
                        ),
                    );
                    frames
                };
                let mut failed = false;
                for message in outgoing {
                    if inbound_handle
                        .send(&host_api::WsMessage {
                            text: Some(message),
                            binary: None,
                        })
                        .is_err()
                    {
                        failed = true;
                        break;
                    }
                }
                if failed {
                    break;
                }
            }
        });
    }
    Ok(CallResult::Session(SessionHandle {
        outbound: outbound_reader,
    }))
}

fn realtime_model(
    call_model: Option<&str>,
    payload: &Map<String, Value>,
) -> Result<String, ProviderError> {
    call_model
        .filter(|model| !model.is_empty())
        .or_else(|| {
            payload
                .get("model")
                .and_then(Value::as_str)
                .filter(|model| !model.is_empty())
        })
        .map(str::to_string)
        .ok_or_else(|| provider_error(400, "invalid_request", "realtime invocation has no model"))
}

/// `wss://openrouter.ai/api/alpha/realtime?model=<id>` from the OpenAI-compatible base URL.
pub(crate) fn realtime_url(base_url: &str, model: &str) -> String {
    let origin = catalog::api_origin(base_url);
    let ws_origin = if let Some(rest) = origin.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = origin.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if origin.starts_with("ws://") || origin.starts_with("wss://") {
        origin.clone()
    } else {
        format!("ws://{origin}")
    };
    format!(
        "{ws_origin}/api/alpha/realtime?model={}",
        percent_encode(model)
    )
}

/// Maps a `ws-connect` host error string (D123): an HTTP upgrade refusal carries
/// `HTTP error: <status> <reason>: <sanitized body>`; a JSON error envelope keeps its
/// status/code/message, everything else stays 502 `upstream_error`.
fn ws_connect_error(error: String) -> ProviderError {
    let Some(rest) = error.strip_prefix("HTTP error: ") else {
        return provider_error(502, "upstream_error", error);
    };
    let (status_text, body) = match rest.split_once(": ") {
        Some((head, body)) => (head, body),
        None => (rest, ""),
    };
    let Some(status) = status_text
        .split_whitespace()
        .next()
        .and_then(|code| code.parse::<u16>().ok())
    else {
        return provider_error(502, "upstream_error", error);
    };
    if let Ok(value) = serde_json::from_str::<Value>(body)
        && value.get("error").is_some_and(|error| !error.is_null())
    {
        let (code, message) = extract_error(&value);
        return ProviderError {
            status,
            code,
            message,
        };
    }
    ProviderError {
        status,
        code: "upstream_error".to_string(),
        message: error,
    }
}

// ---------------------------------------------------------------------------------------
// Native protocol translation (best-effort; openai_realtime is verbatim)
// ---------------------------------------------------------------------------------------

struct Translator {
    codec: Codec,
    gpt_live_started: bool,
    inworld_stt_configured: bool,
}

impl Translator {
    fn new(codec: Codec) -> Self {
        Translator {
            codec,
            gpt_live_started: false,
            inworld_stt_configured: false,
        }
    }

    fn is_verbatim(&self) -> bool {
        self.codec == Codec::Verbatim
    }

    /// Upstream frame sent right after the WebSocket opens (native protocols only).
    fn initial_upstream(&mut self) -> Option<String> {
        match self.codec {
            Codec::Verbatim => None,
            Codec::Native(NativeProtocol::InworldStt) => None,
            Codec::Native(NativeProtocol::GptLive) => {
                self.gpt_live_started = true;
                Some(json!({"type": "session.start", "session": {}}).to_string())
            }
            _ => None,
        }
    }

    /// Client (OpenAI Realtime) event → upstream native frame(s).
    fn client_text(&mut self, text: &str) -> Vec<String> {
        let Ok(event) = serde_json::from_str::<Value>(text) else {
            return Vec::new();
        };
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        let Codec::Native(protocol) = self.codec else {
            return vec![text.to_string()];
        };
        match protocol {
            NativeProtocol::MistralStt => mistral_client(kind, &event),
            NativeProtocol::InworldStt => {
                let mut out = Vec::new();
                if !self.inworld_stt_configured {
                    self.inworld_stt_configured = true;
                    out.push(inworld_stt_config());
                }
                out.extend(inworld_stt_client(kind, &event));
                out
            }
            NativeProtocol::InworldTts => inworld_tts_client(kind, &event),
            NativeProtocol::ElevenlabsScribe => scribe_client(kind, &event),
            NativeProtocol::GptLive => {
                let mut out = Vec::new();
                if !self.gpt_live_started {
                    self.gpt_live_started = true;
                    if kind == "session.update" {
                        out.push(
                            json!({"type": "session.start", "session": gpt_live_session(&event)})
                                .to_string(),
                        );
                        return out;
                    }
                    out.push(json!({"type": "session.start", "session": {}}).to_string());
                }
                match kind {
                    "input_audio_buffer.append" => {
                        if let Some(audio) = event.get("audio").and_then(Value::as_str) {
                            out.push(
                                json!({"type": "session.input_audio.append", "audio": audio})
                                    .to_string(),
                            );
                        }
                    }
                    "session.close" => out.push(json!({"type": "session.close"}).to_string()),
                    _ => {}
                }
                out
            }
        }
    }

    /// Upstream native frame → OpenAI Realtime server event(s).
    fn server_text(&mut self, text: &str) -> Vec<Value> {
        let Ok(event) = serde_json::from_str::<Value>(text) else {
            return Vec::new();
        };
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        match self.codec {
            Codec::Verbatim => vec![event],
            Codec::Native(protocol) => match protocol {
                NativeProtocol::MistralStt => mistral_server(kind, &event),
                NativeProtocol::InworldStt => inworld_stt_server(kind, &event),
                NativeProtocol::InworldTts => inworld_tts_server(kind, &event),
                NativeProtocol::ElevenlabsScribe => scribe_server(kind, &event),
                NativeProtocol::GptLive => gpt_live_server(kind, &event),
            },
        }
    }
}

fn error_event(message: &str, code: Option<&str>) -> Value {
    json!({
        "type": "error",
        "error": {
            "type": "server_error",
            "code": code.unwrap_or("upstream_error"),
            "message": message,
        }
    })
}

fn upstream_error_event(event: &Value) -> Value {
    let (code, message) = extract_error(event);
    error_event(&message, Some(&code))
}

fn text_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .filter(|text| !text.is_empty())
}

fn transcription_delta(delta: &str) -> Value {
    json!({
        "type": "conversation.item.input_audio_transcription.delta",
        "item_id": null,
        "content_index": 0,
        "delta": delta,
    })
}

fn transcription_completed(transcript: &str) -> Value {
    json!({
        "type": "conversation.item.input_audio_transcription.completed",
        "item_id": null,
        "content_index": 0,
        "transcript": transcript,
    })
}

fn audio_delta(delta: &str) -> Value {
    json!({
        "type": "response.audio.delta",
        "response_id": "",
        "item_id": "",
        "output_index": 0,
        "content_index": 0,
        "delta": delta,
    })
}

fn session_event(kind: &str) -> Value {
    json!({"type": kind, "session": {}})
}

fn audio_append(kind: &str, event: &Value) -> Option<String> {
    event
        .get("audio")
        .and_then(Value::as_str)
        .map(|audio| match kind {
            "mistral" => json!({"type": "input_audio.append", "audio": audio}).to_string(),
            "inworld" => json!({"audioChunk": {"content": audio}}).to_string(),
            _ => json!({"type": "input_audio_chunk", "audio_base_64": audio}).to_string(),
        })
}

fn mistral_client(kind: &str, event: &Value) -> Vec<String> {
    match kind {
        "session.update" => {
            let session = event.get("session").and_then(Value::as_object);
            let mut mapped = Map::new();
            if let Some(session) = session {
                let rate = event
                    .pointer("/session/audio/input/format/rate")
                    .and_then(Value::as_u64)
                    .unwrap_or(16000);
                mapped.insert(
                    "audio_format".to_string(),
                    json!({"encoding": "pcm_s16le", "sample_rate": rate}),
                );
                if let Some(language) = session.get("language").and_then(Value::as_str) {
                    mapped.insert("language".to_string(), json!(language));
                }
                if let Some(bias) = session.get("context_bias").filter(|v| !v.is_null()) {
                    mapped.insert("context_bias".to_string(), bias.clone());
                }
                if let Some(delay) = session
                    .get("target_streaming_delay_ms")
                    .filter(|v| !v.is_null())
                {
                    mapped.insert("target_streaming_delay_ms".to_string(), delay.clone());
                }
            }
            vec![json!({"type": "session.update", "session": mapped}).to_string()]
        }
        "input_audio_buffer.append" => audio_append("mistral", event).into_iter().collect(),
        "input_audio_buffer.commit" | "response.create" => {
            vec![json!({"type": "input_audio.flush"}).to_string()]
        }
        _ => Vec::new(),
    }
}

fn mistral_server(kind: &str, event: &Value) -> Vec<Value> {
    match kind {
        "transcription.text.delta" | "transcription.segment" => {
            text_field(event, &["delta", "text"])
                .map(|text| vec![transcription_delta(text)])
                .unwrap_or_default()
        }
        "transcription.done" => vec![transcription_completed(
            text_field(event, &["text", "transcript"]).unwrap_or(""),
        )],
        "session.created" | "session.updated" => vec![session_event(kind)],
        "error" => vec![upstream_error_event(event)],
        _ => Vec::new(),
    }
}

fn inworld_stt_config() -> String {
    json!({
        "audioProtocol": "JSON",
        "transcribeConfig": {
            "audioEncoding": "LINEAR16",
            "sampleRateHertz": 16000,
            "numberOfChannels": 1
        }
    })
    .to_string()
}

fn inworld_stt_client(kind: &str, event: &Value) -> Vec<String> {
    match kind {
        "input_audio_buffer.append" => audio_append("inworld", event).into_iter().collect(),
        "input_audio_buffer.commit" | "response.create" => vec![json!({"endTurn": {}}).to_string()],
        _ => Vec::new(),
    }
}

fn inworld_status_error(event: &Value) -> Option<Value> {
    let result = event.get("result").unwrap_or(event);
    let status = result.get("status")?;
    let code = status.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code == 0 {
        return None;
    }
    let message = status
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .unwrap_or("inworld realtime error");
    Some(error_event(message, Some(&format!("inworld_{code}"))))
}

fn inworld_stt_server(kind: &str, event: &Value) -> Vec<Value> {
    let result = event.get("result");
    let mut events = Vec::new();
    if let Some(result) = result {
        if let Some(transcription) = result.get("transcription") {
            let payload = transcription;
            let text = if let Some(text) = payload.as_str() {
                text
            } else {
                text_field(payload, &["text", "transcription", "transcript"]).unwrap_or("")
            };
            let is_final = payload
                .get("isFinal")
                .or_else(|| result.get("isFinal"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if is_final {
                events.push(transcription_completed(text));
            } else if !text.is_empty() {
                events.push(transcription_delta(text));
            }
        }
        if result.get("speechStarted").is_some() {
            events.push(json!({"type": "input_audio_buffer.speech_started"}));
        }
        if result.get("speechStopped").is_some() {
            events.push(json!({"type": "input_audio_buffer.speech_stopped"}));
        }
        if let Some(error) = inworld_status_error(event) {
            events.push(error);
        }
        if !events.is_empty() {
            return events;
        }
    }
    match kind {
        "result.transcription" => {
            let payload = result.unwrap_or(event);
            let text = text_field(payload, &["transcription", "text"]).unwrap_or("");
            if payload
                .get("isFinal")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                vec![transcription_completed(text)]
            } else if !text.is_empty() {
                vec![transcription_delta(text)]
            } else {
                Vec::new()
            }
        }
        "result.speechStarted" => vec![json!({"type": "input_audio_buffer.speech_started"})],
        "result.speechStopped" => vec![json!({"type": "input_audio_buffer.speech_stopped"})],
        "error" => vec![upstream_error_event(event)],
        _ => Vec::new(),
    }
}

fn inworld_tts_client(kind: &str, event: &Value) -> Vec<String> {
    match kind {
        "session.update" => {
            let voice = event
                .pointer("/session/audio/output/voice")
                .or_else(|| event.pointer("/session/voice"))
                .and_then(Value::as_str);
            let mut create = Map::new();
            if let Some(voice) = voice {
                create.insert("voiceId".to_string(), json!(voice));
            }
            let mut frame = Map::new();
            frame.insert("create".to_string(), Value::Object(create));
            vec![Value::Object(frame).to_string()]
        }
        "conversation.item.create" => {
            let mut text = String::new();
            if let Some(parts) = event.pointer("/item/content").and_then(Value::as_array) {
                for part in parts {
                    if let Some(found) = part.get("text").and_then(Value::as_str) {
                        text.push_str(found);
                    }
                }
            }
            if text.is_empty() {
                Vec::new()
            } else {
                vec![json!({"sendText": {"text": text, "contextId": "default"}}).to_string()]
            }
        }
        "response.create" => vec![json!({"flushContext": {"contextId": "default"}}).to_string()],
        "response.cancel" => vec![json!({"cancelContext": {"contextId": "default"}}).to_string()],
        _ => Vec::new(),
    }
}

fn inworld_tts_server(kind: &str, event: &Value) -> Vec<Value> {
    let result = event.get("result");
    let mut events = Vec::new();
    if let Some(result) = result {
        if let Some(chunk) = result.get("audioChunk") {
            let audio = text_field(chunk, &["audioContent", "audio"]);
            if let Some(audio) = audio {
                events.push(audio_delta(audio));
            }
        }
        if result.get("contextCreated").is_some() {
            events.push(session_event("session.created"));
        }
        if result.get("flushCompleted").is_some() {
            events.push(json!({
                "type": "response.audio.done",
                "response_id": "",
                "item_id": "",
                "output_index": 0,
                "content_index": 0,
            }));
            events.push(json!({"type": "response.done", "response": {"status": "completed"}}));
        }
        if let Some(error) = inworld_status_error(event) {
            events.push(error);
        }
        if !events.is_empty() {
            return events;
        }
    }
    match kind {
        "result.audioChunk" => {
            let payload = event.get("result").unwrap_or(event);
            let audio = text_field(payload, &["audio", "audioContent"]);
            audio
                .map(|audio| vec![audio_delta(audio)])
                .unwrap_or_default()
        }
        "result.flushCompleted" => vec![
            json!({
                "type": "response.audio.done",
                "response_id": "",
                "item_id": "",
                "output_index": 0,
                "content_index": 0,
            }),
            json!({"type": "response.done", "response": {"status": "completed"}}),
        ],
        "error" => vec![upstream_error_event(event)],
        _ => Vec::new(),
    }
}

fn scribe_client(kind: &str, event: &Value) -> Vec<String> {
    match kind {
        "input_audio_buffer.append" => audio_append("scribe", event).into_iter().collect(),
        "input_audio_buffer.commit" | "response.create" => {
            vec![
                json!({"type": "input_audio_chunk", "audio_base_64": "", "commit": true})
                    .to_string(),
            ]
        }
        _ => Vec::new(),
    }
}

fn scribe_server(kind: &str, event: &Value) -> Vec<Value> {
    match kind {
        "partial_transcript" => text_field(event, &["text", "transcript"])
            .map(|text| vec![transcription_delta(text)])
            .unwrap_or_default(),
        "committed_transcript" | "committed_transcript_with_timestamps" => {
            vec![transcription_completed(
                text_field(event, &["text", "transcript"]).unwrap_or(""),
            )]
        }
        "session_started" => vec![session_event("session.created")],
        "error" => vec![upstream_error_event(event)],
        _ => Vec::new(),
    }
}

fn gpt_live_session(event: &Value) -> Value {
    let mut mapped = Map::new();
    if let Some(session) = event.get("session").and_then(Value::as_object) {
        for key in [
            "instructions",
            "speech_eagerness",
            "delegation",
            "tools",
            "tool_choice",
        ] {
            if let Some(value) = session.get(key).filter(|value| !value.is_null()) {
                mapped.insert(key.to_string(), value.clone());
            }
        }
    }
    Value::Object(mapped)
}

fn gpt_live_server(kind: &str, event: &Value) -> Vec<Value> {
    match kind {
        "session.started" => vec![session_event("session.created")],
        "session.output_audio.delta" => text_field(event, &["delta", "audio"])
            .map(|delta| vec![audio_delta(delta)])
            .unwrap_or_default(),
        "session.input_transcript.delta" => text_field(event, &["delta", "text"])
            .map(|delta| vec![transcription_delta(delta)])
            .unwrap_or_default(),
        "session.output_transcript.delta" => text_field(event, &["delta", "text"])
            .map(|delta| {
                vec![json!({
                    "type": "response.audio_transcript.delta",
                    "response_id": "",
                    "item_id": "",
                    "output_index": 0,
                    "content_index": 0,
                    "delta": delta,
                })]
            })
            .unwrap_or_default(),
        "session.output_transcript.done" => text_field(event, &["text", "transcript"])
            .map(|text| {
                vec![json!({
                    "type": "response.audio_transcript.done",
                    "response_id": "",
                    "item_id": "",
                    "output_index": 0,
                    "content_index": 0,
                    "transcript": text,
                })]
            })
            .unwrap_or_default(),
        "error" => vec![upstream_error_event(event)],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_ws_url_from_base_url_with_encoded_model() {
        assert_eq!(
            realtime_url("https://openrouter.ai/api/v1", "openai/gpt-realtime-2.1"),
            "wss://openrouter.ai/api/alpha/realtime?model=openai%2Fgpt-realtime-2.1"
        );
        assert_eq!(
            realtime_url(
                "http://127.0.0.1:8080/v1",
                "qwen/qwen-audio-3.1-realtime-flash"
            ),
            "ws://127.0.0.1:8080/api/alpha/realtime?model=qwen%2Fqwen-audio-3.1-realtime-flash"
        );
    }

    #[test]
    fn maps_event_schemas_and_rejects_unknown_protocols() {
        assert_eq!(codec_for("openai_realtime"), Some(Codec::Verbatim));
        assert_eq!(
            codec_for("mistral_stt"),
            Some(Codec::Native(NativeProtocol::MistralStt))
        );
        assert_eq!(
            codec_for("inworld_stt"),
            Some(Codec::Native(NativeProtocol::InworldStt))
        );
        assert_eq!(
            codec_for("inworld_tts"),
            Some(Codec::Native(NativeProtocol::InworldTts))
        );
        assert_eq!(
            codec_for("elevenlabs_scribe"),
            Some(Codec::Native(NativeProtocol::ElevenlabsScribe))
        );
        assert_eq!(
            codec_for("gpt_live"),
            Some(Codec::Native(NativeProtocol::GptLive))
        );
        assert_eq!(codec_for("something_new"), None);
    }

    #[test]
    fn verbatim_codec_relays_verbatim() {
        let mut translator = Translator::new(Codec::Verbatim);
        assert!(translator.is_verbatim());
        assert!(translator.initial_upstream().is_none());
        assert_eq!(
            translator.client_text(r#"{"type":"session.update","session":{}}"#),
            vec![r#"{"type":"session.update","session":{}}"#.to_string()]
        );
        let events = translator.server_text(r#"{"type":"session.created","session":{}}"#);
        assert_eq!(
            events,
            vec![json!({"type": "session.created", "session": {}})]
        );
    }

    #[test]
    fn mistral_translation_round_trip() {
        let mut translator = Translator::new(Codec::Native(NativeProtocol::MistralStt));
        assert!(translator.initial_upstream().is_none());
        let client = translator.client_text(
            r#"{"type":"session.update","session":{"audio":{"input":{"format":{"type":"audio/pcm","rate":24000}}},"language":"en"}}"#,
        );
        let frame: Value = serde_json::from_str(&client[0]).expect("json");
        assert_eq!(frame["type"], "session.update");
        assert_eq!(frame["session"]["audio_format"]["sample_rate"], 24000);
        assert_eq!(frame["session"]["language"], "en");
        let append =
            translator.client_text(r#"{"type":"input_audio_buffer.append","audio":"AAAA"}"#);
        let frame: Value = serde_json::from_str(&append[0]).expect("json");
        assert_eq!(
            frame,
            json!({"type": "input_audio.append", "audio": "AAAA"})
        );
        assert_eq!(
            translator.client_text(r#"{"type":"input_audio_buffer.commit"}"#),
            vec![r#"{"type":"input_audio.flush"}"#.to_string()]
        );
        let events = translator.server_text(r#"{"type":"transcription.text.delta","delta":"Hel"}"#);
        assert_eq!(
            events[0]["type"],
            "conversation.item.input_audio_transcription.delta"
        );
        assert_eq!(events[0]["delta"], "Hel");
        let events = translator.server_text(r#"{"type":"transcription.done","text":"Hello"}"#);
        assert_eq!(
            events[0]["type"],
            "conversation.item.input_audio_transcription.completed"
        );
        assert_eq!(events[0]["transcript"], "Hello");
        let events =
            translator.server_text(r#"{"type":"error","error":{"message":"bad","code":"x"}}"#);
        assert_eq!(events[0]["type"], "error");
        assert_eq!(events[0]["error"]["code"], "x");
    }

    #[test]
    fn inworld_stt_translation() {
        let mut translator = Translator::new(Codec::Native(NativeProtocol::InworldStt));
        assert!(translator.initial_upstream().is_none());
        let append =
            translator.client_text(r#"{"type":"input_audio_buffer.append","audio":"BBBB"}"#);
        assert_eq!(append.len(), 2);
        let config: Value = serde_json::from_str(&append[0]).expect("json");
        assert_eq!(config["transcribeConfig"]["sampleRateHertz"], 16000);
        assert_eq!(config["audioProtocol"], "JSON");
        let frame: Value = serde_json::from_str(&append[1]).expect("json");
        assert_eq!(frame, json!({"audioChunk": {"content": "BBBB"}}));
        // The transcribeConfig frame is sent once, before the first audio frame.
        let next = translator.client_text(r#"{"type":"input_audio_buffer.append","audio":"CCCC"}"#);
        assert_eq!(next.len(), 1);
        assert_eq!(
            translator.client_text(r#"{"type":"input_audio_buffer.commit"}"#),
            vec![r#"{"endTurn":{}}"#.to_string()]
        );
        let events = translator.server_text(
            r#"{"type":"result.transcription","result":{"transcription":"hi","isFinal":false}}"#,
        );
        assert_eq!(
            events[0]["type"],
            "conversation.item.input_audio_transcription.delta"
        );
        let events = translator.server_text(
            r#"{"type":"result.transcription","result":{"transcription":"hi there","isFinal":true}}"#,
        );
        assert_eq!(
            events[0]["type"],
            "conversation.item.input_audio_transcription.completed"
        );
        assert_eq!(events[0]["transcript"], "hi there");
        let events = translator.server_text(r#"{"type":"result.speechStarted"}"#);
        assert_eq!(events[0]["type"], "input_audio_buffer.speech_started");
        let events =
            translator.server_text(r#"{"result":{"transcription":{"text":"hey","isFinal":true}}}"#);
        assert_eq!(
            events[0]["type"],
            "conversation.item.input_audio_transcription.completed"
        );
        assert_eq!(events[0]["transcript"], "hey");
        let events = translator.server_text(r#"{"result":{"speechStarted":{}}}"#);
        assert_eq!(events[0]["type"], "input_audio_buffer.speech_started");
    }

    #[test]
    fn inworld_tts_translation() {
        let mut translator = Translator::new(Codec::Native(NativeProtocol::InworldTts));
        let create = translator.client_text(
            r#"{"type":"session.update","session":{"audio":{"output":{"voice":"Ada"}}}}"#,
        );
        let frame: Value = serde_json::from_str(&create[0]).expect("json");
        assert_eq!(frame["create"]["voiceId"], "Ada");
        let send = translator.client_text(
            r#"{"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_text","text":"Hello"}]}}"#,
        );
        let frame: Value = serde_json::from_str(&send[0]).expect("json");
        assert_eq!(frame["sendText"]["text"], "Hello");
        assert_eq!(
            translator.client_text(r#"{"type":"response.create"}"#),
            vec![r#"{"flushContext":{"contextId":"default"}}"#.to_string()]
        );
        let events =
            translator.server_text(r#"{"type":"result.audioChunk","result":{"audio":"QUJD"}}"#);
        assert_eq!(events[0]["type"], "response.audio.delta");
        assert_eq!(events[0]["delta"], "QUJD");
        let events = translator.server_text(r#"{"type":"result.flushCompleted"}"#);
        assert_eq!(events[0]["type"], "response.audio.done");
        assert_eq!(events[1]["type"], "response.done");
    }

    #[test]
    fn scribe_and_gpt_live_translation() {
        let mut translator = Translator::new(Codec::Native(NativeProtocol::ElevenlabsScribe));
        assert!(translator.initial_upstream().is_none());
        let append =
            translator.client_text(r#"{"type":"input_audio_buffer.append","audio":"CCCC"}"#);
        let frame: Value = serde_json::from_str(&append[0]).expect("json");
        assert_eq!(
            frame,
            json!({"type": "input_audio_chunk", "audio_base_64": "CCCC"})
        );
        let events = translator.server_text(r#"{"type":"partial_transcript","text":"Hel"}"#);
        assert_eq!(
            events[0]["type"],
            "conversation.item.input_audio_transcription.delta"
        );
        let events = translator.server_text(r#"{"type":"committed_transcript","text":"Hello"}"#);
        assert_eq!(
            events[0]["type"],
            "conversation.item.input_audio_transcription.completed"
        );

        let mut translator = Translator::new(Codec::Native(NativeProtocol::GptLive));
        let start = translator.initial_upstream().expect("session.start");
        let frame: Value = serde_json::from_str(&start).expect("json");
        assert_eq!(frame["type"], "session.start");
        let append =
            translator.client_text(r#"{"type":"input_audio_buffer.append","audio":"DDDD"}"#);
        let frame: Value = serde_json::from_str(&append[0]).expect("json");
        assert_eq!(
            frame,
            json!({"type": "session.input_audio.append", "audio": "DDDD"})
        );
        let events = translator.server_text(r#"{"type":"session.started"}"#);
        assert_eq!(events[0]["type"], "session.created");
        let events =
            translator.server_text(r#"{"type":"session.output_audio.delta","delta":"QUFB"}"#);
        assert_eq!(events[0]["type"], "response.audio.delta");
        assert_eq!(events[0]["delta"], "QUFB");
        let events =
            translator.server_text(r#"{"type":"session.input_transcript.delta","delta":"hi"}"#);
        assert_eq!(
            events[0]["type"],
            "conversation.item.input_audio_transcription.delta"
        );
    }

    #[test]
    fn ws_refusal_maps_upstream_json_error() {
        let error = ws_connect_error(
            r#"HTTP error: 403 Forbidden: {"error":{"message":"Realtime requires credits.","type":"invalid_request_error","code":"realtime_not_eligible"}}"#.to_string(),
        );
        assert_eq!(error.status, 403);
        assert_eq!(error.code, "realtime_not_eligible");
        assert!(error.message.contains("Realtime requires credits"));
        let plain = ws_connect_error("HTTP error: 502 Bad Gateway: <html>down</html>".to_string());
        assert_eq!(plain.status, 502);
        assert_eq!(plain.code, "upstream_error");
        let transport = ws_connect_error("IO error: Connection refused".to_string());
        assert_eq!(transport.status, 502);
    }

    #[test]
    fn realtime_payload_schema_is_checked() {
        let error = parse_envelope(
            br#"{"schema":"atomic-router.realtime.session/v2","model":"x"}"#,
            REALTIME_SESSION_SCHEMA,
            "realtime",
        )
        .expect_err("wrong schema");
        assert_eq!(error.code, "invalid_request");
        assert!(
            parse_envelope(
                br#"{"schema":"atomic-router.realtime.session/v1","model":"x"}"#,
                REALTIME_SESSION_SCHEMA,
                "realtime",
            )
            .is_ok()
        );
    }
}
