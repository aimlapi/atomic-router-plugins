//! Opaque `tool` entries for AnyAPI: six static tools plus the pinned `anyapi_<sku>`
//! entries from the synced catalog (dispatch via the snapshot's sku map).

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Map, Value, json};

use crate::{
    CallResult, Invocation, OPAQUE_REQUEST_SCHEMA, OPAQUE_RESPONSE_SCHEMA, ProviderError,
    Transport, catalog, json_bytes, parse_envelope, percent_encode, price_rules, provider_error,
    text_block, truncate,
};

const BALANCE_INPUT: &str = r#"{"type":"object","properties":{},"additionalProperties":false}"#;
const CATALOG_INPUT: &str = r#"{"type":"object","properties":{"q":{"type":"string","description":"Ranked search query (optional when category or platform is given)."},"category":{"type":"string","description":"Catalog category, e.g. social, search, shop, maps, data, fin, video, music, reddit, travel, ads."},"platform":{"type":"string","description":"Platform scope, e.g. linkedin, twitter, instagram, reddit, google."},"limit":{"type":"integer","minimum":1,"maximum":50,"description":"Max SKUs to return."}},"additionalProperties":false}"#;
const DESCRIBE_INPUT: &str = r#"{"type":"object","properties":{"sku":{"type":"string","minLength":1,"description":"AnyAPI SKU, e.g. twitter.search or linkedin.jobs."}},"required":["sku"],"additionalProperties":false}"#;
const QUOTE_INPUT: &str = r#"{"type":"object","properties":{"sku":{"type":"string","minLength":1,"description":"AnyAPI SKU."},"input":{"type":"object","description":"Exact SKU input to validate and price (free, nothing executed).","additionalProperties":true}},"required":["sku"],"additionalProperties":false}"#;
const RUN_INPUT: &str = r#"{"type":"object","properties":{"sku":{"type":"string","minLength":1,"description":"AnyAPI SKU, e.g. twitter.search."},"input":{"type":"object","description":"SKU input matching its inputSchema (anyapi_describe).","additionalProperties":true},"fields":{"type":"string","description":"Comma-separated keys to keep from the output (trims the response, not the bill)."},"max_items":{"type":"integer","minimum":1,"description":"Cap the rows returned."},"summary":{"type":"string","description":"Outline-only response mode."}},"required":["sku"],"additionalProperties":false}"#;
const RESULT_INPUT: &str = r#"{"type":"object","properties":{"id":{"type":"string","minLength":1,"description":"resultId returned by a prior run (free for ~15 minutes)."}},"required":["id"],"additionalProperties":false}"#;

struct EntrySpec {
    name: &'static str,
    description: &'static str,
    tags: &'static [&'static str],
    input_schema: &'static str,
}

const STATIC_ENTRIES: &[EntrySpec] = &[
    EntrySpec {
        name: "anyapi_balance",
        description: "Read the AnyAPI wallet balance (GET /v1/balance; free): remaining balance in USD. Calls return 402 insufficient_balance when it runs out.",
        tags: &["anyapi", "account"],
        input_schema: BALANCE_INPUT,
    },
    EntrySpec {
        name: "anyapi_catalog",
        description: "Browse or search the AnyAPI catalog (GET /catalog/search; free, no key): ranked SKUs matching q / category / platform with their price (from.maxUsd), failover flag and description. Every SKU also has a pinned anyapi_<sku> tool entry once the catalog is synced; use anyapi_describe for one SKU's full input schema.",
        tags: &["anyapi", "catalog"],
        input_schema: CATALOG_INPUT,
    },
    EntrySpec {
        name: "anyapi_describe",
        description: "Describe one AnyAPI SKU (GET /catalog/{sku}; free): inputSchema, outputSchema, pricing, lanes and latency. Use it when a pinned anyapi_<sku> entry has a generic input schema.",
        tags: &["anyapi", "catalog"],
        input_schema: DESCRIBE_INPUT,
    },
    EntrySpec {
        name: "anyapi_quote",
        description: "Validate and price one AnyAPI SKU input before running it (POST /v1/apis/{sku}/quote; free, nothing is executed or charged): returns the price and the validation result.",
        tags: &["anyapi", "catalog"],
        input_schema: QUOTE_INPUT,
    },
    EntrySpec {
        name: "anyapi_run",
        description: "Run any AnyAPI SKU (POST /v1/run/{sku}) — the generic fallback for SKUs without a pinned anyapi_<sku> entry. Pass sku and the SKU input; optional fields/max_items/summary trim the response via query parameters (they do not change the bill). Returns the AnyAPI gateway response {output, costUsd, items, ...} as JSON; measures.usd is costUsd.",
        tags: &["anyapi", "run"],
        input_schema: RUN_INPUT,
    },
    EntrySpec {
        name: "anyapi_result",
        description: "Re-read a prior AnyAPI run result by resultId (GET /v1/results/{id}; free for about 15 minutes) instead of paying for the same call twice.",
        tags: &["anyapi", "run"],
        input_schema: RESULT_INPUT,
    },
];

