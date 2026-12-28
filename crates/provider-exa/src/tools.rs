//! Opaque `tool` entries on the Exa search API.
//!
//! Six entries, kind `tool`: `exa_search` (POST /search), `exa_answer` (POST /answer),
//! `exa_contents` (POST /contents), `exa_find_similar` (POST /findSimilar),
//! `exa_agent_run` (POST /agent/runs; polls the run until terminal within `wait_ms`, else
//! returns it pending) and `exa_agent_run_get` (GET /agent/runs/{id}). Request
//! `atomic-router.opaque.request/v1` `{arguments}`; response
//! `atomic-router.opaque.response/v1` with Exa's JSON as a text content block,
//! `measures.calls = 1` and `measures.usd` from the response's `costDollars.total`. Exa
//! error bodies `{requestId, error, tag}` map to `provider-error {status, code, message}`
//! with the tag lowercased as the code (`INVALID_API_KEY` → `invalid_api_key`).

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Map, Value, json};

use crate::{
    CallResult, Clock, Invocation, OPAQUE_REQUEST_SCHEMA, OPAQUE_RESPONSE_SCHEMA, ProviderError,
    Transport, json_bytes, parse_envelope, parse_json_body, percent_encode, price_rules,
    provider_error, request_headers, text_block, truncate,
};

/// Default poll window for `exa_agent_run`: inside the host `tool_run_ms` deadline (60 s).
pub(crate) const TOOL_POLL_BUDGET_MS: u64 = 55_000;
/// Poll backoff 2 s → 10 s (×1.5, capped).
const POLL_START_MS: u64 = 2_000;
const POLL_MAX_MS: u64 = 10_000;
const MAX_NUM_RESULTS: i64 = 100;
const MAX_CONTENT_ITEMS: usize = 100;
const MAX_CHARACTERS: i64 = 1_000_000;
const SEARCH_TYPES: &[&str] = &["auto", "lite", "deep-lite", "deep"];
const CATEGORIES: &[&str] = &[
    "company",
    "publication",
    "news",
    "personal site",
    "financial report",
    "people",
];
const ANSWER_MODELS: &[&str] = &["exa", "exa-pro", "exa-research", "exa-fast"];
const EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "auto", "ultra"];
const VERBOSITIES: &[&str] = &["compact", "standard", "full"];

// ---------------------------------------------------------------------------------------
// Schemas
// ---------------------------------------------------------------------------------------

const SEARCH_INPUT: &str = r###"{
  "type": "object",
  "properties": {
    "query": {"type": "string", "minLength": 1, "description": "Natural-language search query: describe the ideal page, not keywords."},
    "type": {"type": "string", "enum": ["auto", "lite", "deep-lite", "deep"], "default": "auto", "description": "Search mode: auto (balanced, default), lite (cheap low-latency; only query, num_results, domains, dates, category, moderation and text/highlights contents), deep-lite (lightweight synthesized research), deep (multi-step research with synthesis, $12-15/1k)."},
    "num_results": {"type": "integer", "minimum": 1, "maximum": 100, "default": 10, "description": "Number of results (default 10; results above 10 are billed extra)."},
    "include_domains": {"type": "array", "items": {"type": "string"}, "description": "Only results from these domains or domain paths (example.com, example.com/docs, *.example.com)."},
    "exclude_domains": {"type": "array", "items": {"type": "string"}, "description": "Drop results from these domains or domain paths."},
    "start_published_date": {"type": "string", "description": "ISO 8601 date or date-time; only pages published after it."},
    "end_published_date": {"type": "string", "description": "ISO 8601 date or date-time; only pages published before it."},
    "category": {"type": "string", "enum": ["company", "publication", "news", "personal site", "financial report", "people"], "description": "Focus results on one kind of page (legacy; prefer describing the page in the query)."},
    "text": {"anyOf": [{"type": "boolean"}, {"type": "object", "properties": {"max_characters": {"type": "integer", "minimum": 1, "maximum": 1000000}, "verbosity": {"type": "string", "enum": ["compact", "standard", "full"]}}, "additionalProperties": false}], "description": "Return page text for each result: true, or {max_characters, verbosity}."},
    "highlights": {"anyOf": [{"type": "boolean"}, {"type": "object", "properties": {"query": {"type": "string"}, "max_characters": {"type": "integer", "minimum": 1, "maximum": 1000000}}, "additionalProperties": false}], "description": "Return query-relevant excerpts for each result: true, or {query, max_characters}. Cheaper than text."},
    "summary": {"anyOf": [{"type": "boolean"}, {"type": "object", "properties": {"query": {"type": "string"}, "schema": {"type": "object"}}, "additionalProperties": false}], "description": "Return an LLM-written summary per page: true, or {query, schema} (billed $1/1k pages)."},
    "max_age_hours": {"type": "integer", "minimum": -1, "maximum": 720, "description": "Freshness of page contents: 0 fetches live (within 60 s), -1 uses the cache only, up to 720 hours; default cache of any age."},
    "moderation": {"type": "boolean", "description": "Filter unsafe content from results."},
    "additional_queries": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 10, "description": "Extra query variations for deep search types."},
    "objective": {"type": "string", "description": "Goal for this search turn: which documents should rank first, which to exclude, what facts or figures to pull."},
    "system_prompt": {"type": "string", "description": "Extra instructions guiding output or agent behavior."}
  },
  "required": ["query"],
  "additionalProperties": false
}"###;

const ANSWER_INPUT: &str = r###"{
  "type": "object",
  "properties": {
    "query": {"type": "string", "minLength": 1, "description": "Natural-language question or instructions."},
    "model": {"type": "string", "enum": ["exa", "exa-pro", "exa-research", "exa-fast"], "default": "exa", "description": "Answer model (default exa)."},
    "text": {"type": "boolean", "description": "Include full source text in each citation."},
    "system_prompt": {"type": "string", "description": "Additional instructions guiding the answer, sources or constraints."},
    "output_schema": {"type": "object", "description": "JSON Schema (draft-07) for a structured answer object instead of a string."}
  },
  "required": ["query"],
  "additionalProperties": false
}"###;

const CONTENTS_INPUT: &str = r###"{
  "type": "object",
  "properties": {
    "urls": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 100, "description": "URLs to read (1-100), including PDFs."},
    "ids": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 100, "description": "Document ids from an exa_search/exa_find_similar result (1-100)."},
    "text": {"anyOf": [{"type": "boolean"}, {"type": "object", "properties": {"max_characters": {"type": "integer", "minimum": 1, "maximum": 1000000}, "verbosity": {"type": "string", "enum": ["compact", "standard", "full"]}}, "additionalProperties": false}], "description": "Return page text: true, or {max_characters, verbosity}."},
    "highlights": {"anyOf": [{"type": "boolean"}, {"type": "object", "properties": {"query": {"type": "string"}, "max_characters": {"type": "integer", "minimum": 1, "maximum": 1000000}}, "additionalProperties": false}], "description": "Return query-relevant excerpts: true, or {query, max_characters}."},
    "summary": {"anyOf": [{"type": "boolean"}, {"type": "object", "properties": {"query": {"type": "string"}, "schema": {"type": "object"}}, "additionalProperties": false}], "description": "Return an LLM-written summary: true, or {query, schema}."},
    "max_age_hours": {"type": "integer", "minimum": -1, "maximum": 720, "description": "Freshness: 0 fetches live (within 60 s), -1 uses the cache only, up to 720 hours; default cache of any age."}
  },
  "anyOf": [{"required": ["urls"]}, {"required": ["ids"]}],
  "additionalProperties": false
}"###;

const FIND_SIMILAR_INPUT: &str = r###"{
  "type": "object",
  "properties": {
    "url": {"type": "string", "minLength": 3, "description": "The URL to find similar pages for."},
    "num_results": {"type": "integer", "minimum": 1, "maximum": 100, "default": 10, "description": "Number of results (default 10)."},
    "include_domains": {"type": "array", "items": {"type": "string"}, "description": "Only results from these domains or domain paths."},
    "exclude_domains": {"type": "array", "items": {"type": "string"}, "description": "Drop results from these domains or domain paths."},
    "start_published_date": {"type": "string", "description": "ISO 8601 date or date-time; only pages published after it."},
    "end_published_date": {"type": "string", "description": "ISO 8601 date or date-time; only pages published before it."},
    "category": {"type": "string", "enum": ["company", "publication", "news", "personal site", "financial report", "people"], "description": "Focus results on one kind of page."},
    "exclude_source_domain": {"type": "boolean", "description": "Exclude results from the source URL's own domain."},
    "text": {"anyOf": [{"type": "boolean"}, {"type": "object", "properties": {"max_characters": {"type": "integer", "minimum": 1, "maximum": 1000000}, "verbosity": {"type": "string", "enum": ["compact", "standard", "full"]}}, "additionalProperties": false}], "description": "Return page text for each result: true, or {max_characters, verbosity}."},
    "highlights": {"anyOf": [{"type": "boolean"}, {"type": "object", "properties": {"query": {"type": "string"}, "max_characters": {"type": "integer", "minimum": 1, "maximum": 1000000}}, "additionalProperties": false}], "description": "Return query-relevant excerpts: true, or {query, max_characters}."},
    "summary": {"anyOf": [{"type": "boolean"}, {"type": "object", "properties": {"query": {"type": "string"}, "schema": {"type": "object"}}, "additionalProperties": false}], "description": "Return an LLM-written summary per page: true, or {query, schema}."}
  },
  "required": ["url"],
  "additionalProperties": false
}"###;

