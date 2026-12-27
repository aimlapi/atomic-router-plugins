//! Dynamic catalog snapshot for `monid` (D147, D159, D292, D306).
//!
//! `sync()` pages through `GET /public/v1/endpoints` (5,292 endpoints at 50/page, cursor),
//! then hydrates each endpoint's input schema with the free `POST /v1/inspect`
//! (200/min; a self-imposed time budget keeps the first sync inside the host's 45 min
//! `sync_ms`). Snapshot `schema_version: 2` at `/data/catalog.json` stores:
//!
//! - `entries`: the 5,292 pinned `monid_<provider>_<endpoint slug>` entries with kind
//!   (`media`/`tool`), description, tags, compacted `input_schema` (D293), `shape` (how
//!   arguments map into Monid's `input` composite), raw Monid price object and
//!   `timeout_ms` (300,000 for media, null for tools).
//! - `schema_cache`: keyed `provider|endpoint` with the list-item fingerprint
//!   (`displayName`/`price`/`tags`/`categories` hash) and inspection bookkeeping — the
//!   cached schema material itself lives in the entry's `input_schema`.
//! - `models`: the 9 `embedding` model rows (the 3 embedding endpoints' `model` selector
//!   variants, D290/D306) with `input_tokens` + `usd` price rules.
//!
//! A v1/malformed snapshot is invalid (the 8 static control entries are the baseline).
//! A list failure keeps the previous snapshot; an inspect failure keeps the cached schema
//! or degrades to the generic composite schema + tag `schema_unavailable`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::schema::{Shape, compact_inspect, unavailable_schema};
use crate::{percent_encode, provider_error, request_headers, truncate};

pub(super) const CATALOG_TTL_S: u32 = 86_400;
pub(super) const SNAPSHOT_PATH: &str = "/data/catalog.json";
const SNAPSHOT_TMP_PATH: &str = "/data/catalog.json.tmp";
const SNAPSHOT_SCHEMA_VERSION: u64 = 2;
/// Monid caps `/public/v1/endpoints` at 50 items per page.
const PAGE_LIMIT: usize = 50;
/// Defensive bound on cursor pages (5,292 endpoints = 106 pages at 50 per page).
const MAX_PAGES: usize = 500;
const MAX_DESCRIPTION_CHARS_MEDIA: usize = 900;
const MAX_DESCRIPTION_CHARS_TOOL: usize = 1200;
const MAX_TAG_CHARS: usize = 64;
/// Host cap is 16 tags; stored tags stop at 15 so `schema_unavailable` always fits.
const MAX_TAGS_STORED: usize = 15;
const MAX_TAGS_HOST: usize = 16;
pub(super) const MAX_SCHEMA_BYTES: usize = 16 * 1024;
/// Bounded refresh of already-cached endpoints per sync (D292/D306).
const MAX_REFRESH_PER_SYNC: usize = 200;
/// Self-imposed inspect budget inside the host's `sync_ms` 45 min (D297, D306): stops
/// inspecting at 43 min so the list, serialization and the atomic write finish before
/// the host deadline. Measured sequential `/v1/inspect` latency is ~0.6–0.8 s (not the
/// 200/min rate limit), so the first sync hydrates ~3,000 schemas and the next sync
/// finishes the rest from the cache.
pub(super) const SYNC_INSPECT_BUDGET_MS: u64 = 2_580_000;
pub(super) const MEDIA_TIMEOUT_MS: u64 = 300_000;
const EMBEDDING_MODEL_SURFACE: &str = "embedding";
const MEDIA_CATEGORIES: &[&str] = &[
    "image-generation",
    "image-enhancement",
    "video-generation",
    "video-enhancement",
    "video-editing",
    "3d-generation",
    "audio",
    "music-generation",
];

/// The generic pinned-entry input schema: Monid's composite `{body, queryParams,
/// pathParams}` plus the runtime controls. Used by the static `monid_run` entry and as the
/// `schema_unavailable` fallback for pinned entries.
pub(super) const ENDPOINT_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"input":{"type":"object","properties":{"body":{"type":"object","additionalProperties":true,"description":"Request body fields."},"queryParams":{"type":"object","additionalProperties":true,"description":"URL query string parameters."},"pathParams":{"type":"object","additionalProperties":true,"description":"URL path placeholder substitutions."}},"additionalProperties":false,"description":"Composite endpoint input (body, queryParams, pathParams) matching the schema from monid_inspect."},"max_cost_usd":{"type":"number","minimum":0,"maximum":1000,"description":"Maximum USD for this run's estimated cost; defaults to the plugin max_cost_usd setting. Monid rejects an estimate above it with MAX_COST_EXCEEDED."},"tag":{"type":"string","description":"Optional label for grouping runs (1-128 printable ASCII, no '#')."},"wait_ms":{"type":"integer","minimum":0,"maximum":290000,"description":"How long to poll a 202 run before returning its runId and status (default 290000 for media entries, 55000 for tool entries; 0 returns immediately)."}},"additionalProperties":true}"#;

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn normalize_part(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_underscore = false;
    for ch in input.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            last_underscore = false;
        } else if !last_underscore {
            out.push('_');
            last_underscore = true;
        }
    }
    out.trim_matches('_').to_string()
}

/// `monid_<provider>_<endpoint slug>`, normalized; names over 128 chars become
/// `first 119 chars + "_" + sha256_hex(name)[..8]` (D147, frozen by D291).
pub(super) fn endpoint_entry_name(provider: &str, endpoint: &str) -> String {
    let provider_slug = normalize_part(provider);
    let endpoint_slug = normalize_part(endpoint);
    let base = match (provider_slug.is_empty(), endpoint_slug.is_empty()) {
        (false, false) => format!("monid_{provider_slug}_{endpoint_slug}"),
        (false, true) => format!("monid_{provider_slug}"),
        (true, false) => format!("monid_{endpoint_slug}"),
        (true, true) => "monid_endpoint".to_string(),
    };
    if base.chars().count() <= 128 {
        return base;
    }
    let prefix: String = base.chars().take(119).collect();
    format!("{prefix}_{}", &sha256_hex(base.as_bytes())[..8])
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn usd_text(value: f64) -> String {
    if value == 0.0 {
        return "$0".to_string();
    }
    let text = format!("{value:.10}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    format!("${trimmed}")
}

fn money(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(|object| object.get("value"))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
}

/// Maps a Monid unit name to the shared measures vocabulary (D294).
pub(super) fn mapped_unit(unit: &str) -> Option<&'static str> {
    match unit {
        "token" => Some("tokens"),
        "character" => Some("characters"),
        "second" => Some("seconds"),
        "image" => Some("images"),
        "result" => Some("results"),
        "page" => Some("pages"),
        "url" => Some("urls"),
        "step" => Some("steps"),
        "credit" => Some("credits"),
        "cent" => Some("cents"),
        _ => None,
    }
}

/// The headline USD price and optional mapped unit rule (`measure`, `rate`, `per`) of a
/// raw Monid price object (D294). `calls` headline: PER_CALL amount; PER_RESULT amount +
/// flatFee; PER_UNIT amount/per; MATRIX default (selector `default`) or min variant;
/// TIERED default or min (tier/amount).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Headline {
    pub(super) calls: f64,
    pub(super) unit_rule: Option<(String, f64, f64)>,
    /// Raw Monid unit name of a PER_UNIT price (for the description text).
    pub(super) unit: Option<String>,
    pub(super) known: bool,
}

fn headline_of(raw: &Value) -> Headline {
    let kind = raw.get("type").and_then(Value::as_str).unwrap_or("");
    let amount = money(raw.get("amount"));
    match kind {
        "PER_CALL" => Headline {
            calls: amount.unwrap_or(0.0),
            unit_rule: None,
            unit: None,
            known: amount.is_some(),
        },
        "PER_RESULT" => {
            let flat = money(raw.get("flatFee")).unwrap_or(0.0);
            Headline {
                calls: amount.unwrap_or(0.0) + flat,
                unit_rule: None,
                unit: None,
                known: amount.is_some(),
            }
        }
        "PER_UNIT" => {
            let per = raw.get("per").and_then(Value::as_f64).unwrap_or(0.0);
            let Some(amount) = amount.filter(|_| per > 0.0) else {
                return Headline {
                    calls: 0.0,
                    unit_rule: None,
                    unit: None,
                    known: false,
                };
            };
            let unit = raw.get("unit").and_then(Value::as_str).map(str::to_string);
            let unit_rule = unit
                .as_deref()
                .and_then(mapped_unit)
                .map(|measure| (measure.to_string(), amount, per));
            Headline {
                calls: amount / per,
                unit_rule,
                unit,
                known: true,
            }
        }
        "PER_UNIT_MATRIX" => matrix_headline(raw),
        "TIERED" => tiered_headline(raw),
        _ => Headline {
            calls: 0.0,
            unit_rule: None,
            unit: None,
            known: false,
        },
    }
}

fn matrix_variants(raw: &Value) -> Vec<&Value> {
    raw.get("variants")
        .and_then(Value::as_array)
        .map(|variants| {
            variants
                .iter()
                .filter_map(|variant| variant.get("price"))
                .collect()
        })
        .unwrap_or_default()
}

/// The selector's declared `default` value (if any) as `(key, value)`.
fn selector_default(raw: &Value) -> Option<(String, Value)> {
    for selector in raw.get("selectors").and_then(Value::as_array)? {
        let Some(default) = selector.get("default") else {
            continue;
        };
        let Some(key) = selector.get("key").and_then(Value::as_str) else {
            continue;
        };
        return Some((key.to_string(), default.clone()));
    }
    None
}

fn matrix_headline(raw: &Value) -> Headline {
    let variants = matrix_variants(raw);
    if let Some((key, default)) = selector_default(raw)
        && let Some(variant) = raw
            .get("variants")
            .and_then(Value::as_array)
            .and_then(|variants| {
                variants.iter().find(|variant| {
                    variant
                        .get("when")
                        .and_then(Value::as_object)
                        .and_then(|when| when.get(&key))
                        == Some(&default)
                })
            })
        && let Some(price) = variant.get("price")
    {
        let mut headline = headline_of(price);
        if headline.known {
            return headline;
        }
        headline.known = false;
        return headline;
    }
    let mut best: Option<Headline> = None;
    for price in variants {
        let headline = headline_of(price);
        if !headline.known {
            continue;
        }
        let replace = match &best {
            None => true,
            Some(current) => headline.calls < current.calls,
        };
        if replace {
            best = Some(headline);
        }
    }
    best.unwrap_or_else(|| {
        // No usable variant: fall back to the matrix's base amount (PER_CALL-like floor).
        let amount = money(raw.get("amount"));
        Headline {
            calls: amount.unwrap_or(0.0),
            unit_rule: None,
            unit: None,
            known: amount.is_some(),
        }
    })
}

fn tiered_headline(raw: &Value) -> Headline {
    if let Some(default) = raw.get("default").filter(|value| value.is_object()) {
        let headline = headline_of(default);
        if headline.known {
            return headline;
        }
    }
    let mut best: Option<Headline> = None;
    let consider = |candidate: Headline, best: &mut Option<Headline>| {
        if !candidate.known {
            return;
        }
        let replace = match best {
            None => true,
            Some(current) => candidate.calls < current.calls,
        };
        if replace {
            *best = Some(candidate);
        }
    };
    let amount = money(raw.get("amount")).unwrap_or(0.0);
    if amount > 0.0 {
        consider(
            Headline {
                calls: amount,
                unit_rule: None,
                unit: None,
                known: true,
            },
            &mut best,
        );
    }
    if let Some(tiers) = raw.get("tiers").and_then(Value::as_array) {
        for tier in tiers {
            if let Some(price) = tier.get("price") {
                consider(headline_of(price), &mut best);
            }
        }
    }
    best.unwrap_or(Headline {
        calls: 0.0,
        unit_rule: None,
        unit: None,
        known: true,
    })
}

