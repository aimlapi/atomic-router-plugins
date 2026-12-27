//! Dynamic catalog for openrouter (D290–D296, D305): maps the live lists (chat, embedding,
//! TTS, STT, decision, realtime models; image/video/3D media; rerank; server tools) into
//! snapshot v2 (`/data/catalog.json`: all six model surfaces, six timeouts, entries with
//! invocation metadata), written atomically by `sync()` and read by `describe()`/`invoke()`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Value, json};

use crate::entries::{self, DraftEntry, EntryInputs, EntryMeta};
use crate::{
    Attribution, DEFAULT_BASE_URL, MAX_MODELS, provider_error, public_request_headers,
    request_headers,
};

pub(crate) const SNAPSHOT_PATH: &str = "/data/catalog.json";
pub(crate) const SNAPSHOT_SCHEMA_VERSION: u64 = 2;
const MAX_ENTRIES: usize = 8192;
const MAX_SCHEMA_BYTES: usize = 16 * 1024;

pub(crate) fn surface_token(surface: Surface) -> &'static str {
    match surface {
        Surface::Chat => "chat",
        Surface::Realtime => "realtime",
        Surface::Decision => "decision",
        Surface::AudioTts => "audio_tts",
        Surface::AudioStt => "audio_stt",
        Surface::Embedding => "embedding",
        Surface::Tool => "tool",
        Surface::Media => "media",
    }
}

pub(crate) fn surface_from_token(token: &str) -> Option<Surface> {
    match token {
        "chat" => Some(Surface::Chat),
        "realtime" => Some(Surface::Realtime),
        "decision" => Some(Surface::Decision),
        "audio_tts" => Some(Surface::AudioTts),
        "audio_stt" => Some(Surface::AudioStt),
        "embedding" => Some(Surface::Embedding),
        _ => None,
    }
}

pub(crate) fn surface_rank(surface: Surface) -> u8 {
    match surface {
        Surface::Chat => 0,
        Surface::Embedding => 1,
        Surface::Decision => 2,
        Surface::AudioTts => 3,
        Surface::AudioStt => 4,
        Surface::Realtime => 5,
        Surface::Tool | Surface::Media => 6,
    }
}

pub(crate) fn entry_kind_token(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Tool => "tool",
        EntryKind::Media => "media",
    }
}

fn entry_kind_from_token(token: &str) -> Option<EntryKind> {
    match token {
        "tool" => Some(EntryKind::Tool),
        "media" => Some(EntryKind::Media),
        _ => None,
    }
}

fn is_valid_capability(value: &str) -> bool {
    matches!(
        value,
        "streaming" | "tools" | "vision" | "reasoning" | "audio_in" | "audio_out"
    )
}

// ---------------------------------------------------------------------------------------
// Pricing (D294 openrouter row)
// ---------------------------------------------------------------------------------------

/// A non-negative USD price field (string or number); negative (`-1` = variable/unknown)
/// and missing fields yield `None`.
pub(crate) fn price_field(item: &Value, key: &str) -> Option<f64> {
    let raw = item.get("pricing")?.get(key)?;
    let value: f64 = match raw {
        Value::String(text) => text.trim().parse().ok()?,
        Value::Number(number) => number.as_f64()?,
        _ => return None,
    };
    if value.is_finite() && value >= 0.0 {
        Some(value)
    } else {
        None
    }
}

fn per_million(item: &Value, key: &str) -> Option<f64> {
    price_field(item, key).map(|value| (value * 1_000_000.0 * 1e9).round() / 1e9)
}

fn push_million(rules: &mut Vec<PriceRule>, measure: &str, rate: Option<f64>) {
    if let Some(rate) = rate {
        rules.push(PriceRule {
            measure: measure.to_string(),
            rate,
            per: 1_000_000.0,
        });
    }
}

fn push_unit(rules: &mut Vec<PriceRule>, measure: &str, rate: Option<f64>) {
    if let Some(rate) = rate {
        rules.push(PriceRule {
            measure: measure.to_string(),
            rate,
            per: 1.0,
        });
    }
}

/// Maps all 13 openrouter model pricing components (`prompt`, `completion`,
/// `input_cache_read`, `input_cache_write`, `input_cache_write_1h`, `internal_reasoning`,
/// `web_search`, `request`, `image`, `image_token`, `image_output`, `audio`, `audio_output`,
/// `input_audio_cache`). `overrides` (86 rows) and batch prices are not representable in a
/// `PriceRule` (base rates; documented approximation; `usage.cost` is the ground truth).
pub(crate) fn token_price(item: &Value) -> Price {
    let mut rules = Vec::new();
    push_million(&mut rules, "input_tokens", per_million(item, "prompt"));
    push_million(
        &mut rules,
        "cached_input_tokens",
        per_million(item, "input_cache_read"),
    );
    push_million(&mut rules, "output_tokens", per_million(item, "completion"));
    push_million(
        &mut rules,
        "cache_write_tokens",
        per_million(item, "input_cache_write"),
    );
    push_million(
        &mut rules,
        "cache_write_1h_tokens",
        per_million(item, "input_cache_write_1h"),
    );
    push_million(
        &mut rules,
        "reasoning_tokens",
        per_million(item, "internal_reasoning"),
    );
    push_unit(&mut rules, "web_search", price_field(item, "web_search"));
    push_unit(&mut rules, "requests", price_field(item, "request"));
    push_unit(&mut rules, "images", price_field(item, "image"));
    push_million(&mut rules, "image_tokens", per_million(item, "image_token"));
    // Top-level `image_output` is per image token (3e-5 tokens in the live catalog).
    push_million(
        &mut rules,
        "image_output_tokens",
        per_million(item, "image_output"),
    );
    push_million(&mut rules, "audio_input_tokens", per_million(item, "audio"));
    push_million(
        &mut rules,
        "audio_output_tokens",
        per_million(item, "audio_output"),
    );
    push_million(
        &mut rules,
        "cached_audio_input_tokens",
        per_million(item, "input_audio_cache"),
    );
    Price {
        currency: "USD".to_string(),
        rules,
    }
}

/// STT: duration models (`completion == 0`) bill `seconds` at the prompt rate; the five
/// token models (`completion > 0`) bill input/output tokens per 1M.
pub(crate) fn stt_price(item: &Value) -> Price {
    let prompt = price_field(item, "prompt").unwrap_or(0.0);
    let completion = price_field(item, "completion").unwrap_or(0.0);
    let mut rules = Vec::new();
    if completion > 0.0 {
        push_million(&mut rules, "input_tokens", per_million(item, "prompt"));
        push_million(&mut rules, "output_tokens", per_million(item, "completion"));
    } else {
        push_unit(&mut rules, "seconds", Some(prompt));
    }
    Price {
        currency: "USD".to_string(),
        rules,
    }
}

/// TTS: per-character `prompt` → `input_characters`/1 (44 rows incl. 3 free), per-second
/// `completion` → `seconds`/1 (2 rows), token prompt+completion → tokens/1M plus `usd`/1
/// (7 rows; upstream `usage.cost` is authoritative when present, tokens otherwise), free
/// char-priced rows keep a zero `input_characters` rule.
pub(crate) fn tts_price(item: &Value) -> Price {
    let prompt = price_field(item, "prompt");
    let completion = price_field(item, "completion");
    let mut rules = Vec::new();
    match (prompt.unwrap_or(0.0), completion.unwrap_or(0.0)) {
        (p, c) if p > 0.0 && c > 0.0 => {
            push_million(&mut rules, "input_tokens", per_million(item, "prompt"));
            push_million(&mut rules, "output_tokens", per_million(item, "completion"));
            push_unit(&mut rules, "usd", Some(1.0));
        }
        (0.0, c) if c > 0.0 => push_unit(&mut rules, "seconds", Some(c)),
        (p, _) => push_unit(&mut rules, "input_characters", Some(p)),
    }
    Price {
        currency: "USD".to_string(),
        rules,
    }
}