const AGENT_RUN_INPUT: &str = r###"{
  "type": "object",
  "properties": {
    "query": {"type": "string", "minLength": 1, "description": "Natural-language question or instructions for the research run."},
    "effort": {"type": "string", "enum": ["minimal", "low", "medium", "high", "xhigh", "auto", "ultra"], "default": "auto", "description": "Cost and reasoning effort: minimal $0.012, low $0.025, medium $0.10, high $0.50, xhigh $1.00; auto (metered, $5 cap) or ultra (metered, $20 cap)."},
    "output_schema": {"type": "object", "description": "JSON Schema for validated structured output in output.structured."},
    "system_prompt": {"type": "string", "description": "Additional instructions guiding the run."},
    "previous_run_id": {"type": "string", "description": "Completed run id to continue from."},
    "input": {"type": "object", "properties": {"data": {"type": "array", "items": {"type": "object"}}, "exclusion": {"type": "array", "items": {"type": "object"}}}, "additionalProperties": false, "description": "Records to process (data) and records or entities to exclude (exclusion)."},
    "max_cost_dollars": {"type": "number", "minimum": 1, "maximum": 100, "description": "budget.maxCostDollars: cap the total run cost ($1-$100)."},
    "browse": {"type": "boolean", "description": "Let the Agent use a cloud browser when search and page contents cannot answer (auto/ultra only)."},
    "wait_ms": {"type": "integer", "minimum": 0, "maximum": 55000, "default": 55000, "description": "How long to poll for completion before returning the pending run (default and max 55000; 0 returns immediately)."}
  },
  "required": ["query"],
  "additionalProperties": false
}"###;

const AGENT_RUN_GET_INPUT: &str = r###"{
  "type": "object",
  "properties": {
    "run_id": {"type": "string", "minLength": 1, "description": "Agent run id returned by exa_agent_run (agent_run_...)."}
  },
  "required": ["run_id"],
  "additionalProperties": false
}"###;

const SEARCH_ARGS: &[&str] = &[
    "query",
    "type",
    "num_results",
    "include_domains",
    "exclude_domains",
    "start_published_date",
    "end_published_date",
    "category",
    "text",
    "highlights",
    "summary",
    "max_age_hours",
    "moderation",
    "additional_queries",
    "objective",
    "system_prompt",
];
const ANSWER_ARGS: &[&str] = &["query", "model", "text", "system_prompt", "output_schema"];
const CONTENTS_ARGS: &[&str] = &[
    "urls",
    "ids",
    "text",
    "highlights",
    "summary",
    "max_age_hours",
];
const FIND_SIMILAR_ARGS: &[&str] = &[
    "url",
    "num_results",
    "include_domains",
    "exclude_domains",
    "start_published_date",
    "end_published_date",
    "category",
    "exclude_source_domain",
    "text",
    "highlights",
    "summary",
];
const AGENT_RUN_ARGS: &[&str] = &[
    "query",
    "effort",
    "output_schema",
    "system_prompt",
    "previous_run_id",
    "input",
    "max_cost_dollars",
    "browse",
    "wait_ms",
];
const AGENT_RUN_GET_ARGS: &[&str] = &["run_id"];

struct EntrySpec {
    name: &'static str,
    description: &'static str,
    tags: &'static [&'static str],
    input_schema: &'static str,
}

const ENTRY_SPECS: &[EntrySpec] = &[
    EntrySpec {
        name: "exa_search",
        description: "Search the web with Exa's neural search (POST /search): ranked results (title, url, publishedDate, author, plus highlights/summary/text when requested). Default type auto; lite is cheaper and faster, deep-lite/deep do multi-step synthesized research. Filters: include_domains/exclude_domains, start_published_date/end_published_date, category, num_results, moderation. Bills per request plus extra results above 10 and summaries; reports measures.usd from costDollars.total.",
        tags: &["exa", "search", "web"],
        input_schema: SEARCH_INPUT,
    },
    EntrySpec {
        name: "exa_answer",
        description: "Ask a question and get an Exa LLM answer with citations (POST /answer): returns {answer, citations[{title, url, publishedDate, author}], costDollars}. Use when one cited answer is needed instead of a list of links; model exa (default) / exa-pro / exa-research / exa-fast, text:true for full source text, output_schema for a structured answer. $5 / 1k requests, reported as measures.usd.",
        tags: &["exa", "answer", "search"],
        input_schema: ANSWER_INPUT,
    },
    EntrySpec {
        name: "exa_contents",
        description: "Extract text, highlights or summaries from known URLs or search result ids (POST /contents): send urls (1-100) or ids, plus text/highlights/summary options; per-URL failures come back in statuses. Returns results with the requested content and costDollars. $1 / 1k pages per content type, reported as measures.usd.",
        tags: &["exa", "contents", "web"],
        input_schema: CONTENTS_INPUT,
    },
    EntrySpec {
        name: "exa_find_similar",
        description: "Find pages similar to a URL (POST /findSimilar; deprecated upstream — prefer exa_search with a query describing the source). Options: num_results, exclude_source_domain, include_domains/exclude_domains, dates, category, text/highlights/summary. Reports measures.usd.",
        tags: &["exa", "search", "similar"],
        input_schema: FIND_SIMILAR_INPUT,
    },
    EntrySpec {
        name: "exa_agent_run",
        description: "Start an asynchronous Exa Agent run for multi-step research, list building or enrichment (POST /agent/runs) and poll it up to wait_ms (default and max 55000): a terminal run returns output {text, structured, grounding}; a pending run returns the run object with status and id — call exa_agent_run_get. effort: minimal $0.012, low $0.025, medium $0.10, high $0.50, xhigh $1.00, auto (metered, $5 cap) or ultra (metered, $20 cap); output_schema for structured output; max_cost_dollars / browse / input / previous_run_id. Reports measures.usd from costDollars.total when terminal.",
        tags: &["exa", "agent", "research"],
        input_schema: AGENT_RUN_INPUT,
    },
    EntrySpec {
        name: "exa_agent_run_get",
        description: "Get an Exa Agent run by run_id (GET /agent/runs/{id}), including output, usage and cost when terminal. Poll a run returned pending by exa_agent_run; pending reads report measures.calls = 1 with no usd, the first read that observes a terminal run reports measures.usd from costDollars.total.",
        tags: &["exa", "agent", "research"],
        input_schema: AGENT_RUN_GET_INPUT,
    },
];

