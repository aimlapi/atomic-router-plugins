//! AnyAPI provider module (`anyapi`) for atomic-router.
//!
//! A pay-per-call data gateway at `https://api.getanyapi.com` (auth `X-API-Key`): six
//! static opaque `tool` entries — `anyapi_balance`, `anyapi_catalog`, `anyapi_describe`,
//! `anyapi_quote`, `anyapi_run`, `anyapi_result` — plus the bundled `anyapi` skill and
//! the full synced catalog: one pinned `anyapi_<sku>` tool entry per AnyAPI SKU with its
//! own input schema, built by `sync()` from `/catalog` and `/catalog/{sku}` into the
//! `/data/catalog.json` snapshot. A missing snapshot falls back to the six static
//! entries with no network.
//!
//! Every call is `atomic-router.opaque.request/v1` → `atomic-router.opaque.response/v1`,
//! reports `measures.calls = 1` and `measures.usd` from the run response's `costUsd`.

mod catalog;
mod opaque;

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Map, Value};

struct Component;

pub(crate) const CONTRACT: &str = "atomic-router:provider@0.4.0";
pub(crate) const DEFAULT_BASE_URL: &str = "https://api.getanyapi.com";
pub(crate) const OPAQUE_REQUEST_SCHEMA: &str = "atomic-router.opaque.request/v1";
pub(crate) const OPAQUE_RESPONSE_SCHEMA: &str = "atomic-router.opaque.response/v1";