fn modality_list(item: &Value, key: &str) -> Vec<String> {
    let mut out: Vec<String> = item
        .pointer(&format!("/architecture/{key}"))
        .or_else(|| item.get(key))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if out.is_empty()
        && let Some(modality) = item
            .pointer("/architecture/modality")
            .and_then(Value::as_str)
        && let Some((input, output)) = modality.split_once("->")
    {
        let parse = |part: &str| -> Vec<String> {
            part.split(['+', ','])
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect()
        };
        out = if key == "input_modalities" {
            parse(input)
        } else {
            parse(output)
        };
    }
    out
}

fn has_audio_output(item: &Value) -> bool {
    modality_list(item, "output_modalities")
        .iter()
        .any(|part| part == "audio" || part == "speech")
}

fn has_audio_input(item: &Value) -> bool {
    modality_list(item, "input_modalities")
        .iter()
        .any(|part| part == "audio")
}

/// Realtime (D294): token models → blended `(max input + max output) × 30 tokens/s`
/// seconds estimate; per-minute/per-hour → `seconds` (rate / 60 or / 3600); Inworld TTS
/// per synthesized character → `seconds` at 15 chars/s; `-1` → empty rules.
pub(crate) fn realtime_price(detail: &Value) -> Price {
    let raw_prompt = detail.pointer("/pricing/prompt");
    let raw_completion = detail.pointer("/pricing/completion");
    let negative = |value: Option<&Value>| value.and_then(Value::as_str) == Some("-1");
    if negative(raw_prompt) || negative(raw_completion) {
        return Price {
            currency: "USD".to_string(),
            rules: Vec::new(),
        };
    }
    let prompt = price_field(detail, "prompt").unwrap_or(0.0);
    let completion = price_field(detail, "completion").unwrap_or(0.0);
    let mut rules = Vec::new();
    if completion > 0.0 {
        let max_input = ["prompt", "audio", "image"]
            .iter()
            .filter_map(|key| price_field(detail, key))
            .fold(0.0f64, f64::max);
        let max_output = ["completion", "audio_output"]
            .iter()
            .filter_map(|key| price_field(detail, key))
            .fold(0.0f64, f64::max);
        push_unit(&mut rules, "seconds", Some((max_input + max_output) * 30.0));
    } else if has_audio_output(detail) && !has_audio_input(detail) {
        // Text → speech realtime (Inworld TTS): per synthesized character, 15 chars/s.
        push_unit(&mut rules, "seconds", Some(prompt * 15.0));
    } else if has_audio_input(detail) && !has_audio_output(detail) {
        // Speech-to-text realtime (Scribe, Inworld STT, Mistral Voxtral): per session-hour.
        push_unit(&mut rules, "seconds", Some(prompt / 3600.0));
    } else if prompt >= 0.5 {
        // Fish Audio Realtime-1 Mini: per session-hour.
        push_unit(&mut rules, "seconds", Some(prompt / 3600.0));
    } else {
        // Per-minute session voice models (Grok Voice, Muse, GPT-Live, ElevenLabs, Duplex).
        push_unit(&mut rules, "seconds", Some(prompt / 60.0));
    }
    Price {
        currency: "USD".to_string(),
        rules,
    }
}

fn model_price(surface: Surface, item: &Value, realtime_detail: Option<&Value>) -> Price {
    match surface {
        Surface::Chat | Surface::Embedding | Surface::Decision => token_price(item),
        Surface::AudioTts => tts_price(item),
        Surface::AudioStt => stt_price(item),
        Surface::Realtime => realtime_detail.map(realtime_price).unwrap_or(Price {
            currency: "USD".to_string(),
            rules: Vec::new(),
        }),
        Surface::Tool | Surface::Media => Price {
            currency: "USD".to_string(),
            rules: Vec::new(),
        },
    }
}

// ---------------------------------------------------------------------------------------
// Model mapping (D290)
// ---------------------------------------------------------------------------------------

fn string_items(value: Option<&Value>) -> Vec<&str> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn modality_has(part: &str, needle: &str) -> bool {
    part.split(['+', ',']).any(|token| token.trim() == needle)
}

pub(crate) fn chat_capabilities(item: &Value) -> Vec<String> {
    let mut capabilities = vec!["streaming".to_string()];
    let params = string_items(item.get("supported_parameters"));
    if params.contains(&"tools") {
        capabilities.push("tools".to_string());
    }
    let architecture = item.get("architecture");
    let input_modalities =
        string_items(architecture.and_then(|value| value.get("input_modalities")));
    let output_modalities =
        string_items(architecture.and_then(|value| value.get("output_modalities")));
    let modality = architecture
        .and_then(|value| value.get("modality"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let (modality_input, modality_output) = modality.split_once("->").unwrap_or((modality, ""));
    let vision = input_modalities.contains(&"image") || modality_has(modality_input, "image");
    if vision {
        capabilities.push("vision".to_string());
    }
    let reasoning = params.contains(&"reasoning")
        || params.contains(&"include_reasoning")
        || params.contains(&"reasoning_effort")
        || item
            .get("reasoning")
            .map(|value| !value.is_null())
            .unwrap_or(false);
    if reasoning {
        capabilities.push("reasoning".to_string());
    }
    if input_modalities.contains(&"audio") || modality_has(modality_input, "audio") {
        capabilities.push("audio_in".to_string());
    }
    if output_modalities.contains(&"audio") || modality_has(modality_output, "audio") {
        capabilities.push("audio_out".to_string());
    }
    capabilities
}

/// Capabilities for the non-chat surfaces from the same closed set (`supported_parameters`
/// / modalities): realtime always streams; audio in/out follow the modalities; vision
/// follows image input; tools/reasoning follow `supported_parameters`.
fn surface_capabilities(surface: Surface, item: &Value) -> Vec<String> {
    match surface {
        Surface::Chat => chat_capabilities(item),
        Surface::Embedding => Vec::new(),
        Surface::Realtime | Surface::Decision | Surface::AudioTts | Surface::AudioStt => {
            let mut capabilities = Vec::new();
            if surface == Surface::Realtime {
                capabilities.push("streaming".to_string());
            }
            let params = string_items(item.get("supported_parameters"));
            if params.contains(&"tools") {
                capabilities.push("tools".to_string());
            }
            let input = modality_list(item, "input_modalities");
            let output = modality_list(item, "output_modalities");
            if input.iter().any(|part| part == "image") {
                capabilities.push("vision".to_string());
            }
            if params.contains(&"reasoning")
                || params.contains(&"include_reasoning")
                || params.contains(&"reasoning_effort")
                || item
                    .get("reasoning")
                    .map(|value| !value.is_null())
                    .unwrap_or(false)
            {
                capabilities.push("reasoning".to_string());
            }
            if input.iter().any(|part| part == "audio") {
                capabilities.push("audio_in".to_string());
            }
            if output
                .iter()
                .any(|part| part == "audio" || part == "speech")
            {
                capabilities.push("audio_out".to_string());
            }
            capabilities
        }
        Surface::Tool | Surface::Media => Vec::new(),
    }
}

pub(crate) fn model_name(item: &Value) -> Option<&str> {
    item.get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.chars().count() <= 128)
}

fn map_row(surface: Surface, item: &Value, realtime_detail: Option<&Value>) -> Option<Model> {
    Some(Model {
        declared_name: model_name(item)?.to_string(),
        surface,
        capabilities: surface_capabilities(surface, item),
        price: model_price(surface, item, realtime_detail),
        timeout_ms: None,
    })
}

// ---------------------------------------------------------------------------------------
// Snapshot v2 (D292)
// ---------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub(crate) struct Snapshot {
    pub models: Vec<Model>,
    pub entries: Vec<Entry>,
    pub entry_meta: BTreeMap<String, EntryMeta>,
    pub realtime_schema: BTreeMap<String, String>,
}

fn price_to_json(price: &Price) -> Value {
    json!({
        "currency": price.currency,
        "rules": price.rules.iter().map(|rule| json!({
            "measure": rule.measure,
            "rate": rule.rate,
            "per": rule.per,
        })).collect::<Vec<_>>(),
    })
}

