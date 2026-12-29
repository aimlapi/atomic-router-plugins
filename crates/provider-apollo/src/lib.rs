//! Apollo provider module (`apollo`) for atomic-router.
//!
//! Apollo.io's B2B data API at `https://api.apollo.io/api/v1` (auth `x-api-key`), exposed
//! as the full OpenAPI catalog: `sync()` reads the published OpenAPI 3 document
//! (`https://docs.apollo.io/openapi/apollo-rest-api.json`, 87 operations) and writes one
//! pinned `apollo_<operation>` tool entry per operation (parameters → input schema, method,
//! path, query/path/body split) into the `/data/catalog.json` snapshot. A missing snapshot
//! falls back to no entries (the whole surface is the synced catalog).
//!
//! Every call is `atomic-router.opaque.request/v1` → `atomic-router.opaque.response/v1`,
//! reports `measures.calls = 1`; Apollo has no per-call USD in its responses, so no
//! `measures.usd` is reported (it spends Apollo credits, not USD).

mod catalog;
mod opaque;

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Map, Value};

struct Component;

pub(crate) const CONTRACT: &str = "atomic-router:provider@0.4.0";
pub(crate) const DEFAULT_BASE_URL: &str = "https://api.apollo.io/api/v1";
pub(crate) const DEFAULT_OPENAPI_URL: &str = "https://docs.apollo.io/openapi/apollo-rest-api.json";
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
        name: "apollo".to_string(),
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
                "Apollo API key (sent as the x-api-key header)",
            ),
            setting(
                "base_url",
                SettingKind::Url,
                false,
                Some(DEFAULT_BASE_URL),
                "Apollo API base URL (the OpenAPI server URL, https://api.apollo.io/api/v1)",
            ),
            setting(
                "openapi_url",
                SettingKind::Url,
                false,
                Some(DEFAULT_OPENAPI_URL),
                "Apollo OpenAPI 3 document the catalog sync reads",
            ),
        ],
        hosts: vec!["api.apollo.io".to_string(), "docs.apollo.io".to_string()],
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

fn validate_settings(
    api_key: Option<&str>,
    base_url: Option<&str>,
    openapi_url: Option<&str>,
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
    for (name, value) in [("base_url", base_url), ("openapi_url", openapi_url)] {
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
        let openapi_url = host_api::get_setting("openapi_url");
        validate_settings(
            api_key.as_deref(),
            base_url.as_deref(),
            openapi_url.as_deref(),
        )?;
        if api_key.is_none() {
            host_api::log(
                host_api::LogLevel::Warn,
                "apollo: api_key is not set; set it before invoking",
            );
        }
        Ok(InstallReport { message: None })
    }

    fn sync() -> Result<SyncReport, ProviderError> {
        let openapi_url =
            setting_nonempty("openapi_url").unwrap_or_else(|| DEFAULT_OPENAPI_URL.to_string());
        catalog::sync(&openapi_url)
    }

    async fn invoke(call: Invocation) -> Result<CallResult, ProviderError> {
        match call.surface {
            Surface::Tool => {}
            _ => {
                return Err(provider_error(
                    400,
                    "unsupported_surface",
                    "apollo supports tool entries only",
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
    fn descriptor_has_settings_hosts_skill_and_health_entry() {
        let descriptor = descriptor();
        assert_eq!(descriptor.contract, CONTRACT);
        assert!(descriptor.models.is_empty());
        assert!(descriptor.hosts.contains(&"api.apollo.io".to_string()));
        assert!(descriptor.hosts.contains(&"docs.apollo.io".to_string()));
        assert!(
            descriptor.entries.is_empty(),
            "entries come from the synced catalog"
        );
        assert_eq!(descriptor.settings.len(), 3);
        assert_eq!(descriptor.settings[0].name, "api_key");
        assert!(descriptor.settings[0].required);
        assert_eq!(
            descriptor.settings[1].default.as_deref(),
            Some(DEFAULT_BASE_URL)
        );
        assert_eq!(
            descriptor.settings[2].default.as_deref(),
            Some(DEFAULT_OPENAPI_URL)
        );
        assert_eq!(descriptor.skills[0].name, "apollo");
        assert!(
            descriptor.skills[0].files[0]
                .contents
                .starts_with("---\nname: apollo\n")
        );
    }

    #[test]
    fn settings_validation() {
        assert!(validate_settings(None, None, None).is_ok());
        assert!(
            validate_settings(Some("k"), Some(DEFAULT_BASE_URL), Some(DEFAULT_OPENAPI_URL)).is_ok()
        );
        assert_eq!(
            validate_settings(Some(" "), None, None)
                .expect_err("empty")
                .code,
            "invalid_setting"
        );
        assert_eq!(
            validate_settings(None, Some("ftp://x"), None)
                .expect_err("bad")
                .code,
            "invalid_setting"
        );
        assert_eq!(
            validate_settings(None, None, Some("nope"))
                .expect_err("bad")
                .code,
            "invalid_setting"
        );
    }

    #[test]
    fn entry_names_are_sanitized() {
        assert_eq!(
            catalog::entry_name("people-enrichment"),
            "apollo_people_enrichment"
        );
        assert_eq!(
            catalog::entry_name("people-api-search"),
            "apollo_people_api_search"
        );
        assert_eq!(catalog::entry_name("GET /x/{id}"), "apollo_get_x_id");
    }
}