/// Maps a raw Monid price object to the contract `Price` (D294/D306):
/// `[calls headline, mapped unit rule?, usd 1/1]` for priced entries; free (headline 0
/// with a known price type) → `calls 0/1` only; unknown → `rules: []`.
pub(super) fn price_from_raw(raw: &Value) -> Price {
    let headline = headline_of(raw);
    if !headline.known {
        return Price {
            currency: "USD".to_string(),
            rules: vec![],
        };
    }
    let mut rules = vec![PriceRule {
        measure: "calls".to_string(),
        rate: headline.calls,
        per: 1.0,
    }];
    if headline.calls <= 0.0 {
        return Price {
            currency: "USD".to_string(),
            rules,
        };
    }
    if let Some((measure, rate, per)) = headline.unit_rule {
        rules.push(PriceRule { measure, rate, per });
    }
    rules.push(PriceRule {
        measure: "usd".to_string(),
        rate: 1.0,
        per: 1.0,
    });
    Price {
        currency: "USD".to_string(),
        rules,
    }
}

fn price_text(raw: &Value) -> String {
    let kind = raw.get("type").and_then(Value::as_str).unwrap_or("");
    let amount = money(raw.get("amount"));
    let flat_fee = money(raw.get("flatFee"));
    match kind {
        "PER_CALL" => match amount {
            Some(amount) => format!("{} per call", usd_text(amount)),
            None => "per-call pricing".to_string(),
        },
        "PER_RESULT" => {
            let mut text = match amount {
                Some(amount) => format!("{} per result", usd_text(amount)),
                None => "per-result pricing".to_string(),
            };
            if let Some(fee) = flat_fee {
                text.push_str(&format!(" + {} flat fee", usd_text(fee)));
            }
            text
        }
        "PER_UNIT" => {
            let per = raw.get("per").and_then(Value::as_u64).unwrap_or(1);
            let unit = raw.get("unit").and_then(Value::as_str).unwrap_or("unit");
            match amount {
                Some(amount) => format!("{} per {per} {unit}", usd_text(amount)),
                None => format!("per-{unit} pricing"),
            }
        }
        "PER_UNIT_MATRIX" | "TIERED" => {
            let headline = headline_of(raw);
            if headline.known {
                let suffix = if kind == "TIERED" {
                    "tiered"
                } else {
                    "varies by options"
                };
                match headline.unit_rule {
                    Some((_, rate, per)) => format!(
                        "from {} per {per} {} ({suffix})",
                        usd_text(rate),
                        headline.unit.as_deref().unwrap_or("unit")
                    ),
                    None => format!("from {} ({suffix})", usd_text(headline.calls)),
                }
            } else if kind == "TIERED" {
                "tiered pricing".to_string()
            } else {
                "per-unit matrix pricing".to_string()
            }
        }
        other if !other.is_empty() => format!("{other} pricing"),
        _ => "price unavailable".to_string(),
    }
}

/// Whether an endpoint is a generator/TTS/STT entry (`kind: media`, D291).
fn is_media(categories: &[String], endpoint: &str) -> bool {
    if categories
        .iter()
        .any(|category| MEDIA_CATEGORIES.contains(&category.as_str()))
    {
        return true;
    }
    let endpoint = endpoint.to_ascii_lowercase();
    endpoint.contains("text-to-speech")
        || endpoint.contains("speech-to-text")
        || endpoint.contains("speech-to-speech")
        || endpoint.contains("text-to-dialogue")
        || endpoint.contains("t2a")
        || endpoint == "/voices/preview"
}

fn media_kind_tag(categories: &[String], endpoint: &str) -> &'static str {
    let endpoint = endpoint.to_ascii_lowercase();
    if endpoint.contains("text-to-speech")
        || endpoint.contains("speech-to-text")
        || endpoint.contains("speech-to-speech")
        || endpoint.contains("text-to-dialogue")
        || endpoint.contains("t2a")
        || endpoint == "/voices/preview"
    {
        return "audio";
    }
    for category in categories {
        match category.as_str() {
            "image-generation" | "image-enhancement" => return "image",
            "video-generation" | "video-enhancement" | "video-editing" => return "video",
            "3d-generation" => return "3d",
            "audio" | "music-generation" => return "audio",
            _ => {}
        }
    }
    "audio"
}

fn build_tags(item: &Value, provider: &str, media: bool, categories: &[String]) -> Vec<String> {
    let mut tags: Vec<String> = vec![
        "monid".to_string(),
        if media { "media" } else { "tools" }.to_string(),
    ];
    let push = |tag: &str, tags: &mut Vec<String>| {
        let tag = tag.trim();
        if tag.is_empty()
            || tag.chars().count() > MAX_TAG_CHARS
            || tags.len() >= MAX_TAGS_STORED
            || tags.iter().any(|existing| existing == tag)
        {
            return;
        }
        tags.push(tag.to_string());
    };
    if media {
        let endpoint = item.get("endpoint").and_then(Value::as_str).unwrap_or("");
        push(media_kind_tag(categories, endpoint), &mut tags);
    }
    push(provider, &mut tags);
    if let Some(categories) = item.get("categories").and_then(Value::as_array) {
        for category in categories.iter().filter_map(Value::as_str).take(5) {
            push(category, &mut tags);
        }
    }
    if let Some(item_tags) = item.get("tags").and_then(Value::as_array) {
        for tag in item_tags.iter().filter_map(Value::as_str).take(5) {
            push(tag, &mut tags);
        }
    }
    tags
}

/// List-item fingerprint for the schema cache: sha256 of the canonical
/// `{displayName, price, tags, categories}` JSON (D292/D306).
fn item_fingerprint(item: &Value) -> String {
    let canonical = json!({
        "displayName": item.get("displayName").cloned().unwrap_or(Value::Null),
        "price": item.get("price").cloned().unwrap_or(Value::Null),
        "tags": item.get("tags").cloned().unwrap_or(Value::Null),
        "categories": item.get("categories").cloned().unwrap_or(Value::Null),
    });
    sha256_hex(canonical.to_string().as_bytes())
}

pub(super) struct EndpointItem {
    pub(super) name: String,
    pub(super) provider: String,
    pub(super) endpoint: String,
    pub(super) media: bool,
    pub(super) description: String,
    pub(super) tags: Vec<String>,
    pub(super) categories: Vec<String>,
    pub(super) price: Value,
    pub(super) fingerprint: String,
}