fn price_from_json(value: &Value) -> Option<Price> {
    let object = value.as_object()?;
    if object.get("currency").and_then(Value::as_str) != Some("USD") {
        return None;
    }
    let rules_value = object.get("rules")?.as_array()?;
    if rules_value.len() > 64 {
        return None;
    }
    let mut rules = Vec::with_capacity(rules_value.len());
    for rule in rules_value {
        let measure = rule.get("measure")?.as_str()?.to_string();
        let rate = rule.get("rate")?.as_f64()?;
        let per = rule.get("per")?.as_f64()?;
        if measure.is_empty() || !rate.is_finite() || rate < 0.0 || !per.is_finite() || per <= 0.0 {
            return None;
        }
        rules.push(PriceRule { measure, rate, per });
    }
    Some(Price {
        currency: "USD".to_string(),
        rules,
    })
}

fn model_to_json(model: &Model, realtime_schema: Option<&str>) -> Value {
    let mut value = json!({
        "declared_name": model.declared_name,
        "surface": surface_token(model.surface),
        "capabilities": model.capabilities,
        "price": price_to_json(&model.price),
        "timeout_ms": model.timeout_ms,
    });
    if let Some(schema) = realtime_schema
        && let Some(object) = value.as_object_mut()
    {
        object.insert(
            "realtime_schema".to_string(),
            Value::String(schema.to_string()),
        );
    }
    value
}

fn model_from_json(value: &Value) -> Option<Model> {
    let declared_name = value.get("declared_name")?.as_str()?.trim();
    if declared_name.is_empty() || declared_name.chars().count() > 128 {
        return None;
    }
    let surface = surface_from_token(value.get("surface")?.as_str()?)?;
    let capabilities = value
        .get("capabilities")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(Value::as_str)
        .filter(|capability| is_valid_capability(capability))
        .map(str::to_string)
        .collect::<Vec<_>>();
    let price = price_from_json(value.get("price")?)?;
    let timeout_ms = value.get("timeout_ms").and_then(Value::as_u64);
    Some(Model {
        declared_name: declared_name.to_string(),
        surface,
        capabilities,
        price,
        timeout_ms,
    })
}

fn entry_to_json(entry: &DraftEntry) -> Value {
    json!({
        "kind": entry_kind_token(entry.kind),
        "name": entry.name,
        "description": entry.description,
        "input_schema": entry.input_schema,
        "output_schema": entry.output_schema,
        "tags": entry.tags,
        "price": price_to_json(&entry.price),
        "timeout_ms": entry.timeout_ms,
        "metadata": {
            "entry_type": entry.meta.entry_type,
            "upstream": entry.meta.upstream,
        },
    })
}

struct ParsedEntry {
    entry: Entry,
    meta: EntryMeta,
}

fn entry_from_json(value: &Value) -> Option<ParsedEntry> {
    let kind = entry_kind_from_token(value.get("kind")?.as_str()?)?;
    let name = value.get("name")?.as_str()?.trim();
    if name.is_empty() || name.chars().count() > 128 {
        return None;
    }
    let description = value.get("description")?.as_str()?.to_string();
    let input_schema = value.get("input_schema")?.as_str()?.to_string();
    let schema_value: Value = serde_json::from_str(&input_schema).ok()?;
    if !schema_value.is_object() || input_schema.len() > MAX_SCHEMA_BYTES {
        return None;
    }
    let output_schema = match value.get("output_schema") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let parsed: Value = serde_json::from_str(text).ok()?;
            parsed.is_object().then(|| text.clone())
        }
        Some(_) => return None,
    };
    let tags = value
        .get("tags")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<Vec<_>>();
    if tags.len() > 16
        || tags
            .iter()
            .any(|tag| tag.is_empty() || tag.chars().count() > 64)
    {
        return None;
    }
    let price = price_from_json(value.get("price")?)?;
    let timeout_ms = value.get("timeout_ms").and_then(Value::as_u64);
    let metadata = value.get("metadata")?;
    let entry_type = metadata.get("entry_type")?.as_str()?.to_string();
    let upstream = metadata
        .get("upstream")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some(ParsedEntry {
        entry: Entry {
            kind,
            manifest: Manifest {
                name: name.to_string(),
                description,
                input_schema,
                output_schema,
                tags,
                price,
                timeout_ms,
            },
        },
        meta: EntryMeta {
            entry_type,
            upstream,
        },
    })
}

/// Parses snapshot v2; v1 or malformed content returns `None` (describe falls back to the
/// static baseline, D291/D292).
pub(crate) fn parse_snapshot(value: &Value) -> Option<Snapshot> {
    if value.get("schema_version").and_then(Value::as_u64) != Some(SNAPSHOT_SCHEMA_VERSION) {
        return None;
    }
    let model_items = value.get("models")?.as_array()?;
    let entry_items = value.get("entries")?.as_array()?;
    if model_items.len() > MAX_MODELS || entry_items.len() > MAX_ENTRIES {
        return None;
    }
    let mut models = Vec::new();
    let mut seen_models = BTreeSet::new();
    let mut realtime_schema = BTreeMap::new();
    for item in model_items {
        let Some(model) = model_from_json(item) else {
            continue;
        };
        let key = (surface_token(model.surface), model.declared_name.clone());
        if seen_models.insert(key) {
            if model.surface == Surface::Realtime
                && let Some(schema) = item.get("realtime_schema").and_then(Value::as_str)
            {
                realtime_schema.insert(model.declared_name.clone(), schema.to_string());
            }
            models.push(model);
        }
    }
    let mut entries = Vec::new();
    let mut entry_meta = BTreeMap::new();
    let mut seen_entries = BTreeSet::new();
    for item in entry_items {
        let Some(parsed) = entry_from_json(item) else {
            continue;
        };
        let key = (
            entry_kind_token(parsed.entry.kind),
            parsed.entry.manifest.name.clone(),
        );
        if seen_entries.insert(key) {
            entry_meta.insert(parsed.entry.manifest.name.clone(), parsed.meta);
            entries.push(parsed.entry);
        }
    }
    if models.is_empty() && entries.is_empty() {
        return None;
    }
    models.sort_by(|a, b| {
        surface_rank(a.surface)
            .cmp(&surface_rank(b.surface))
            .then_with(|| a.declared_name.cmp(&b.declared_name))
    });
    entries.sort_by(|a, b| {
        entry_kind_token(a.kind)
            .cmp(entry_kind_token(b.kind))
            .then_with(|| a.manifest.name.cmp(&b.manifest.name))
    });
    Some(Snapshot {
        models,
        entries,
        entry_meta,
        realtime_schema,
    })
}

pub(crate) fn snapshot_json(models: &[(Model, Option<String>)], entries: &[DraftEntry]) -> Value {
    json!({
        "schema_version": SNAPSHOT_SCHEMA_VERSION,
        "models": models
            .iter()
            .map(|(model, realtime)| model_to_json(model, realtime.as_deref()))
            .collect::<Vec<_>>(),
        "entries": entries.iter().map(entry_to_json).collect::<Vec<_>>(),
    })
}

pub(crate) fn load_snapshot(path: &Path) -> Option<Snapshot> {
    let contents = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&contents).ok()?;
    parse_snapshot(&value)
}

pub(crate) fn save_snapshot_value(path: &Path, value: &Value) -> Result<(), ProviderError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| provider_error(500, "internal", format!("serialize snapshot: {error}")))?;
    let tmp = format!("{}.tmp", path.display());
    std::fs::write(&tmp, &bytes)
        .map_err(|error| provider_error(500, "io_error", format!("write {tmp}: {error}")))?;
    std::fs::rename(&tmp, path)
        .map_err(|error| provider_error(500, "io_error", format!("rename {tmp}: {error}")))?;
    Ok(())
}