pub(crate) fn price_rules(rules: &[(&str, f64, f64)]) -> Price {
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

fn skill_description() -> String {
    include_str!("../SKILL.md")
        .lines()
        .find_map(|line| line.strip_prefix("description:"))
        .map(|value| value.trim().to_string())
        .unwrap_or_default()
}

fn skill() -> Skill {
    Skill {
        name: "anyapi".to_string(),
        description: skill_description(),
        files: vec![SkillFile {
            path: "SKILL.md".to_string(),
            contents: include_str!("../SKILL.md").to_string(),
        }],
    }
}

pub(crate) fn provider_error(status: u16, code: &str, message: impl Into<String>) -> ProviderError {
    ProviderError {
        status,
        code: code.to_string(),
        message: message.into(),
    }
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

fn descriptor() -> Descriptor {
    let mut entries = opaque::entries();
    entries.extend(catalog::snapshot_entries());
    Descriptor {
        contract: CONTRACT.to_string(),
        models: vec![],
        entries,
        skills: vec![skill()],
        settings: vec![
            setting(
                "api_key",
                SettingKind::Secret,
                true,
                None,
                "AnyAPI API key (sent as the X-API-Key header)",
            ),
            setting(
                "base_url",
                SettingKind::Url,
                false,
                Some(DEFAULT_BASE_URL),
                "AnyAPI API base URL",
            ),
        ],
        hosts: vec!["api.getanyapi.com".to_string()],
        dependencies: vec![],
        catalog_ttl_s: catalog::CATALOG_TTL_S,
        oauth: None,
    }
}

pub(crate) fn setting_nonempty(name: &str) -> Option<String> {
    host_api::get_setting(name)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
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

fn validate_settings(api_key: Option<&str>, base_url: Option<&str>) -> Result<(), ProviderError> {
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
    Ok(())
}

pub(crate) trait Transport {
    fn fetch(
        &mut self,
        request: host_api::HttpRequest,
    ) -> Result<host_api::HttpResponse, ProviderError>;
}

pub(crate) struct HostTransport;

impl Transport for HostTransport {
    fn fetch(
        &mut self,
        request: host_api::HttpRequest,
    ) -> Result<host_api::HttpResponse, ProviderError> {
        host_api::http_fetch(&request).map_err(transport_error)
    }
}

pub(crate) fn transport_error(message: String) -> ProviderError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("timeout") || lower.contains("timed out") {
        provider_error(504, "upstream_timeout", truncate(&message, 512))
    } else {
        provider_error(502, "upstream_error", truncate(&message, 512))
    }
}

pub(crate) fn parse_envelope(
    payload: &[u8],
    schema: &str,
    surface: &str,
) -> Result<Map<String, Value>, ProviderError> {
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

pub(crate) fn json_bytes(value: &Value) -> Result<Vec<u8>, ProviderError> {
    serde_json::to_vec(value)
        .map_err(|error| provider_error(500, "internal", format!("serialize response: {error}")))
}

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

pub(crate) fn text_block(value: &Value) -> Value {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    serde_json::json!({"type": "text", "text": text})
}

impl atomic_router_provider_sdk::exports::atomic_router::provider::provider::Guest for Component {
    fn describe() -> Result<Descriptor, ProviderError> {
        Ok(descriptor())
    }

    fn install() -> Result<InstallReport, ProviderError> {
        let api_key = host_api::get_setting("api_key");
        let base_url = host_api::get_setting("base_url");
        validate_settings(api_key.as_deref(), base_url.as_deref())?;
        if api_key.is_none() {
            host_api::log(
                host_api::LogLevel::Warn,
                "anyapi: api_key is not set; set it before invoking",
            );
        }
        Ok(InstallReport { message: None })
    }

    fn sync() -> Result<SyncReport, ProviderError> {
        let base_url = setting_nonempty("base_url").unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        catalog::sync(&base_url)
    }

    async fn invoke(call: Invocation) -> Result<CallResult, ProviderError> {
        match call.surface {
            Surface::Tool => {}
            _ => {
                return Err(provider_error(
                    400,
                    "unsupported_surface",
                    "anyapi supports tool entries only",
                ));
            }
        }
        let api_key = setting_nonempty("api_key")
            .ok_or_else(|| provider_error(400, "missing_setting", "api_key"))?;
        let base_url = setting_nonempty("base_url")
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
            .trim_end_matches('/')
            .to_string();
        let mut transport = HostTransport;
        opaque::opaque_with(&mut transport, &call, &api_key, &base_url).await
    }
}

atomic_router_provider_sdk::export!(Component);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_has_static_entries_settings_hosts_and_skill() {
        let descriptor = descriptor();
        assert_eq!(descriptor.contract, CONTRACT);
        assert!(descriptor.models.is_empty());
        assert_eq!(descriptor.hosts, vec!["api.getanyapi.com".to_string()]);
        assert!(descriptor.entries.len() >= 6);
        let names: Vec<&str> = descriptor
            .entries
            .iter()
            .map(|entry| entry.manifest.name.as_str())
            .collect();
        for expected in [
            "anyapi_balance",
            "anyapi_catalog",
            "anyapi_describe",
            "anyapi_quote",
            "anyapi_run",
            "anyapi_result",
        ] {
            assert!(names.contains(&expected), "missing {expected}");
        }
        assert_eq!(descriptor.settings.len(), 2);
        assert_eq!(descriptor.settings[0].name, "api_key");
        assert!(descriptor.settings[0].required);
        assert_eq!(descriptor.settings[1].name, "base_url");
        assert_eq!(
            descriptor.settings[1].default.as_deref(),
            Some(DEFAULT_BASE_URL)
        );
        assert_eq!(descriptor.skills.len(), 1);
        assert_eq!(descriptor.skills[0].name, "anyapi");
        assert!(
            descriptor.skills[0].files[0]
                .contents
                .starts_with("---\nname: anyapi\n")
        );
    }

    #[test]
    fn settings_validation_and_url_checks() {
        assert!(validate_settings(None, None).is_ok());
        assert!(validate_settings(Some("key"), Some(DEFAULT_BASE_URL)).is_ok());
        assert_eq!(
            validate_settings(Some("  "), None).expect_err("empty").code,
            "invalid_setting"
        );
        assert_eq!(
            validate_settings(None, Some("ftp://x"))
                .expect_err("bad")
                .code,
            "invalid_setting"
        );
        assert!(valid_http_url("http://127.0.0.1:8080"));
        assert!(!valid_http_url("not a url"));
    }

    #[test]
    fn entry_names_are_normalized() {
        assert_eq!(
            catalog::entry_name("twitter.search"),
            "anyapi_twitter_search"
        );
        assert_eq!(
            catalog::entry_name("linkedin.search_profiles_email"),
            "anyapi_linkedin_search_profiles_email"
        );
    }

    #[test]
    fn transport_timeouts_map_to_504() {
        let timeout = transport_error("request timed out".to_string());
        assert_eq!(
            (timeout.status, timeout.code.as_str()),
            (504, "upstream_timeout")
        );
    }
}
