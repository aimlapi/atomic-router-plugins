//! Dynamic catalog snapshot v2 and sync for `fal` (D291–D294, D304).
//!
//! `sync()` fetches the catalog listing (`/v1/models?limit=100`), the per-endpoint
//! Queue OpenAPI documents (`expand=openapi-3.0&limit=10`), extracts and compacts each
//! input schema (D293), fetches unit prices (`/v1/models/pricing`, batches of ≤50,
//! best-effort with 429 retry-after and 404 chunk bisection) and writes
//! `/data/catalog.json` with `schema_version: 2`. `describe()` maps the snapshot entries
//! straight onto the descriptor; an absent/v1/malformed snapshot yields the 2-helper
//! baseline (`fal_schema`, `fal_request_get`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Value, json};

use crate::schemas::{SchemaExtraction, extract_input_schema, generic_input_schema};

pub(crate) const SNAPSHOT_PATH: &str = "/data/catalog.json";
pub(crate) const SNAPSHOT_SCHEMA_VERSION: u64 = 2;
/// Total descriptor entry cap (host `MAX_ENTRIES`); 2 helpers are always present.
pub(crate) const MAX_ENTRIES: usize = 8192;
pub(crate) const MAX_STATIC_ENTRIES: usize = 2;
/// Host tag caps (D291/D297).
pub(crate) const MAX_TAGS: usize = 16;
pub(crate) const MAX_TAG_CHARS: usize = 64;
/// Per-entry `timeout_ms` ceiling (30 days, D248).
pub(crate) const MAX_TIMEOUT_MS: u64 = 2_592_000_000;
/// Description caps (D291): media 900 chars, tools 1,200 chars.
const MAX_MEDIA_DESCRIPTION_CHARS: usize = 900;
const MAX_TOOL_DESCRIPTION_CHARS: usize = 1_200;
/// Catalog listing page size and defensive page bounds.
const MODELS_PAGE_LIMIT: usize = 100;
/// Schema pages are capped at 10 models by the upstream API.
const SCHEMA_PAGE_LIMIT: usize = 10;
const MAX_SYNC_PAGES: usize = 500;
/// Pricing batches are capped at 50 ids; the API rate limit is harsh (~1 request / 5.5 s
/// sustained, 429 carries `retry-after`).
const PRICING_BATCH_LIMIT: usize = 50;
/// On a whole-batch 404, batches up to this size are probed one id per request; larger
/// batches are first split into chunks of this size (bounds requests for all-unknown runs).
const PRICING_SPLIT_CHUNK: usize = 8;
/// Overall pricing time budget; the sync still fits well under `sync_ms` 45 min.
pub(crate) const PRICING_BUDGET_MS: u64 = 1_800_000;
const MAX_HTTP_RETRIES: usize = 8;
const DEFAULT_RETRY_AFTER_MS: u64 = 6_000;
const MIN_RETRY_AFTER_MS: u64 = 1_000;
const MAX_RETRY_AFTER_MS: u64 = 60_000;
const RETRY_BASE_MS: u64 = 1_000;
const RETRY_MAX_MS: u64 = 16_000;

/// The injectable host HTTP seam used by the sync path.
pub(crate) type HostFetch<'a> =
    &'a dyn Fn(&host_api::HttpRequest) -> Result<host_api::HttpResponse, String>;
/// The injectable sleep seam (blocking in production, recorded in tests).
pub(crate) type Sleep<'a> = &'a dyn Fn(u64);
/// The injectable monotonic clock seam (production: `host_api::now_ms`).
pub(crate) type Now<'a> = &'a dyn Fn() -> u64;

/// One per-model catalog entry stored in the snapshot and mapped to a descriptor entry.
#[derive(Debug, Clone)]
pub(crate) struct CatalogEntry {
    pub kind: EntryKind,
    pub name: String,
    pub endpoint_id: String,
    pub description: String,
    pub input_schema: String,
    pub tags: Vec<String>,
    pub price: Price,
    pub timeout_ms: u64,
}

/// One row returned by `/v1/models/pricing`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PricingRow {
    pub unit_price: Option<f64>,
    pub unit: String,
}

/// Per-sync counters reported in the `SyncReport` message and asserted by tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SyncStats {
    pub models: usize,
    pub entries: usize,
    pub tools: usize,
    pub media: usize,
    pub schemas: usize,
    pub schema_unavailable: usize,
    pub priced: usize,
    pub unpriced: usize,
    pub schema_pages: usize,
    pub pricing_requests: usize,
    pub pricing_not_found: usize,
    pub pricing_failed_batches: usize,
    pub pricing_budget_exhausted: bool,
}

/// Maps an upstream fal category to the entry kind (D291).
pub(crate) fn category_kind(category: Option<&str>) -> EntryKind {
    match category.unwrap_or("") {
        "llm" | "vision" | "text-to-text" | "text-to-json" | "json" | "image-to-json"
        | "image-to-text" | "video-to-text" | "audio-to-text" | "unknown" => EntryKind::Tool,
        _ => EntryKind::Media,
    }
}

/// Per-kind deadline in ms (D295/D304): tool 60 s, TTS/STT 120 s, image/edit/audio gen
/// 180 s, 3D/audio-to-video 300 s, video/training 900 s, no-POST realtime 120 s.
pub(crate) fn entry_timeout_ms(category: Option<&str>, kind: EntryKind, has_post: bool) -> u64 {
    if !has_post {
        return 120_000;
    }
    match category.unwrap_or("") {
        "llm" | "vision" | "text-to-text" | "text-to-json" | "json" | "image-to-json"
        | "image-to-text" | "video-to-text" | "audio-to-text" | "unknown" => 60_000,
        "text-to-speech" | "speech-to-text" | "speech-to-speech" => 120_000,
        "text-to-audio" | "audio-to-audio" => 180_000,
        "image-to-3d" | "text-to-3d" | "3d-to-3d" | "audio-to-video" => 300_000,
        "text-to-video" | "image-to-video" | "video-to-video" | "video-to-audio" | "training" => {
            900_000
        }
        "text-to-image" | "image-to-image" | "video-to-image" | "worlds" | "workflow" => 180_000,
        _ if kind == EntryKind::Tool => 60_000,
        _ => 180_000,
    }
}

/// The frozen fal slug algorithm (D291): lowercase; keep `[a-z0-9-]`; `/`, `.`, `_` and
/// any other char become `_`, collapsed and trimmed; the full endpoint id is kept.
pub(crate) fn slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_underscore = false;
    for c in raw.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == '-' {
            out.push(c);
            last_underscore = false;
        } else if c == '_' || !last_underscore {
            if !out.is_empty() {
                out.push('_');
            }
            last_underscore = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// Deterministic collision fallback (D291): append `_<sha256(kind|upstream_id)[..8]>`.
pub(crate) fn collision_name(base: &str, kind: EntryKind, endpoint_id: &str) -> String {
    let kind_token = kind_token(kind);
    let digest = sha256_hex(format!("{kind_token}|{endpoint_id}").as_bytes());
    let prefix: String = base.chars().take(119).collect();
    let candidate = format!("{prefix}_{}", &digest[..8]);
    if candidate != base {
        return candidate;
    }
    format!("{prefix}_{}", &digest[..16])
}

pub(crate) fn kind_token(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Tool => "tool",
        EntryKind::Media => "media",
    }
}

/// Minimal SHA-256 for the D291 collision suffix (keeps the crate dependency-free).
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for block in padded.chunks(64) {
        let mut w = [0u32; 64];
        for (index, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes([
                block[index * 4],
                block[index * 4 + 1],
                block[index * 4 + 2],
                block[index * 4 + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        let mut f = h[5];
        let mut g = h[6];
        let mut hh = h[7];
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

fn number_text(value: f64) -> String {
    let text = format!("{value}");
    if text.contains(['e', 'E']) {
        format!("{value:.12}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    } else {
        text
    }
}

fn usd_text(value: f64) -> String {
    format!("${}", number_text(value))
}

/// Maps an upstream pricing `unit` to the D294 fal price rule. Returns `None` when the
/// row has no usable unit price (null / non-finite / negative).
pub(crate) fn price_from_pricing(row: &PricingRow) -> Option<Price> {
    let rate = row
        .unit_price
        .filter(|value| value.is_finite() && *value >= 0.0)?;
    let unit = row.unit.trim().to_ascii_lowercase();
    let (measure, per) = match unit.as_str() {
        "seconds" | "input seconds" => ("seconds", 1.0),
        "minutes" => ("seconds", 60.0),
        "images" => ("images", 1.0),
        "megapixels" | "processed megapixels" => ("megapixels", 1.0),
        "compute seconds" => ("compute_seconds", 1.0),
        "1000 characters" | "1000 utf-8 bytes" => ("characters", 1_000.0),
        "1000 tokens" => ("tokens", 1_000.0),
        "1m tokens" => ("tokens", 1_000_000.0),
        "generations" | "requests" | "audios" | "videos" | "video segments" | "30 frames"
        | "16 frames" | "5 seconds" | "30 seconds" | "cloned voices" | "trainings"
        | "train units" | "steps" | "10 steps" | "units" | "credits" | "1" | "" => ("calls", 1.0),
        // Any unlisted unit falls back to a per-call estimate at the listed unit price.
        _ => ("calls", 1.0),
    };
    Some(Price {
        currency: "USD".to_string(),
        rules: vec![
            PriceRule {
                measure: measure.to_string(),
                rate,
                per,
            },
            PriceRule {
                measure: "usd".to_string(),
                rate: 1.0,
                per: 1.0,
            },
        ],
    })
}

pub(crate) fn empty_price() -> Price {
    Price {
        currency: "USD".to_string(),
        rules: vec![],
    }
}

fn is_free_price(price: &Price) -> bool {
    !price.rules.is_empty()
        && price
            .rules
            .iter()
            .filter(|rule| rule.measure != "usd")
            .all(|rule| rule.rate == 0.0)
        && price.rules.iter().any(|rule| rule.measure != "usd")
}

fn price_text(price: &Price, raw_unit: Option<&str>) -> String {
    let Some(rule) = price.rules.iter().find(|rule| rule.measure != "usd") else {
        return "no listed price".to_string();
    };
    let rate = usd_text(rule.rate);
    match rule.measure.as_str() {
        "calls" => {
            let raw_unit = raw_unit.map(str::trim).unwrap_or("");
            if raw_unit.is_empty()
                || raw_unit == "1"
                || raw_unit == "units"
                || raw_unit == "credits"
            {
                if raw_unit.is_empty() || raw_unit == "1" {
                    format!("per call {rate}")
                } else {
                    format!("per call {rate} (billing unit \"{raw_unit}\")")
                }
            } else {
                format!("per call {rate} (billed per {raw_unit})")
            }
        }
        "seconds" if rule.per == 60.0 => format!("unit price {rate} per minute"),
        "seconds" => format!("unit price {rate} per second"),
        "images" => format!("unit price {rate} per image"),
        "megapixels" => format!("unit price {rate} per megapixel"),
        "compute_seconds" => format!("unit price {rate} per compute second"),
        "characters" if rule.per == 1_000.0 => format!("unit price {rate} per 1000 characters"),
        "tokens" if rule.per == 1_000_000.0 => format!("unit price {rate} per 1M tokens"),
        "tokens" if rule.per == 1_000.0 => format!("unit price {rate} per 1000 tokens"),
        other => format!("unit price {rate} per {other}"),
    }
}

fn clean_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

fn kind_tag(category: &str) -> Option<&'static str> {
    match category {
        "text-to-image" | "video-to-image" => Some("image"),
        "image-to-image" => Some("edit"),
        "text-to-video" | "image-to-video" | "video-to-video" | "audio-to-video" => Some("video"),
        "text-to-audio" | "audio-to-audio" | "video-to-audio" | "text-to-speech"
        | "speech-to-text" | "speech-to-speech" => Some("audio"),
        "image-to-3d" | "text-to-3d" | "3d-to-3d" => Some("3d"),
        "vision" => Some("ocr"),
        _ => None,
    }
}

fn provider_slug(endpoint_id: &str) -> Option<String> {
    let raw = endpoint_id.split('/').next().unwrap_or("");
    let mut out = String::new();
    for c in raw.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == '-' {
            out.push(c);
        }
    }
    out.truncate(6);
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() { None } else { Some(out) }
}

fn sanitize_tag(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut last_dash = false;
    for c in raw.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
            last_dash = false;
        } else if !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches(['-', '_']);
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_chars(trimmed, MAX_TAG_CHARS))
}

struct TagInputs<'a> {
    endpoint_id: &'a str,
    category: &'a str,
    kind: EntryKind,
    state_tags: &'a [&'a str],
    metadata_tags: &'a [String],
}