/// Invocation metadata for a snapshot entry (loaded on demand from `/data/catalog.json`).
pub(crate) fn entry_meta_for(entry: &str) -> Option<EntryMeta> {
    if entry == "or_video_get" {
        return Some(EntryMeta {
            entry_type: "video_get".to_string(),
            upstream: String::new(),
        });
    }
    load_snapshot(Path::new(SNAPSHOT_PATH))
        .and_then(|snapshot| snapshot.entry_meta.get(entry).cloned())
}

/// The event schema recorded for a realtime model (`openai_realtime` when unknown).
pub(crate) fn realtime_schema_for(model: &str) -> Option<String> {
    load_snapshot(Path::new(SNAPSHOT_PATH))
        .and_then(|snapshot| snapshot.realtime_schema.get(model).cloned())
}

// ---------------------------------------------------------------------------------------
// Sync
// ---------------------------------------------------------------------------------------

type HostFetch<'a> = &'a dyn Fn(&host_api::HttpRequest) -> Result<host_api::HttpResponse, String>;

fn check_response(url: &str, response: &host_api::HttpResponse) -> Result<(), ProviderError> {
    if (200..300).contains(&response.status) {
        return Ok(());
    }
    let error = crate::upstream_http_error(response.status, &response.body);
    Err(provider_error(
        error.status,
        &error.code,
        format!("GET {url}: {}", error.message),
    ))
}

fn get_json_with(
    fetch: HostFetch<'_>,
    url: &str,
    headers: Vec<(String, String)>,
) -> Result<Value, ProviderError> {
    let request = host_api::HttpRequest {
        method: "GET".to_string(),
        url: url.to_string(),
        headers,
        body: None,
    };
    let response = fetch(&request).map_err(|error| provider_error(502, "upstream_error", error))?;
    check_response(url, &response)?;
    serde_json::from_slice(&response.body)
        .map_err(|error| provider_error(502, "upstream_error", format!("GET {url}: {error}")))
}

fn data_items(value: &Value, url: &str) -> Result<Vec<Value>, ProviderError> {
    value
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| {
            provider_error(
                502,
                "upstream_error",
                format!("GET {url}: response has no data array"),
            )
        })
}

fn fetch_data_list(
    fetch: HostFetch<'_>,
    url: &str,
    headers: Vec<(String, String)>,
) -> Result<Vec<Value>, ProviderError> {
    let value = get_json_with(fetch, url, headers)?;
    data_items(&value, url)
}

/// `base_url` root without the `/api/v1` OpenAI-compatible suffix: the alpha endpoints
/// (`/api/alpha/realtime`, `/api/alpha/3d`) and the image `/endpoints` paths live there.
pub(crate) fn api_origin(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    trimmed
        .strip_suffix("/api/v1")
        .or_else(|| trimmed.strip_suffix("/v1"))
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_string()
}

/// Joins an upstream absolute-path field (`/api/v1/images/models/…/endpoints`) to the
/// API origin, or falls back to the constructed path.
fn image_endpoint_url(origin: &str, item: &Value) -> Option<String> {
    let id = item.get("id").and_then(Value::as_str)?;
    if let Some(path) = item.get("endpoints").and_then(Value::as_str)
        && path.starts_with('/')
    {
        return Some(format!("{origin}{path}"));
    }
    let (author, slug) = id.split_once('/')?;
    Some(format!(
        "{origin}/api/v1/images/models/{author}/{slug}/endpoints"
    ))
}

fn realtime_detail_url(base_url: &str, id: &str) -> Option<String> {
    let (author, slug) = id.split_once('/')?;
    let slug = crate::percent_encode(slug);
    Some(format!("{base_url}/model/{author}/{slug}"))
}

fn event_schema_of(item: &Value) -> String {
    let endpoints = item.get("endpoints").and_then(Value::as_array);
    if let Some(endpoints) = endpoints {
        for endpoint in endpoints {
            if let Some(schema) = endpoint.get("event_schema").and_then(Value::as_str)
                && schema == "openai_realtime"
            {
                return schema.to_string();
            }
        }
        if let Some(endpoint) = endpoints.first()
            && let Some(schema) = endpoint.get("event_schema").and_then(Value::as_str)
        {
            return schema.to_string();
        }
    }
    "openai_realtime".to_string()
}