pub(super) fn entries() -> Vec<Entry> {
    ENTRY_SPECS
        .iter()
        .map(|spec| Entry {
            kind: EntryKind::Tool,
            manifest: Manifest {
                name: spec.name.to_string(),
                description: spec.description.to_string(),
                input_schema: spec.input_schema.to_string(),
                output_schema: None,
                tags: spec.tags.iter().map(|tag| (*tag).to_string()).collect(),
                // Actual cost is reported as `measures.usd`; a zero `calls` rule gives a
                // finite `sort_price` of 0 for tool entries (aimlapi/monid/hirebase pattern).
                price: price_rules(&[("calls", 0.0, 1.0), ("usd", 1.0, 1.0)]),
                timeout_ms: None,
            },
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------------------

#[derive(Debug)]
struct Outcome {
    content: Vec<Value>,
    is_error: bool,
    usd: Option<f64>,
}

impl Outcome {
    fn ok(content: Vec<Value>, usd: Option<f64>) -> Outcome {
        Outcome {
            content,
            is_error: false,
            usd,
        }
    }
}

pub(super) async fn opaque_with<T: Transport, C: Clock>(
    transport: &mut T,
    clock: &C,
    call: &Invocation,
    api_key: &str,
    base_url: &str,
) -> Result<CallResult, ProviderError> {
    let (args, entry) = opaque_call(call)?;
    let outcome = match entry.as_str() {
        "exa_search" => simple_outcome(transport, search_request(&args, api_key, base_url)?)?,
        "exa_answer" => simple_outcome(transport, answer_request(&args, api_key, base_url)?)?,
        "exa_contents" => simple_outcome(transport, contents_request(&args, api_key, base_url)?)?,
        "exa_find_similar" => {
            simple_outcome(transport, find_similar_request(&args, api_key, base_url)?)?
        }
        "exa_agent_run" => agent_run(transport, clock, &args, api_key, base_url).await?,
        "exa_agent_run_get" => {
            let request = agent_run_get_request(&args, api_key, base_url)?;
            let response = transport.fetch(request)?;
            read_outcome(success_json(&response)?)
        }
        other => {
            return Err(provider_error(
                400,
                "invalid_request",
                format!("unknown opaque entry `{other}`"),
            ));
        }
    };
    Ok(CallResult::Complete(opaque_bytes(&outcome)?))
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
        .ok_or_else(|| provider_error(400, "invalid_request", "opaque invocation has no entry"))?;
    if !ENTRY_SPECS.iter().any(|spec| spec.name == entry) {
        return Err(provider_error(
            400,
            "invalid_request",
            format!("unknown opaque entry `{entry}`"),
        ));
    }
    Ok((args, entry.to_string()))
}

fn opaque_bytes(outcome: &Outcome) -> Result<Vec<u8>, ProviderError> {
    let mut measures = Map::new();
    measures.insert("calls".to_string(), json!(1));
    if let Some(usd) = outcome.usd.filter(|usd| usd.is_finite() && *usd >= 0.0) {
        measures.insert("usd".to_string(), json!(round_usd(usd)));
    }
    let out = json!({
        "schema": OPAQUE_RESPONSE_SCHEMA,
        "content": outcome.content,
        "is_error": outcome.is_error,
        "usage": {"measures": Value::Object(measures)},
    });
    json_bytes(&out)
}

fn round_usd(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

fn simple_outcome<T: Transport>(
    transport: &mut T,
    request: host_api::HttpRequest,
) -> Result<Outcome, ProviderError> {
    let response = transport.fetch(request)?;
    let value = success_json(&response)?;
    Ok(Outcome::ok(vec![text_block(&value)], cost_usd(&value)))
}

/// `costDollars.total` from an Exa response, when present and finite.
fn cost_usd(value: &Value) -> Option<f64> {
    value
        .get("costDollars")
        .and_then(|cost| cost.get("total"))
        .and_then(Value::as_f64)
        .filter(|usd| usd.is_finite() && *usd >= 0.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunState {
    Pending,
    Completed,
    Failed,
}

fn run_state(value: &Value) -> RunState {
    match value.get("status").and_then(Value::as_str) {
        Some("completed") => RunState::Completed,
        Some("failed" | "cancelled") => RunState::Failed,
        _ => RunState::Pending,
    }
}

/// A terminal run observed by `exa_agent_run` (create response or poll).
fn run_outcome(value: Value) -> Outcome {
    let is_error = run_state(&value) == RunState::Failed;
    let usd = cost_usd(&value);
    Outcome {
        content: vec![text_block(&value)],
        is_error,
        usd,
    }
}

/// A read of an existing run (`exa_agent_run_get`): pending runs report `measures.calls = 1`
/// only; the call that first observes a terminal run reports `measures.usd` from
/// `costDollars.total` — a run returned pending by `exa_agent_run` therefore reports its
/// USD on `exa_agent_run_get`.
fn read_outcome(value: Value) -> Outcome {
    let state = run_state(&value);
    let usd = if state == RunState::Pending {
        None
    } else {
        cost_usd(&value)
    };
    Outcome {
        content: vec![text_block(&value)],
        is_error: state == RunState::Failed,
        usd,
    }
}

fn pending_outcome(value: Value) -> Outcome {
    Outcome {
        content: vec![text_block(&value)],
        is_error: false,
        usd: None,
    }
}

fn next_delay(delay: u64, cap: u64) -> u64 {
    (delay.saturating_mul(3) / 2).min(cap)
}

pub(crate) async fn sleep_ms(ms: u64) {
    atomic_router_provider_sdk::wasi::clocks::monotonic_clock::wait_for(
        ms.saturating_mul(1_000_000),
    )
    .await;
}

async fn agent_run<T: Transport, C: Clock>(
    transport: &mut T,
    clock: &C,
    args: &Map<String, Value>,
    api_key: &str,
    base_url: &str,
) -> Result<Outcome, ProviderError> {
    let (request, wait_ms) = agent_run_request(args, api_key, base_url)?;
    let started = clock.now_ms();
    let response = transport.fetch(request)?;
    let mut last = success_json(&response)?;
    if run_state(&last) != RunState::Pending {
        return Ok(run_outcome(last));
    }
    let run_id = last
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_default();
    if run_id.is_empty() {
        return Err(provider_error(
            502,
            "upstream_error",
            "Exa agent run response has no id",
        ));
    }
    let mut delay = POLL_START_MS;
    loop {
        let elapsed = clock.now_ms().saturating_sub(started);
        if elapsed >= wait_ms {
            return Ok(pending_outcome(last));
        }
        sleep_ms(delay.min(wait_ms - elapsed)).await;
        let poll = get_request(
            base_url,
            &format!("/agent/runs/{}", percent_encode(&run_id)),
            api_key,
        );
        let response = transport.fetch(poll)?;
        last = success_json(&response)?;
        if run_state(&last) != RunState::Pending {
            return Ok(run_outcome(last));
        }
        delay = next_delay(delay, POLL_MAX_MS);
    }
}

// ---------------------------------------------------------------------------------------
// Upstream errors
// ---------------------------------------------------------------------------------------

fn success_json(response: &host_api::HttpResponse) -> Result<Value, ProviderError> {
    if (200..300).contains(&response.status) {
        parse_json_body(&response.body)
    } else {
        Err(upstream_http_error(response.status, &response.body))
    }
}

/// Exa's error envelope is `{requestId, error, tag}`; the tag lowercased is the provider
/// error code, the HTTP status is preserved.
fn upstream_http_error(status: u16, body: &[u8]) -> ProviderError {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    let tag = parsed
        .as_ref()
        .and_then(|value| value.get("tag"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|tag| !tag.is_empty());
    let message = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(str::to_string);
    let code = match tag {
        Some(tag) => tag.to_ascii_lowercase(),
        None => default_error_code(status).to_string(),
    };
    let message = match message {
        Some(message) => message,
        None => {
            let text = String::from_utf8_lossy(body);
            let text = text.trim();
            if text.is_empty() {
                format!("Exa API error (HTTP {status})")
            } else {
                truncate(text, 512)
            }
        }
    };
    provider_error(status, &code, message)
}

fn default_error_code(status: u16) -> &'static str {
    match status {
        400 => "bad_request",
        401 => "unauthorized",
        402 => "payment_required",
        403 => "forbidden",
        404 => "not_found",
        409 => "conflict",
        422 => "validation_error",
        429 => "rate_limited",
        500..=599 => "upstream_error",
        _ => "upstream_error",
    }
}

// ---------------------------------------------------------------------------------------
// Argument validation
// ---------------------------------------------------------------------------------------

fn reject_unknown(
    args: &Map<String, Value>,
    allowed: &[&str],
    entry: &str,
) -> Result<(), ProviderError> {
    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(provider_error(
                400,
                "invalid_request",
                format!(
                    "{entry}: unknown argument `{key}` (allowed: {})",
                    allowed.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

fn string_arg<'a>(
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

fn required_string<'a>(
    args: &'a Map<String, Value>,
    key: &str,
    entry: &str,
) -> Result<&'a str, ProviderError> {
    string_arg(args, key, entry)?
        .ok_or_else(|| provider_error(400, "invalid_request", format!("{entry} requires `{key}`")))
}

fn as_integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().or_else(|| {
            let value = number.as_f64()?;
            (value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64)
                .then_some(value as i64)
        }),
        _ => None,
    }
}

fn checked_integer(
    value: &Value,
    label: &str,
    min: i64,
    max: Option<i64>,
) -> Result<i64, ProviderError> {
    let Some(number) = as_integer(value) else {
        return Err(provider_error(
            400,
            "invalid_request",
            format!("{label} must be an integer"),
        ));
    };
    if number < min || max.is_some_and(|max| number > max) {
        let range = match max {
            Some(max) => format!("between {min} and {max}"),
            None => format!("at least {min}"),
        };
        return Err(provider_error(
            400,
            "invalid_request",
            format!("{label} must be {range}"),
        ));
    }
    Ok(number)
}

fn optional_integer(
    args: &Map<String, Value>,
    key: &str,
    entry: &str,
    min: i64,
    max: Option<i64>,
) -> Result<Option<i64>, ProviderError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => checked_integer(value, &format!("{entry} `{key}`"), min, max).map(Some),
    }
}

fn optional_number(
    args: &Map<String, Value>,
    key: &str,
    entry: &str,
) -> Result<Option<f64>, ProviderError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => match number.as_f64() {
            Some(value) if value.is_finite() => Ok(Some(value)),
            _ => Err(provider_error(
                400,
                "invalid_request",
                format!("{entry} `{key}` must be a finite number"),
            )),
        },
        Some(_) => Err(provider_error(
            400,
            "invalid_request",
            format!("{entry} `{key}` must be a number"),
        )),
    }
}

fn optional_bool(
    args: &Map<String, Value>,
    key: &str,
    entry: &str,
) -> Result<Option<bool>, ProviderError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(provider_error(
            400,
            "invalid_request",
            format!("{entry} `{key}` must be a boolean"),
        )),
    }
}