fn build_tags(inputs: TagInputs<'_>) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    let mut push = |tag: String| {
        if tags.len() >= MAX_TAGS || tag.is_empty() || tag.chars().count() > MAX_TAG_CHARS {
            return;
        }
        if !tags.iter().any(|existing| existing == &tag) {
            tags.push(tag);
        }
    };
    push("fal".to_string());
    push(if inputs.kind == EntryKind::Tool {
        "tools".to_string()
    } else {
        "media".to_string()
    });
    if let Some(tag) = kind_tag(inputs.category) {
        push(tag.to_string());
    }
    if let Some(slug) = provider_slug(inputs.endpoint_id) {
        push(slug);
    }
    if let Some(tag) = sanitize_tag(inputs.category) {
        push(tag);
    }
    for state in inputs.state_tags {
        push((*state).to_string());
    }
    for tag in inputs.metadata_tags {
        if let Some(tag) = sanitize_tag(tag) {
            push(tag);
        }
    }
    tags
}

/// Maps one `api.fal.ai/v1/models` endpoint (metadata, schema extraction, price) to a
/// catalog entry (D291–D295, D304). The caller handles name deduplication.
pub(crate) fn map_endpoint(
    endpoint: &Value,
    extraction: Option<&SchemaExtraction>,
    price: Price,
    raw_unit: Option<&str>,
) -> Option<CatalogEntry> {
    let endpoint_id = endpoint
        .get("endpoint_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    let metadata = endpoint.get("metadata").and_then(Value::as_object);
    let metadata_str = |key: &str| {
        metadata
            .and_then(|metadata| metadata.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let category = metadata_str("category").unwrap_or("");
    let kind = category_kind(metadata_str("category"));
    let has_post = !matches!(extraction, Some(SchemaExtraction::NoPost));
    let timeout_ms = entry_timeout_ms(metadata_str("category"), kind, has_post);
    let state = match extraction {
        Some(SchemaExtraction::Schema(_)) => State::Schema,
        Some(SchemaExtraction::NoPost) => State::NoPost,
        Some(SchemaExtraction::Unavailable) => State::Unavailable,
        Some(SchemaExtraction::Oversize) => State::Oversize,
        Some(SchemaExtraction::UnresolvedRef) => State::UnresolvedRef,
        None => State::Unavailable,
    };
    let input_schema = match extraction {
        Some(SchemaExtraction::Schema(schema)) => schema.clone(),
        _ => generic_input_schema(endpoint_id),
    };
    let schema_unavailable = !matches!(state, State::Schema);
    let display_name = metadata_str("display_name");
    let description = metadata_str("description");
    let mut body = String::new();
    if let Some(display_name) = display_name {
        body.push_str(&clean_text(display_name));
    }
    if let Some(description) = description {
        let cleaned = clean_text(description);
        if !cleaned.is_empty() {
            if !body.is_empty() {
                body.push_str(" — ");
            }
            body.push_str(&cleaned);
        }
    }
    if body.is_empty() {
        body = endpoint_id.to_string();
    }
    let max_chars = if kind == EntryKind::Tool {
        MAX_TOOL_DESCRIPTION_CHARS
    } else {
        MAX_MEDIA_DESCRIPTION_CHARS
    };
    let mut text = truncate_chars(&body, max_chars);
    text.push_str(&format!(
        " (fal endpoint {endpoint_id}; {})",
        price_text(&price, raw_unit)
    ));
    if let Some(retires_at) = endpoint.get("retires_at").filter(|value| !value.is_null()) {
        let retires_text = match retires_at {
            Value::String(text) => text.trim().to_string(),
            other => other.to_string(),
        };
        if !retires_text.is_empty() {
            text.push_str(&format!("; retires_at {retires_text}"));
        }
    }
    if let Some(replacement) = endpoint
        .get("replacement")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        text.push_str(&format!("; replacement {replacement}"));
    }

    let mut state_tags: Vec<&str> = Vec::new();
    if schema_unavailable {
        state_tags.push("schema_unavailable");
    }
    if matches!(state, State::NoPost) {
        state_tags.push("realtime");
    }
    if category == "training" {
        state_tags.push("training");
    }
    if endpoint
        .get("retires_at")
        .is_some_and(|value| !value.is_null())
    {
        state_tags.push("retiring");
    }
    if is_free_price(&price) {
        state_tags.push("free");
    }
    let metadata_tags: Vec<String> = metadata
        .and_then(|metadata| metadata.get("tags"))
        .and_then(Value::as_array)
        .map(|tags| {
            tags.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let tags = build_tags(TagInputs {
        endpoint_id,
        category,
        kind,
        state_tags: &state_tags,
        metadata_tags: &metadata_tags,
    });
    Some(CatalogEntry {
        kind,
        name: format!("fal_{}", slug(endpoint_id)),
        endpoint_id: endpoint_id.to_string(),
        description: text,
        input_schema,
        tags,
        price,
        timeout_ms,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Schema,
    NoPost,
    Unavailable,
    Oversize,
    UnresolvedRef,
}

// ---------------------------------------------------------------------------------------
// Snapshot v2 (D292)
// ---------------------------------------------------------------------------------------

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

fn parse_price(value: &Value) -> Option<Price> {
    let object = value.as_object()?;
    let currency = object.get("currency").and_then(Value::as_str)?;
    if currency != "USD" {
        return None;
    }
    let rules = object.get("rules")?.as_array()?;
    if rules.len() > 64 {
        return None;
    }
    let mut parsed = Vec::with_capacity(rules.len());
    for rule in rules {
        let rule = rule.as_object()?;
        let measure = rule
            .get("measure")
            .and_then(Value::as_str)
            .filter(|measure| !measure.is_empty())?;
        let rate = rule.get("rate").and_then(Value::as_f64)?;
        let per = rule.get("per").and_then(Value::as_f64)?;
        if !rate.is_finite() || rate < 0.0 || !per.is_finite() || per <= 0.0 {
            return None;
        }
        parsed.push(PriceRule {
            measure: measure.to_string(),
            rate,
            per,
        });
    }
    Some(Price {
        currency: "USD".to_string(),
        rules: parsed,
    })
}

fn entry_to_json(entry: &CatalogEntry) -> Value {
    json!({
        "kind": kind_token(entry.kind),
        "name": entry.name,
        "endpoint_id": entry.endpoint_id,
        "description": entry.description,
        "input_schema": entry.input_schema,
        "tags": entry.tags,
        "price": price_to_json(&entry.price),
        "timeout_ms": entry.timeout_ms,
    })
}

pub(crate) fn snapshot_value(entries: &[CatalogEntry], synced_at_ms: u64) -> Value {
    json!({
        "schema_version": SNAPSHOT_SCHEMA_VERSION,
        "synced_at_ms": synced_at_ms,
        "entries": entries.iter().map(entry_to_json).collect::<Vec<_>>(),
    })
}

pub(crate) fn parse_snapshot(value: &Value) -> Option<Vec<CatalogEntry>> {
    if value.get("schema_version").and_then(Value::as_u64) != Some(SNAPSHOT_SCHEMA_VERSION) {
        return None;
    }
    let items = value.get("entries")?.as_array()?;
    let mut seen = BTreeSet::new();
    let mut entries: Vec<CatalogEntry> = Vec::new();
    for item in items {
        if entries.len() >= MAX_ENTRIES - MAX_STATIC_ENTRIES {
            break;
        }
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(kind) = object
            .get("kind")
            .and_then(Value::as_str)
            .and_then(|kind| match kind {
                "tool" => Some(EntryKind::Tool),
                "media" => Some(EntryKind::Media),
                _ => None,
            })
        else {
            continue;
        };
        let Some(name) = object
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty() && name.chars().count() <= 128)
        else {
            continue;
        };
        let Some(endpoint_id) = object
            .get("endpoint_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let description = object
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or(name);
        let Some(input_schema) =
            object
                .get("input_schema")
                .and_then(Value::as_str)
                .filter(|schema| {
                    !schema.is_empty()
                        && schema.len() <= crate::schemas::MAX_INPUT_SCHEMA_BYTES
                        && schema.trim_start().starts_with('{')
                })
        else {
            continue;
        };
        let tags: Vec<String> = object
            .get("tags")
            .and_then(Value::as_array)
            .map(|tags| {
                tags.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|tag| !tag.is_empty() && tag.chars().count() <= MAX_TAG_CHARS)
                    .map(str::to_string)
                    .take(MAX_TAGS)
                    .collect()
            })
            .unwrap_or_default();
        let Some(price) = object.get("price").and_then(parse_price) else {
            continue;
        };
        let Some(timeout_ms) = object
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .filter(|timeout| *timeout <= MAX_TIMEOUT_MS)
        else {
            continue;
        };
        if !seen.insert(name.to_string()) {
            continue;
        }
        entries.push(CatalogEntry {
            kind,
            name: name.to_string(),
            endpoint_id: endpoint_id.to_string(),
            description: description.to_string(),
            input_schema: input_schema.to_string(),
            tags,
            price,
            timeout_ms,
        });
    }
    if entries.is_empty() {
        None
    } else {
        Some(entries)
    }
}

pub(crate) fn load_snapshot(path: &Path) -> Option<Vec<CatalogEntry>> {
    let contents = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&contents).ok()?;
    parse_snapshot(&value)
}

fn validate_snapshot(entries: &[CatalogEntry]) -> Result<(), ProviderError> {
    if entries.len() > MAX_ENTRIES - MAX_STATIC_ENTRIES {
        return Err(provider_error(
            500,
            "internal",
            format!(
                "fal snapshot has {} entries (cap {})",
                entries.len(),
                MAX_ENTRIES - MAX_STATIC_ENTRIES
            ),
        ));
    }
    let mut seen = BTreeSet::new();
    for entry in entries {
        if entry.name.is_empty() || entry.name.chars().count() > 128 {
            return Err(provider_error(
                500,
                "internal",
                format!("fal entry name invalid: `{}`", entry.name),
            ));
        }
        if entry.name == crate::FAL_SCHEMA_NAME || entry.name == crate::opaque::FAL_REQUEST_GET_NAME
        {
            return Err(provider_error(
                500,
                "internal",
                format!("fal entry name collides with helper: `{}`", entry.name),
            ));
        }
        if !seen.insert(entry.name.clone()) {
            return Err(provider_error(
                500,
                "internal",
                format!("duplicate fal entry name: `{}`", entry.name),
            ));
        }
        if entry.input_schema.len() > crate::schemas::MAX_INPUT_SCHEMA_BYTES {
            return Err(provider_error(
                500,
                "internal",
                format!(
                    "fal entry `{}` input_schema is {} bytes (> {})",
                    entry.name,
                    entry.input_schema.len(),
                    crate::schemas::MAX_INPUT_SCHEMA_BYTES
                ),
            ));
        }
        let schema: Value = serde_json::from_str(&entry.input_schema).map_err(|error| {
            provider_error(
                500,
                "internal",
                format!(
                    "fal entry `{}` input_schema is not JSON: {error}",
                    entry.name
                ),
            )
        })?;
        if !schema.is_object() {
            return Err(provider_error(
                500,
                "internal",
                format!(
                    "fal entry `{}` input_schema is not a JSON object",
                    entry.name
                ),
            ));
        }
        if entry.tags.len() > MAX_TAGS {
            return Err(provider_error(
                500,
                "internal",
                format!(
                    "fal entry `{}` has {} tags (> {MAX_TAGS})",
                    entry.name,
                    entry.tags.len()
                ),
            ));
        }
        for tag in &entry.tags {
            if tag.is_empty() || tag.chars().count() > MAX_TAG_CHARS {
                return Err(provider_error(
                    500,
                    "internal",
                    format!("fal entry `{}` has invalid tag `{tag}`", entry.name),
                ));
            }
        }
        if entry.price.currency != "USD" || entry.price.rules.len() > 64 {
            return Err(provider_error(
                500,
                "internal",
                format!("fal entry `{}` has an invalid price", entry.name),
            ));
        }
        for rule in &entry.price.rules {
            if rule.measure.is_empty()
                || !rule.rate.is_finite()
                || rule.rate < 0.0
                || !rule.per.is_finite()
                || rule.per <= 0.0
            {
                return Err(provider_error(
                    500,
                    "internal",
                    format!("fal entry `{}` has an invalid price rule", entry.name),
                ));
            }
        }
        if entry.timeout_ms > MAX_TIMEOUT_MS {
            return Err(provider_error(
                500,
                "internal",
                format!("fal entry `{}` timeout_ms exceeds the ceiling", entry.name),
            ));
        }
    }
    Ok(())
}

pub(crate) fn save_snapshot(
    path: &Path,
    entries: &[CatalogEntry],
    synced_at_ms: u64,
) -> Result<(), ProviderError> {
    validate_snapshot(entries)?;
    let bytes = serde_json::to_vec(&snapshot_value(entries, synced_at_ms))
        .map_err(|error| provider_error(500, "internal", format!("serialize snapshot: {error}")))?;
    let tmp = format!("{}.tmp", path.display());
    std::fs::write(&tmp, &bytes)
        .map_err(|error| provider_error(500, "io_error", format!("write {tmp}: {error}")))?;
    std::fs::rename(&tmp, path)
        .map_err(|error| provider_error(500, "io_error", format!("rename {tmp}: {error}")))?;
    Ok(())
}

/// Maps a snapshot entry to the descriptor entry (no output schema on fal, D293).
pub(crate) fn entry_to_descriptor(entry: &CatalogEntry) -> Entry {
    Entry {
        kind: entry.kind,
        manifest: Manifest {
            name: entry.name.clone(),
            description: entry.description.clone(),
            input_schema: entry.input_schema.clone(),
            output_schema: None,
            tags: entry.tags.clone(),
            price: entry.price.clone(),
            timeout_ms: Some(entry.timeout_ms),
        },
    }
}

/// Snapshot entries mapped to descriptor entries (empty when no valid v2 snapshot).
pub(crate) fn snapshot_entries() -> Vec<Entry> {
    load_snapshot(Path::new(SNAPSHOT_PATH))
        .unwrap_or_default()
        .iter()
        .map(entry_to_descriptor)
        .collect()
}

/// Looks up one snapshot entry by name (for invocation routing).
pub(crate) fn snapshot_entry_named(name: &str) -> Option<CatalogEntry> {
    load_snapshot(Path::new(SNAPSHOT_PATH))?
        .into_iter()
        .find(|entry| entry.name == name)
}

/// The previous snapshot's non-empty price for `endpoint_id` (best-effort retention).
fn previous_price(previous: &[CatalogEntry], endpoint_id: &str) -> Option<Price> {
    previous
        .iter()
        .find(|entry| entry.endpoint_id == endpoint_id && !entry.price.rules.is_empty())
        .map(|entry| entry.price.clone())
}

// ---------------------------------------------------------------------------------------
// Host HTTP helpers
// ---------------------------------------------------------------------------------------

pub(crate) fn provider_error(status: u16, code: &str, message: impl Into<String>) -> ProviderError {
    ProviderError {
        status,
        code: code.to_string(),
        message: message.into(),
    }
}

pub(crate) fn fetch_via(
    fetch: HostFetch<'_>,
    request: host_api::HttpRequest,
) -> Result<host_api::HttpResponse, ProviderError> {
    fetch(&request).map_err(|error| provider_error(502, "upstream_error", error))
}

fn retry_after_ms(headers: &[(String, String)]) -> Option<u64> {
    let value = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .map(|(_, value)| value.trim())?;
    let seconds: f64 = value.parse().ok()?;
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    let ms = (seconds * 1000.0).ceil() as u64;
    Some(ms.clamp(MIN_RETRY_AFTER_MS, MAX_RETRY_AFTER_MS))
}

fn exponential_delay(attempt: usize) -> u64 {
    RETRY_BASE_MS
        .saturating_mul(1u64 << attempt.min(10))
        .min(RETRY_MAX_MS)
}

/// GET with retries on 429 (honoring `retry-after`), 5xx and transport errors.
fn get_with_retry(
    fetch: HostFetch<'_>,
    sleep: Sleep<'_>,
    request: host_api::HttpRequest,
) -> Result<host_api::HttpResponse, ProviderError> {
    let mut attempt = 0usize;
    loop {
        match fetch_via(fetch, request.clone()) {
            Ok(response) if response.status == 429 && attempt < MAX_HTTP_RETRIES => {
                let wait = retry_after_ms(&response.headers).unwrap_or(DEFAULT_RETRY_AFTER_MS);
                sleep(wait);
                attempt += 1;
            }
            Ok(response) if response.status >= 500 && attempt < MAX_HTTP_RETRIES => {
                sleep(exponential_delay(attempt));
                attempt += 1;
            }
            Ok(response) => return Ok(response),
            Err(error) if attempt < MAX_HTTP_RETRIES => {
                sleep(exponential_delay(attempt));
                attempt += 1;
                if attempt >= MAX_HTTP_RETRIES {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn models_request(url: String, api_key: &str) -> host_api::HttpRequest {
    host_api::HttpRequest {
        method: "GET".to_string(),
        url,
        headers: vec![
            ("authorization".to_string(), format!("Key {api_key}")),
            ("accept".to_string(), "application/json".to_string()),
        ],
        body: None,
    }
}

fn next_cursor_of(value: &Value) -> Result<Option<String>, ProviderError> {
    let has_more = value
        .get("has_more")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !has_more {
        return Ok(None);
    }
    let next = value
        .get("next_cursor")
        .and_then(|cursor| match cursor {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .filter(|cursor| !cursor.is_empty())
        .ok_or_else(|| {
            provider_error(
                502,
                "upstream_error",
                "fal models response has has_more but no next_cursor",
            )
        })?;
    Ok(Some(next))
}

/// Fetches every `/v1/models?limit=100` page (primary catalog listing; failures are
/// errors that keep the previous snapshot).
pub(crate) fn fetch_all_endpoints_with(
    fetch: HostFetch<'_>,
    sleep: Sleep<'_>,
    api_key: &str,
    api_base: &str,
) -> Result<Vec<Value>, ProviderError> {
    let mut endpoints = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = BTreeSet::new();
    for _ in 0..MAX_SYNC_PAGES {
        let mut url = format!("{api_base}/v1/models?limit={MODELS_PAGE_LIMIT}");
        if let Some(cursor) = cursor.as_deref() {
            url.push_str("&cursor=");
            url.push_str(&crate::percent_encode(cursor));
        }
        let response = get_with_retry(fetch, sleep, models_request(url, api_key))?;
        if !(200..300).contains(&response.status) {
            return Err(crate::upstream_http_error(response.status, &response.body));
        }
        let value = crate::parse_json_body(&response.body)?;
        let Some(models) = value.get("models").and_then(Value::as_array) else {
            return Err(provider_error(
                502,
                "upstream_error",
                "fal models response has no models array",
            ));
        };
        endpoints.extend(models.iter().cloned());
        match next_cursor_of(&value)? {
            None => return Ok(endpoints),
            Some(next) => {
                if !seen_cursors.insert(next.clone()) {
                    return Err(provider_error(
                        502,
                        "upstream_error",
                        "fal models pagination cursor repeated",
                    ));
                }
                cursor = Some(next);
            }
        }
    }
    Err(provider_error(
        502,
        "upstream_error",
        "fal models pagination exceeded page limit",
    ))
}

/// Minimal standard base64 for the numeric page-position cursors (`"2"` -> `"Mg"`).
fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    while out.ends_with('=') {
        out.pop();
    }
    out
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    fn value(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = text.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut padded = bytes.to_vec();
    while !padded.len().is_multiple_of(4) {
        padded.push(b'=');
    }
    let mut out = Vec::new();
    for chunk in padded.chunks(4) {
        let a = value(chunk[0])?;
        let b = value(chunk[1])?;
        let c = if chunk[2] == b'=' {
            0
        } else {
            value(chunk[2])?
        };
        let d = if chunk[3] == b'=' {
            0
        } else {
            value(chunk[3])?
        };
        out.push(((a << 2) | (b >> 4)) as u8);
        if chunk[2] != b'=' {
            out.push((((b & 0xf) << 4) | (c >> 2)) as u8);
        }
        if chunk[3] != b'=' {
            out.push((((c & 0x3) << 6) | d) as u8);
        }
    }
    Some(out)
}

/// Computes the next page-position cursor after a failed schema page, when the upstream
/// cursor is the base64 page position (`"2"` -> `"Mg"`).
fn derive_next_cursor(current: Option<&str>, next_page: u64) -> Option<String> {
    if let Some(current) = current {
        let decoded = base64_decode(current)?;
        let text = String::from_utf8(decoded).ok()?;
        let page: u64 = text.trim().parse().ok()?;
        if page + 1 != next_page {
            return None;
        }
    } else if next_page != 2 {
        return None;
    }
    Some(base64_encode(next_page.to_string().as_bytes()))
}

/// Fetches `expand=openapi-3.0` pages and extracts every wanted endpoint's input schema.
/// A permanently failed page degrades its items (they get the generic schema); only a
/// failure of the very first page aborts the sync.
pub(crate) fn fetch_schemas_with(
    fetch: HostFetch<'_>,
    sleep: Sleep<'_>,
    api_key: &str,
    api_base: &str,
    wanted: &BTreeSet<String>,
) -> Result<(BTreeMap<String, SchemaExtraction>, usize), ProviderError> {
    let mut schemas = BTreeMap::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = BTreeSet::new();
    let mut pages = 0usize;
    for page_index in 1..=MAX_SYNC_PAGES as u64 {
        let mut url = format!("{api_base}/v1/models?limit={SCHEMA_PAGE_LIMIT}&expand=openapi-3.0");
        if let Some(cursor) = cursor.as_deref() {
            url.push_str("&cursor=");
            url.push_str(&crate::percent_encode(cursor));
        }
        let request = models_request(url, api_key);
        let response = get_with_retry(fetch, sleep, request);
        let value = match response {
            Ok(response) if (200..300).contains(&response.status) => {
                match crate::parse_json_body(&response.body) {
                    Ok(value) => Some(value),
                    Err(error) => {
                        if page_index == 1 {
                            return Err(error);
                        }
                        None
                    }
                }
            }
            Ok(response) => {
                let error = crate::upstream_http_error(response.status, &response.body);
                if page_index == 1 {
                    return Err(error);
                }
                host_api::log(
                    host_api::LogLevel::Warn,
                    &format!(
                        "fal: openapi page {page_index} failed ({}), degrading its models",
                        error.message
                    ),
                );
                None
            }
            Err(error) => {
                if page_index == 1 {
                    return Err(error);
                }
                host_api::log(
                    host_api::LogLevel::Warn,
                    &format!(
                        "fal: openapi page {page_index} failed ({}), degrading its models",
                        error.message
                    ),
                );
                None
            }
        };
        let Some(value) = value else {
            // Derive the next page-position cursor; stop degrading when impossible.
            match derive_next_cursor(cursor.as_deref(), page_index + 1) {
                Some(next) => {
                    pages += 1;
                    cursor = Some(next);
                    continue;
                }
                None => break,
            }
        };
        pages += 1;
        let models = value
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for model in &models {
            let Some(endpoint_id) = model
                .get("endpoint_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            if !wanted.contains(endpoint_id) {
                continue;
            }
            let openapi = model.get("openapi").unwrap_or(&Value::Null);
            let extraction = extract_input_schema(endpoint_id, openapi);
            schemas.insert(endpoint_id.to_string(), extraction);
        }
        let next = next_cursor_of(&value)?;
        match next {
            None => break,
            Some(next) => {
                if !seen_cursors.insert(next.clone()) {
                    return Err(provider_error(
                        502,
                        "upstream_error",
                        "fal openapi pagination cursor repeated",
                    ));
                }
                cursor = Some(next);
            }
        }
    }
    Ok((schemas, pages))
}

enum BatchOutcome {
    Found(Vec<(String, PricingRow)>),
    NotFound,
    Failed,
}

fn pricing_request(url: String, api_key: &str) -> host_api::HttpRequest {
    host_api::HttpRequest {
        method: "GET".to_string(),
        url,
        headers: vec![
            ("authorization".to_string(), format!("Key {api_key}")),
            ("accept".to_string(), "application/json".to_string()),
        ],
        body: None,
    }
}

fn fetch_price_batch_with(
    fetch: HostFetch<'_>,
    sleep: Sleep<'_>,
    api_key: &str,
    api_base: &str,
    ids: &[String],
    requests: &mut usize,
) -> BatchOutcome {
    let mut url = format!("{api_base}/v1/models/pricing");
    for (index, id) in ids.iter().enumerate() {
        url.push(if index == 0 { '?' } else { '&' });
        url.push_str("endpoint_id=");
        url.push_str(&crate::percent_encode(id));
    }
    for attempt in 0..MAX_HTTP_RETRIES {
        *requests += 1;
        match fetch_via(fetch, pricing_request(url.clone(), api_key)) {
            Ok(response) if response.status == 200 => {
                let Ok(value) = crate::parse_json_body(&response.body) else {
                    return BatchOutcome::Failed;
                };
                let mut rows = Vec::new();
                if let Some(prices) = value.get("prices").and_then(Value::as_array) {
                    for price in prices {
                        let Some(endpoint_id) = price.get("endpoint_id").and_then(Value::as_str)
                        else {
                            continue;
                        };
                        let unit_price = price.get("unit_price").and_then(Value::as_f64);
                        let unit = price
                            .get("unit")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        rows.push((endpoint_id.to_string(), PricingRow { unit_price, unit }));
                    }
                }
                return BatchOutcome::Found(rows);
            }
            Ok(response) if response.status == 404 => return BatchOutcome::NotFound,
            Ok(response) if response.status == 429 => {
                if attempt + 1 >= MAX_HTTP_RETRIES {
                    return BatchOutcome::Failed;
                }
                let wait = retry_after_ms(&response.headers).unwrap_or(DEFAULT_RETRY_AFTER_MS);
                sleep(wait);
            }
            Ok(response) if response.status >= 500 => {
                if attempt + 1 >= MAX_HTTP_RETRIES {
                    return BatchOutcome::Failed;
                }
                sleep(exponential_delay(attempt));
            }
            Ok(_) => return BatchOutcome::Failed,
            Err(_) => {
                if attempt + 1 >= MAX_HTTP_RETRIES {
                    return BatchOutcome::Failed;
                }
                sleep(exponential_delay(attempt));
            }
        }
    }
    BatchOutcome::Failed
}

/// Best-effort pricing pass: batches of ≤50 endpoint ids, 429 honors `retry-after`, a
/// whole-batch 404 is narrowed (chunks of 8, then per-id), and the whole pass stops at
/// `PRICING_BUDGET_MS`. Failures leave those ids absent from the map.
pub(crate) fn fetch_prices_with(
    fetch: HostFetch<'_>,
    sleep: Sleep<'_>,
    now: Now<'_>,
    api_key: &str,
    api_base: &str,
    ids: &[String],
) -> (BTreeMap<String, PricingRow>, usize, usize, usize, bool) {
    let started = now();
    let mut prices = BTreeMap::new();
    let mut requests = 0usize;
    let mut not_found = 0usize;
    let mut failed_batches = 0usize;
    let mut budget_exhausted = false;
    let mut pending: Vec<Vec<String>> = ids
        .chunks(PRICING_BATCH_LIMIT)
        .map(|chunk| chunk.to_vec())
        .collect();
    pending.reverse();
    while let Some(current) = pending.pop() {
        if now().saturating_sub(started) >= PRICING_BUDGET_MS {
            budget_exhausted = true;
            break;
        }
        match fetch_price_batch_with(fetch, sleep, api_key, api_base, &current, &mut requests) {
            BatchOutcome::Found(rows) => {
                for (endpoint_id, row) in rows {
                    if current.iter().any(|id| id == &endpoint_id) {
                        prices.insert(endpoint_id, row);
                    }
                }
            }
            BatchOutcome::NotFound => {
                if current.len() > PRICING_SPLIT_CHUNK {
                    let chunks: Vec<Vec<String>> = current
                        .chunks(PRICING_SPLIT_CHUNK)
                        .map(|chunk| chunk.to_vec())
                        .collect();
                    for chunk in chunks.into_iter().rev() {
                        pending.push(chunk);
                    }
                } else if current.len() > 1 {
                    for id in current.into_iter().rev() {
                        pending.push(vec![id]);
                    }
                } else {
                    not_found += 1;
                }
            }
            BatchOutcome::Failed => {
                failed_batches += 1;
            }
        }
    }
    (
        prices,
        requests,
        not_found,
        failed_batches,
        budget_exhausted,
    )
}

/// Builds the catalog entries for every listed endpoint: listing + schema pages + pricing
/// pass + per-model mapping with deterministic name deduplication.
pub(crate) fn build_catalog(
    fetch: HostFetch<'_>,
    sleep: Sleep<'_>,
    now: Now<'_>,
    api_key: &str,
    api_base: &str,
    previous: Option<&[CatalogEntry]>,
) -> Result<(Vec<CatalogEntry>, SyncStats), ProviderError> {
    let previous_slice: &[CatalogEntry] = previous.unwrap_or(&[]);
    let endpoints = fetch_all_endpoints_with(fetch, sleep, api_key, api_base)?;
    let mut wanted = BTreeSet::new();
    for endpoint in &endpoints {
        if let Some(id) = endpoint
            .get("endpoint_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            wanted.insert(id.to_string());
        }
    }
    if wanted.is_empty() {
        return Err(provider_error(
            502,
            "upstream_error",
            "fal returned no endpoints",
        ));
    }
    let (schemas, schema_pages) = fetch_schemas_with(fetch, sleep, api_key, api_base, &wanted)?;
    let ids: Vec<String> = endpoints
        .iter()
        .filter_map(|endpoint| {
            endpoint
                .get("endpoint_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        })
        .collect();
    let mut unique_ids: Vec<String> = Vec::new();
    let mut seen_ids = BTreeSet::new();
    for id in ids {
        if seen_ids.insert(id.clone()) {
            unique_ids.push(id);
        }
        if unique_ids.len() >= MAX_ENTRIES - MAX_STATIC_ENTRIES {
            break;
        }
    }
    let (pricing, pricing_requests, pricing_not_found, pricing_failed_batches, budget_exhausted) =
        fetch_prices_with(fetch, sleep, now, api_key, api_base, &unique_ids);

    let mut seen_names = BTreeSet::new();
    let mut entries = Vec::with_capacity(unique_ids.len());
    let mut stats = SyncStats {
        models: wanted.len(),
        entries: 0,
        tools: 0,
        media: 0,
        schemas: 0,
        schema_unavailable: 0,
        priced: 0,
        unpriced: 0,
        schema_pages,
        pricing_requests,
        pricing_not_found,
        pricing_failed_batches,
        pricing_budget_exhausted: budget_exhausted,
    };
    let mut endpoint_by_id: BTreeMap<&str, &Value> = BTreeMap::new();
    for endpoint in &endpoints {
        if let Some(id) = endpoint
            .get("endpoint_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            endpoint_by_id.entry(id).or_insert(endpoint);
        }
    }
    for endpoint_id in &unique_ids {
        let Some(endpoint) = endpoint_by_id.get(endpoint_id.as_str()).copied() else {
            continue;
        };
        let endpoint_id: &str = endpoint_id.as_str();
        let (price, raw_unit) = match pricing.get(endpoint_id) {
            Some(row) => match price_from_pricing(row) {
                Some(price) => (price, Some(row.unit.as_str())),
                None => (
                    previous_price(previous_slice, endpoint_id).unwrap_or_else(empty_price),
                    None,
                ),
            },
            None => (
                previous_price(previous_slice, endpoint_id).unwrap_or_else(empty_price),
                None,
            ),
        };
        let extraction = schemas.get(endpoint_id);
        let Some(mut entry) = map_endpoint(endpoint, extraction, price, raw_unit) else {
            continue;
        };
        if !seen_names.insert(entry.name.clone()) {
            entry.name = collision_name(&entry.name, entry.kind, &entry.endpoint_id);
            if !seen_names.insert(entry.name.clone()) {
                continue;
            }
        }
        match entry.kind {
            EntryKind::Tool => stats.tools += 1,
            EntryKind::Media => stats.media += 1,
        }
        if matches!(extraction, Some(SchemaExtraction::Schema(_))) {
            stats.schemas += 1;
        } else {
            stats.schema_unavailable += 1;
        }
        if entry.price.rules.is_empty() {
            stats.unpriced += 1;
        } else {
            stats.priced += 1;
        }
        entries.push(entry);
    }
    if entries.is_empty() {
        return Err(provider_error(
            502,
            "upstream_error",
            "fal returned no valid endpoints",
        ));
    }
    stats.entries = entries.len();
    Ok((entries, stats))
}

pub(crate) fn sync_message(stats: &SyncStats) -> String {
    format!(
        "synced {} fal entries ({} models, {} tool, {} media, {} schemas, {} schema_unavailable, {} priced, {} unpriced, {} schema pages, {} pricing requests, {} not-found, {} pricing batch failures{})",
        stats.entries,
        stats.models,
        stats.tools,
        stats.media,
        stats.schemas,
        stats.schema_unavailable,
        stats.priced,
        stats.unpriced,
        stats.schema_pages,
        stats.pricing_requests,
        stats.pricing_not_found,
        stats.pricing_failed_batches,
        if stats.pricing_budget_exhausted {
            ", pricing budget exhausted"
        } else {
            ""
        }
    )
}

/// `sync()` entry point: fetch and write snapshot v2; a missing `api_key` is a no-op.
pub(crate) fn sync_catalog() -> Result<SyncReport, ProviderError> {
    let Some(api_key) = crate::should_sync_with(crate::setting_nonempty("api_key").as_deref())
    else {
        return Ok(SyncReport { message: None });
    };
    let api_base = crate::setting_base_url("api_base_url", crate::DEFAULT_API_BASE_URL);
    let fetch = |request: &host_api::HttpRequest| host_api::http_fetch(request);
    // `sync()` is a synchronous WIT export: the async WASI `wait-for` cannot be driven
    // without a task context, so blocking sleeps use std's wasm atomic-wait sleep.
    let sleep = |ms: u64| std::thread::sleep(std::time::Duration::from_millis(ms));
    let now = || host_api::now_ms();
    let previous = load_snapshot(Path::new(SNAPSHOT_PATH));
    let (entries, stats) = build_catalog(
        &fetch,
        &sleep,
        &now,
        &api_key,
        &api_base,
        previous.as_deref(),
    )?;
    save_snapshot(Path::new(SNAPSHOT_PATH), &entries, host_api::now_ms())?;
    Ok(SyncReport {
        message: Some(sync_message(&stats)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schemas::MAX_INPUT_SCHEMA_BYTES;
    use std::cell::RefCell;

    /// Installs the native `host-api.log` import stub (logs from degraded sync paths).
    fn install_log_stub() {
        use std::ptr::NonNull;
        use std::sync::Once;
        static INIT: Once = Once::new();
        unsafe extern "C" fn log(_level: i32, _ptr: *mut u8, _len: usize) {}
        INIT.call_once(|| unsafe {
            atomic_router_provider_sdk::wit_bindgen::rt::register_import_resolver(
                |module, name| {
                    if module == "atomic-router:provider/host-api@0.4.0" && name == "log" {
                        NonNull::new(log as *mut ())
                    } else {
                        None
                    }
                },
            );
        });
    }

    fn ok_json(body: Value) -> Result<host_api::HttpResponse, String> {
        Ok(host_api::HttpResponse {
            status: 200,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: serde_json::to_vec(&body).expect("json"),
        })
    }

    fn status_with_retry(
        status: u16,
        retry_after: Option<&str>,
    ) -> Result<host_api::HttpResponse, String> {
        Ok(host_api::HttpResponse {
            status,
            headers: retry_after
                .map(|value| vec![("Retry-After".to_string(), value.to_string())])
                .unwrap_or_default(),
            body: b"{}".to_vec(),
        })
    }

    fn endpoint(id: &str, category: &str) -> Value {
        json!({
            "endpoint_id": id,
            "metadata": {
                "display_name": id,
                "description": "A model.",
                "category": category,
                "tags": ["tag one"]
            }
        })
    }

    fn openapi_doc(id: &str) -> Value {
        json!({
            "paths": {
                format!("/{id}"): {
                    "post": {
                        "requestBody": {"content": {"application/json": {"schema": {
                            "type": "object",
                            "properties": {"prompt": {"type": "string", "title": "P"}},
                            "required": ["prompt"]
                        }}}}
                    }
                }
            }
        })
    }

    fn percent_decode(input: &str) -> String {
        let bytes = input.as_bytes();
        let mut out = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' && index + 2 < bytes.len() {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).expect("hex");
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    index += 3;
                    continue;
                }
            }
            out.push(bytes[index]);
            index += 1;
        }
        String::from_utf8(out).expect("utf8")
    }

    fn pricing_ids(url: &str) -> Vec<String> {
        let query = url.split('?').nth(1).unwrap_or("");
        query
            .split('&')
            .filter_map(|pair| pair.strip_prefix("endpoint_id="))
            .map(percent_decode)
            .collect()
    }

    #[test]
    fn pricing_unit_mapping_table_and_null_prices() {
        let map = |unit: &str, price: Option<f64>| {
            price_from_pricing(&PricingRow {
                unit_price: price,
                unit: unit.to_string(),
            })
        };
        let rule = |price: &Price| {
            (
                price.rules[0].measure.clone(),
                price.rules[0].rate,
                price.rules[0].per,
            )
        };
        assert_eq!(
            rule(&map("seconds", Some(0.002)).unwrap()),
            ("seconds".to_string(), 0.002, 1.0)
        );
        assert_eq!(
            rule(&map("minutes", Some(0.12)).unwrap()),
            ("seconds".to_string(), 0.12, 60.0)
        );
        assert_eq!(
            rule(&map("input seconds", Some(0.01)).unwrap()),
            ("seconds".to_string(), 0.01, 1.0)
        );
        assert_eq!(
            rule(&map("images", Some(0.05)).unwrap()),
            ("images".to_string(), 0.05, 1.0)
        );
        assert_eq!(
            rule(&map("megapixels", Some(0.003)).unwrap()),
            ("megapixels".to_string(), 0.003, 1.0)
        );
        assert_eq!(
            rule(&map("processed megapixels", Some(0.004)).unwrap()),
            ("megapixels".to_string(), 0.004, 1.0)
        );
        assert_eq!(
            rule(&map("compute seconds", Some(0.000575)).unwrap()),
            ("compute_seconds".to_string(), 0.000575, 1.0)
        );
        assert_eq!(
            rule(&map("1000 characters", Some(0.004)).unwrap()),
            ("characters".to_string(), 0.004, 1000.0)
        );
        assert_eq!(
            rule(&map("1000 characters ", Some(0.004)).unwrap()),
            ("characters".to_string(), 0.004, 1000.0)
        );
        assert_eq!(
            rule(&map("1000 UTF-8 bytes", Some(0.001)).unwrap()),
            ("characters".to_string(), 0.001, 1000.0)
        );
        assert_eq!(
            rule(&map("1000 tokens", Some(0.01)).unwrap()),
            ("tokens".to_string(), 0.01, 1000.0)
        );
        assert_eq!(
            rule(&map("1m tokens", Some(3.0)).unwrap()),
            ("tokens".to_string(), 3.0, 1_000_000.0)
        );
        for unit in [
            "generations",
            "requests",
            "audios",
            "videos",
            "video segments",
            "30 frames",
            "16 frames",
            "5 seconds",
            "30 seconds",
            "cloned voices",
            "trainings",
            "train units",
            "steps",
            "10 steps",
            "units",
            "credits",
            "1",
            "",
            "some future unit",
        ] {
            let price = map(unit, Some(0.25)).expect("price");
            assert_eq!(rule(&price), ("calls".to_string(), 0.25, 1.0), "{unit}");
            assert!(
                price
                    .rules
                    .iter()
                    .any(|rule| rule.measure == "usd" && rule.rate == 1.0 && rule.per == 1.0)
            );
        }
        // Every priced entry carries usd:1/1.
        for price in [
            map("seconds", Some(0.1)).unwrap(),
            map("images", Some(0.1)).unwrap(),
            map("units", Some(0.1)).unwrap(),
        ] {
            assert_eq!(price.rules.len(), 2);
            assert_eq!(price.rules[1].measure, "usd");
            assert_eq!(price.rules[1].rate, 1.0);
            assert_eq!(price.rules[1].per, 1.0);
        }
        // null / negative / non-finite unit prices are unpriced.
        assert!(map("seconds", None).is_none());
        assert!(map("seconds", Some(-1.0)).is_none());
        assert!(map("seconds", Some(f64::NAN)).is_none());
        // A zero unit price stays a zero-rate rule (tagged free by map_endpoint).
        let free = map("seconds", Some(0.0)).unwrap();
        assert_eq!(free.rules[0].rate, 0.0);
    }

    #[test]
    fn sha256_matches_the_standard_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn slug_algorithm_samples_and_collision_fallback() {
        assert_eq!(slug("fal-ai/flux/schnell"), "fal-ai_flux_schnell");
        assert_eq!(slug("ideogram/v4.6/edit"), "ideogram_v4_6_edit");
        assert_eq!(
            slug("openrouter/router/openai/v1/chat/completions"),
            "openrouter_router_openai_v1_chat_completions"
        );
        assert_eq!(slug("A/B"), "a_b");
        assert_eq!(slug("a//b"), "a_b");
        assert_eq!(slug("a/b/"), "a_b");
        assert_eq!(
            format!("fal_{}", slug("fal-ai/flux/schnell")),
            "fal_fal-ai_flux_schnell"
        );

        // 1,497 synthetic ids produce 0 collisions and stay well under 128 chars.
        let mut names = BTreeSet::new();
        for index in 0..1497 {
            let id = format!(
                "vendor{}/family-{}/model.v{}",
                index % 37,
                index % 11,
                index
            );
            let name = format!("fal_{}", slug(&id));
            assert!(name.chars().count() <= 128);
            assert!(names.insert(name), "collision at {id}");
        }

        // Frozen slug maps `a.b` and `a/b` to the same base: the second gets the hash suffix.
        let base = format!("fal_{}", slug("a/b"));
        assert_eq!(base, format!("fal_{}", slug("a.b")));
        let fallback = collision_name(&base, EntryKind::Media, "a.b");
        assert_ne!(fallback, base);
        assert!(fallback.starts_with(&format!("{base}_")));
        assert_eq!(fallback.chars().count(), base.chars().count() + 9);
        assert_eq!(fallback, collision_name(&base, EntryKind::Media, "a.b"));
        assert_ne!(fallback, collision_name(&base, EntryKind::Tool, "a.b"));
        assert_ne!(fallback, collision_name(&base, EntryKind::Media, "a/c"));
    }

    #[test]
    fn snapshot_v2_round_trips_and_v1_or_malformed_falls_back() {
        let dir = std::env::temp_dir().join(format!("fal-snapshot-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("catalog.json");
        let _ = std::fs::remove_file(&path);
        assert!(load_snapshot(&path).is_none());

        let endpoint = json!({
            "endpoint_id": "acme/model",
            "metadata": {"display_name": "Acme", "description": "Desc.", "category": "text-to-image"},
            "retires_at": "2027-01-01T00:00:00Z",
            "replacement": "acme/new"
        });
        let schema = SchemaExtraction::Schema(
            r#"{"type":"object","properties":{"prompt":{"type":"string"}}}"#.to_string(),
        );
        let price = price_from_pricing(&PricingRow {
            unit_price: Some(0.003),
            unit: "megapixels".to_string(),
        })
        .expect("price");
        let entry =
            map_endpoint(&endpoint, Some(&schema), price, Some("megapixels")).expect("entry");
        save_snapshot(&path, std::slice::from_ref(&entry), 1_767_000_000_000).expect("save");
        assert!(!dir.join("catalog.json.tmp").exists());
        let raw: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(raw["schema_version"], 2);
        assert_eq!(raw["synced_at_ms"], 1_767_000_000_000u64);
        assert_eq!(raw["entries"][0]["kind"], "media");
        assert_eq!(raw["entries"][0]["endpoint_id"], "acme/model");
        assert_eq!(raw["entries"][0]["timeout_ms"], 180_000);
        assert_eq!(
            raw["entries"][0]["price"]["rules"][0]["measure"],
            "megapixels"
        );
        assert_eq!(raw["entries"][0]["price"]["rules"][1]["measure"], "usd");
        let loaded = load_snapshot(&path).expect("valid v2 snapshot");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].kind, entry.kind);
        assert_eq!(loaded[0].name, entry.name);
        assert_eq!(loaded[0].endpoint_id, entry.endpoint_id);
        assert_eq!(loaded[0].description, entry.description);
        assert_eq!(loaded[0].input_schema, entry.input_schema);
        assert_eq!(loaded[0].tags, entry.tags);
        assert_eq!(loaded[0].price.rules.len(), entry.price.rules.len());
        assert_eq!(loaded[0].price.rules[0].measure, "megapixels");
        assert_eq!(loaded[0].price.rules[0].rate, 0.003);
        assert_eq!(loaded[0].timeout_ms, entry.timeout_ms);

        // v1 snapshots, malformed JSON and empty entry arrays are invalid (baseline fallback).
        for contents in [
            r#"{"schema_version":1,"entries":[{"name":"fal_x","endpoint_id":"x","description":"d","tags":["fal"]}]}"#.to_string(),
            "not json".to_string(),
            r#"{"schema_version":2}"#.to_string(),
            r#"{"schema_version":2,"entries":{}}"#.to_string(),
            r#"{"schema_version":2,"entries":[]}"#.to_string(),
            r#"{"schema_version":2,"entries":[{"kind":"media","name":"fal_x","endpoint_id":"x","description":"d","input_schema":"{}","tags":[],"price":{"currency":"USD","rules":[]},"timeout_ms":"nope"}]}"#.to_string(),
        ] {
            std::fs::write(&path, &contents).expect("write");
            assert!(load_snapshot(&path).is_none(), "{contents}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_validation_enforces_the_contract_caps() {
        let base = |name: &str| CatalogEntry {
            kind: EntryKind::Media,
            name: name.to_string(),
            endpoint_id: "acme/model".to_string(),
            description: "desc".to_string(),
            input_schema: r#"{"type":"object"}"#.to_string(),
            tags: vec!["fal".to_string()],
            price: empty_price(),
            timeout_ms: 180_000,
        };
        assert!(validate_snapshot(&[base("fal_a")]).is_ok());
        assert!(validate_snapshot(&[base("fal_a"), base("fal_a")]).is_err());
        assert!(validate_snapshot(&[base("fal_schema")]).is_err());
        assert!(validate_snapshot(&[base("fal_request_get")]).is_err());
        let mut big = base("fal_big");
        big.input_schema = format!(
            r#"{{"type":"object","description":"{}"}}"#,
            "x".repeat(MAX_INPUT_SCHEMA_BYTES)
        );
        assert!(validate_snapshot(&[big]).is_err());
        let mut array_schema = base("fal_array");
        array_schema.input_schema = "[]".to_string();
        assert!(validate_snapshot(&[array_schema]).is_err());
        let mut many_tags = base("fal_tags");
        many_tags.tags = (0..17).map(|index| format!("t{index}")).collect();
        assert!(validate_snapshot(&[many_tags]).is_err());
        let mut long_tag = base("fal_tag");
        long_tag.tags = vec!["x".repeat(65)];
        assert!(validate_snapshot(&[long_tag]).is_err());
        let mut long_timeout = base("fal_timeout");
        long_timeout.timeout_ms = MAX_TIMEOUT_MS + 1;
        assert!(validate_snapshot(&[long_timeout]).is_err());
        let mut bad_price = base("fal_price");
        bad_price.price = Price {
            currency: "USD".to_string(),
            rules: vec![PriceRule {
                measure: "seconds".to_string(),
                rate: 1.0,
                per: 0.0,
            }],
        };
        assert!(validate_snapshot(&[bad_price]).is_err());
    }

    #[test]
    fn pricing_404_splits_into_chunks_and_429_honors_retry_after() {
        let ids: Vec<String> = (0..20).map(|index| format!("acme/model-{index}")).collect();
        let unknown: BTreeSet<String> = ["acme/model-3", "acme/model-17"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let request_count = RefCell::new(0usize);
        let first = RefCell::new(true);
        let fetch = |request: &host_api::HttpRequest| {
            *request_count.borrow_mut() += 1;
            if *first.borrow() {
                *first.borrow_mut() = false;
                return status_with_retry(429, Some("2"));
            }
            let batch = pricing_ids(&request.url);
            if batch.iter().any(|id| unknown.contains(id)) {
                return status_with_retry(404, None);
            }
            ok_json(json!({
                "prices": batch.iter().map(|id| json!({
                    "endpoint_id": id,
                    "unit_price": 0.002,
                    "unit": "seconds",
                    "currency": "USD"
                })).collect::<Vec<_>>(),
                "has_more": false,
                "next_cursor": null
            }))
        };
        let sleeps = RefCell::new(Vec::new());
        let sleep = |ms: u64| sleeps.borrow_mut().push(ms);
        let now = || 0u64;
        let (prices, requests, not_found, failed, exhausted) =
            fetch_prices_with(&fetch, &sleep, &now, "key", "https://api.fal.ai", &ids);
        assert_eq!(prices.len(), 18);
        assert_eq!(not_found, 2);
        assert_eq!(failed, 0);
        assert!(!exhausted);
        assert_eq!(requests, *request_count.borrow());
        // First request got 429 and slept retry-after 2 s.
        assert_eq!(sleeps.borrow()[0], 2_000);
        // Chunk strategy: batch of 20 -> chunks of 8,8,4; the first and last chunk 404 and
        // are probed per id.
        assert!(requests >= 1 + 3 + 12, "requests {requests}");
        assert_eq!(prices["acme/model-0"].unit_price, Some(0.002));
        assert!(!prices.contains_key("acme/model-3"));
    }

    #[test]
    fn pricing_budget_exhaustion_stops_gracefully() {
        let ids: Vec<String> = (0..300)
            .map(|index| format!("acme/model-{index}"))
            .collect();
        let clock = RefCell::new(0u64);
        let fetch = |_: &host_api::HttpRequest| status_with_retry(429, Some("400"));
        let sleep = |ms: u64| *clock.borrow_mut() += ms;
        let now = || *clock.borrow();
        let (prices, _requests, _not_found, _failed, exhausted) =
            fetch_prices_with(&fetch, &sleep, &now, "key", "https://api.fal.ai", &ids);
        assert!(prices.is_empty());
        assert!(exhausted);
    }

    #[test]
    fn build_catalog_syncs_catalog_schemas_prices_and_retains_previous() {
        let endpoints = [
            endpoint("acme/img", "text-to-image"),
            endpoint("acme/txt", "llm"),
            endpoint("acme/realtime", "image-to-image"),
        ];
        let models_pages = RefCell::new(vec![
            ok_json(
                json!({"models": [endpoints[0].clone(), endpoints[1].clone()], "has_more": true, "next_cursor": "page-2"}),
            ),
            ok_json(json!({"models": [endpoints[2].clone()], "has_more": false})),
        ]);
        let requests = RefCell::new(Vec::new());
        let fetch = |request: &host_api::HttpRequest| {
            requests.borrow_mut().push(request.url.clone());
            assert_eq!(request.method, "GET");
            assert!(
                request
                    .headers
                    .contains(&("authorization".to_string(), "Key key-123".to_string()))
            );
            if request.url.contains("/v1/models/pricing") {
                let batch = pricing_ids(&request.url);
                if batch.iter().any(|id| id == "acme/realtime") {
                    return status_with_retry(404, None);
                }
                return ok_json(json!({
                    "prices": batch.iter().map(|id| {
                        let (price, unit) = if id == "acme/txt" {
                            (0.0001, "1000 tokens")
                        } else {
                            (0.003, "megapixels")
                        };
                        json!({"endpoint_id": id, "unit_price": price, "unit": unit, "currency": "USD"})
                    }).collect::<Vec<_>>()
                }));
            }
            if request.url.contains("expand=openapi-3.0") {
                return ok_json(json!({
                    "models": [
                        {"endpoint_id": "acme/img", "openapi": openapi_doc("acme/img")},
                        {"endpoint_id": "acme/txt", "openapi": {"error": {"code": "expansion_failed"}}},
                        {"endpoint_id": "acme/realtime", "openapi": {"paths": {}}}
                    ],
                    "has_more": false
                }));
            }
            match models_pages.borrow_mut().remove(0) {
                Ok(response) => Ok(response),
                Err(error) => Err(error),
            }
        };
        let sleeps = RefCell::new(Vec::new());
        let sleep = |ms: u64| sleeps.borrow_mut().push(ms);
        let now = || 0u64;
        let previous = vec![CatalogEntry {
            kind: EntryKind::Media,
            name: "fal_acme_realtime".to_string(),
            endpoint_id: "acme/realtime".to_string(),
            description: "old".to_string(),
            input_schema: "{\"type\":\"object\"}".to_string(),
            tags: vec!["fal".to_string()],
            price: Price {
                currency: "USD".to_string(),
                rules: vec![
                    PriceRule {
                        measure: "seconds".to_string(),
                        rate: 0.5,
                        per: 1.0,
                    },
                    PriceRule {
                        measure: "usd".to_string(),
                        rate: 1.0,
                        per: 1.0,
                    },
                ],
            },
            timeout_ms: 180_000,
        }];
        let (entries, stats) = build_catalog(
            &fetch,
            &sleep,
            &now,
            "key-123",
            "https://api.fal.ai",
            Some(&previous),
        )
        .expect("catalog");
        assert_eq!(entries.len(), 3);
        assert_eq!(stats.tools, 1);
        assert_eq!(stats.media, 2);
        assert_eq!(stats.schemas, 1);
        assert_eq!(stats.schema_unavailable, 2);
        assert_eq!(stats.priced, 3);
        assert_eq!(stats.unpriced, 0);

        let img = entries
            .iter()
            .find(|entry| entry.endpoint_id == "acme/img")
            .expect("img");
        assert_eq!(img.kind, EntryKind::Media);
        assert_eq!(img.name, "fal_acme_img");
        assert_eq!(img.timeout_ms, 180_000);
        assert!(img.input_schema.contains("\"prompt\""));
        assert!(img.input_schema.contains("\"type\":\"object\""));
        assert!(img.tags.contains(&"media".to_string()));
        assert!(img.tags.contains(&"image".to_string()));
        assert!(img.tags.contains(&"acme".to_string()));
        assert!(img.description.contains("unit price $0.003 per megapixel"));
        assert_eq!(img.price.rules.len(), 2);
        assert_eq!(img.price.rules[0].measure, "megapixels");
        assert_eq!(img.price.rules[1].measure, "usd");

        let txt = entries
            .iter()
            .find(|entry| entry.endpoint_id == "acme/txt")
            .expect("txt");
        assert_eq!(txt.kind, EntryKind::Tool);
        assert_eq!(txt.timeout_ms, 60_000);
        assert!(txt.tags.contains(&"tools".to_string()));
        assert!(txt.tags.contains(&"schema_unavailable".to_string()));
        assert!(txt.input_schema.contains("acme/txt"));
        assert_eq!(txt.price.rules[0].measure, "tokens");
        assert_eq!(txt.price.rules[0].per, 1000.0);

        let realtime = entries
            .iter()
            .find(|entry| entry.endpoint_id == "acme/realtime")
            .expect("realtime");
        // No-POST realtime entries use the 120 s deadline (D295/D304).
        assert_eq!(realtime.timeout_ms, 120_000);
        assert!(realtime.tags.contains(&"realtime".to_string()));
        assert!(realtime.tags.contains(&"schema_unavailable".to_string()));
        // Pricing 404 for acme/realtime retained the previous snapshot's price.
        assert_eq!(realtime.price.rules[0].measure, "seconds");
        assert_eq!(realtime.price.rules[0].rate, 0.5);

        let urls = requests.borrow();
        assert!(urls[0].starts_with("https://api.fal.ai/v1/models?limit=100"));
        assert_eq!(
            urls[1],
            "https://api.fal.ai/v1/models?limit=100&cursor=page-2"
        );
        assert!(
            urls.iter()
                .any(|url| url.contains("limit=10&expand=openapi-3.0")),
            "{urls:?}"
        );
        assert!(urls.iter().any(|url| url.contains("/v1/models/pricing?")));
        assert!(stats.pricing_requests >= 1);
        let _ = sleeps;
    }

    #[test]
    fn schema_page_failure_degrades_that_page_and_continues_via_page_cursor() {
        install_log_stub();
        // Three schema pages: page 1 has m1, page 2 fails permanently, page 3 has m3.
        let endpoints = vec![
            endpoint("acme/m1", "text-to-image"),
            endpoint("acme/m2", "text-to-image"),
            endpoint("acme/m3", "text-to-image"),
        ];
        let page1_cursor = base64_encode(b"2");
        let page3_cursor = base64_encode(b"3");
        let calls = RefCell::new(0usize);
        let fetch = |request: &host_api::HttpRequest| {
            if request.url.contains("/v1/models/pricing") {
                return status_with_retry(404, None);
            }
            if request.url.contains("expand=openapi-3.0") {
                if request
                    .url
                    .contains(&format!("cursor={}", crate::percent_encode(&page1_cursor)))
                {
                    return status_with_retry(500, None);
                }
                if request
                    .url
                    .contains(&format!("cursor={}", crate::percent_encode(&page3_cursor)))
                {
                    return ok_json(json!({
                        "models": [{"endpoint_id": "acme/m3", "openapi": openapi_doc("acme/m3")}],
                        "has_more": false
                    }));
                }
                if request.url.contains("cursor=") {
                    return status_with_retry(500, None);
                }
                return ok_json(json!({
                    "models": [{"endpoint_id": "acme/m1", "openapi": openapi_doc("acme/m1")}],
                    "has_more": true,
                    "next_cursor": page1_cursor
                }));
            }
            *calls.borrow_mut() += 1;
            if *calls.borrow() == 1 {
                ok_json(json!({"models": endpoints, "has_more": false}))
            } else {
                ok_json(json!({"models": [], "has_more": false}))
            }
        };
        let sleeps = RefCell::new(Vec::new());
        let sleep = |ms: u64| sleeps.borrow_mut().push(ms);
        let now = || 0u64;
        let (entries, stats) =
            build_catalog(&fetch, &sleep, &now, "key", "https://api.fal.ai", None)
                .expect("catalog");
        assert_eq!(entries.len(), 3);
        assert_eq!(stats.schema_pages, 3);
        assert_eq!(stats.schemas, 2);
        assert_eq!(stats.schema_unavailable, 1);
        let m2 = entries
            .iter()
            .find(|entry| entry.endpoint_id == "acme/m2")
            .expect("m2");
        assert!(m2.tags.contains(&"schema_unavailable".to_string()));
        assert!(m2.input_schema.contains("acme/m2"));
        let m3 = entries
            .iter()
            .find(|entry| entry.endpoint_id == "acme/m3")
            .expect("m3");
        assert!(m3.input_schema.contains("\"prompt\""));
        assert!(!m3.tags.contains(&"schema_unavailable".to_string()));
        // The failed page was retried with exponential backoff.
        assert!(sleeps.borrow().len() >= 8, "{:?}", sleeps.borrow());
    }

    #[test]
    fn primary_list_failure_is_an_error_and_first_schema_page_failure_is_an_error() {
        let sleep = |_ms: u64| {};
        let now = || 0u64;
        let fetch = |_: &host_api::HttpRequest| status_with_retry(401, None);
        let error = build_catalog(&fetch, &sleep, &now, "key", "https://api.fal.ai", None)
            .expect_err("list failure");
        assert_eq!(error.status, 401);

        let fetch = |request: &host_api::HttpRequest| {
            if request.url.contains("expand=openapi-3.0") {
                status_with_retry(503, None)
            } else {
                ok_json(
                    json!({"models": [endpoint("acme/m1", "text-to-image")], "has_more": false}),
                )
            }
        };
        let error = build_catalog(&fetch, &sleep, &now, "key", "https://api.fal.ai", None)
            .expect_err("schema page 1 failure");
        assert_eq!(error.status, 503);

        // Empty catalog listing is an error too.
        let fetch = |_: &host_api::HttpRequest| ok_json(json!({"models": [], "has_more": false}));
        assert_eq!(
            build_catalog(&fetch, &sleep, &now, "key", "https://api.fal.ai", None)
                .expect_err("empty")
                .message,
            "fal returned no endpoints"
        );
    }

    #[test]
    fn base64_page_cursors_match_the_live_scheme() {
        assert_eq!(base64_encode(b"2"), "Mg");
        assert_eq!(base64_encode(b"150"), "MTUw");
        assert_eq!(base64_decode("Mg"), Some(b"2".to_vec()));
        assert_eq!(derive_next_cursor(None, 2), Some("Mg".to_string()));
        assert_eq!(derive_next_cursor(Some("Mg"), 3), Some("Mw".to_string()));
        assert_eq!(derive_next_cursor(Some("page-2"), 3), None);
        assert_eq!(derive_next_cursor(None, 3), None);
    }

    #[test]
    fn endpoint_name_collisions_get_the_deterministic_hash_suffix() {
        let endpoints = vec![
            endpoint("acme/a.b", "text-to-image"),
            endpoint("acme/a/b", "text-to-image"),
            endpoint("acme/tool", "llm"),
        ];
        let fetch = |request: &host_api::HttpRequest| {
            if request.url.contains("expand=openapi-3.0") {
                ok_json(json!({
                    "models": [
                        {"endpoint_id": "acme/a.b", "openapi": openapi_doc("acme/a.b")},
                        {"endpoint_id": "acme/a/b", "openapi": openapi_doc("acme/a/b")},
                        {"endpoint_id": "acme/tool", "openapi": openapi_doc("acme/tool")}
                    ],
                    "has_more": false
                }))
            } else if request.url.contains("/v1/models/pricing") {
                ok_json(json!({"prices": []}))
            } else {
                ok_json(json!({"models": endpoints, "has_more": false}))
            }
        };
        let (entries, _) =
            build_catalog(&fetch, &|_| {}, &|| 0u64, "key", "https://api.fal.ai", None)
                .expect("catalog");
        assert_eq!(entries.len(), 3);
        let first = entries
            .iter()
            .find(|entry| entry.endpoint_id == "acme/a.b")
            .expect("first");
        let second = entries
            .iter()
            .find(|entry| entry.endpoint_id == "acme/a/b")
            .expect("second");
        assert_eq!(first.name, "fal_acme_a_b");
        assert_eq!(
            second.name,
            collision_name("fal_acme_a_b", EntryKind::Media, "acme/a/b")
        );
        assert_ne!(first.name, second.name);
    }

    #[test]
    fn full_live_shape_counts_1447_priced_1472_schemas_62_tools_1435_media() {
        // Category distribution measured on the live catalog (2026-12-27, 1,497 models).
        let categories: &[(&str, usize)] = &[
            ("text-to-image", 185),
            ("image-to-image", 376),
            ("image-to-video", 210),
            ("video-to-video", 205),
            ("text-to-video", 122),
            ("text-to-audio", 61),
            ("training", 51),
            ("image-to-3d", 49),
            ("audio-to-audio", 46),
            ("text-to-speech", 40),
            ("vision", 29),
            ("text-to-3d", 20),
            ("3d-to-3d", 18),
            ("speech-to-text", 14),
            ("audio-to-video", 14),
            ("video-to-audio", 9),
            ("llm", 8),
            ("worlds", 8),
            ("speech-to-speech", 5),
            ("json", 4),
            ("video-to-text", 4),
            ("audio-to-text", 4),
            ("unknown", 3),
            ("text-to-text", 3),
            ("text-to-json", 3),
            ("image-to-json", 2),
            ("image-to-text", 2),
            ("video-to-image", 1),
            ("workflow", 1),
        ];
        let mut endpoints: Vec<Value> = Vec::new();
        let mut index = 0usize;
        for (category, count) in categories {
            for _ in 0..*count {
                endpoints.push(endpoint(
                    &format!("vendor{}/model-{index}", index % 13),
                    category,
                ));
                index += 1;
            }
        }
        assert_eq!(endpoints.len(), 1497);

        // 18 openapi.error + 7 no-POST realtime (the first realtime-category endpoints are
        // replaced by a no-POST doc; the classification only needs paths:{}).
        let error_ids: BTreeSet<String> = endpoints
            .iter()
            .take(18)
            .map(|endpoint| endpoint["endpoint_id"].as_str().unwrap().to_string())
            .collect();
        let nopost_ids: BTreeSet<String> = endpoints
            .iter()
            .skip(18)
            .take(7)
            .map(|endpoint| endpoint["endpoint_id"].as_str().unwrap().to_string())
            .collect();
        let unpriced_ids: BTreeSet<String> = endpoints
            .iter()
            .skip(1447)
            .map(|endpoint| endpoint["endpoint_id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(unpriced_ids.len(), 50);

        let schema_pages: Vec<Value> = endpoints
            .chunks(10)
            .enumerate()
            .map(|(page, chunk)| {
                let models: Vec<Value> = chunk
                    .iter()
                    .map(|endpoint_value| {
                        let id = endpoint_value["endpoint_id"].as_str().unwrap();
                        let openapi = if error_ids.contains(id) {
                            json!({"error": {"code": "expansion_failed"}})
                        } else if nopost_ids.contains(id) {
                            json!({"paths": {}})
                        } else {
                            openapi_doc(id)
                        };
                        json!({"endpoint_id": id, "openapi": openapi})
                    })
                    .collect();
                let has_more = (page + 1) * 10 < endpoints.len();
                let mut value = json!({"models": models, "has_more": has_more});
                if has_more {
                    let cursor = base64_encode((page + 2).to_string().as_bytes());
                    value["next_cursor"] = json!(cursor);
                }
                value
            })
            .collect();
        assert_eq!(schema_pages.len(), 150);

        let schema_page_index = RefCell::new(0usize);
        let pricing_requests = RefCell::new(0usize);
        let fetch = |request: &host_api::HttpRequest| {
            if request.url.contains("expand=openapi-3.0") {
                let mut index = schema_page_index.borrow_mut();
                let page = schema_pages[*index].clone();
                *index += 1;
                return ok_json(page);
            }
            if request.url.contains("/v1/models/pricing") {
                *pricing_requests.borrow_mut() += 1;
                let batch = pricing_ids(&request.url);
                if batch.iter().any(|id| unpriced_ids.contains(id)) {
                    return status_with_retry(404, None);
                }
                return ok_json(json!({
                    "prices": batch.iter().enumerate().map(|(position, id)| json!({
                        "endpoint_id": id,
                        "unit_price": 0.001,
                        "unit": if position % 2 == 0 { "seconds" } else { "megapixels" },
                        "currency": "USD"
                    })).collect::<Vec<_>>()
                }));
            }
            ok_json(json!({"models": endpoints, "has_more": false}))
        };
        let sleeps = RefCell::new(Vec::new());
        let sleep = |ms: u64| sleeps.borrow_mut().push(ms);
        let now = || 0u64;
        let (entries, stats) =
            build_catalog(&fetch, &sleep, &now, "key", "https://api.fal.ai", None)
                .expect("catalog");
        assert_eq!(stats.models, 1497);
        assert_eq!(stats.entries, 1497);
        assert_eq!(stats.tools, 62);
        assert_eq!(stats.media, 1435);
        assert_eq!(stats.schemas, 1472);
        assert_eq!(stats.schema_unavailable, 25);
        assert_eq!(stats.priced, 1447);
        assert_eq!(stats.unpriced, 50);
        assert_eq!(stats.schema_pages, 150);
        assert_eq!(stats.pricing_not_found, 50);
        assert_eq!(entries.len(), 1497);
        let names: BTreeSet<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names.len(), 1497);
        // Descriptor entries = 1,497 + 2 helpers = 1,499; full snapshot saves/loads.
        let descriptor_entries =
            crate::entries_with_snapshot(entries.iter().map(entry_to_descriptor).collect());
        assert_eq!(descriptor_entries.len(), 1499);
        // Pricing request count: 29 priced batches + chunk/per-id probes for the last 47
        // unknown ids (6 chunks + 47 singles) — bounded well below a per-id crawl.
        assert!(
            *pricing_requests.borrow() <= 120,
            "pricing requests {}",
            pricing_requests.borrow()
        );
        let dir = std::env::temp_dir().join(format!("fal-full-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("catalog.json");
        save_snapshot(&path, &entries, 1_767_000_000_000).expect("save");
        let loaded = load_snapshot(&path).expect("load");
        assert_eq!(loaded.len(), 1497);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