pub(crate) fn entries() -> Vec<Entry> {
    STATIC_ENTRIES
        .iter()
        .map(|spec| Entry {
            kind: EntryKind::Tool,
            manifest: Manifest {
                name: spec.name.to_string(),
                description: spec.description.to_string(),
                input_schema: spec.input_schema.to_string(),
                output_schema: None,
                tags: spec.tags.iter().map(|tag| (*tag).to_string()).collect(),
                price: price_rules(&[("calls", 0.0, 1.0), ("usd", 1.0, 1.0)]),
                timeout_ms: None,
            },
        })
        .collect()
}

#[derive(Debug)]
struct Outcome {
    content: Vec<Value>,
    usd: Option<f64>,
}

fn outcome_from(response: host_api::HttpResponse) -> Result<Outcome, ProviderError> {
    let value: Value = serde_json::from_slice(&response.body)
        .unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(&response.body).to_string()}));
    if response.status >= 400 {
        let code = value
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("upstream_error")
            .to_string();
        let message = value
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| value.get("message").and_then(Value::as_str))
            .map(str::to_string)
            .unwrap_or_else(|| truncate(&value.to_string(), 512));
        return Err(provider_error(response.status, &code, message));
    }
    let usd = value
        .get("costUsd")
        .and_then(Value::as_f64)
        .filter(|usd| usd.is_finite() && *usd >= 0.0);
    Ok(Outcome {
        content: vec![text_block(&value)],
        usd,
    })
}

fn opaque_bytes(outcome: &Outcome) -> Result<Vec<u8>, ProviderError> {
    let mut measures = Map::new();
    measures.insert("calls".to_string(), json!(1));
    if let Some(usd) = outcome.usd {
        measures.insert(
            "usd".to_string(),
            json!((usd * 1_000_000.0).round() / 1_000_000.0),
        );
    }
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

fn required_str(args: &Map<String, Value>, key: &str) -> Result<String, ProviderError> {
    match args
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(value) => Ok(value.to_string()),
        None => Err(provider_error(
            400,
            "invalid_request",
            format!("`{key}` is required"),
        )),
    }
}

fn get_request(url: &str, api_key: &str) -> host_api::HttpRequest {
    host_api::HttpRequest {
        method: "GET".to_string(),
        url: url.to_string(),
        headers: vec![
            ("x-api-key".to_string(), api_key.to_string()),
            ("accept".to_string(), "application/json".to_string()),
        ],
        body: None,
    }
}

fn post_request(
    url: &str,
    api_key: &str,
    body: &Value,
) -> Result<host_api::HttpRequest, ProviderError> {
    let bytes = serde_json::to_vec(body).map_err(|error| {
        provider_error(400, "invalid_request", format!("serialize input: {error}"))
    })?;
    Ok(host_api::HttpRequest {
        method: "POST".to_string(),
        url: url.to_string(),
        headers: vec![
            ("x-api-key".to_string(), api_key.to_string()),
            ("accept".to_string(), "application/json".to_string()),
            ("content-type".to_string(), "application/json".to_string()),
        ],
        body: Some(bytes),
    })
}