fn optional_string_array(
    args: &Map<String, Value>,
    key: &str,
    entry: &str,
) -> Result<Option<Vec<String>>, ProviderError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let text = item
                    .as_str()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| {
                        provider_error(
                            400,
                            "invalid_request",
                            format!("{entry} `{key}` must be an array of non-empty strings"),
                        )
                    })?;
                out.push(text.to_string());
            }
            Ok(Some(out))
        }
        Some(_) => Err(provider_error(
            400,
            "invalid_request",
            format!("{entry} `{key}` must be an array of strings"),
        )),
    }
}

fn optional_string_enum<'a>(
    args: &'a Map<String, Value>,
    key: &str,
    entry: &str,
    allowed: &[&str],
) -> Result<Option<&'a str>, ProviderError> {
    let Some(value) = string_arg(args, key, entry)? else {
        return Ok(None);
    };
    if !allowed.contains(&value) {
        return Err(provider_error(
            400,
            "invalid_request",
            format!("{entry} `{key}` must be one of {}", allowed.join(", ")),
        ));
    }
    Ok(Some(value))
}

fn optional_object<'a>(
    args: &'a Map<String, Value>,
    key: &str,
    entry: &str,
) -> Result<Option<&'a Map<String, Value>>, ProviderError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(object)) => Ok(Some(object)),
        Some(_) => Err(provider_error(
            400,
            "invalid_request",
            format!("{entry} `{key}` must be a JSON object"),
        )),
    }
}

// ---------------------------------------------------------------------------------------
// Contents options (`text`, `highlights`, `summary`, `maxAgeHours`)
// ---------------------------------------------------------------------------------------

fn text_option(value: &Value, entry: &str) -> Result<Value, ProviderError> {
    match value {
        Value::Bool(flag) => Ok(Value::Bool(*flag)),
        Value::Object(object) => {
            let label = format!("{entry} `text`");
            reject_unknown(object, &["max_characters", "verbosity"], &label)?;
            let mut out = Map::new();
            if let Some(value) = object.get("max_characters") {
                let max = checked_integer(
                    value,
                    &format!("{label}.max_characters"),
                    1,
                    Some(MAX_CHARACTERS),
                )?;
                out.insert("maxCharacters".to_string(), json!(max));
            }
            if let Some(value) = object.get("verbosity") {
                let verbosity = value
                    .as_str()
                    .filter(|verbosity| VERBOSITIES.contains(verbosity))
                    .ok_or_else(|| {
                        provider_error(
                            400,
                            "invalid_request",
                            format!(
                                "{label}.verbosity must be one of {}",
                                VERBOSITIES.join(", ")
                            ),
                        )
                    })?;
                out.insert("verbosity".to_string(), json!(verbosity));
            }
            Ok(Value::Object(out))
        }
        _ => Err(provider_error(
            400,
            "invalid_request",
            format!("{entry} `text` must be a boolean or an object"),
        )),
    }
}

fn highlights_option(value: &Value, entry: &str) -> Result<Value, ProviderError> {
    match value {
        Value::Bool(flag) => Ok(Value::Bool(*flag)),
        Value::Object(object) => {
            let label = format!("{entry} `highlights`");
            reject_unknown(object, &["query", "max_characters"], &label)?;
            let mut out = Map::new();
            if let Some(query) = object.get("query") {
                let query = query
                    .as_str()
                    .map(str::trim)
                    .filter(|query| !query.is_empty())
                    .ok_or_else(|| {
                        provider_error(
                            400,
                            "invalid_request",
                            format!("{label}.query must be a non-empty string"),
                        )
                    })?;
                out.insert("query".to_string(), json!(query));
            }
            if let Some(value) = object.get("max_characters") {
                let max = checked_integer(
                    value,
                    &format!("{label}.max_characters"),
                    1,
                    Some(MAX_CHARACTERS),
                )?;
                out.insert("maxCharacters".to_string(), json!(max));
            }
            Ok(Value::Object(out))
        }
        _ => Err(provider_error(
            400,
            "invalid_request",
            format!("{entry} `highlights` must be a boolean or an object"),
        )),
    }
}

fn summary_option(value: &Value, entry: &str) -> Result<Value, ProviderError> {
    match value {
        Value::Bool(flag) => Ok(Value::Bool(*flag)),
        Value::Object(object) => {
            let label = format!("{entry} `summary`");
            reject_unknown(object, &["query", "schema"], &label)?;
            let mut out = Map::new();
            if let Some(query) = object.get("query") {
                let query = query
                    .as_str()
                    .map(str::trim)
                    .filter(|query| !query.is_empty())
                    .ok_or_else(|| {
                        provider_error(
                            400,
                            "invalid_request",
                            format!("{label}.query must be a non-empty string"),
                        )
                    })?;
                out.insert("query".to_string(), json!(query));
            }
            if let Some(schema) = object.get("schema") {
                if !schema.is_object() {
                    return Err(provider_error(
                        400,
                        "invalid_request",
                        format!("{label}.schema must be a JSON Schema object"),
                    ));
                }
                out.insert("schema".to_string(), schema.clone());
            }
            Ok(Value::Object(out))
        }
        _ => Err(provider_error(
            400,
            "invalid_request",
            format!("{entry} `summary` must be a boolean or an object"),
        )),
    }
}

/// The Exa `contents` object from the `text` / `highlights` / `summary` / `max_age_hours`
/// arguments (camelCased). `/contents` takes these fields at the top level, so callers
/// either nest the map under `contents` or merge its entries into the body.
fn contents_options(
    args: &Map<String, Value>,
    entry: &str,
) -> Result<Map<String, Value>, ProviderError> {
    let mut contents = Map::new();
    if let Some(value) = args.get("text") {
        contents.insert("text".to_string(), text_option(value, entry)?);
    }
    if let Some(value) = args.get("highlights") {
        contents.insert("highlights".to_string(), highlights_option(value, entry)?);
    }
    if let Some(value) = args.get("summary") {
        contents.insert("summary".to_string(), summary_option(value, entry)?);
    }
    if let Some(hours) = optional_integer(args, "max_age_hours", entry, -1, Some(720))? {
        contents.insert("maxAgeHours".to_string(), json!(hours));
    }
    Ok(contents)
}