fn map_endpoint(item: &Value, previous_price: Option<&Value>) -> Option<EndpointItem> {
    let provider = item.get("provider")?.as_str()?.trim();
    let endpoint = item.get("endpoint")?.as_str()?.trim();
    if provider.is_empty() || endpoint.is_empty() {
        return None;
    }
    let display_name = item
        .get("displayName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let display_description = item
        .get("displayDescription")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let price = match item.get("price").filter(|value| value.is_object()) {
        Some(price) => price.clone(),
        None => previous_price
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or(Value::Null),
    };
    let price_text = price_text(&price);
    let categories: Vec<String> = item
        .get("categories")
        .and_then(Value::as_array)
        .map(|categories| {
            categories
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let media = is_media(&categories, endpoint);
    let mut description = String::new();
    if !display_name.is_empty() {
        description.push_str(display_name);
    }
    if !display_description.is_empty() {
        if !description.is_empty() {
            description.push_str(" — ");
        }
        description.push_str(&display_description);
    }
    if !description.is_empty() {
        description.push(' ');
    }
    description.push_str(&format!("(Monid {provider} {endpoint}; {price_text}.)"));
    let limit = if media {
        MAX_DESCRIPTION_CHARS_MEDIA
    } else {
        MAX_DESCRIPTION_CHARS_TOOL
    };
    let description = truncate_chars(&description, limit);
    let name = endpoint_entry_name(provider, endpoint);
    let tags = build_tags(item, provider, media, &categories);
    Some(EndpointItem {
        name,
        provider: provider.to_string(),
        endpoint: endpoint.to_string(),
        media,
        description,
        tags,
        categories,
        price,
        fingerprint: item_fingerprint(item),
    })
}

/// Maps one `/public/v1/endpoints` page to `(items, next_cursor)` (raw list objects).
pub(super) fn page_from_response(
    root: &Value,
) -> Result<(Vec<Value>, Option<String>), ProviderError> {
    let items = root
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| provider_error(502, "upstream_error", "endpoints response has no items"))?;
    let cursor = root
        .get("cursor")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_string);
    Ok((items.clone(), cursor))
}

pub(super) fn cache_key(provider: &str, endpoint: &str) -> String {
    format!("{provider}|{endpoint}")
}

#[derive(Debug, Clone, Default)]
pub(super) struct CacheMeta {
    pub(super) fingerprint: String,
    pub(super) inspected_at_ms: u64,
    pub(super) failed: bool,
    pub(super) unavailable: bool,
}

/// The previous snapshot's entries (schema cache material) + schema_cache metadata.
#[derive(Debug, Default)]
struct Previous {
    entries: BTreeMap<String, PrevEntry>,
    prices: BTreeMap<String, Value>,
    cache: BTreeMap<String, CacheMeta>,
}

#[derive(Debug, Clone)]
struct PrevEntry {
    input_schema: String,
    shape: Shape,
    unavailable: bool,
}

/// The descriptor material read from a snapshot (`models`, `entries`).
pub(super) fn snapshot_parts() -> (Vec<Model>, Vec<Entry>) {
    let Some(contents) = read_snapshot_at(Path::new(SNAPSHOT_PATH)) else {
        return (vec![], vec![]);
    };
    parts_from_snapshot(&contents)
}

pub(super) fn parts_from_snapshot(contents: &str) -> (Vec<Model>, Vec<Entry>) {
    let Ok(root) = serde_json::from_str::<Value>(contents) else {
        return (vec![], vec![]);
    };
    let Value::Object(mut root) = root else {
        return (vec![], vec![]);
    };
    if root.get("schema_version").and_then(Value::as_u64) != Some(SNAPSHOT_SCHEMA_VERSION) {
        return (vec![], vec![]);
    }
    let (models, entries) = match (root.remove("models"), root.remove("entries")) {
        (Some(Value::Array(models)), Some(Value::Array(entries))) => (models, entries),
        _ => return (vec![], vec![]),
    };
    let mut seen_models = BTreeSet::new();
    let mut out_models = Vec::new();
    for item in &models {
        let Some(declared_name) = item
            .get("declared_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty() && name.chars().count() <= 128)
        else {
            continue;
        };
        if !seen_models.insert(declared_name.to_string()) {
            continue;
        }
        let price = item.get("price").map(price_from_value).unwrap_or(Price {
            currency: "USD".to_string(),
            rules: vec![],
        });
        out_models.push(Model {
            declared_name: declared_name.to_string(),
            surface: Surface::Embedding,
            capabilities: vec![],
            price,
            timeout_ms: None,
        });
    }
    let mut seen_entries = BTreeSet::new();
    let mut out_entries = Vec::new();
    for item in &entries {
        let Some(name) = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty() && name.chars().count() <= 128)
        else {
            continue;
        };
        if !name.starts_with("monid_") || !seen_entries.insert(name.to_string()) {
            continue;
        }
        let Some(provider) = item.get("provider").and_then(Value::as_str) else {
            continue;
        };
        let Some(endpoint) = item.get("endpoint").and_then(Value::as_str) else {
            continue;
        };
        let media = item.get("kind").and_then(Value::as_str) == Some("media");
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|description| !description.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Run Monid endpoint {provider} {endpoint}."));
        let mut tags: Vec<String> = item
            .get("tags")
            .and_then(Value::as_array)
            .map(|tags| {
                tags.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .filter(|tag| !tag.is_empty() && tag.chars().count() <= MAX_TAG_CHARS)
                    .collect()
            })
            .unwrap_or_default();
        tags.truncate(MAX_TAGS_HOST);
        let schema = item
            .get("input_schema")
            .and_then(Value::as_str)
            .filter(|schema| schema_is_valid(schema));
        let schema_unavailable = item
            .get("schema_unavailable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let input_schema = match schema {
            Some(schema) if !schema_unavailable => schema.to_string(),
            _ => {
                if !tags.iter().any(|tag| tag == "schema_unavailable") && tags.len() < MAX_TAGS_HOST
                {
                    tags.push("schema_unavailable".to_string());
                }
                unavailable_schema(provider, endpoint)
            }
        };
        let price = item.get("price").map(price_from_value).unwrap_or(Price {
            currency: "USD".to_string(),
            rules: vec![],
        });
        let timeout_ms = item.get("timeout_ms").and_then(Value::as_u64).or(if media {
            Some(MEDIA_TIMEOUT_MS)
        } else {
            None
        });
        out_entries.push(Entry {
            kind: if media {
                EntryKind::Media
            } else {
                EntryKind::Tool
            },
            manifest: Manifest {
                name: name.to_string(),
                description,
                input_schema,
                output_schema: None,
                tags,
                price,
                timeout_ms,
            },
        });
    }
    (out_models, out_entries)
}

fn schema_is_valid(schema: &str) -> bool {
    if schema.len() > MAX_SCHEMA_BYTES {
        return false;
    }
    serde_json::from_str::<Value>(schema)
        .map(|value| {
            value.is_object() && value.get("type").and_then(Value::as_str) == Some("object")
        })
        .unwrap_or(false)
}

fn price_from_value(raw: &Value) -> Price {
    // Snapshot entries store the raw Monid price object; models store contract rules.
    if raw.get("rules").is_some() && raw.get("type").is_none() {
        let rules: Vec<PriceRule> = raw
            .get("rules")
            .and_then(Value::as_array)
            .map(|rules| {
                rules
                    .iter()
                    .filter_map(|rule| {
                        let measure = rule.get("measure").and_then(Value::as_str)?;
                        let rate = rule.get("rate").and_then(Value::as_f64)?;
                        let per = rule.get("per").and_then(Value::as_f64)?;
                        if rate.is_finite() && rate >= 0.0 && per.is_finite() && per > 0.0 {
                            Some(PriceRule {
                                measure: measure.to_string(),
                                rate,
                                per,
                            })
                        } else {
                            None
                        }
                    })
                    .take(64)
                    .collect()
            })
            .unwrap_or_default();
        Price {
            currency: raw
                .get("currency")
                .and_then(Value::as_str)
                .unwrap_or("USD")
                .to_string(),
            rules,
        }
    } else {
        price_from_raw(raw)
    }
}

/// Runtime invocation metadata of a pinned `monid_*` snapshot entry.
#[derive(Debug, Clone)]
pub(super) struct EndpointRuntime {
    pub(super) provider: String,
    pub(super) endpoint: String,
    pub(super) media: bool,
    pub(super) shape: Shape,
}

fn read_snapshot_at(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// Looks up a pinned entry's `(provider, endpoint, media, shape)` in the snapshot.
pub(super) fn entry_runtime(entry: &str) -> Option<EndpointRuntime> {
    let contents = read_snapshot_at(Path::new(SNAPSHOT_PATH))?;
    runtime_from_snapshot(&contents, entry)
}

pub(super) fn runtime_from_snapshot(contents: &str, entry: &str) -> Option<EndpointRuntime> {
    let root = serde_json::from_str::<Value>(contents).ok()?;
    if root.get("schema_version").and_then(Value::as_u64) != Some(SNAPSHOT_SCHEMA_VERSION) {
        return None;
    }
    for item in root.get("entries").and_then(Value::as_array)? {
        if item.get("name").and_then(Value::as_str) != Some(entry) {
            continue;
        }
        let provider = item.get("provider").and_then(Value::as_str)?.to_string();
        let endpoint = item.get("endpoint").and_then(Value::as_str)?.to_string();
        let media = item.get("kind").and_then(Value::as_str) == Some("media");
        let shape = item
            .get("shape")
            .and_then(Value::as_str)
            .and_then(Shape::parse)
            .unwrap_or(Shape::Generic);
        return Some(EndpointRuntime {
            provider,
            endpoint,
            media,
            shape,
        });
    }
    None
}

/// `(provider, endpoint)` behind an embedding model `declared_name` in the snapshot.
pub(super) fn embedding_target(model: &str) -> Option<(String, String)> {
    let contents = read_snapshot_at(Path::new(SNAPSHOT_PATH))?;
    embedding_target_from_snapshot(&contents, model)
}

pub(super) fn embedding_target_from_snapshot(
    contents: &str,
    model: &str,
) -> Option<(String, String)> {
    let root = serde_json::from_str::<Value>(contents).ok()?;
    if root.get("schema_version").and_then(Value::as_u64) != Some(SNAPSHOT_SCHEMA_VERSION) {
        return None;
    }
    for item in root.get("models").and_then(Value::as_array)? {
        if item.get("declared_name").and_then(Value::as_str) == Some(model) {
            let provider = item.get("provider").and_then(Value::as_str)?.to_string();
            let endpoint = item.get("endpoint").and_then(Value::as_str)?.to_string();
            return Some((provider, endpoint));
        }
    }
    None
}

fn parse_previous(contents: &str) -> Previous {
    let mut previous = Previous::default();
    let Ok(root) = serde_json::from_str::<Value>(contents) else {
        return previous;
    };
    if root.get("schema_version").and_then(Value::as_u64) != Some(SNAPSHOT_SCHEMA_VERSION) {
        return previous;
    }
    if let Some(entries) = root.get("entries").and_then(Value::as_array) {
        for item in entries {
            let Some(name) = item.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(input_schema) = item.get("input_schema").and_then(Value::as_str) else {
                continue;
            };
            let shape = item
                .get("shape")
                .and_then(Value::as_str)
                .and_then(Shape::parse)
                .unwrap_or(Shape::Generic);
            let unavailable = item
                .get("schema_unavailable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(price) = item.get("price").filter(|value| value.is_object()) {
                previous.prices.insert(name.to_string(), price.clone());
            }
            previous.entries.insert(
                name.to_string(),
                PrevEntry {
                    input_schema: input_schema.to_string(),
                    shape,
                    unavailable,
                },
            );
        }
    }
    if let Some(cache) = root.get("schema_cache").and_then(Value::as_object) {
        for (key, meta) in cache {
            let fingerprint = meta
                .get("fingerprint")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            previous.cache.insert(
                key.clone(),
                CacheMeta {
                    fingerprint,
                    inspected_at_ms: meta
                        .get("inspected_at_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    failed: meta.get("failed").and_then(Value::as_bool).unwrap_or(false),
                    unavailable: meta
                        .get("unavailable")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                },
            );
        }
    }
    previous
}

fn embedding_models(items: &[EndpointItem]) -> Vec<Value> {
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for item in items {
        // Only embedding endpoints' `model` selector variants become Model rows (D290/D306).
        if !item
            .categories
            .iter()
            .any(|category| category == "embeddings")
        {
            continue;
        }
        if item.price.get("type").and_then(Value::as_str) != Some("PER_UNIT_MATRIX") {
            continue;
        }
        let has_model_selector = item
            .price
            .get("selectors")
            .and_then(Value::as_array)
            .is_some_and(|selectors| {
                selectors
                    .iter()
                    .any(|selector| selector.get("key").and_then(Value::as_str) == Some("model"))
            });
        if !has_model_selector {
            continue;
        }
        let Some(variants) = item.price.get("variants").and_then(Value::as_array) else {
            continue;
        };
        for variant in variants {
            let Some(declared_name) = variant
                .get("when")
                .and_then(Value::as_object)
                .and_then(|when| when.get("model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty() && name.chars().count() <= 128)
            else {
                continue;
            };
            let Some(variant_price) = variant.get("price") else {
                continue;
            };
            if variant_price.get("type").and_then(Value::as_str) != Some("PER_UNIT") {
                continue;
            }
            if variant_price.get("unit").and_then(Value::as_str) != Some("token") {
                continue;
            }
            let Some(amount) = money(variant_price.get("amount")) else {
                continue;
            };
            let Some(per) = variant_price
                .get("per")
                .and_then(Value::as_f64)
                .filter(|per| *per > 0.0)
            else {
                continue;
            };
            if !seen.insert(declared_name.to_string()) {
                continue;
            }
            // `input_tokens` = amount × 1000 / per (per-1000-token list price) + `usd 1/1`.
            let per_1000 = amount * 1000.0 / per;
            let price = json!({
                "currency": "USD",
                "rules": [
                    {"measure": "input_tokens", "rate": per_1000, "per": 1000.0},
                    {"measure": "usd", "rate": 1.0, "per": 1.0},
                ],
            });
            models.push(json!({
                "declared_name": declared_name,
                "surface": EMBEDDING_MODEL_SURFACE,
                "price": price,
                "provider": item.provider,
                "endpoint": item.endpoint,
            }));
        }
    }
    models
}

fn write_atomic(path: &str, tmp: &str, bytes: &[u8]) -> Result<(), ProviderError> {
    std::fs::write(tmp, bytes)
        .map_err(|error| provider_error(500, "io_error", format!("write {tmp}: {error}")))?;
    std::fs::rename(tmp, path)
        .map_err(|error| provider_error(500, "io_error", format!("rename {tmp}: {error}")))
}

/// The injectable host HTTP seam used by the sync path (production: `host_api::http_fetch`;
/// unit tests: canned responses).
type HostFetch<'a> = &'a dyn Fn(&host_api::HttpRequest) -> Result<host_api::HttpResponse, String>;

fn fetch_page_with(
    fetch: HostFetch<'_>,
    base_url: &str,
    api_key: &str,
    cursor: Option<&str>,
) -> Result<Value, ProviderError> {
    let mut url = format!("{base_url}/public/v1/endpoints?limit={PAGE_LIMIT}");
    if let Some(cursor) = cursor {
        url.push_str("&cursor=");
        url.push_str(&percent_encode(cursor));
    }
    let request = host_api::HttpRequest {
        method: "GET".to_string(),
        url: url.clone(),
        headers: request_headers(api_key, None),
        body: None,
    };
    let response = fetch(&request).map_err(|error| provider_error(502, "upstream_error", error))?;
    if !(200..300).contains(&response.status) {
        let body = String::from_utf8_lossy(&response.body);
        return Err(provider_error(
            response.status,
            "upstream_error",
            format!(
                "GET {url} returned {}: {}",
                response.status,
                truncate(body.trim(), 300)
            ),
        ));
    }
    crate::parse_json_body(&response.body).map_err(|error| {
        provider_error(
            502,
            "upstream_error",
            format!("GET {url}: {}", error.message),
        )
    })
}

/// Pages through the public catalog with the injected fetch (raw items, first page order).
fn collect_items_with(
    fetch: HostFetch<'_>,
    base_url: &str,
    api_key: &str,
) -> Result<Vec<Value>, ProviderError> {
    let mut items = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let page = fetch_page_with(fetch, base_url, api_key, cursor.as_deref())?;
        let (page_items, next_cursor) = page_from_response(&page)?;
        items.extend(page_items);
        match next_cursor {
            Some(next) if Some(next.as_str()) != cursor.as_deref() => cursor = Some(next),
            _ => break,
        }
    }
    Ok(items)
}

/// Sleep used only for a rare 429 retry on `/v1/inspect` (the sequential inspect pace sits
/// far below the 200/min limit).
fn sync_sleep_ms(ms: u64) {
    if ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

fn retry_after_ms(response: &host_api::HttpResponse) -> u64 {
    response
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .and_then(|(_, value)| value.trim().parse::<u64>().ok())
        .map(|seconds| seconds.clamp(1, 5) * 1000)
        .unwrap_or(1_000)
}

enum InspectReply {
    Ok(Value),
    Failed,
}

fn inspect_endpoint(
    fetch: HostFetch<'_>,
    base_url: &str,
    api_key: &str,
    provider: &str,
    endpoint: &str,
) -> InspectReply {
    let url = format!("{}/v1/inspect", base_url.trim_end_matches('/'));
    let body = json!({"provider": provider, "endpoint": endpoint});
    let request = host_api::HttpRequest {
        method: "POST".to_string(),
        url: url.clone(),
        headers: request_headers(api_key, Some("application/json")),
        body: Some(serde_json::to_vec(&body).unwrap_or_default()),
    };
    let mut attempt = 0;
    loop {
        attempt += 1;
        let response = match fetch(&request) {
            Ok(response) => response,
            Err(_) => return InspectReply::Failed,
        };
        if response.status == 200 {
            return match serde_json::from_slice::<Value>(&response.body) {
                Ok(value) => InspectReply::Ok(value),
                Err(_) => InspectReply::Failed,
            };
        }
        if response.status == 429 && attempt < 3 {
            let delay = retry_after_ms(&response);
            sync_sleep_ms(delay);
            continue;
        }
        return InspectReply::Failed;
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct SyncStats {
    pub(super) entries: usize,
    pub(super) hydrated: usize,
    pub(super) inspected: usize,
    pub(super) models: usize,
}

#[derive(Clone)]
struct SnapshotEntryOut {
    name: String,
    provider: String,
    endpoint: String,
    media: bool,
    description: String,
    tags: Vec<String>,
    input_schema: String,
    shape: Shape,
    unavailable: bool,
    price: Value,
    timeout_ms: Option<u64>,
}

fn validate_snapshot(
    entries: &[SnapshotEntryOut],
    _cache: &BTreeMap<String, CacheMeta>,
    models: &[Value],
) -> Result<(), ProviderError> {
    if entries.len() > 8192 || models.len() > 8192 {
        return Err(provider_error(
            500,
            "internal",
            "snapshot exceeds the 8,192 entry/model cap",
        ));
    }
    let mut names = BTreeSet::new();
    for entry in entries {
        if entry.name.is_empty()
            || entry.name.chars().count() > 128
            || !entry.name.starts_with("monid_")
            || !names.insert(entry.name.clone())
        {
            return Err(provider_error(
                500,
                "internal",
                format!("snapshot entry name invalid or duplicate: {}", entry.name),
            ));
        }
        if entry.input_schema.len() > MAX_SCHEMA_BYTES || !schema_is_valid(&entry.input_schema) {
            return Err(provider_error(
                500,
                "internal",
                format!("snapshot schema invalid for {}", entry.name),
            ));
        }
        if entry.tags.len() > MAX_TAGS_HOST {
            return Err(provider_error(
                500,
                "internal",
                format!("snapshot entry has too many tags: {}", entry.name),
            ));
        }
        for tag in &entry.tags {
            if tag.is_empty() || tag.chars().count() > MAX_TAG_CHARS {
                return Err(provider_error(
                    500,
                    "internal",
                    format!("snapshot tag invalid on {}", entry.name),
                ));
            }
        }
        // Entries without a `schema_cache` key are missing schemas (budget-limited first
        // sync) and are re-inspected on the next sync.
    }
    let mut model_names = BTreeSet::new();
    for model in models {
        let name = model
            .get("declared_name")
            .and_then(Value::as_str)
            .unwrap_or("");
        if name.is_empty() || name.chars().count() > 128 || !model_names.insert(name.to_string()) {
            return Err(provider_error(
                500,
                "internal",
                format!("snapshot embedding model invalid or duplicate: {name}"),
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn sync_into(
    fetch: HostFetch<'_>,
    now: &dyn Fn() -> u64,
    base_url: &str,
    api_key: &str,
    path: &str,
    tmp: &str,
    started: u64,
    budget_ms: u64,
    max_refresh: usize,
) -> Result<SyncStats, ProviderError> {
    let raw_items = collect_items_with(fetch, base_url, api_key)?;
    if raw_items.is_empty() {
        return Err(provider_error(
            502,
            "upstream_error",
            "endpoints list returned no items",
        ));
    }
    let previous = read_snapshot_at(Path::new(path))
        .map(|contents| parse_previous(&contents))
        .unwrap_or_default();
    // Map + dedupe by entry name (first occurrence wins); a missing list price keeps the
    // previous snapshot's price for that entry (D292).
    let mut items: Vec<EndpointItem> = Vec::new();
    let mut seen_names = BTreeSet::new();
    for raw in &raw_items {
        let provider = raw
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let endpoint = raw
            .get("endpoint")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if provider.is_empty() || endpoint.is_empty() {
            continue;
        }
        let name = endpoint_entry_name(provider, endpoint);
        if !seen_names.insert(name.clone()) {
            continue;
        }
        if let Some(item) = map_endpoint(raw, previous.prices.get(&name)) {
            items.push(item);
        }
    }
    if items.is_empty() {
        return Err(provider_error(
            502,
            "upstream_error",
            "endpoints list has no valid items",
        ));
    }
    let current_keys: BTreeSet<String> = items
        .iter()
        .map(|item| cache_key(&item.provider, &item.endpoint))
        .collect();

    // Due work: missing cache, changed fingerprint, or previous inspect failure.
    let mut due: Vec<(String, String, String)> = Vec::new();
    let mut refresh_candidates: Vec<(u64, String, String, String)> = Vec::new();
    for item in &items {
        let key = cache_key(&item.provider, &item.endpoint);
        let meta = previous.cache.get(&key);
        let has_entry = previous.entries.contains_key(&item.name);
        let due_now = match meta {
            None => true,
            Some(meta) => meta.failed || meta.fingerprint != item.fingerprint || !has_entry,
        };
        if due_now {
            due.push((key, item.provider.clone(), item.endpoint.clone()));
        } else if let Some(meta) = meta {
            refresh_candidates.push((
                meta.inspected_at_ms,
                key,
                item.provider.clone(),
                item.endpoint.clone(),
            ));
        }
    }
    due.sort_by(|a, b| a.0.cmp(&b.0));
    refresh_candidates.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));

    // Inspection results keyed `provider|endpoint`: (schema, shape, unavailable, meta).
    let mut results: BTreeMap<String, (String, Shape, bool, CacheMeta)> = BTreeMap::new();
    let mut inspected = 0usize;
    let work: Vec<(String, String, String)> =
        due.iter()
            .cloned()
            .chain(refresh_candidates.iter().take(max_refresh).map(
                |(_, key, provider, endpoint)| (key.clone(), provider.clone(), endpoint.clone()),
            ))
            .collect();
    for (key, provider, endpoint) in work {
        if now().saturating_sub(started) >= budget_ms {
            break;
        }
        let Some(item) = items
            .iter()
            .find(|item| cache_key(&item.provider, &item.endpoint) == key)
        else {
            continue;
        };
        inspected += 1;
        match inspect_endpoint(fetch, base_url, api_key, &provider, &endpoint) {
            InspectReply::Ok(inspect) => {
                let compacted = compact_inspect(&inspect, item.media);
                let at = now();
                match compacted.schema {
                    Some(schema) => {
                        results.insert(
                            key.clone(),
                            (
                                schema,
                                compacted.shape,
                                false,
                                CacheMeta {
                                    fingerprint: item.fingerprint.clone(),
                                    inspected_at_ms: at,
                                    failed: false,
                                    unavailable: false,
                                },
                            ),
                        );
                    }
                    None => {
                        results.insert(
                            key.clone(),
                            (
                                unavailable_schema(&item.provider, &item.endpoint),
                                Shape::Generic,
                                true,
                                CacheMeta {
                                    fingerprint: item.fingerprint.clone(),
                                    inspected_at_ms: at,
                                    failed: false,
                                    unavailable: true,
                                },
                            ),
                        );
                    }
                }
            }
            InspectReply::Failed => {
                let previous_entry = previous.entries.get(&item.name);
                let previous_meta = previous.cache.get(&key);
                match (previous_entry, previous_meta) {
                    (Some(entry), Some(meta)) => {
                        results.insert(
                            key.clone(),
                            (
                                entry.input_schema.clone(),
                                entry.shape,
                                entry.unavailable,
                                CacheMeta {
                                    fingerprint: meta.fingerprint.clone(),
                                    inspected_at_ms: meta.inspected_at_ms,
                                    failed: true,
                                    unavailable: meta.unavailable,
                                },
                            ),
                        );
                    }
                    _ => {
                        results.insert(
                            key.clone(),
                            (
                                unavailable_schema(&item.provider, &item.endpoint),
                                Shape::Generic,
                                true,
                                CacheMeta {
                                    fingerprint: item.fingerprint.clone(),
                                    inspected_at_ms: 0,
                                    failed: true,
                                    unavailable: true,
                                },
                            ),
                        );
                    }
                }
            }
        }
    }

    // Assemble entries + schema_cache for the complete replacement.
    let mut entries: Vec<SnapshotEntryOut> = Vec::with_capacity(items.len());
    let mut cache: BTreeMap<String, CacheMeta> = BTreeMap::new();
    for item in &items {
        let key = cache_key(&item.provider, &item.endpoint);
        let previous_entry = previous.entries.get(&item.name);
        let previous_meta = previous.cache.get(&key);
        let (input_schema, shape, unavailable, meta) = match results.remove(&key) {
            Some((schema, shape, unavailable, meta)) => (schema, shape, unavailable, Some(meta)),
            None => match (previous_entry, previous_meta) {
                (Some(entry), Some(meta)) => (
                    entry.input_schema.clone(),
                    entry.shape,
                    entry.unavailable,
                    Some(meta.clone()),
                ),
                (Some(entry), None) => (
                    entry.input_schema.clone(),
                    entry.shape,
                    entry.unavailable,
                    None,
                ),
                _ => (
                    unavailable_schema(&item.provider, &item.endpoint),
                    Shape::Generic,
                    true,
                    None,
                ),
            },
        };
        if let Some(meta) = meta {
            cache.insert(key.clone(), meta);
        }
        let mut tags = item.tags.clone();
        if unavailable && !tags.iter().any(|tag| tag == "schema_unavailable") {
            if tags.len() >= MAX_TAGS_HOST {
                tags.pop();
            }
            tags.push("schema_unavailable".to_string());
        }
        entries.push(SnapshotEntryOut {
            name: item.name.clone(),
            provider: item.provider.clone(),
            endpoint: item.endpoint.clone(),
            media: item.media,
            description: item.description.clone(),
            tags,
            input_schema,
            shape: if unavailable { Shape::Generic } else { shape },
            unavailable,
            price: item.price.clone(),
            timeout_ms: if item.media {
                Some(MEDIA_TIMEOUT_MS)
            } else {
                None
            },
        });
    }
    cache.retain(|key, _| current_keys.contains(key));
    let models = embedding_models(&items);
    validate_snapshot(&entries, &cache, &models)?;
    entries.sort_by(|a, b| a.name.cmp(&b.name));

    let entry_values: Vec<Value> = entries
        .iter()
        .map(|entry| {
            let mut value = json!({
                "name": entry.name,
                "provider": entry.provider,
                "endpoint": entry.endpoint,
                "kind": if entry.media { "media" } else { "tool" },
                "description": entry.description,
                "tags": entry.tags,
                "input_schema": entry.input_schema,
                "shape": entry.shape.as_str(),
                "price": entry.price,
                "timeout_ms": entry.timeout_ms,
            });
            if entry.unavailable
                && let Some(object) = value.as_object_mut()
            {
                object.insert("schema_unavailable".to_string(), Value::Bool(true));
            }
            value
        })
        .collect();
    let cache_values: Map<String, Value> = cache
        .iter()
        .map(|(key, meta)| {
            let mut value = json!({
                "fingerprint": meta.fingerprint,
                "inspected_at_ms": meta.inspected_at_ms,
            });
            if let Some(object) = value.as_object_mut() {
                if meta.failed {
                    object.insert("failed".to_string(), Value::Bool(true));
                }
                if meta.unavailable {
                    object.insert("unavailable".to_string(), Value::Bool(true));
                }
            }
            (key.clone(), value)
        })
        .collect();
    let hydrated = entries.iter().filter(|entry| !entry.unavailable).count();
    let snapshot = json!({
        "schema_version": SNAPSHOT_SCHEMA_VERSION,
        "synced_at_ms": now(),
        "entries": entry_values,
        "schema_cache": Value::Object(cache_values),
        "models": models,
    });
    let bytes = serde_json::to_vec(&snapshot)
        .map_err(|error| provider_error(500, "internal", format!("serialize snapshot: {error}")))?;
    write_atomic(path, tmp, &bytes)?;
    Ok(SyncStats {
        entries: entries.len(),
        hydrated,
        inspected,
        models: snapshot
            .get("models")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0),
    })
}

/// `sync()`: lists the public catalog, hydrates inspect schemas within the self-imposed
/// budget and writes `/data/catalog.json` atomically. Without an `api_key` it is a no-op
/// `ok` leaving the snapshot unchanged (D147).
pub(super) fn sync(api_key: &str) -> Result<(), ProviderError> {
    let base_url = crate::setting_nonempty("base_url")
        .unwrap_or_else(|| crate::DEFAULT_BASE_URL.to_string())
        .trim_end_matches('/')
        .to_string();
    let fetch = |request: &host_api::HttpRequest| host_api::http_fetch(request);
    let now = || host_api::now_ms();
    let started = now();
    sync_into(
        &fetch,
        &now,
        &base_url,
        api_key,
        SNAPSHOT_PATH,
        SNAPSHOT_TMP_PATH,
        started,
        SYNC_INSPECT_BUDGET_MS,
        MAX_REFRESH_PER_SYNC,
    )
    .map(|_| ())
}

/// Runs `run` only when a non-blank key exists; otherwise a keyless no-op `ok` without
/// network and the snapshot is left unchanged (D147).
pub(super) fn sync_with_key(
    api_key: Option<&str>,
    run: impl FnOnce(&str) -> Result<(), ProviderError>,
) -> Result<SyncReport, ProviderError> {
    match api_key.map(str::trim).filter(|key| !key.is_empty()) {
        Some(api_key) => {
            run(api_key)?;
            Ok(SyncReport { message: None })
        }
        None => Ok(SyncReport { message: None }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn list_item(provider: &str, endpoint: &str, name: &str, desc: &str, price: Value) -> Value {
        json!({
            "provider": provider,
            "providerDisplayName": provider,
            "endpoint": endpoint,
            "displayName": name,
            "displayDescription": desc,
            "price": price,
            "tags": ["no-markup"],
            "categories": ["maps", provider],
        })
    }

    fn media_item(provider: &str, endpoint: &str, category: &str) -> Value {
        json!({
            "provider": provider,
            "providerDisplayName": provider,
            "endpoint": endpoint,
            "displayName": "Generate",
            "displayDescription": "Generates media.",
            "price": {"type": "PER_CALL", "amount": {"value": 0.1, "currency": "USD"}},
            "tags": ["no-markup"],
            "categories": [category, provider],
        })
    }

    fn per_call(amount: f64) -> Value {
        json!({"type": "PER_CALL", "amount": {"value": amount, "currency": "USD"}})
    }

    fn embedding_item(provider: &str, endpoint: &str, models: &[(&str, f64, u64)]) -> Value {
        let variants: Vec<Value> = models
            .iter()
            .map(|(model, amount, per)| {
                json!({
                    "when": {"model": model},
                    "price": {
                        "type": "PER_UNIT",
                        "amount": {"value": amount, "currency": "USD"},
                        "per": per,
                        "unit": "token"
                    },
                    "label": model
                })
            })
            .collect();
        json!({
            "provider": provider,
            "providerDisplayName": provider,
            "endpoint": endpoint,
            "displayName": "Embed",
            "displayDescription": "Embedding endpoint.",
            "price": {
                "type": "PER_UNIT_MATRIX",
                "amount": {"value": 0.00004, "currency": "USD"},
                "selectors": [{"label": "Model", "key": "model", "in": "body"}],
                "variants": variants
            },
            "tags": ["no-markup"],
            "categories": ["embeddings", provider],
        })
    }

    fn inspect_body(locations: Value) -> Value {
        json!({"input": locations, "method": "POST", "price": {}})
    }

    fn response(status: u16, body: Value) -> host_api::HttpResponse {
        host_api::HttpResponse {
            status,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: serde_json::to_vec(&body).expect("json"),
        }
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("monid-catalog-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    }

    fn rules(price: &Price) -> Vec<(&str, f64, f64)> {
        price
            .rules
            .iter()
            .map(|rule| (rule.measure.as_str(), rule.rate, rule.per))
            .collect()
    }

    /// Local mirror of the host Tail `sort_price` for Tool/Media (D294): calls first.
    fn sort_price(price: &Price) -> f64 {
        for rule in &price.rules {
            if rule.measure == "calls" && rule.per > 0.0 {
                return rule.rate / rule.per;
            }
        }
        for rule in &price.rules {
            if rule.measure == "usd" && rule.per > 0.0 {
                return rule.rate / rule.per;
            }
        }
        1e30
    }

    #[test]
    fn names_follow_the_frozen_monid_scheme() {
        assert_eq!(
            endpoint_entry_name("serpapi", "/duckduckgo/maps"),
            "monid_serpapi_duckduckgo_maps"
        );
        assert_eq!(
            endpoint_entry_name("DataForSEO", "/labs/keyword-ideas"),
            "monid_dataforseo_labs_keyword_ideas"
        );
        let long_endpoint = format!("/pm/polymarket/candlesticks/{}", "9".repeat(128));
        let long_name = endpoint_entry_name("blockrun_ai", &long_endpoint);
        assert_eq!(long_name.chars().count(), 128);
        assert!(long_name.starts_with("monid_blockrun_ai_pm_polymarket"));
        let base = format!("monid_blockrun_ai_{}", normalize_part(&long_endpoint));
        assert!(long_name.ends_with(&format!("_{}", &sha256_hex(base.as_bytes())[..8])));
    }

    #[test]
    fn price_mapping_covers_every_monid_price_type() {
        // PER_CALL priced.
        let per_call_price = price_from_raw(&per_call(0.015));
        assert_eq!(
            rules(&per_call_price),
            vec![("calls", 0.015, 1.0), ("usd", 1.0, 1.0)]
        );
        assert!((sort_price(&per_call_price) - 0.015).abs() < 1e-12);

        // Free: calls 0/1 only, no usd rule.
        let free = price_from_raw(&per_call(0.0));
        assert_eq!(rules(&free), vec![("calls", 0.0, 1.0)]);
        assert_eq!(sort_price(&free), 0.0);

        // PER_RESULT: calls = amount + flatFee (min one result).
        let per_result = price_from_raw(&json!({
            "type": "PER_RESULT",
            "amount": {"value": 0.00012, "currency": "USD"},
            "flatFee": {"value": 0.012, "currency": "USD"}
        }));
        assert_eq!(
            rules(&per_result),
            vec![("calls", 0.01212, 1.0), ("usd", 1.0, 1.0)]
        );
        let per_result_plain = price_from_raw(&json!({
            "type": "PER_RESULT",
            "amount": {"value": 0.00012, "currency": "USD"}
        }));
        assert_eq!(
            rules(&per_result_plain),
            vec![("calls", 0.00012, 1.0), ("usd", 1.0, 1.0)]
        );

        // PER_UNIT: mapped unit rule + headline calls = amount/per.
        let per_token = price_from_raw(&json!({
            "type": "PER_UNIT",
            "amount": {"value": 0.0002, "currency": "USD"},
            "per": 10000,
            "unit": "token"
        }));
        assert_eq!(
            rules(&per_token),
            vec![
                ("calls", 2e-8, 1.0),
                ("tokens", 0.0002, 10000.0),
                ("usd", 1.0, 1.0)
            ]
        );
        let per_credit = price_from_raw(&json!({
            "type": "PER_UNIT",
            "amount": {"value": 0.12, "currency": "USD"},
            "per": 1,
            "unit": "credit"
        }));
        assert_eq!(
            rules(&per_credit),
            vec![
                ("calls", 0.12, 1.0),
                ("credits", 0.12, 1.0),
                ("usd", 1.0, 1.0)
            ]
        );
        let per_byte = price_from_raw(&json!({
            "type": "PER_UNIT",
            "amount": {"value": 0.01, "currency": "USD"},
            "per": 1000,
            "unit": "byte"
        }));
        assert_eq!(
            rules(&per_byte),
            vec![("calls", 1e-5, 1.0), ("usd", 1.0, 1.0)]
        );

        // PER_UNIT_MATRIX without a default: min variant.
        let matrix_min = price_from_raw(&json!({
            "type": "PER_UNIT_MATRIX",
            "amount": {"value": 0.0, "currency": "USD"},
            "selectors": [{"label": "Route", "key": "route", "in": "body"}],
            "variants": [
                {"when": {"route": "a"}, "price": {"type": "PER_CALL", "amount": {"value": 0.002, "currency": "USD"}}},
                {"when": {"route": "b"}, "price": {"type": "PER_CALL", "amount": {"value": 0.001, "currency": "USD"}}}
            ]
        }));
        assert_eq!(
            rules(&matrix_min),
            vec![("calls", 0.001, 1.0), ("usd", 1.0, 1.0)]
        );

        // PER_UNIT_MATRIX with a selector default: chosen variant, mapped unit rule.
        let matrix_default = price_from_raw(&json!({
            "type": "PER_UNIT_MATRIX",
            "amount": {"value": 0.01, "currency": "USD"},
            "selectors": [{"label": "Model", "key": "model", "in": "body", "default": "big"}],
            "variants": [
                {"when": {"model": "small"}, "price": {"type": "PER_UNIT", "amount": {"value": 0.01, "currency": "USD"}, "per": 1000000, "unit": "token"}},
                {"when": {"model": "big"}, "price": {"type": "PER_UNIT", "amount": {"value": 0.04, "currency": "USD"}, "per": 1000000, "unit": "token"}}
            ]
        }));
        assert_eq!(
            rules(&matrix_default),
            vec![
                ("calls", 4e-8, 1.0),
                ("tokens", 0.04, 1_000_000.0),
                ("usd", 1.0, 1.0)
            ]
        );

        // TIERED with a PER_UNIT default: headline + unit rule from the default.
        let tiered_default = price_from_raw(&json!({
            "type": "TIERED",
            "amount": {"value": 0.0016, "currency": "USD"},
            "default": {"type": "PER_UNIT", "amount": {"value": 0.0016, "currency": "USD"}, "per": 1, "unit": "url"},
            "tiers": [{"price": {"type": "PER_UNIT", "amount": {"value": 0.0032, "currency": "USD"}, "per": 1, "unit": "url"}}]
        }));
        assert_eq!(
            rules(&tiered_default),
            vec![
                ("calls", 0.0016, 1.0),
                ("urls", 0.0016, 1.0),
                ("usd", 1.0, 1.0)
            ]
        );

        // TIERED without a default: minimum of amount and tier headlines.
        let tiered_min = price_from_raw(&json!({
            "type": "TIERED",
            "amount": {"value": 0.01815, "currency": "USD"},
            "tiers": [
                {"price": {"type": "PER_CALL", "amount": {"value": 0.00005, "currency": "USD"}}},
                {"price": {"type": "PER_RESULT", "amount": {"value": 0.0006, "currency": "USD"}}}
            ]
        }));
        assert_eq!(
            rules(&tiered_min),
            vec![("calls", 0.00005, 1.0), ("usd", 1.0, 1.0)]
        );

        // TIERED amount 0 with token tiers: min tier headline, no unit rule without default.
        let tiered_tokens = price_from_raw(&json!({
            "type": "TIERED",
            "amount": {"value": 0.0, "currency": "USD"},
            "tiers": [
                {"price": {"type": "PER_UNIT", "amount": {"value": 0.00002, "currency": "USD"}, "per": 1000, "unit": "token"}},
                {"price": {"type": "PER_UNIT", "amount": {"value": 0.00001, "currency": "USD"}, "per": 1000, "unit": "token"}}
            ]
        }));
        assert_eq!(
            rules(&tiered_tokens),
            vec![
                ("calls", 1e-8, 1.0),
                ("tokens", 0.00001, 1000.0),
                ("usd", 1.0, 1.0)
            ]
        );

        // Unknown / absent price: empty rules (no price invention).
        assert!(price_from_raw(&Value::Null).rules.is_empty());
        assert!(price_from_raw(&json!({"type": "WEIRD"})).rules.is_empty());
        for price in [
            per_call_price,
            per_result,
            per_token,
            matrix_min,
            tiered_default,
        ] {
            assert!(price.rules.len() <= 64);
            for rule in &price.rules {
                assert!(rule.per > 0.0 && rule.rate >= 0.0 && rule.rate.is_finite());
            }
        }
    }

    #[test]
    fn price_text_describes_non_expressible_pricing() {
        assert_eq!(price_text(&per_call(0.015)), "$0.015 per call");
        assert_eq!(price_text(&per_call(0.0)), "$0 per call");
        assert_eq!(
            price_text(
                &json!({"type": "PER_RESULT", "amount": {"value": 0.00012, "currency": "USD"}, "flatFee": {"value": 0.012, "currency": "USD"}})
            ),
            "$0.00012 per result + $0.012 flat fee"
        );
        assert_eq!(
            price_text(
                &json!({"type": "PER_UNIT", "amount": {"value": 0.0002, "currency": "USD"}, "per": 10000, "unit": "token"})
            ),
            "$0.0002 per 10000 token"
        );
        let matrix = json!({
            "type": "PER_UNIT_MATRIX",
            "amount": {"value": 0.042, "currency": "USD"},
            "selectors": [{"key": "resolution", "in": "body"}],
            "variants": [
                {"when": {"resolution": "480p"}, "price": {"type": "PER_UNIT", "amount": {"value": 0.042, "currency": "USD"}, "per": 1, "unit": "second"}}
            ]
        });
        assert_eq!(
            price_text(&matrix),
            "from $0.042 per 1 second (varies by options)"
        );
        let tiered =
            json!({"type": "TIERED", "amount": {"value": 0.03, "currency": "USD"}, "tiers": []});
        assert_eq!(price_text(&tiered), "from $0.03 (tiered)");
    }

    #[test]
    fn kinds_tags_and_descriptions_follow_d291() {
        let mut media = map_endpoint(&media_item("kling", "/v1/video", "video-generation"), None)
            .expect("media");
        assert!(media.media);
        assert_eq!(media.tags[0], "monid");
        assert_eq!(media.tags[1], "media");
        assert_eq!(media.tags[2], "video");
        assert!(media.tags.contains(&"kling".to_string()));
        assert!(
            media
                .description
                .contains("(Monid kling /v1/video; $0.1 per call.)")
        );
        assert!(media.description.chars().count() <= 900);

        for category in [
            "image-generation",
            "image-enhancement",
            "video-generation",
            "video-enhancement",
            "video-editing",
            "3d-generation",
            "audio",
            "music-generation",
        ] {
            let item = map_endpoint(&media_item("p", "/x", category), None).expect("item");
            assert!(item.media, "category {category}");
        }
        for endpoint in [
            "/text-to-speech",
            "/text-to-speech/timestamps",
            "/v1/t2a_v2",
            "/speech-to-text",
            "/v1/speech-to-text",
            "/v1/speech-to-speech",
            "/text-to-dialogue",
            "/voices/preview",
        ] {
            let mut item = list_item("p", endpoint, "Speech", "Speech.", per_call(0.01));
            item["categories"] = json!(["speech", "p"]);
            let mapped = map_endpoint(&item, None).expect("item");
            assert!(mapped.media, "endpoint {endpoint}");
        }
        for endpoint in ["/voices", "/voices/clone", "/v1/forced-alignment"] {
            let mut item = list_item("p", endpoint, "Voices", "Voices.", per_call(0.0));
            item["categories"] = json!(["speech", "p"]);
            let mapped = map_endpoint(&item, None).expect("item");
            assert!(!mapped.media, "endpoint {endpoint}");
        }
        let tool = map_endpoint(
            &list_item(
                "serpapi",
                "/duckduckgo/maps",
                "Search Maps",
                "Maps.",
                per_call(0.015),
            ),
            None,
        )
        .expect("tool");
        assert!(!tool.media);
        assert_eq!(tool.tags[..2], ["monid".to_string(), "tools".to_string()]);
        assert!(tool.description.chars().count() <= 1200);
        assert!(tool.description.contains("$0.015 per call"));
        assert_eq!(
            media.tags.len(),
            media.tags.iter().collect::<BTreeSet<_>>().len()
        );
        assert!(media.tags.len() <= MAX_TAGS_STORED);
        assert!(
            media
                .tags
                .iter()
                .all(|tag| tag.chars().count() <= MAX_TAG_CHARS)
        );
        media.description = truncate_chars(&"x".repeat(5000), MAX_DESCRIPTION_CHARS_MEDIA);
        assert_eq!(media.description.chars().count(), 900);
        assert!(media.description.ends_with('…'));
    }

    fn embedding_fixture() -> Vec<Value> {
        vec![
            embedding_item(
                "perplexity",
                "/embeddings",
                &[
                    ("pplx-embed-v2-context-0.6b", 0.0002, 10_000),
                    ("pplx-embed-v1-0.6b", 0.00004, 10_000),
                ],
            ),
            embedding_item(
                "perplexity",
                "/contextualized-embeddings",
                &[("pplx-embed-context-v1-0.6b", 0.00008, 10_000)],
            ),
            embedding_item(
                "octen",
                "/embedding",
                &[
                    ("octen-embedding-0.6b", 0.01, 1_000_000),
                    ("octen-embedding-4b", 0.04, 1_000_000),
                ],
            ),
            // A non-embedding matrix with a model selector stays a single entry price.
            json!({
                "provider": "other",
                "providerDisplayName": "Other",
                "endpoint": "/v1/speech",
                "displayName": "Speech",
                "displayDescription": "TTS.",
                "price": {
                    "type": "PER_UNIT_MATRIX",
                    "amount": {"value": 0.1, "currency": "USD"},
                    "selectors": [{"key": "model", "in": "body"}],
                    "variants": [{"when": {"model": "voice-1"}, "price": {"type": "PER_UNIT", "amount": {"value": 0.1, "currency": "USD"}, "per": 1000, "unit": "token"}}]
                },
                "tags": ["no-markup"],
                "categories": ["speech", "other"],
            }),
        ]
    }

    #[test]
    fn embedding_model_rows_come_only_from_embedding_endpoints() {
        let items: Vec<EndpointItem> = embedding_fixture()
            .iter()
            .filter_map(|raw| map_endpoint(raw, None))
            .collect();
        let models = embedding_models(&items);
        assert_eq!(models.len(), 5);
        let names: Vec<&str> = models
            .iter()
            .filter_map(|model| model.get("declared_name").and_then(Value::as_str))
            .collect();
        assert_eq!(
            names,
            vec![
                "pplx-embed-v2-context-0.6b",
                "pplx-embed-v1-0.6b",
                "pplx-embed-context-v1-0.6b",
                "octen-embedding-0.6b",
                "octen-embedding-4b"
            ]
        );
        // input_tokens = amount × 1000 / per (per-1000-token list price) + usd 1/1.
        let first = &models[0];
        assert_eq!(first["surface"], "embedding");
        assert_eq!(first["provider"], "perplexity");
        assert_eq!(first["endpoint"], "/embeddings");
        let price = price_from_value(&first["price"]);
        assert_eq!(
            rules(&price),
            vec![("input_tokens", 2e-5, 1000.0), ("usd", 1.0, 1.0)]
        );
        let octen = price_from_value(&models[3]["price"]);
        assert_eq!(
            rules(&octen),
            vec![("input_tokens", 1e-5, 1000.0), ("usd", 1.0, 1.0)]
        );
        let octen_4b = price_from_value(&models[4]["price"]);
        assert_eq!(
            rules(&octen_4b),
            vec![("input_tokens", 4e-5, 1000.0), ("usd", 1.0, 1.0)]
        );
    }

    type Scripted = RefCell<Vec<(u16, Value)>>;

    fn fetch_from(
        script: &Scripted,
    ) -> impl Fn(&host_api::HttpRequest) -> Result<host_api::HttpResponse, String> + '_ {
        move |request: &host_api::HttpRequest| {
            let (status, body) = script.borrow_mut().remove(0);
            assert!(
                request.url.contains("/public/v1/endpoints") || request.url.contains("/v1/inspect"),
                "{}",
                request.url
            );
            Ok(response(status, body))
        }
    }

    #[test]
    fn sync_v2_round_trip_cache_shapes_and_v1_fallback() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("catalog.json");
        let tmp = dir.join("catalog.json.tmp");
        let items = vec![
            json!({
                "provider": "serpapi", "endpoint": "/duckduckgo/maps", "displayName": "Search Maps",
                "displayDescription": "Maps.", "price": per_call(0.015),
                "tags": ["no-markup"], "categories": ["maps", "serpapi"]
            }),
            media_item("kling", "/v1/video", "video-generation"),
            json!({
                "provider": "p", "endpoint": "/multi", "displayName": "Multi", "displayDescription": "Multi.",
                "price": per_call(0.01), "tags": ["free"], "categories": ["p"]
            }),
        ];
        let script: Scripted = RefCell::new(vec![
            (200, json!({"items": items, "cursor": "", "total": 3})),
            (
                200,
                inspect_body(
                    json!({"body": {"type": "object", "properties": {"prompt": {"type": "string"}}}}),
                ),
            ),
            (
                200,
                inspect_body(
                    json!({"body": {"type": "object", "properties": {"a": {"type": "string"}}}, "queryParams": {"type": "object", "properties": {"page": {"type": "integer"}}}, "bodyType": "json"}),
                ),
            ),
            (
                200,
                inspect_body(
                    json!({"body": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}}),
                ),
            ),
        ]);
        let now = || 1_000u64;
        let stats = sync_into(
            &fetch_from(&script),
            &now,
            "https://api.monid.ai",
            "secret",
            path.to_str().expect("path"),
            tmp.to_str().expect("tmp"),
            0,
            10_000_000,
            200,
        )
        .expect("sync");
        assert_eq!(stats.entries, 3);
        assert_eq!(stats.hydrated, 3);
        assert_eq!(stats.inspected, 3);
        assert_eq!(stats.models, 0);
        assert!(
            script.borrow().is_empty(),
            "all scripted responses consumed"
        );

        let saved = std::fs::read_to_string(&path).expect("snapshot written");
        let root: Value = serde_json::from_str(&saved).expect("json");
        assert_eq!(root["schema_version"], 2);
        assert_eq!(root["entries"].as_array().expect("entries").len(), 3);
        assert_eq!(root["schema_cache"].as_object().expect("cache").len(), 3);
        let entry = root["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .find(|entry| entry["name"] == "monid_kling_v1_video")
            .expect("media entry");
        assert_eq!(entry["kind"], "media");
        assert_eq!(entry["timeout_ms"], MEDIA_TIMEOUT_MS);
        assert_eq!(entry["shape"], "single_body");

        let (models, entries) = parts_from_snapshot(&saved);
        assert!(models.is_empty());
        assert_eq!(entries.len(), 3);
        let media = entries
            .iter()
            .find(|entry| entry.manifest.name == "monid_kling_v1_video")
            .expect("media");
        assert_eq!(media.kind, EntryKind::Media);
        assert_eq!(media.manifest.timeout_ms, Some(MEDIA_TIMEOUT_MS));
        let schema: Value = serde_json::from_str(&media.manifest.input_schema).expect("schema");
        assert!(schema["properties"]["prompt"].is_object());
        assert!(schema["properties"]["max_cost_usd"].is_object());
        assert!(schema["properties"]["wait_ms"].is_object());
        let tool = entries
            .iter()
            .find(|entry| entry.manifest.name == "monid_serpapi_duckduckgo_maps")
            .expect("tool");
        assert_eq!(tool.kind, EntryKind::Tool);
        assert_eq!(tool.manifest.timeout_ms, None);
        assert_eq!(
            rules(&tool.manifest.price),
            vec![("calls", 0.015, 1.0), ("usd", 1.0, 1.0)]
        );
        let multi = entries
            .iter()
            .find(|entry| entry.manifest.name == "monid_p_multi")
            .expect("multi");
        let multi_schema: Value = serde_json::from_str(&multi.manifest.input_schema).expect("json");
        assert!(multi_schema["properties"]["body"].is_object());
        assert!(multi_schema["properties"]["queryParams"].is_object());
        assert!(multi.manifest.tags.contains(&"free".to_string()));

        let runtime = runtime_from_snapshot(&saved, "monid_p_multi").expect("runtime");
        assert_eq!(runtime.provider, "p");
        assert_eq!(runtime.endpoint, "/multi");
        assert!(!runtime.media);
        assert_eq!(runtime.shape, Shape::Multi);
        let runtime = runtime_from_snapshot(&saved, "monid_kling_v1_video").expect("runtime");
        assert!(runtime.media);
        assert_eq!(runtime.shape, Shape::SingleBody);
        assert!(runtime_from_snapshot(&saved, "monid_missing").is_none());

        // v1 and malformed snapshots are invalid → baseline (no entries/models).
        let (models, entries) = parts_from_snapshot(r#"{"schema_version":1,"entries":[]}"#);
        assert!(models.is_empty() && entries.is_empty());
        assert!(parts_from_snapshot("not json").1.is_empty());
        assert!(runtime_from_snapshot("not json", "monid_x").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_with_embedding_endpoints_writes_models_and_targets() {
        let dir = temp_dir("embedding");
        let path = dir.join("catalog.json");
        let tmp = dir.join("catalog.json.tmp");
        let items = embedding_fixture();
        let script: Scripted = RefCell::new(vec![
            (200, json!({"items": items, "cursor": "", "total": 4})),
            (
                200,
                inspect_body(
                    json!({"body": {"type": "object", "properties": {"model": {"type": "string"}, "input": {"type": "string"}}, "required": ["model", "input"]}}),
                ),
            ),
            (
                200,
                inspect_body(
                    json!({"body": {"type": "object", "properties": {"model": {"type": "string"}, "input": {"type": "array"}}, "required": ["model", "input"]}}),
                ),
            ),
            (
                200,
                inspect_body(
                    json!({"body": {"type": "object", "properties": {"model": {"type": "string"}, "input": {"type": "array"}}, "required": ["input"]}}),
                ),
            ),
            (
                200,
                inspect_body(
                    json!({"body": {"type": "object", "properties": {"model": {"type": "string"}, "input": {"type": "array"}}, "required": ["input"]}}),
                ),
            ),
        ]);
        let now = || 500u64;
        let stats = sync_into(
            &fetch_from(&script),
            &now,
            "https://api.monid.ai",
            "k",
            path.to_str().expect("path"),
            tmp.to_str().expect("tmp"),
            0,
            10_000_000,
            200,
        )
        .expect("sync");
        assert_eq!(stats.entries, 4);
        assert_eq!(stats.models, 5);
        let saved = std::fs::read_to_string(&path).expect("snapshot");
        let (models, entries) = parts_from_snapshot(&saved);
        assert_eq!(models.len(), 5);
        assert_eq!(entries.len(), 4);
        assert!(
            models
                .iter()
                .all(|model| model.surface == Surface::Embedding)
        );
        assert_eq!(models[0].declared_name, "pplx-embed-v2-context-0.6b");
        assert_eq!(
            embedding_target_from_snapshot(&saved, "octen-embedding-4b"),
            Some(("octen".to_string(), "/embedding".to_string()))
        );
        assert!(embedding_target_from_snapshot(&saved, "nope").is_none());
        // Embedding endpoints stay tool entries with the matrix headline price.
        let entry = entries
            .iter()
            .find(|entry| entry.manifest.name == "monid_perplexity_embeddings")
            .expect("entry");
        assert_eq!(entry.kind, EntryKind::Tool);
        let calls = entry
            .manifest
            .price
            .rules
            .iter()
            .find(|rule| rule.measure == "calls")
            .expect("calls rule");
        assert!((calls.rate - 0.00004 / 10000.0).abs() < 1e-15);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn incremental_cache_reuses_changed_reinspects_and_bounded_refresh() {
        let dir = temp_dir("cache");
        let path = dir.join("catalog.json");
        let tmp = dir.join("catalog.json.tmp");
        let item_a = list_item("p", "/a", "A", "A.", per_call(0.01));
        let item_b = list_item("p", "/b", "B", "B.", per_call(0.02));
        let inspect = inspect_body(
            json!({"body": {"type": "object", "properties": {"q": {"type": "string"}}}}),
        );
        let now = || 100u64;
        // First sync hydrates both.
        let script: Scripted = RefCell::new(vec![
            (
                200,
                json!({"items": [item_a.clone(), item_b.clone()], "cursor": ""}),
            ),
            (200, inspect.clone()),
            (200, inspect.clone()),
        ]);
        let fetch = fetch_from(&script);
        let stats = sync_into(
            &fetch,
            &now,
            "https://api.monid.ai",
            "k",
            path.to_str().unwrap(),
            tmp.to_str().unwrap(),
            0,
            10_000_000,
            200,
        )
        .expect("first");
        assert_eq!(stats.inspected, 2);

        // Second sync: same list, max_refresh 1 → exactly one refresh inspect (bounded).
        let script: Scripted = RefCell::new(vec![
            (
                200,
                json!({"items": [item_a.clone(), item_b.clone()], "cursor": ""}),
            ),
            (200, inspect.clone()),
        ]);
        let fetch = fetch_from(&script);
        let stats = sync_into(
            &fetch,
            &now,
            "https://api.monid.ai",
            "k",
            path.to_str().unwrap(),
            tmp.to_str().unwrap(),
            0,
            10_000_000,
            1,
        )
        .expect("second");
        assert_eq!(stats.inspected, 1);
        assert!(script.borrow().is_empty());

        // Third sync: item b's price changed → due (re-inspected before refresh).
        let item_b_changed = list_item("p", "/b", "B", "B.", per_call(0.05));
        let script: Scripted = RefCell::new(vec![
            (
                200,
                json!({"items": [item_a.clone(), item_b_changed], "cursor": ""}),
            ),
            (200, inspect),
        ]);
        let fetch = fetch_from(&script);
        let stats = sync_into(
            &fetch,
            &now,
            "https://api.monid.ai",
            "k",
            path.to_str().unwrap(),
            tmp.to_str().unwrap(),
            0,
            10_000_000,
            0,
        )
        .expect("third");
        assert_eq!(stats.inspected, 1);
        assert!(script.borrow().is_empty());
        let saved = std::fs::read_to_string(&path).expect("snapshot");
        let (_, entries) = parts_from_snapshot(&saved);
        let b = entries
            .iter()
            .find(|entry| entry.manifest.name == "monid_p_b")
            .expect("b");
        let calls = b
            .manifest
            .price
            .rules
            .iter()
            .find(|rule| rule.measure == "calls")
            .expect("calls");
        assert_eq!(calls.rate, 0.05);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_failure_keeps_the_previous_snapshot() {
        let dir = temp_dir("listfail");
        let path = dir.join("catalog.json");
        let tmp = dir.join("catalog.json.tmp");
        let item = list_item("p", "/a", "A", "A.", per_call(0.01));
        let inspect = inspect_body(
            json!({"body": {"type": "object", "properties": {"q": {"type": "string"}}}}),
        );
        let now = || 1u64;
        let script: Scripted = RefCell::new(vec![
            (200, json!({"items": [item], "cursor": ""})),
            (200, inspect),
        ]);
        let fetch = fetch_from(&script);
        sync_into(
            &fetch,
            &now,
            "https://api.monid.ai",
            "k",
            path.to_str().unwrap(),
            tmp.to_str().unwrap(),
            0,
            10_000_000,
            200,
        )
        .expect("sync");
        let before = std::fs::read(&path).expect("snapshot");

        let script: Scripted = RefCell::new(vec![(500, json!({"code": 500, "message": "down"}))]);
        let fetch = fetch_from(&script);
        let error = sync_into(
            &fetch,
            &now,
            "https://api.monid.ai",
            "k",
            path.to_str().unwrap(),
            tmp.to_str().unwrap(),
            0,
            10_000_000,
            200,
        )
        .expect_err("list failure");
        assert_eq!(error.status, 500);
        let after = std::fs::read(&path).expect("snapshot");
        assert_eq!(before, after);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspect_failure_keeps_cached_schema_then_degrades_to_generic() {
        let dir = temp_dir("inspectfail");
        let path = dir.join("catalog.json");
        let tmp = dir.join("catalog.json.tmp");
        let item = list_item("p", "/a", "A", "A.", per_call(0.01));
        let item_changed = list_item("p", "/a", "A", "A.", per_call(0.02));
        let inspect = inspect_body(
            json!({"body": {"type": "object", "properties": {"q": {"type": "string"}}}}),
        );
        let now = || 1u64;
        let script: Scripted = RefCell::new(vec![
            (200, json!({"items": [item.clone()], "cursor": ""})),
            (200, inspect.clone()),
        ]);
        let fetch = fetch_from(&script);
        sync_into(
            &fetch,
            &now,
            "https://api.monid.ai",
            "k",
            path.to_str().unwrap(),
            tmp.to_str().unwrap(),
            0,
            10_000_000,
            200,
        )
        .expect("sync");

        // Changed fingerprint + failing inspect: cached schema is kept, retried next sync.
        let script: Scripted = RefCell::new(vec![
            (200, json!({"items": [item_changed.clone()], "cursor": ""})),
            (500, json!({"code": 500, "message": "boom"})),
        ]);
        let fetch = fetch_from(&script);
        let stats = sync_into(
            &fetch,
            &now,
            "https://api.monid.ai",
            "k",
            path.to_str().unwrap(),
            tmp.to_str().unwrap(),
            0,
            10_000_000,
            0,
        )
        .expect("sync with inspect failure");
        assert_eq!(stats.inspected, 1);
        assert_eq!(stats.hydrated, 1);
        let saved = std::fs::read_to_string(&path).expect("snapshot");
        let root: Value = serde_json::from_str(&saved).expect("json");
        assert_eq!(root["schema_cache"]["p|/a"]["failed"], true);
        let (_, entries) = parts_from_snapshot(&saved);
        assert!(entries[0].manifest.input_schema.contains("\"q\""));
        assert!(
            !entries[0]
                .manifest
                .tags
                .iter()
                .any(|tag| tag == "schema_unavailable")
        );

        // Next sync retries because the cache entry is marked failed.
        let script: Scripted = RefCell::new(vec![
            (200, json!({"items": [item_changed.clone()], "cursor": ""})),
            (
                200,
                inspect_body(
                    json!({"body": {"type": "object", "properties": {"q2": {"type": "string"}}}}),
                ),
            ),
        ]);
        let fetch = fetch_from(&script);
        let stats = sync_into(
            &fetch,
            &now,
            "https://api.monid.ai",
            "k",
            path.to_str().unwrap(),
            tmp.to_str().unwrap(),
            0,
            10_000_000,
            0,
        )
        .expect("retry");
        assert_eq!(stats.inspected, 1);
        let saved = std::fs::read_to_string(&path).expect("snapshot");
        let (_, entries) = parts_from_snapshot(&saved);
        assert!(entries[0].manifest.input_schema.contains("\"q2\""));

        // A fresh entry whose inspect fails: generic fallback + schema_unavailable.
        let dir2 = temp_dir("inspectfail2");
        let path2 = dir2.join("catalog.json");
        let tmp2 = dir2.join("catalog.json.tmp");
        let script: Scripted = RefCell::new(vec![
            (200, json!({"items": [item], "cursor": ""})),
            (502, json!({"code": 502, "message": "bad gateway"})),
        ]);
        let fetch = fetch_from(&script);
        let stats = sync_into(
            &fetch,
            &now,
            "https://api.monid.ai",
            "k",
            path2.to_str().unwrap(),
            tmp2.to_str().unwrap(),
            0,
            10_000_000,
            0,
        )
        .expect("degrade");
        assert_eq!(stats.hydrated, 0);
        let saved = std::fs::read_to_string(&path2).expect("snapshot");
        let (_, entries) = parts_from_snapshot(&saved);
        assert!(
            entries[0]
                .manifest
                .tags
                .iter()
                .any(|tag| tag == "schema_unavailable")
        );
        assert!(!entries[0].manifest.tags.is_empty());
        assert!(entries[0].manifest.tags.len() <= MAX_TAGS_HOST);
        let schema: Value = serde_json::from_str(&entries[0].manifest.input_schema).expect("json");
        assert!(
            schema["description"]
                .as_str()
                .expect("desc")
                .contains("p /a")
        );
        assert!(schema["properties"]["input"].is_object());
        let root: Value = serde_json::from_str(&saved).expect("json");
        assert_eq!(root["schema_cache"]["p|/a"]["failed"], true);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn oversized_schema_degrades_and_is_not_retried_until_fingerprint_changes() {
        let dir = temp_dir("oversized");
        let path = dir.join("catalog.json");
        let tmp = dir.join("catalog.json.tmp");
        let item = list_item("p", "/huge", "Huge", "Huge.", per_call(0.01));
        let mut properties = Map::new();
        for i in 0..900 {
            properties.insert(
                format!("field_{i:04}"),
                json!({"type": "string", "enum": [format!("value-{i:04}")]}),
            );
        }
        let huge = inspect_body(json!({"body": {"type": "object", "properties": properties}}));
        let now = || 1u64;
        let script: Scripted = RefCell::new(vec![
            (200, json!({"items": [item.clone()], "cursor": ""})),
            (200, huge),
        ]);
        let fetch = fetch_from(&script);
        let stats = sync_into(
            &fetch,
            &now,
            "https://api.monid.ai",
            "k",
            path.to_str().unwrap(),
            tmp.to_str().unwrap(),
            0,
            10_000_000,
            0,
        )
        .expect("sync");
        assert_eq!(stats.hydrated, 0);
        let saved = std::fs::read_to_string(&path).expect("snapshot");
        let root: Value = serde_json::from_str(&saved).expect("json");
        assert_eq!(root["schema_cache"]["p|/huge"]["unavailable"], true);
        assert_eq!(root["schema_cache"]["p|/huge"]["failed"], Value::Null);
        // Unchanged fingerprint: next sync with max_refresh 0 does not re-inspect.
        let script: Scripted = RefCell::new(vec![(200, json!({"items": [item], "cursor": ""}))]);
        let fetch = fetch_from(&script);
        let stats = sync_into(
            &fetch,
            &now,
            "https://api.monid.ai",
            "k",
            path.to_str().unwrap(),
            tmp.to_str().unwrap(),
            0,
            10_000_000,
            0,
        )
        .expect("cached unavailable");
        assert_eq!(stats.inspected, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_budget_stops_inspecting_and_next_sync_resumes_missing() {
        let dir = temp_dir("budget");
        let path = dir.join("catalog.json");
        let tmp = dir.join("catalog.json.tmp");
        let items: Vec<Value> = (0..4)
            .map(|i| list_item("p", &format!("/e{i}"), "E", "E.", per_call(0.01)))
            .collect();
        let inspect = inspect_body(
            json!({"body": {"type": "object", "properties": {"q": {"type": "string"}}}}),
        );
        let clock = std::cell::Cell::new(0u64);
        let now = || clock.get();
        // Each request costs the fake clock 1,000 ms; budget 2,500 ms allows the list
        // page plus two inspects (list completes, then inspecting stops at 3,000).
        let script: Scripted = RefCell::new(vec![
            (200, json!({"items": items.clone(), "cursor": ""})),
            (200, inspect.clone()),
            (200, inspect.clone()),
            (200, inspect.clone()),
            (200, inspect.clone()),
        ]);
        let fetch = |request: &host_api::HttpRequest| -> Result<host_api::HttpResponse, String> {
            clock.set(clock.get() + 1_000);
            let (status, body) = script.borrow_mut().remove(0);
            assert!(
                request.url.contains("/public/v1/endpoints") || request.url.contains("/v1/inspect")
            );
            Ok(response(status, body))
        };
        let stats = sync_into(
            &fetch,
            &now,
            "https://api.monid.ai",
            "k",
            path.to_str().unwrap(),
            tmp.to_str().unwrap(),
            0,
            2_500,
            0,
        )
        .expect("budgeted sync");
        assert_eq!(stats.entries, 4);
        assert_eq!(stats.inspected, 2);
        assert_eq!(stats.hydrated, 2);
        let saved = std::fs::read_to_string(&path).expect("snapshot");
        let root: Value = serde_json::from_str(&saved).expect("json");
        let unavailable = root["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter(|entry| entry.get("schema_unavailable").and_then(Value::as_bool) == Some(true))
            .count();
        assert_eq!(unavailable, 2);
        // Missing cache entries are not recorded in schema_cache, so the next sync
        // treats them as due.
        assert_eq!(root["schema_cache"].as_object().expect("cache").len(), 2);

        // Second sync with a fresh budget and only the two missing endpoints served.
        let mut second: Vec<(u16, Value)> = vec![(200, json!({"items": items, "cursor": ""}))];
        second.push((200, inspect.clone()));
        second.push((200, inspect));
        let script: Scripted = RefCell::new(second);
        let now2 = || 0u64;
        let fetch = fetch_from(&script);
        let stats = sync_into(
            &fetch,
            &now2,
            "https://api.monid.ai",
            "k",
            path.to_str().unwrap(),
            tmp.to_str().unwrap(),
            0,
            10_000_000,
            0,
        )
        .expect("resume");
        assert_eq!(stats.inspected, 2);
        assert_eq!(stats.hydrated, 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_validation_rejects_invalid_builds() {
        let schema = unavailable_schema("p", "/e");
        let ok_entry = SnapshotEntryOut {
            name: "monid_p_e".to_string(),
            provider: "p".to_string(),
            endpoint: "/e".to_string(),
            media: false,
            description: "d".to_string(),
            tags: vec!["monid".to_string(), "tools".to_string()],
            input_schema: schema.clone(),
            shape: Shape::Generic,
            unavailable: true,
            price: Value::Null,
            timeout_ms: None,
        };
        let mut cache = BTreeMap::new();
        cache.insert(
            cache_key("p", "/e"),
            CacheMeta {
                fingerprint: "f".to_string(),
                inspected_at_ms: 1,
                failed: false,
                unavailable: true,
            },
        );
        assert!(validate_snapshot(std::slice::from_ref(&ok_entry), &cache, &[]).is_ok());

        let mut duplicate = ok_entry.clone();
        duplicate.name = "monid_p_e".to_string();
        assert!(validate_snapshot(&[ok_entry.clone(), duplicate], &cache, &[]).is_err());

        let mut oversized = ok_entry.clone();
        oversized.input_schema = format!(
            "{{\"type\":\"object\",\"description\":\"{}\"}}",
            "x".repeat(MAX_SCHEMA_BYTES)
        );
        assert!(validate_snapshot(&[oversized], &cache, &[]).is_err());

        let mut too_many_tags = ok_entry.clone();
        too_many_tags.tags = (0..17).map(|i| format!("t{i}")).collect();
        assert!(validate_snapshot(&[too_many_tags], &cache, &[]).is_err());

        // Missing schema_cache key is allowed (a budget-limited first sync leaves entries
        // without cache metadata; they are due again next sync).
        assert!(validate_snapshot(std::slice::from_ref(&ok_entry), &BTreeMap::new(), &[]).is_ok());

        // Duplicate embedding model names.
        let model = json!({"declared_name": "m1", "price": {"currency": "USD", "rules": []}});
        assert!(
            validate_snapshot(
                std::slice::from_ref(&ok_entry),
                &cache,
                &[model.clone(), model]
            )
            .is_err()
        );
    }

    #[test]
    fn sync_without_key_is_a_noop_ok() {
        let report = sync_with_key(None, |_| panic!("keyless sync must not hit the network"))
            .expect("keyless sync is ok");
        assert!(report.message.is_none());
        let report =
            sync_with_key(Some("  "), |_| panic!("blank key is keyless")).expect("blank key is ok");
        assert!(report.message.is_none());
        let report = sync_with_key(Some(" key "), |key| {
            assert_eq!(key, "key");
            Ok(())
        })
        .expect("keyed sync");
        assert!(report.message.is_none());
    }

    #[test]
    fn cursor_pagination_dedups_by_name_and_errors_keep_the_snapshot() {
        let pages = RefCell::new(vec![
            Ok(response(
                200,
                json!({"items": [list_item("p", "/a", "A", "A.", per_call(0.01))], "cursor": "page 2"}),
            )),
            Ok(response(
                200,
                json!({"items": [list_item("p", "/b", "B", "B.", per_call(0.01))], "cursor": ""}),
            )),
        ]);
        let requests = RefCell::new(Vec::new());
        let fetch = |request: &host_api::HttpRequest| {
            requests.borrow_mut().push(request.clone());
            pages.borrow_mut().remove(0)
        };
        let items = collect_items_with(&fetch, "https://api.monid.ai", "secret").expect("collect");
        assert_eq!(items.len(), 2);
        let requests = requests.borrow();
        assert_eq!(
            requests[0].url,
            "https://api.monid.ai/public/v1/endpoints?limit=50"
        );
        assert_eq!(
            requests[1].url,
            "https://api.monid.ai/public/v1/endpoints?limit=50&cursor=page%202"
        );

        assert_eq!(
            page_from_response(&json!({"data": []}))
                .expect_err("items")
                .status,
            502
        );
        let fetch = |_: &host_api::HttpRequest| Err("dns failed".to_string());
        let error = fetch_page_with(&fetch, "https://x", "k", None).unwrap_err();
        assert_eq!(error.status, 502);
        assert!(error.message.contains("dns failed"));
        let fetch = |_: &host_api::HttpRequest| {
            Ok(host_api::HttpResponse {
                status: 200,
                headers: vec![],
                body: b"not json".to_vec(),
            })
        };
        assert_eq!(
            fetch_page_with(&fetch, "https://x", "k", None)
                .unwrap_err()
                .status,
            502
        );
        let fetch = |_: &host_api::HttpRequest| {
            Ok(host_api::HttpResponse {
                status: 429,
                headers: vec![("retry-after".to_string(), "0".to_string())],
                body: b"{}".to_vec(),
            })
        };
        assert_eq!(
            fetch_page_with(&fetch, "https://x", "k", Some("c"))
                .unwrap_err()
                .status,
            429
        );

        // Repeated cursor ends pagination; a never-ending cursor stops at MAX_PAGES.
        let calls = std::cell::Cell::new(0);
        let fetch = |_: &host_api::HttpRequest| {
            calls.set(calls.get() + 1);
            Ok(response(
                200,
                json!({"items": [list_item("p", "/1", "N", "D", per_call(0.01))], "cursor": "same"}),
            ))
        };
        let items = collect_items_with(&fetch, "https://x", "k").expect("collect");
        assert_eq!(calls.get(), 2);
        assert_eq!(items.len(), 2);
        let calls = std::cell::Cell::new(0u64);
        let fetch = |_: &host_api::HttpRequest| {
            let next = calls.get() + 1;
            calls.set(next);
            Ok(response(
                200,
                json!({"items": [list_item("p", "/1", "N", "D", per_call(0.01))], "cursor": format!("c{next}")}),
            ))
        };
        let items = collect_items_with(&fetch, "https://x", "k").expect("collect");
        assert_eq!(calls.get(), MAX_PAGES as u64);
        assert_eq!(items.len(), MAX_PAGES);
    }
}