/// `sync()`: fetch every openrouter list, build all six model surfaces and 133 entries,
/// validate, and write snapshot v2 atomically. Without an `api_key` it is a no-op `ok`
/// (D147). A failed primary list leaves the previous snapshot and returns the error;
/// alpha/auth-gated list failures omit that surface/entry set for this sync (D292).
pub(crate) fn sync_with(
    fetch: HostFetch<'_>,
    base_url: &str,
    api_key: &str,
    attribution: &Attribution,
    snapshot_path: &Path,
) -> Result<(usize, usize, usize), ProviderError> {
    let origin = api_origin(base_url);
    let public = |accept: &str| public_request_headers(attribution, accept);
    let bearer = |accept: &str| request_headers(api_key, attribution, accept, None);

    // Primary public lists (failure → error, previous snapshot kept).
    let chat_url = format!("{base_url}/models");
    let chat = fetch_data_list(fetch, &chat_url, public("application/json"))?;
    let embedding_url = format!("{base_url}/embeddings/models");
    let embeddings = fetch_data_list(fetch, &embedding_url, public("application/json"))?;
    let transcription_url = format!("{base_url}/models?output_modalities=transcription");
    let transcription = fetch_data_list(fetch, &transcription_url, public("application/json"))?;
    let speech_list_url = format!("{base_url}/audio/speech/models");
    let speech_list = fetch_data_list(fetch, &speech_list_url, public("application/json"))?;
    let decisions_url = format!("{base_url}/models?output_modalities=decisions");
    let decisions = fetch_data_list(fetch, &decisions_url, public("application/json"))?;
    let images_url = format!("{base_url}/images/models");
    let images = fetch_data_list(fetch, &images_url, public("application/json"))?;
    let videos_url = format!("{base_url}/videos/models");
    let videos = fetch_data_list(fetch, &videos_url, public("application/json"))?;
    let rerank_url = format!("{base_url}/rerank/models");
    let rerank = fetch_data_list(fetch, &rerank_url, public("application/json"))?;

    // TTS pricing enrichment (`/models?output_modalities=speech`: same 56 ids, pricing
    // strings). Best-effort: a failure leaves prices to the previous snapshot / empty.
    let speech_prices_url = format!("{base_url}/models?output_modalities=speech");
    let speech_prices: Vec<Value> =
        fetch_data_list(fetch, &speech_prices_url, public("application/json")).unwrap_or_default();

    // Alpha/auth-gated lists: failure omits the set (D292).
    let realtime_url = format!("{origin}/api/alpha/realtime/models");
    let realtime_items =
        fetch_data_list(fetch, &realtime_url, bearer("application/json")).unwrap_or_default();
    let threed_url = format!("{origin}/api/alpha/3d/models");
    let threed_items =
        fetch_data_list(fetch, &threed_url, bearer("application/json")).unwrap_or_default();
    let tools_url = format!("{base_url}/tools");
    let tools_items =
        fetch_data_list(fetch, &tools_url, bearer("application/json")).unwrap_or_default();

    let previous = load_snapshot(snapshot_path);
    let previous_image_prices: BTreeMap<String, Price> = previous
        .as_ref()
        .map(|snapshot| {
            snapshot
                .entry_meta
                .iter()
                .filter(|(_, meta)| meta.entry_type == "image")
                .filter_map(|(name, meta)| {
                    let entry = snapshot
                        .entries
                        .iter()
                        .find(|entry| &entry.manifest.name == name)?;
                    Some((meta.upstream.clone(), entry.manifest.price.clone()))
                })
                .collect()
        })
        .unwrap_or_default();
    let previous_realtime_prices: BTreeMap<String, Price> = previous
        .as_ref()
        .map(|snapshot| {
            snapshot
                .models
                .iter()
                .filter(|model| model.surface == Surface::Realtime)
                .map(|model| (model.declared_name.clone(), model.price.clone()))
                .collect()
        })
        .unwrap_or_default();

    // Per-model image `/endpoints` (70, cheapest/default output line; D294/D305).
    let mut image_endpoints: BTreeMap<String, Value> = BTreeMap::new();
    for item in &images {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(url) = image_endpoint_url(&origin, item) else {
            continue;
        };
        if let Ok(value) = get_json_with(fetch, &url, bearer("application/json")) {
            image_endpoints.insert(id.to_string(), value);
        }
    }

    // Per-model realtime detail price fetches (28, Bearer; D305).
    let mut realtime_details: BTreeMap<String, Value> = BTreeMap::new();
    for item in &realtime_items {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(url) = realtime_detail_url(base_url, id) else {
            continue;
        };
        if let Ok(value) = get_json_with(fetch, &url, bearer("application/json"))
            && let Some(data) = value.get("data")
            && data.get("pricing").is_some()
        {
            realtime_details.insert(id.to_string(), data.clone());
        }
    }

    let speech_price_map: BTreeMap<String, Value> = speech_prices
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?;
            Some((id.to_string(), item.clone()))
        })
        .collect();

    let mut models: Vec<(Model, Option<String>)> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push_model = |surface: Surface,
                          item: &Value,
                          detail: Option<&Value>,
                          realtime_schema: Option<String>| {
        let Some(model) = map_row(surface, item, detail) else {
            return;
        };
        let key = (surface_token(surface), model.declared_name.clone());
        if seen.insert(key) {
            models.push((model, realtime_schema));
        }
    };

    for item in &chat {
        let Some(id) = model_name(item) else {
            continue;
        };
        if id.contains(":batch") {
            continue;
        }
        push_model(Surface::Chat, item, None, None);
    }
    for item in &embeddings {
        let Some(id) = model_name(item) else {
            continue;
        };
        if id.contains(":batch") {
            continue;
        }
        push_model(Surface::Embedding, item, None, None);
    }
    for item in &transcription {
        let Some(id) = model_name(item) else {
            continue;
        };
        if id.contains(":batch") {
            continue;
        }
        push_model(Surface::AudioStt, item, None, None);
    }
    for item in &speech_list {
        let Some(id) = model_name(item) else {
            continue;
        };
        let priced = speech_price_map.get(id).unwrap_or(item);
        push_model(Surface::AudioTts, priced, None, None);
    }
    for item in &decisions {
        let Some(id) = model_name(item) else {
            continue;
        };
        if id.contains(":batch") {
            continue;
        }
        push_model(Surface::Decision, item, None, None);
    }
    for item in &realtime_items {
        let Some(id) = model_name(item) else {
            continue;
        };
        let Some(name) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let price = match realtime_details.get(name) {
            Some(detail) => realtime_price(detail),
            None => previous_realtime_prices
                .get(name)
                .cloned()
                .unwrap_or(Price {
                    currency: "USD".to_string(),
                    rules: Vec::new(),
                }),
        };
        let model = Model {
            declared_name: id.to_string(),
            surface: Surface::Realtime,
            capabilities: surface_capabilities(Surface::Realtime, item),
            price,
            timeout_ms: None,
        };
        let key = (
            surface_token(Surface::Realtime),
            model.declared_name.clone(),
        );
        if seen.insert(key) {
            models.push((model, Some(event_schema_of(item))));
        }
    }
    models.sort_by(|a, b| {
        surface_rank(a.0.surface)
            .cmp(&surface_rank(b.0.surface))
            .then_with(|| a.0.declared_name.cmp(&b.0.declared_name))
    });
    if models.len() > MAX_MODELS {
        models.truncate(MAX_MODELS);
    }
    if models.is_empty() {
        return Err(provider_error(
            502,
            "upstream_error",
            "openrouter returned no models",
        ));
    }
    {
        let mut model_keys = BTreeSet::new();
        for (model, _) in &models {
            if !model_keys.insert((surface_token(model.surface), model.declared_name.clone())) {
                return Err(provider_error(
                    500,
                    "internal",
                    format!("duplicate model {}", model.declared_name),
                ));
            }
        }
    }

    let inputs = EntryInputs {
        images: &images,
        image_endpoints: &image_endpoints,
        previous_image_prices: &previous_image_prices,
        videos: &videos,
        threed: &threed_items,
        rerank: &rerank,
        tools: &tools_items,
    };
    let (entries, schema_unavailable) = entries::build_entries(&inputs);
    entries::validate_entries(&entries).map_err(|message| {
        provider_error(
            500,
            "internal",
            format!("invalid openrouter catalog snapshot: {message}"),
        )
    })?;

    let value = snapshot_json(&models, &entries);
    // Validate the encoded snapshot parses back to the same shape before the atomic write.
    let parsed = parse_snapshot(&value).ok_or_else(|| {
        provider_error(
            500,
            "internal",
            "openrouter catalog snapshot failed self-validation",
        )
    })?;
    save_snapshot_value(snapshot_path, &value)?;
    Ok((
        parsed.models.len(),
        parsed.entries.len(),
        schema_unavailable,
    ))
}