/// `numResults`, domain and date filters plus `category` (shared by /search and
/// /findSimilar).
fn search_filters(
    body: &mut Map<String, Value>,
    args: &Map<String, Value>,
    entry: &str,
) -> Result<(), ProviderError> {
    if let Some(num) = optional_integer(args, "num_results", entry, 1, Some(MAX_NUM_RESULTS))? {
        body.insert("numResults".to_string(), json!(num));
    }
    if let Some(domains) = optional_string_array(args, "include_domains", entry)? {
        body.insert("includeDomains".to_string(), json!(domains));
    }
    if let Some(domains) = optional_string_array(args, "exclude_domains", entry)? {
        body.insert("excludeDomains".to_string(), json!(domains));
    }
    if let Some(date) = string_arg(args, "start_published_date", entry)? {
        body.insert("startPublishedDate".to_string(), json!(date));
    }
    if let Some(date) = string_arg(args, "end_published_date", entry)? {
        body.insert("endPublishedDate".to_string(), json!(date));
    }
    if let Some(category) = optional_string_enum(args, "category", entry, CATEGORIES)? {
        body.insert("category".to_string(), json!(category));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Request building
// ---------------------------------------------------------------------------------------

fn post_request(
    base_url: &str,
    path: &str,
    api_key: &str,
    body: &Value,
) -> Result<host_api::HttpRequest, ProviderError> {
    Ok(host_api::HttpRequest {
        method: "POST".to_string(),
        url: format!("{base_url}{path}"),
        headers: request_headers(api_key, true),
        body: Some(json_bytes(body)?),
    })
}

fn get_request(base_url: &str, path: &str, api_key: &str) -> host_api::HttpRequest {
    host_api::HttpRequest {
        method: "GET".to_string(),
        url: format!("{base_url}{path}"),
        headers: request_headers(api_key, false),
        body: None,
    }
}

fn search_request(
    args: &Map<String, Value>,
    api_key: &str,
    base_url: &str,
) -> Result<host_api::HttpRequest, ProviderError> {
    let entry = "exa_search";
    reject_unknown(args, SEARCH_ARGS, entry)?;
    let mut body = Map::new();
    body.insert(
        "query".to_string(),
        json!(required_string(args, "query", entry)?),
    );
    if let Some(kind) = optional_string_enum(args, "type", entry, SEARCH_TYPES)? {
        body.insert("type".to_string(), json!(kind));
    }
    search_filters(&mut body, args, entry)?;
    if let Some(moderation) = optional_bool(args, "moderation", entry)? {
        body.insert("moderation".to_string(), json!(moderation));
    }
    if let Some(queries) = optional_string_array(args, "additional_queries", entry)? {
        if queries.is_empty() || queries.len() > 10 {
            return Err(provider_error(
                400,
                "invalid_request",
                format!("{entry} `additional_queries` must have 1 to 10 entries"),
            ));
        }
        body.insert("additionalQueries".to_string(), json!(queries));
    }
    if let Some(objective) = string_arg(args, "objective", entry)? {
        body.insert("objective".to_string(), json!(objective));
    }
    if let Some(prompt) = string_arg(args, "system_prompt", entry)? {
        body.insert("systemPrompt".to_string(), json!(prompt));
    }
    let contents = contents_options(args, entry)?;
    if !contents.is_empty() {
        body.insert("contents".to_string(), Value::Object(contents));
    }
    post_request(base_url, "/search", api_key, &Value::Object(body))
}

fn answer_request(
    args: &Map<String, Value>,
    api_key: &str,
    base_url: &str,
) -> Result<host_api::HttpRequest, ProviderError> {
    let entry = "exa_answer";
    reject_unknown(args, ANSWER_ARGS, entry)?;
    let mut body = Map::new();
    body.insert(
        "query".to_string(),
        json!(required_string(args, "query", entry)?),
    );
    if let Some(model) = optional_string_enum(args, "model", entry, ANSWER_MODELS)? {
        body.insert("model".to_string(), json!(model));
    }
    if let Some(text) = optional_bool(args, "text", entry)? {
        body.insert("text".to_string(), json!(text));
    }
    if let Some(prompt) = string_arg(args, "system_prompt", entry)? {
        body.insert("systemPrompt".to_string(), json!(prompt));
    }
    if let Some(schema) = optional_object(args, "output_schema", entry)? {
        body.insert("outputSchema".to_string(), Value::Object(schema.clone()));
    }
    post_request(base_url, "/answer", api_key, &Value::Object(body))
}

fn contents_request(
    args: &Map<String, Value>,
    api_key: &str,
    base_url: &str,
) -> Result<host_api::HttpRequest, ProviderError> {
    let entry = "exa_contents";
    reject_unknown(args, CONTENTS_ARGS, entry)?;
    let mut body = Map::new();
    for key in ["urls", "ids"] {
        if let Some(items) = optional_string_array(args, key, entry)? {
            if items.is_empty() || items.len() > MAX_CONTENT_ITEMS {
                return Err(provider_error(
                    400,
                    "invalid_request",
                    format!("{entry} `{key}` must have 1 to {MAX_CONTENT_ITEMS} entries"),
                ));
            }
            body.insert(key.to_string(), json!(items));
        }
    }
    if body.is_empty() {
        return Err(provider_error(
            400,
            "invalid_request",
            format!("{entry} requires `urls` or `ids`"),
        ));
    }
    // /contents takes the content options at the top level, not under `contents`.
    for (key, value) in contents_options(args, entry)? {
        body.insert(key, value);
    }
    post_request(base_url, "/contents", api_key, &Value::Object(body))
}

fn find_similar_request(
    args: &Map<String, Value>,
    api_key: &str,
    base_url: &str,
) -> Result<host_api::HttpRequest, ProviderError> {
    let entry = "exa_find_similar";
    reject_unknown(args, FIND_SIMILAR_ARGS, entry)?;
    let mut body = Map::new();
    body.insert(
        "url".to_string(),
        json!(required_string(args, "url", entry)?),
    );
    if let Some(exclude) = optional_bool(args, "exclude_source_domain", entry)? {
        body.insert("excludeSourceDomain".to_string(), json!(exclude));
    }
    search_filters(&mut body, args, entry)?;
    let contents = contents_options(args, entry)?;
    if !contents.is_empty() {
        body.insert("contents".to_string(), Value::Object(contents));
    }
    post_request(base_url, "/findSimilar", api_key, &Value::Object(body))
}

fn agent_run_request(
    args: &Map<String, Value>,
    api_key: &str,
    base_url: &str,
) -> Result<(host_api::HttpRequest, u64), ProviderError> {
    let entry = "exa_agent_run";
    reject_unknown(args, AGENT_RUN_ARGS, entry)?;
    let mut body = Map::new();
    body.insert(
        "query".to_string(),
        json!(required_string(args, "query", entry)?),
    );
    if let Some(effort) = optional_string_enum(args, "effort", entry, EFFORTS)? {
        body.insert("effort".to_string(), json!(effort));
    }
    if let Some(schema) = optional_object(args, "output_schema", entry)? {
        body.insert("outputSchema".to_string(), Value::Object(schema.clone()));
    }
    if let Some(prompt) = string_arg(args, "system_prompt", entry)? {
        body.insert("systemPrompt".to_string(), json!(prompt));
    }
    if let Some(previous) = string_arg(args, "previous_run_id", entry)? {
        body.insert("previousRunId".to_string(), json!(previous));
    }
    if let Some(input) = optional_object(args, "input", entry)? {
        let label = format!("{entry} `input`");
        reject_unknown(input, &["data", "exclusion"], &label)?;
        for key in ["data", "exclusion"] {
            if let Some(value) = input.get(key) {
                let items = value.as_array().ok_or_else(|| {
                    provider_error(
                        400,
                        "invalid_request",
                        format!("{label}.{key} must be an array of objects"),
                    )
                })?;
                if !items.iter().all(Value::is_object) {
                    return Err(provider_error(
                        400,
                        "invalid_request",
                        format!("{label}.{key} must be an array of objects"),
                    ));
                }
            }
        }
        body.insert("input".to_string(), Value::Object(input.clone()));
    }
    if let Some(max) = optional_number(args, "max_cost_dollars", entry)? {
        if !(1.0..=100.0).contains(&max) {
            return Err(provider_error(
                400,
                "invalid_request",
                format!("{entry} `max_cost_dollars` must be between 1 and 100"),
            ));
        }
        body.insert("budget".to_string(), json!({"maxCostDollars": max}));
    }
    if let Some(browse) = optional_bool(args, "browse", entry)? {
        body.insert("browse".to_string(), json!(browse));
    }
    let wait_ms = optional_integer(args, "wait_ms", entry, 0, Some(TOOL_POLL_BUDGET_MS as i64))?
        .unwrap_or(TOOL_POLL_BUDGET_MS as i64) as u64;
    Ok((
        post_request(base_url, "/agent/runs", api_key, &Value::Object(body))?,
        wait_ms,
    ))
}

fn agent_run_get_request(
    args: &Map<String, Value>,
    api_key: &str,
    base_url: &str,
) -> Result<host_api::HttpRequest, ProviderError> {
    let entry = "exa_agent_run_get";
    reject_unknown(args, AGENT_RUN_GET_ARGS, entry)?;
    let run_id = required_string(args, "run_id", entry)?;
    Ok(get_request(
        base_url,
        &format!("/agent/runs/{}", percent_encode(run_id)),
        api_key,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut future = pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(value) => return value,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    struct TestClock(Cell<u64>);

    impl TestClock {
        fn new(start: u64) -> TestClock {
            TestClock(Cell::new(start))
        }
    }

    impl Clock for TestClock {
        fn now_ms(&self) -> u64 {
            self.0.get()
        }
    }

    fn response(status: u16, value: Value) -> host_api::HttpResponse {
        host_api::HttpResponse {
            status,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: serde_json::to_vec(&value).expect("json"),
        }
    }

    struct MockTransport {
        responses: VecDeque<Result<host_api::HttpResponse, ProviderError>>,
        requests: Vec<host_api::HttpRequest>,
    }

    impl MockTransport {
        fn new(responses: Vec<(u16, Value)>) -> MockTransport {
            MockTransport {
                responses: responses
                    .into_iter()
                    .map(|(status, value)| Ok(response(status, value)))
                    .collect(),
                requests: Vec::new(),
            }
        }

        fn urls(&self) -> Vec<String> {
            self.requests
                .iter()
                .map(|request| request.url.clone())
                .collect()
        }
    }

    impl Transport for MockTransport {
        fn fetch(
            &mut self,
            request: host_api::HttpRequest,
        ) -> Result<host_api::HttpResponse, ProviderError> {
            self.requests.push(request);
            self.responses
                .pop_front()
                .unwrap_or_else(|| Err(provider_error(500, "internal", "no scripted response")))
        }
    }

    fn invocation(entry: &str, args: Value) -> Invocation {
        Invocation {
            surface: Surface::Tool,
            model: None,
            entry: Some(entry.to_string()),
            payload: json!({"schema": OPAQUE_REQUEST_SCHEMA, "arguments": args})
                .to_string()
                .into_bytes(),
            inbound: None,
        }
    }

    fn envelope(result: Result<CallResult, ProviderError>) -> Value {
        match result.expect("call ok") {
            CallResult::Complete(bytes) => serde_json::from_slice(&bytes).expect("envelope JSON"),
            _ => panic!("expected a complete result"),
        }
    }

    fn body_of(request: &host_api::HttpRequest) -> Value {
        serde_json::from_slice(request.body.as_deref().expect("request body"))
            .expect("request JSON")
    }

    #[test]
    fn search_request_builds_exa_body_and_maps_fields() {
        let args = json!({
            "query": "Exa search API pricing",
            "type": "auto",
            "num_results": 5,
            "include_domains": ["exa.ai"],
            "exclude_domains": ["spam.example"],
            "start_published_date": "2026-01-01",
            "end_published_date": "2026-06-01T00:00:00Z",
            "category": "news",
            "text": {"max_characters": 500, "verbosity": "compact"},
            "highlights": {"query": "pricing", "max_characters": 800},
            "summary": true,
            "max_age_hours": 24,
            "moderation": true,
            "additional_queries": ["exa api cost"],
            "objective": "rank pricing pages first",
            "system_prompt": "be terse"
        });
        let request = search_request(
            args.as_object().expect("object"),
            "key",
            "https://api.exa.ai",
        )
        .expect("request");
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, "https://api.exa.ai/search");
        assert!(
            request
                .headers
                .contains(&("x-api-key".to_string(), "key".to_string()))
        );
        let body = body_of(&request);
        assert_eq!(body["query"], "Exa search API pricing");
        assert_eq!(body["type"], "auto");
        assert_eq!(body["numResults"], 5);
        assert_eq!(body["includeDomains"], json!(["exa.ai"]));
        assert_eq!(body["excludeDomains"], json!(["spam.example"]));
        assert_eq!(body["startPublishedDate"], "2026-01-01");
        assert_eq!(body["endPublishedDate"], "2026-06-01T00:00:00Z");
        assert_eq!(body["category"], "news");
        assert_eq!(body["moderation"], true);
        assert_eq!(body["additionalQueries"], json!(["exa api cost"]));
        assert_eq!(body["objective"], "rank pricing pages first");
        assert_eq!(body["systemPrompt"], "be terse");
        assert_eq!(
            body["contents"]["text"],
            json!({"maxCharacters": 500, "verbosity": "compact"})
        );
        assert_eq!(
            body["contents"]["highlights"],
            json!({"query": "pricing", "maxCharacters": 800})
        );
        assert_eq!(body["contents"]["summary"], true);
        assert_eq!(body["contents"]["maxAgeHours"], 24);
        assert!(body.get("num_results").is_none());
    }

    #[test]
    fn search_request_minimal_body_is_just_the_query() {
        let mut args = Map::new();
        args.insert("query".to_string(), json!("hello"));
        let request = search_request(&args, "key", "https://api.exa.ai").expect("request");
        assert_eq!(body_of(&request), json!({"query": "hello"}));
    }

    #[test]
    fn search_request_rejects_bad_arguments() {
        let err = |args: Value| {
            search_request(
                args.as_object().expect("object"),
                "key",
                "https://api.exa.ai",
            )
            .expect_err("error")
        };
        let missing = err(json!({}));
        assert_eq!(missing.code, "invalid_request");
        assert!(missing.message.contains("requires `query`"));
        assert_eq!(err(json!({"query": "  "})).code, "invalid_request");
        assert_eq!(
            err(json!({"query": "x", "num_results": 0})).code,
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "x", "num_results": 101})).code,
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "x", "num_results": "5"})).code,
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "x", "type": "bogus"})).code,
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "x", "category": "bogus"})).code,
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "x", "include_domains": "exa.ai"})).code,
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "x", "include_domains": [""]})).code,
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "x", "max_age_hours": 721})).code,
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "x", "additional_queries": []})).code,
            "invalid_request"
        );
        assert!(
            err(json!({"query": "x", "numresult": 3}))
                .message
                .contains("unknown argument `numresult`")
        );
        assert_eq!(
            err(json!({"query": "x", "text": "yes"})).code,
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "x", "text": {"max_characters": 0}})).code,
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "x", "text": {"bogus": 1}})).code,
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "x", "highlights": {"query": "  "}})).code,
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "x", "summary": {"schema": "not-object"}})).code,
            "invalid_request"
        );
    }

    #[test]
    fn contents_options_accept_booleans_and_objects() {
        assert_eq!(text_option(&json!(true), "e").expect("text"), json!(true));
        assert_eq!(
            text_option(&json!({"max_characters": 100}), "e").expect("text"),
            json!({"maxCharacters": 100})
        );
        assert_eq!(
            text_option(&json!({"verbosity": "full"}), "e").expect("text"),
            json!({"verbosity": "full"})
        );
        assert_eq!(
            highlights_option(&json!({"query": "q"}), "e").expect("highlights"),
            json!({"query": "q"})
        );
        assert_eq!(
            summary_option(&json!(false), "e").expect("summary"),
            json!(false)
        );
        assert_eq!(
            summary_option(&json!({"query": "q"}), "e").expect("summary"),
            json!({"query": "q"})
        );
        let schema = json!({"type": "object"});
        assert_eq!(
            summary_option(&json!({"schema": schema}), "e").expect("summary"),
            json!({"schema": schema})
        );
        assert_eq!(
            highlights_option(&json!(1), "e").expect_err("number").code,
            "invalid_request"
        );
        assert_eq!(
            text_option(&json!({"verbosity": "max"}), "e")
                .expect_err("verbosity")
                .code,
            "invalid_request"
        );
    }

    #[test]
    fn answer_request_builds_body_and_validates() {
        let mut args = Map::new();
        args.insert("query".into(), json!("What is the capital of France?"));
        args.insert("model".into(), json!("exa-pro"));
        args.insert("text".into(), json!(true));
        args.insert("system_prompt".into(), json!("cite primary sources"));
        args.insert("output_schema".into(), json!({"type": "object"}));
        let request = answer_request(&args, "key", "https://api.exa.ai").expect("request");
        assert_eq!(request.url, "https://api.exa.ai/answer");
        let body = body_of(&request);
        assert_eq!(body["query"], "What is the capital of France?");
        assert_eq!(body["model"], "exa-pro");
        assert_eq!(body["text"], true);
        assert_eq!(body["systemPrompt"], "cite primary sources");
        assert_eq!(body["outputSchema"], json!({"type": "object"}));

        let mut bad_model = Map::new();
        bad_model.insert("query".into(), json!("q"));
        bad_model.insert("model".into(), json!("gpt"));
        assert_eq!(
            answer_request(&bad_model, "key", "https://api.exa.ai")
                .expect_err("model")
                .code,
            "invalid_request"
        );
        let mut bad_schema = Map::new();
        bad_schema.insert("query".into(), json!("q"));
        bad_schema.insert("output_schema".into(), json!([1]));
        assert_eq!(
            answer_request(&bad_schema, "key", "https://api.exa.ai")
                .expect_err("schema")
                .code,
            "invalid_request"
        );
    }

    #[test]
    fn contents_request_requires_urls_or_ids_and_uses_top_level_options() {
        let mut args = Map::new();
        args.insert("urls".into(), json!(["https://example.com"]));
        args.insert("text".into(), json!({"max_characters": 200}));
        args.insert("highlights".into(), json!(true));
        let request = contents_request(&args, "key", "https://api.exa.ai").expect("request");
        assert_eq!(request.url, "https://api.exa.ai/contents");
        let body = body_of(&request);
        assert_eq!(body["urls"], json!(["https://example.com"]));
        assert_eq!(body["text"], json!({"maxCharacters": 200}));
        assert_eq!(body["highlights"], true);
        assert!(body.get("contents").is_none());

        let mut ids = Map::new();
        ids.insert("ids".into(), json!(["https://example.com"]));
        let body = body_of(&contents_request(&ids, "key", "https://api.exa.ai").expect("ids"));
        assert_eq!(body["ids"], json!(["https://example.com"]));

        assert_eq!(
            contents_request(&Map::new(), "key", "https://api.exa.ai")
                .expect_err("empty")
                .code,
            "invalid_request"
        );
        let mut too_many = Map::new();
        too_many.insert("urls".into(), json!(vec!["https://example.com"; 101]));
        assert_eq!(
            contents_request(&too_many, "key", "https://api.exa.ai")
                .expect_err("too many")
                .code,
            "invalid_request"
        );
    }

    #[test]
    fn find_similar_request_requires_url_and_maps_filters() {
        let mut args = Map::new();
        args.insert("url".into(), json!("https://example.com"));
        args.insert("num_results".into(), json!(3));
        args.insert("exclude_source_domain".into(), json!(true));
        args.insert("include_domains".into(), json!(["iana.org"]));
        args.insert("highlights".into(), json!(true));
        let request = find_similar_request(&args, "key", "https://api.exa.ai").expect("request");
        assert_eq!(request.url, "https://api.exa.ai/findSimilar");
        let body = body_of(&request);
        assert_eq!(body["url"], "https://example.com");
        assert_eq!(body["numResults"], 3);
        assert_eq!(body["excludeSourceDomain"], true);
        assert_eq!(body["includeDomains"], json!(["iana.org"]));
        assert_eq!(body["contents"]["highlights"], true);
        assert_eq!(
            find_similar_request(&Map::new(), "key", "https://api.exa.ai")
                .expect_err("missing url")
                .code,
            "invalid_request"
        );
    }

    #[test]
    fn agent_run_request_maps_effort_schema_budget_input_and_wait() {
        let mut args = Map::new();
        args.insert("query".into(), json!("Find B2B SaaS companies in Berlin"));
        args.insert("effort".into(), json!("medium"));
        args.insert("output_schema".into(), json!({"type": "object"}));
        args.insert("system_prompt".into(), json!("be precise"));
        args.insert("previous_run_id".into(), json!("agent_run_prev"));
        args.insert(
            "input".into(),
            json!({"data": [{"name": "Acme"}], "exclusion": [{"name": "Beta"}]}),
        );
        args.insert("max_cost_dollars".into(), json!(2.5));
        args.insert("browse".into(), json!(true));
        args.insert("wait_ms".into(), json!(1000));
        let (request, wait_ms) =
            agent_run_request(&args, "key", "https://api.exa.ai").expect("request");
        assert_eq!(request.url, "https://api.exa.ai/agent/runs");
        let body = body_of(&request);
        assert_eq!(body["query"], "Find B2B SaaS companies in Berlin");
        assert_eq!(body["effort"], "medium");
        assert_eq!(body["outputSchema"], json!({"type": "object"}));
        assert_eq!(body["systemPrompt"], "be precise");
        assert_eq!(body["previousRunId"], "agent_run_prev");
        assert_eq!(body["input"]["data"], json!([{"name": "Acme"}]));
        assert_eq!(body["budget"], json!({"maxCostDollars": 2.5}));
        assert_eq!(body["browse"], true);
        assert_eq!(wait_ms, 1000);

        let mut minimal = Map::new();
        minimal.insert("query".into(), json!("q"));
        let (_, default_wait) =
            agent_run_request(&minimal, "key", "https://api.exa.ai").expect("default wait");
        assert_eq!(default_wait, TOOL_POLL_BUDGET_MS);

        let err = |args: Value| {
            agent_run_request(
                args.as_object().expect("object"),
                "key",
                "https://api.exa.ai",
            )
            .expect_err("error")
            .code
        };
        assert_eq!(
            err(json!({"query": "q", "effort": "turbo"})),
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "q", "max_cost_dollars": 0.5})),
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "q", "wait_ms": 60000})),
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "q", "input": {"data": [1]}})),
            "invalid_request"
        );
        assert_eq!(
            err(json!({"query": "q", "input": {"bogus": []}})),
            "invalid_request"
        );
    }

    #[test]
    fn agent_run_get_request_encodes_run_id() {
        let mut args = Map::new();
        args.insert("run_id".into(), json!("agent_run_abc-1"));
        let request = agent_run_get_request(&args, "key", "https://api.exa.ai").expect("request");
        assert_eq!(request.method, "GET");
        assert_eq!(request.url, "https://api.exa.ai/agent/runs/agent_run_abc-1");
        assert!(request.body.is_none());
        assert_eq!(
            agent_run_get_request(&Map::new(), "key", "https://api.exa.ai")
                .expect_err("missing")
                .code,
            "invalid_request"
        );
        let mut encoded = Map::new();
        encoded.insert("run_id".into(), json!("a/b"));
        assert_eq!(
            agent_run_get_request(&encoded, "key", "https://api.exa.ai")
                .expect("request")
                .url,
            "https://api.exa.ai/agent/runs/a%2Fb"
        );
    }

    #[test]
    fn upstream_errors_map_tag_status_and_message() {
        let body = serde_json::to_vec(&json!({
            "requestId": "r1",
            "error": "Invalid API key.",
            "tag": "INVALID_API_KEY"
        }))
        .expect("json");
        let error = upstream_http_error(401, &body);
        assert_eq!(
            (error.status, error.code.as_str(), error.message.as_str()),
            (401, "invalid_api_key", "Invalid API key.")
        );
        let body = serde_json::to_vec(&json!({"error": "No credits", "tag": "NO_MORE_CREDITS"}))
            .expect("json");
        assert_eq!(upstream_http_error(402, &body).code, "no_more_credits");
        let body = serde_json::to_vec(&json!({"error": "Too many"})).expect("json");
        assert_eq!(upstream_http_error(429, &body).code, "rate_limited");
        let body = serde_json::to_vec(&json!({"tag": "SERVICE_OVERLOADED"})).expect("json");
        let error = upstream_http_error(503, &body);
        assert_eq!(error.code, "service_overloaded");
        assert_eq!(error.message, r#"{"tag":"SERVICE_OVERLOADED"}"#);
        let error = upstream_http_error(502, b"<html>bad gateway</html>");
        assert_eq!(error.code, "upstream_error");
        assert_eq!(error.message, "<html>bad gateway</html>");
        let error = upstream_http_error(500, b"");
        assert_eq!(error.message, "Exa API error (HTTP 500)");
        let long = "x".repeat(600);
        assert!(
            upstream_http_error(500, long.as_bytes())
                .message
                .chars()
                .count()
                <= 513
        );
    }

    #[test]
    fn opaque_bytes_reports_calls_and_usd() {
        let ok = Outcome::ok(vec![text_block(&json!({"results": []}))], Some(0.0071));
        let out: Value = serde_json::from_slice(&opaque_bytes(&ok).expect("bytes")).expect("json");
        assert_eq!(out["schema"], OPAQUE_RESPONSE_SCHEMA);
        assert_eq!(out["is_error"], false);
        assert_eq!(out["usage"]["measures"]["calls"], 1);
        assert_eq!(out["usage"]["measures"]["usd"], 0.0071);
        let error = Outcome {
            content: vec![text_block(&json!({"error": "x"}))],
            is_error: true,
            usd: Some(-1.0),
        };
        let out: Value =
            serde_json::from_slice(&opaque_bytes(&error).expect("bytes")).expect("json");
        assert_eq!(out["is_error"], true);
        assert!(out["usage"]["measures"].get("usd").is_none());
    }

    #[test]
    fn run_state_classifies_agent_runs() {
        assert_eq!(run_state(&json!({"status": "queued"})), RunState::Pending);
        assert_eq!(run_state(&json!({"status": "running"})), RunState::Pending);
        assert_eq!(run_state(&json!({})), RunState::Pending);
        assert_eq!(
            run_state(&json!({"status": "completed"})),
            RunState::Completed
        );
        assert_eq!(run_state(&json!({"status": "failed"})), RunState::Failed);
        assert_eq!(run_state(&json!({"status": "cancelled"})), RunState::Failed);

        let running = pending_outcome(json!({
            "id": "agent_run_1",
            "status": "running",
            "costDollars": {"total": 0.012}
        }));
        assert_eq!(running.usd, None);
        assert!(!running.is_error);

        let done = read_outcome(json!({
            "id": "agent_run_1",
            "status": "completed",
            "costDollars": {"total": 0.012}
        }));
        assert_eq!(done.usd, Some(0.012));
        assert!(!done.is_error);

        let pending_read = read_outcome(json!({"id": "agent_run_1", "status": "running"}));
        assert_eq!(pending_read.usd, None);

        let failed = read_outcome(json!({
            "id": "agent_run_1",
            "status": "failed",
            "costDollars": {"total": 0.02}
        }));
        assert!(failed.is_error);
        assert_eq!(failed.usd, Some(0.02));

        let failed_run = run_outcome(json!({"id": "agent_run_1", "status": "failed"}));
        assert!(failed_run.is_error);
        assert_eq!(failed_run.usd, None);

        assert_eq!(next_delay(2000, 10_000), 3000);
        assert_eq!(next_delay(8000, 10_000), 10_000);
    }

    #[test]
    fn search_call_returns_upstream_json_and_measures_usd() {
        let mut transport = MockTransport::new(vec![(
            200,
            json!({
                "requestId": "r1",
                "results": [{"title": "Exa", "url": "https://exa.ai"}],
                "costDollars": {"total": 0.007}
            }),
        )]);
        let clock = TestClock::new(0);
        let call = invocation("exa_search", json!({"query": "exa"}));
        let out = envelope(block_on(opaque_with(
            &mut transport,
            &clock,
            &call,
            "key",
            "https://api.exa.ai",
        )));
        assert_eq!(out["schema"], OPAQUE_RESPONSE_SCHEMA);
        assert_eq!(out["is_error"], false);
        assert_eq!(out["usage"]["measures"]["calls"], 1);
        assert_eq!(out["usage"]["measures"]["usd"], 0.007);
        let text = out["content"][0]["text"].as_str().expect("text");
        let payload: Value = serde_json::from_str(text).expect("upstream JSON");
        assert_eq!(payload["results"][0]["url"], "https://exa.ai");
        assert_eq!(
            transport.urls(),
            vec!["https://api.exa.ai/search".to_string()]
        );
        assert!(
            transport.requests[0]
                .headers
                .contains(&("x-api-key".to_string(), "key".to_string()))
        );
    }

    #[test]
    fn upstream_error_response_becomes_provider_error() {
        let mut transport = MockTransport::new(vec![(
            401,
            json!({"requestId": "r1", "error": "Invalid API key.", "tag": "INVALID_API_KEY"}),
        )]);
        let clock = TestClock::new(0);
        let call = invocation("exa_search", json!({"query": "exa"}));
        let error = block_on(opaque_with(
            &mut transport,
            &clock,
            &call,
            "key",
            "https://api.exa.ai",
        ))
        .expect_err("provider error");
        assert_eq!(
            (error.status, error.code.as_str(), error.message.as_str()),
            (401, "invalid_api_key", "Invalid API key.")
        );
    }

    #[test]
    fn pending_agent_run_stays_pending_without_usd_then_get_reports_usd_once() {
        let mut transport = MockTransport::new(vec![
            (
                200,
                json!({
                    "id": "agent_run_1",
                    "status": "running",
                    "output": {"text": ""},
                    "costDollars": {"total": 0.012}
                }),
            ),
            (
                200,
                json!({
                    "id": "agent_run_1",
                    "status": "completed",
                    "output": {"text": "answer"},
                    "costDollars": {"total": 0.012}
                }),
            ),
            (200, json!({"id": "agent_run_1", "status": "running"})),
        ]);
        let clock = TestClock::new(100);
        let create = invocation("exa_agent_run", json!({"query": "q", "wait_ms": 0}));
        let out = envelope(block_on(opaque_with(
            &mut transport,
            &clock,
            &create,
            "key",
            "https://api.exa.ai",
        )));
        assert_eq!(out["is_error"], false);
        assert_eq!(out["usage"]["measures"]["calls"], 1);
        assert!(out["usage"]["measures"].get("usd").is_none());
        let pending: Value =
            serde_json::from_str(out["content"][0]["text"].as_str().expect("text")).expect("json");
        assert_eq!(pending["status"], "running");

        let get = invocation("exa_agent_run_get", json!({"run_id": "agent_run_1"}));
        let out = envelope(block_on(opaque_with(
            &mut transport,
            &clock,
            &get,
            "key",
            "https://api.exa.ai",
        )));
        assert_eq!(out["usage"]["measures"]["usd"], 0.012);
        assert_eq!(out["is_error"], false);

        let out = envelope(block_on(opaque_with(
            &mut transport,
            &clock,
            &get,
            "key",
            "https://api.exa.ai",
        )));
        assert!(out["usage"]["measures"].get("usd").is_none());

        assert_eq!(
            transport.urls(),
            vec![
                "https://api.exa.ai/agent/runs".to_string(),
                "https://api.exa.ai/agent/runs/agent_run_1".to_string(),
                "https://api.exa.ai/agent/runs/agent_run_1".to_string(),
            ]
        );
    }

    #[test]
    fn terminal_agent_run_returns_immediately_with_usd() {
        let mut transport = MockTransport::new(vec![(
            200,
            json!({
                "id": "agent_run_1",
                "status": "completed",
                "output": {"text": "answer"},
                "costDollars": {"total": 0.012}
            }),
        )]);
        let clock = TestClock::new(0);
        let create = invocation("exa_agent_run", json!({"query": "q"}));
        let out = envelope(block_on(opaque_with(
            &mut transport,
            &clock,
            &create,
            "key",
            "https://api.exa.ai",
        )));
        assert_eq!(out["usage"]["measures"]["usd"], 0.012);
        assert_eq!(out["is_error"], false);
        assert_eq!(
            transport.urls(),
            vec!["https://api.exa.ai/agent/runs".to_string()]
        );

        let mut transport = MockTransport::new(vec![(
            200,
            json!({
                "id": "agent_run_2",
                "status": "failed",
                "error": {"code": "internal", "message": "boom"},
                "costDollars": {"total": 0.02}
            }),
        )]);
        let out = envelope(block_on(opaque_with(
            &mut transport,
            &clock,
            &create,
            "key",
            "https://api.exa.ai",
        )));
        assert_eq!(out["is_error"], true);
        assert_eq!(out["usage"]["measures"]["usd"], 0.02);
    }

    #[test]
    fn opaque_call_validates_envelope_and_entry() {
        let call = invocation("exa_search", json!({"query": "q"}));
        assert!(opaque_call(&call).is_ok());

        let wrong_schema = Invocation {
            surface: Surface::Tool,
            model: None,
            entry: Some("exa_search".to_string()),
            payload: json!({"schema": "other", "arguments": {}})
                .to_string()
                .into_bytes(),
            inbound: None,
        };
        assert_eq!(
            opaque_call(&wrong_schema).expect_err("schema").code,
            "invalid_request"
        );

        let wrong_args = Invocation {
            surface: Surface::Tool,
            model: None,
            entry: Some("exa_search".to_string()),
            payload: json!({"schema": OPAQUE_REQUEST_SCHEMA, "arguments": [1]})
                .to_string()
                .into_bytes(),
            inbound: None,
        };
        assert_eq!(
            opaque_call(&wrong_args).expect_err("args").code,
            "invalid_request"
        );

        let no_args = Invocation {
            surface: Surface::Tool,
            model: None,
            entry: Some("exa_search".to_string()),
            payload: json!({"schema": OPAQUE_REQUEST_SCHEMA})
                .to_string()
                .into_bytes(),
            inbound: None,
        };
        assert!(opaque_call(&no_args).is_ok());

        let unknown = Invocation {
            surface: Surface::Tool,
            model: None,
            entry: Some("exa_nope".to_string()),
            payload: call.payload.clone(),
            inbound: None,
        };
        assert_eq!(
            opaque_call(&unknown).expect_err("entry").code,
            "invalid_request"
        );

        let missing = Invocation {
            surface: Surface::Tool,
            model: None,
            entry: None,
            payload: call.payload.clone(),
            inbound: None,
        };
        assert_eq!(
            opaque_call(&missing).expect_err("missing entry").code,
            "invalid_request"
        );
    }
}