fn encode_query(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn with_query(url: &str, pairs: &[(String, String)]) -> String {
    if pairs.is_empty() {
        url.to_string()
    } else {
        format!("{url}?{}", encode_query(pairs))
    }
}

fn query_pairs(args: &Map<String, Value>, keys: &[&str]) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for key in keys {
        match args.get(*key) {
            Some(Value::String(text)) => pairs.push(((*key).to_string(), text.clone())),
            Some(Value::Number(number)) => pairs.push(((*key).to_string(), number.to_string())),
            Some(Value::Bool(flag)) => pairs.push(((*key).to_string(), flag.to_string())),
            _ => {}
        }
    }
    pairs
}

pub(crate) async fn opaque_with<T: Transport>(
    transport: &mut T,
    call: &Invocation,
    api_key: &str,
    base_url: &str,
) -> Result<CallResult, ProviderError> {
    let (args, entry) = opaque_call(call)?;
    let outcome = match entry.as_str() {
        "anyapi_balance" => {
            outcome_from(transport.fetch(get_request(&format!("{base_url}/v1/balance"), api_key))?)?
        }
        "anyapi_catalog" => {
            let pairs = query_pairs(&args, &["q", "category", "platform", "limit"]);
            let url = with_query(&format!("{base_url}/catalog/search"), &pairs);
            outcome_from(transport.fetch(get_request(&url, api_key))?)?
        }
        "anyapi_describe" => {
            let sku = required_str(&args, "sku")?;
            let url = format!("{base_url}/catalog/{}", percent_encode(&sku));
            outcome_from(transport.fetch(get_request(&url, api_key))?)?
        }
        "anyapi_quote" => {
            let sku = required_str(&args, "sku")?;
            let input = args.get("input").cloned().unwrap_or_else(|| json!({}));
            let url = format!("{base_url}/v1/apis/{}/quote", percent_encode(&sku));
            let request = post_request(&url, api_key, &input)?;
            outcome_from(transport.fetch(request)?)?
        }
        "anyapi_run" => {
            let sku = required_str(&args, "sku")?;
            let input = args.get("input").cloned().unwrap_or_else(|| json!({}));
            let pairs = query_pairs(&args, &["fields", "max_items", "summary"]);
            let url = with_query(
                &format!("{base_url}/v1/run/{}", percent_encode(&sku)),
                &pairs,
            );
            let request = post_request(&url, api_key, &input)?;
            outcome_from(transport.fetch(request)?)?
        }
        "anyapi_result" => {
            let id = required_str(&args, "id")?;
            let url = format!("{base_url}/v1/results/{}", percent_encode(&id));
            outcome_from(transport.fetch(get_request(&url, api_key))?)?
        }
        other => {
            let sku = catalog::sku_for_entry(other).ok_or_else(|| {
                provider_error(
                    400,
                    "invalid_request",
                    format!("unknown opaque entry `{other}`"),
                )
            })?;
            let url = format!("{base_url}/v1/run/{}", percent_encode(&sku));
            let request = post_request(&url, api_key, &Value::Object(args))?;
            outcome_from(transport.fetch(request)?)?
        }
    };
    Ok(CallResult::Complete(opaque_bytes(&outcome)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_entries_have_valid_schemas_and_prices() {
        let entries = entries();
        assert_eq!(entries.len(), STATIC_ENTRIES.len());
        for entry in &entries {
            let input: Value = serde_json::from_str(&entry.manifest.input_schema).expect("schema");
            assert_eq!(input.get("type").and_then(Value::as_str), Some("object"));
            assert_eq!(entry.manifest.price.rules[0].measure, "calls");
            assert_eq!(entry.manifest.price.rules[0].rate, 0.0);
        }
    }
}