pub(crate) fn sync(api_key: &str) -> Result<SyncReport, ProviderError> {
    let base_url = crate::setting_nonempty("base_url")
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
        .trim_end_matches('/')
        .to_string();
    let attribution = Attribution {
        http_referer: crate::setting_nonempty("http_referer"),
        title: crate::setting_nonempty("title"),
    };
    let fetch = |request: &host_api::HttpRequest| host_api::http_fetch(request);
    let _ = &fetch;
    let (models, entries, _) = sync_with(
        &fetch,
        &base_url,
        api_key,
        &attribution,
        Path::new(SNAPSHOT_PATH),
    )?;
    Ok(SyncReport {
        message: Some(format!("synced {models} models and {entries} entries")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(price: &Price, measure: &str) -> Option<(f64, f64)> {
        price
            .rules
            .iter()
            .find(|rule| rule.measure == measure)
            .map(|rule| (rule.rate, rule.per))
    }

    fn has_rule(price: &Price, measure: &str) -> bool {
        rule(price, measure).is_some()
    }

    #[test]
    fn chat_price_maps_all_thirteen_components() {
        let item = json!({"pricing": {
            "prompt": "0.000003",
            "completion": "0.000015",
            "input_cache_read": "0.0000003",
            "input_cache_write": "0.00000375",
            "input_cache_write_1h": "0.000006",
            "internal_reasoning": "0.000015",
            "web_search": "0.014",
            "request": "0.1",
            "image": "0.000002",
            "image_token": "0.00000004",
            "image_output": "0.00003",
            "audio": "0.000003",
            "audio_output": "0.000012",
            "input_audio_cache": "0.0000003",
            "overrides": [{"min_prompt_tokens": 272000, "prompt": "0.000006"}]
        }});
        let price = token_price(&item);
        assert_eq!(rule(&price, "input_tokens"), Some((3.0, 1_000_000.0)));
        assert_eq!(rule(&price, "output_tokens"), Some((15.0, 1_000_000.0)));
        assert_eq!(
            rule(&price, "cached_input_tokens"),
            Some((0.3, 1_000_000.0))
        );
        assert_eq!(
            rule(&price, "cache_write_tokens"),
            Some((3.75, 1_000_000.0))
        );
        assert_eq!(
            rule(&price, "cache_write_1h_tokens"),
            Some((6.0, 1_000_000.0))
        );
        assert_eq!(rule(&price, "reasoning_tokens"), Some((15.0, 1_000_000.0)));
        assert_eq!(rule(&price, "web_search"), Some((0.014, 1.0)));
        assert_eq!(rule(&price, "requests"), Some((0.1, 1.0)));
        assert_eq!(rule(&price, "images"), Some((0.000002, 1.0)));
        assert_eq!(rule(&price, "image_tokens"), Some((0.04, 1_000_000.0)));
        assert_eq!(
            rule(&price, "image_output_tokens"),
            Some((30.0, 1_000_000.0))
        );
        assert_eq!(rule(&price, "audio_input_tokens"), Some((3.0, 1_000_000.0)));
        assert_eq!(
            rule(&price, "audio_output_tokens"),
            Some((12.0, 1_000_000.0))
        );
        assert_eq!(
            rule(&price, "cached_audio_input_tokens"),
            Some((0.3, 1_000_000.0))
        );
        assert_eq!(price.rules.len(), 14);
    }

    #[test]
    fn minus_one_prices_are_empty_rules_and_zero_stays_zero() {
        let router = json!({"pricing": {"prompt": "-1", "completion": "-1"}});
        assert!(token_price(&router).rules.is_empty());
        let free = json!({"pricing": {"prompt": "0", "completion": "0"}});
        let price = token_price(&free);
        assert_eq!(rule(&price, "input_tokens"), Some((0.0, 1_000_000.0)));
        assert_eq!(rule(&price, "output_tokens"), Some((0.0, 1_000_000.0)));
        // A single -1 component is skipped, the other kept.
        let partial = json!({"pricing": {"prompt": "-1", "completion": "0.000001"}});
        let price = token_price(&partial);
        assert!(!has_rule(&price, "input_tokens"));
        assert!(has_rule(&price, "output_tokens"));
    }

    #[test]
    fn stt_and_tts_unit_classification() {
        let duration = json!({"pricing": {"prompt": "0.0001", "completion": "0"}});
        let price = stt_price(&duration);
        assert_eq!(rule(&price, "seconds"), Some((0.0001, 1.0)));
        assert!(!has_rule(&price, "input_tokens"));
        let token = json!({"pricing": {"prompt": "0.0000025", "completion": "0.00001"}});
        let price = stt_price(&token);
        assert_eq!(rule(&price, "input_tokens"), Some((2.5, 1_000_000.0)));
        assert_eq!(rule(&price, "output_tokens"), Some((10.0, 1_000_000.0)));
        assert!(!has_rule(&price, "seconds"));

        let chars = json!({"pricing": {"prompt": "0.000015", "completion": "0"}});
        let price = tts_price(&chars);
        assert_eq!(rule(&price, "input_characters"), Some((0.000015, 1.0)));
        let per_second = json!({"pricing": {"prompt": "0", "completion": "0.0025"}});
        assert_eq!(
            rule(&tts_price(&per_second), "seconds"),
            Some((0.0025, 1.0))
        );
        let tts_token = json!({"pricing": {"prompt": "0.00000023", "completion": "0.00000187"}});
        let price = tts_price(&tts_token);
        assert_eq!(rule(&price, "input_tokens"), Some((0.23, 1_000_000.0)));
        assert_eq!(rule(&price, "output_tokens"), Some((1.87, 1_000_000.0)));
        assert_eq!(rule(&price, "usd"), Some((1.0, 1.0)));
        assert_eq!(rule(&price, "input_characters"), None);
        let free = json!({"pricing": {"prompt": "0", "completion": "0"}});
        assert_eq!(
            rule(&tts_price(&free), "input_characters"),
            Some((0.0, 1.0))
        );
    }

    #[test]
    fn realtime_price_classification() {
        let token = json!({
            "architecture": {"modality": "text+image+audio->text+audio"},
            "pricing": {"prompt": "0.000004", "completion": "0.000024", "image": "0.000005", "audio": "0.000032", "audio_output": "0.000064"}
        });
        let price = realtime_price(&token);
        let expected = (0.000032 + 0.000064) * 30.0;
        assert!((rule(&price, "seconds").unwrap().0 - expected).abs() < 1e-12);

        let per_minute = json!({"architecture": {"modality": "text+audio->text+audio"}, "pricing": {"prompt": "0.08", "completion": "0"}});
        let price = realtime_price(&per_minute);
        assert!((rule(&price, "seconds").unwrap().0 - 0.08 / 60.0).abs() < 1e-12);
        let per_hour = json!({"architecture": {"modality": "audio->text"}, "pricing": {"prompt": "0.22", "completion": "0"}});
        let price = realtime_price(&per_hour);
        assert!((rule(&price, "seconds").unwrap().0 - 0.22 / 3600.0).abs() < 1e-12);
        let chars = json!({"architecture": {"modality": "text->audio"}, "pricing": {"prompt": "0.000015", "completion": "0"}});
        let price = realtime_price(&chars);
        assert!((rule(&price, "seconds").unwrap().0 - 0.000015 * 15.0).abs() < 1e-12);
        let unknown = json!({"architecture": {"modality": "text->text"}, "pricing": {"prompt": "-1", "completion": "-1"}});
        assert!(realtime_price(&unknown).rules.is_empty());
        let partial_prompt = json!({"architecture": {"modality": "text+audio->text+audio"}, "pricing": {"prompt": "-1", "completion": "0.000024"}});
        assert!(realtime_price(&partial_prompt).rules.is_empty());
        let partial_completion = json!({"architecture": {"modality": "text->audio"}, "pricing": {"prompt": "0.000015", "completion": "-1"}});
        assert!(realtime_price(&partial_completion).rules.is_empty());
    }

    #[test]
    fn maps_live_catalog_items_with_capabilities_and_prices() {
        let chat = [
            json!({
                "id": "acme/vision-pro",
                "architecture": {"modality": "text+image->text", "input_modalities": ["text", "image"], "output_modalities": ["text"]},
                "pricing": {"prompt": "0.000001", "completion": "0.000002", "input_cache_read": "0.0000001"},
                "supported_parameters": ["tools", "reasoning"],
                "reasoning": {"mandatory": false}
            }),
            json!({"id": "acme/free", "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]}, "pricing": {"prompt": "0", "completion": "0"}, "supported_parameters": []}),
            json!({"id": "acme/router", "architecture": {"modality": "text->text"}, "pricing": {"prompt": "-1", "completion": "-1"}}),
            json!({"id": "acme/audio", "architecture": {"input_modalities": ["text", "audio"], "output_modalities": ["text", "audio"]}, "pricing": {"prompt": "0.0000005", "completion": "0.0000005"}}),
        ];
        let pro = map_row(Surface::Chat, &chat[0], None).expect("pro");
        assert_eq!(pro.surface, Surface::Chat);
        assert_eq!(
            pro.capabilities,
            vec!["streaming", "tools", "vision", "reasoning"]
        );
        assert_eq!(rule(&pro.price, "input_tokens"), Some((1.0, 1_000_000.0)));
        assert_eq!(
            rule(&pro.price, "cached_input_tokens"),
            Some((0.1, 1_000_000.0))
        );
        assert_eq!(rule(&pro.price, "output_tokens"), Some((2.0, 1_000_000.0)));
        let free = map_row(Surface::Chat, &chat[1], None).expect("free");
        assert_eq!(rule(&free.price, "input_tokens"), Some((0.0, 1_000_000.0)));
        assert!(!has_rule(&free.price, "cached_input_tokens"));
        let router = map_row(Surface::Chat, &chat[2], None).expect("router");
        assert!(router.price.rules.is_empty());
        let audio = map_row(Surface::Chat, &chat[3], None).expect("audio");
        assert!(audio.capabilities.contains(&"audio_in".to_string()));
        assert!(audio.capabilities.contains(&"audio_out".to_string()));
        let embed = map_row(Surface::Embedding, &json!({"id": "acme/embed", "pricing": {"prompt": "0.00000002", "completion": "0", "image_token": "0.0000004"}}), None).expect("embed");
        assert!(embed.capabilities.is_empty());
        assert_eq!(
            rule(&embed.price, "input_tokens"),
            Some((0.02, 1_000_000.0))
        );
        assert_eq!(rule(&embed.price, "image_tokens"), Some((0.4, 1_000_000.0)));
        let decision = map_row(Surface::Decision, &json!({"id": "acme/dec", "architecture": {"modality": "text+image->decisions"}, "pricing": {"prompt": "0.0000001", "completion": "0", "request": "0.001"}}), None).expect("decision");
        assert!(decision.capabilities.contains(&"vision".to_string()));
        assert_eq!(rule(&decision.price, "requests"), Some((0.001, 1.0)));
        let tts = map_row(Surface::AudioTts, &json!({"id": "acme/tts", "architecture": {"modality": "text->speech"}, "pricing": {"prompt": "0.00001", "completion": "0"}}), None).expect("tts");
        assert!(tts.capabilities.contains(&"audio_out".to_string()));
        let stt = map_row(Surface::AudioStt, &json!({"id": "acme/stt", "architecture": {"modality": "audio->transcription"}, "pricing": {"prompt": "0.0001", "completion": "0"}}), None).expect("stt");
        assert!(stt.capabilities.contains(&"audio_in".to_string()));
        let realtime = map_row(Surface::Realtime, &json!({"id": "acme/rt", "architecture": {"modality": "text+audio->text+audio"}, "pricing": {"prompt": "0.000004", "completion": "0.000024"}}), None).expect("realtime");
        assert!(realtime.capabilities.contains(&"streaming".to_string()));
        assert!(realtime.capabilities.contains(&"audio_in".to_string()));
        assert!(realtime.capabilities.contains(&"audio_out".to_string()));
    }

    #[test]
    fn snapshot_v2_round_trips_models_entries_and_metadata() {
        let model = Model {
            declared_name: "acme/vision-pro".to_string(),
            surface: Surface::Chat,
            capabilities: vec!["streaming".to_string(), "tools".to_string()],
            price: token_price(
                &json!({"pricing": {"prompt": "0.000001", "completion": "0.000002"}}),
            ),
            timeout_ms: None,
        };
        let realtime = Model {
            declared_name: "acme/rt".to_string(),
            surface: Surface::Realtime,
            capabilities: vec!["streaming".to_string()],
            price: Price {
                currency: "USD".to_string(),
                rules: vec![PriceRule {
                    measure: "seconds".to_string(),
                    rate: 0.001,
                    per: 1.0,
                }],
            },
            timeout_ms: None,
        };
        let entries = vec![
            entries::static_video_get_entry(),
            DraftEntry {
                kind: EntryKind::Media,
                name: "or_image_acme_image".to_string(),
                description: "image".to_string(),
                input_schema: r#"{"type":"object","properties":{"prompt":{"type":"string"}},"required":["prompt"]}"#.to_string(),
                output_schema: None,
                tags: vec!["openrouter".to_string(), "media".to_string(), "image".to_string()],
                price: entries::price_rules(&[("images", 0.007, 1.0), ("usd", 1.0, 1.0)]),
                timeout_ms: Some(300_000),
                meta: EntryMeta { entry_type: "image".to_string(), upstream: "acme/image".to_string() },
            },
        ];
        let value = snapshot_json(
            &[
                (model.clone(), None),
                (realtime.clone(), Some("openai_realtime".to_string())),
            ],
            &entries,
        );
        assert_eq!(value["schema_version"], 2);
        let parsed = parse_snapshot(&value).expect("valid v2");
        assert_eq!(parsed.models.len(), 2);
        assert_eq!(parsed.models[0].declared_name, "acme/vision-pro");
        assert_eq!(parsed.models[0].surface, Surface::Chat);
        assert_eq!(parsed.models[1].declared_name, "acme/rt");
        assert_eq!(parsed.models[1].surface, Surface::Realtime);
        assert_eq!(parsed.models[1].capabilities, vec!["streaming".to_string()]);
        assert_eq!(
            parsed.realtime_schema.get("acme/rt").map(String::as_str),
            Some("openai_realtime")
        );
        assert_eq!(parsed.entries.len(), 2);
        assert_eq!(
            parsed
                .entry_meta
                .get("or_image_acme_image")
                .expect("meta")
                .upstream,
            "acme/image"
        );
        assert_eq!(
            parsed
                .entry_meta
                .get("or_video_get")
                .expect("meta")
                .entry_type,
            "video_get"
        );
        let image = parsed
            .entries
            .iter()
            .find(|entry| entry.manifest.name == "or_image_acme_image")
            .expect("image");
        assert_eq!(image.kind, EntryKind::Media);
        assert_eq!(image.manifest.timeout_ms, Some(300_000));
        assert_eq!(rule(&image.manifest.price, "images"), Some((0.007, 1.0)));

        // v1 / malformed / empty snapshots are invalid (baseline fallback).
        assert!(parse_snapshot(&json!({"schema_version": 1, "models": []})).is_none());
        assert!(parse_snapshot(&json!({"schema_version": 2})).is_none());
        assert!(
            parse_snapshot(&json!({"schema_version": 2, "models": [], "entries": []})).is_none()
        );
    }

    #[test]
    fn api_origin_strips_v1_suffix() {
        assert_eq!(
            api_origin("https://openrouter.ai/api/v1"),
            "https://openrouter.ai"
        );
        assert_eq!(
            api_origin("https://openrouter.ai/api/v1/"),
            "https://openrouter.ai"
        );
        assert_eq!(
            api_origin("http://127.0.0.1:8080/v1"),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            api_origin("https://proxy.example/openrouter"),
            "https://proxy.example/openrouter"
        );
    }

    fn response(status: u16, body: Value) -> Result<host_api::HttpResponse, String> {
        Ok(host_api::HttpResponse {
            status,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: serde_json::to_vec(&body).expect("json"),
        })
    }

    #[test]
    fn sync_fetches_all_lists_endpoints_and_details_and_writes_v2() {
        let dir = std::env::temp_dir().join(format!("openrouter-catalog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("catalog.json");
        let _ = std::fs::remove_file(&path);

        let requests = std::cell::RefCell::new(Vec::new());
        let fetch = |request: &host_api::HttpRequest| {
            requests.borrow_mut().push(request.clone());
            let url = request.url.as_str();
            if url.ends_with("/api/v1/models") {
                response(
                    200,
                    json!({"data": [
                        {"id": "acme/chat", "pricing": {"prompt": "0.000001", "completion": "0.000002"}, "architecture": {"modality": "text->text"}},
                        {"id": "acme/chat:batch", "pricing": {"prompt": "0.0000005", "completion": "0.000001"}}
                    ]}),
                )
            } else if url.ends_with("/embeddings/models") {
                response(
                    200,
                    json!({"data": [{"id": "acme/embed", "pricing": {"prompt": "0.00000002"}}]}),
                )
            } else if url.ends_with("output_modalities=transcription") {
                response(
                    200,
                    json!({"data": [
                        {"id": "acme/stt", "architecture": {"modality": "audio->transcription"}, "pricing": {"prompt": "0.0001", "completion": "0"}},
                        {"id": "acme/stt:batch", "pricing": {"prompt": "0.00005", "completion": "0"}}
                    ]}),
                )
            } else if url.ends_with("/audio/speech/models") {
                response(200, json!({"data": [{"id": "acme/tts"}]}))
            } else if url.ends_with("output_modalities=speech") {
                response(
                    200,
                    json!({"data": [{"id": "acme/tts", "pricing": {"prompt": "0.000015", "completion": "0"}, "architecture": {"modality": "text->speech"}}]}),
                )
            } else if url.ends_with("output_modalities=decisions") {
                response(
                    200,
                    json!({"data": [{"id": "acme/dec", "architecture": {"modality": "text->decisions"}, "pricing": {"prompt": "0.0000001", "completion": "0"}}]}),
                )
            } else if url.ends_with("/api/alpha/realtime/models") {
                response(
                    200,
                    json!({"data": [{"id": "acme/rt", "architecture": {"modality": "text+audio->text+audio"}, "endpoints": [{"protocol": "openai_realtime", "event_schema": "openai_realtime"}]}]}),
                )
            } else if url.ends_with("/api/v1/model/acme/rt") {
                response(
                    200,
                    json!({"data": {"id": "acme/rt", "architecture": {"modality": "text+audio->text+audio"}, "pricing": {"prompt": "0.000004", "completion": "0.000024"}}}),
                )
            } else if url.ends_with("/api/alpha/3d/models") {
                response(
                    200,
                    json!({"data": [{"id": "acme/3d", "pricing": {"request": "1.4"}, "supported_parameters": {}}]}),
                )
            } else if url.ends_with("/api/v1/tools") {
                response(
                    200,
                    json!({"data": [{"id": "openrouter:web_search", "tool_description": "Search.", "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}, "engines": [{"id": "exa", "default_mode": "auto", "pricing": [{"mode": "auto", "unit": "request", "price": "0.007"}]}]}]}),
                )
            } else if url.ends_with("/images/models") {
                response(
                    200,
                    json!({"data": [{"id": "acme/image", "description": "Image model.", "supported_parameters": {"aspect_ratio": {"type": "enum", "values": ["1:1"]}}, "endpoints": "/api/v1/images/models/acme/image/endpoints"}]}),
                )
            } else if url.ends_with("/api/v1/images/models/acme/image/endpoints") {
                response(
                    200,
                    json!({"endpoints": [{"pricing": [{"billable": "output_image", "unit": "image", "cost_usd": 0.007}]}]}),
                )
            } else if url.ends_with("/videos/models") {
                response(
                    200,
                    json!({"data": [{"id": "acme/video", "pricing_skus": {"cents_per_video_output_second_480p": "0.5"}, "supported_resolutions": ["480p"], "supported_durations": [5]}]}),
                )
            } else if url.ends_with("/rerank/models") {
                response(
                    200,
                    json!({"data": [{"id": "acme/rerank", "pricing": {"prompt": "0", "completion": "0", "request": "0.001"}}]}),
                )
            } else {
                response(
                    404,
                    json!({"error": {"message": format!("unexpected {url}")}}),
                )
            }
        };
        let (models, entries_count, unavailable) = sync_with(
            &fetch,
            "https://openrouter.ai/api/v1",
            "sk-test",
            &Attribution::default(),
            &path,
        )
        .expect("sync");
        assert_eq!(models, 6);
        assert_eq!(entries_count, 6);
        assert_eq!(unavailable, 0);
        let snapshot = load_snapshot(&path).expect("snapshot");
        assert_eq!(snapshot.models.len(), 6);
        let surfaces: Vec<Surface> = snapshot.models.iter().map(|m| m.surface).collect();
        assert!(surfaces.contains(&Surface::Chat));
        assert!(surfaces.contains(&Surface::Embedding));
        assert!(surfaces.contains(&Surface::AudioTts));
        assert!(surfaces.contains(&Surface::AudioStt));
        assert!(surfaces.contains(&Surface::Decision));
        assert!(surfaces.contains(&Surface::Realtime));
        assert!(
            !snapshot
                .models
                .iter()
                .any(|m| m.declared_name.contains(":batch"))
        );
        let names: BTreeSet<&str> = snapshot
            .entries
            .iter()
            .map(|e| e.manifest.name.as_str())
            .collect();
        assert!(names.contains("or_image_acme_image"));
        assert!(names.contains("or_video_acme_video"));
        assert!(names.contains("or_3d_acme_3d"));
        assert!(names.contains("or_rerank_acme_rerank"));
        assert!(names.contains("or_tool_web_search"));
        assert!(names.contains("or_video_get"));
        let tool = snapshot
            .entries
            .iter()
            .find(|e| e.manifest.name == "or_tool_web_search")
            .expect("tool");
        let schema: Value = serde_json::from_str(&tool.manifest.input_schema).expect("schema");
        assert!(schema["properties"].get("model").is_some());
        assert!(schema["properties"].get("query").is_some());

        let requests = requests.borrow();
        let by_url = |needle: &str| {
            requests
                .iter()
                .filter(|r| r.url.ends_with(needle))
                .collect::<Vec<_>>()
        };
        // Public lists send no Authorization; alpha/tools/endpoints/detail send Bearer.
        assert!(by_url("/api/v1/models").iter().all(|r| {
            !r.headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        }));
        assert!(by_url("/api/alpha/realtime/models").iter().all(|r| {
            r.headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "Bearer sk-test")
        }));
        assert!(by_url("/api/v1/tools").iter().all(|r| {
            r.headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        }));
        assert!(by_url("/api/alpha/3d/models").iter().all(|r| {
            r.headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        }));
        assert_eq!(
            by_url("/api/v1/images/models/acme/image/endpoints").len(),
            1
        );
        assert_eq!(by_url("/api/v1/model/acme/rt").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_errors_when_primary_list_fails_and_omits_alpha_sets() {
        let dir =
            std::env::temp_dir().join(format!("openrouter-catalog-err-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("catalog.json");
        let _ = std::fs::remove_file(&path);

        // Existing snapshot must survive a failed primary fetch.
        let sentinel = snapshot_json(
            &[(
                Model {
                    declared_name: "acme/old".to_string(),
                    surface: Surface::Chat,
                    capabilities: vec!["streaming".to_string()],
                    price: Price {
                        currency: "USD".to_string(),
                        rules: vec![],
                    },
                    timeout_ms: None,
                },
                None,
            )],
            &[entries::static_video_get_entry()],
        );
        save_snapshot_value(&path, &sentinel).expect("seed");

        let fetch = |request: &host_api::HttpRequest| -> Result<host_api::HttpResponse, String> {
            if request.url.ends_with("/api/v1/models") {
                response(500, json!({"error": {"message": "boom"}}))
            } else {
                response(200, json!({"data": []}))
            }
        };
        let error = sync_with(
            &fetch,
            "https://openrouter.ai/api/v1",
            "sk-test",
            &Attribution::default(),
            &path,
        )
        .expect_err("primary failure");
        assert_eq!(error.status, 500);
        assert_eq!(
            load_snapshot(&path).expect("previous kept").models[0].declared_name,
            "acme/old"
        );

        // Alpha lists failing omits those sets while the sync still succeeds.
        let fetch = |request: &host_api::HttpRequest| -> Result<host_api::HttpResponse, String> {
            let url = request.url.as_str();
            if url.contains("/api/alpha/") || url.ends_with("/api/v1/tools") {
                response(403, json!({"error": {"message": "alpha off"}}))
            } else if url.ends_with("/api/v1/models") {
                response(
                    200,
                    json!({"data": [{"id": "acme/chat", "pricing": {"prompt": "0.000001", "completion": "0.000002"}}]}),
                )
            } else if url.ends_with("/embeddings/models") {
                response(
                    200,
                    json!({"data": [{"id": "acme/embed", "pricing": {"prompt": "0.00000002"}}]}),
                )
            } else {
                response(200, json!({"data": []}))
            }
        };
        let (models, entries_count, _) = sync_with(
            &fetch,
            "https://openrouter.ai/api/v1",
            "sk-test",
            &Attribution::default(),
            &path,
        )
        .expect("sync");
        assert_eq!(models, 2);
        assert_eq!(entries_count, 1);
        let snapshot = load_snapshot(&path).expect("snapshot");
        assert!(
            !snapshot
                .models
                .iter()
                .any(|m| m.surface == Surface::Realtime)
        );
        assert_eq!(snapshot.entries.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn image_price_failure_keeps_previous_snapshot_price() {
        let previous = entries::price_rules(&[("images", 0.111, 1.0), ("usd", 1.0, 1.0)]);
        let mut previous_prices = BTreeMap::new();
        previous_prices.insert("acme/image".to_string(), previous.clone());
        let images = vec![json!({"id": "acme/image", "supported_parameters": {}})];
        let endpoints = BTreeMap::new();
        let inputs = EntryInputs {
            images: &images,
            image_endpoints: &endpoints,
            previous_image_prices: &previous_prices,
            videos: &[],
            threed: &[],
            rerank: &[],
            tools: &[],
        };
        let (entries, _) = entries::build_entries(&inputs);
        let entry = entries
            .iter()
            .find(|e| e.name == "or_image_acme_image")
            .expect("entry");
        assert_eq!(rule(&entry.price, "images"), Some((0.111, 1.0)));
        assert!(entry.description.contains("previous catalog"));
    }
}
