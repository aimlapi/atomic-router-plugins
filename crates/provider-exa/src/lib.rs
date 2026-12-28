//! Exa provider module (`exa`) for atomic-router.
//!
//! A web-search provider at `https://api.exa.ai` (auth `x-api-key`): six opaque `tool`
//! entries — `exa_search`, `exa_answer`, `exa_contents`, `exa_find_similar`,
//! `exa_agent_run`, `exa_agent_run_get` — plus the bundled `exa` skill (the tool
//! reference). No models. `describe()` is static: the Exa API surface is a fixed protocol
//! (Search, Answer, Contents, Find Similar and the Agent runs API), not a per-model
//! catalog.
//!
//! Prices follow the aimlapi/monid/hirebase opaque pattern (`calls` 0 + `usd` 1.0 per
//! 1.0 → `sort_price` 0); every tool reports `measures.usd` from Exa's
//! `costDollars.total` on the response. Every call is
//! `atomic-router.opaque.request/v1` → `atomic-router.opaque.response/v1`.

mod tools;

use atomic_router_provider_sdk::atomic_router::provider::host_api;
use atomic_router_provider_sdk::atomic_router::provider::types::*;
use serde_json::{Map, Value};

struct Component;

const CONTRACT: &str = "atomic-router:provider@0.4.0";
const DEFAULT_BASE_URL: &str = "https://api.exa.ai";
const OPAQUE_REQUEST_SCHEMA: &str = "atomic-router.opaque.request/v1";
const OPAQUE_RESPONSE_SCHEMA: &str = "atomic-router.opaque.response/v1";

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

fn skill_description() -> String {
    include_str!("../SKILL.md")
        .lines()
        .find_map(|line| line.strip_prefix("description:"))
        .map(|value| value.trim().to_string())
        .unwrap_or_default()
}

fn skill() -> Skill {
    Skill {
        name: "exa".to_string(),
        description: skill_description(),
        files: vec![SkillFile {
            path: "SKILL.md".to_string(),
            contents: include_str!("../SKILL.md").to_string(),
        }],
    }
}

fn descriptor() -> Descriptor {
    Descriptor {
        contract: CONTRACT.to_string(),
        models: vec![],
        entries: tools::entries(),
        skills: vec![skill()],
        settings: vec![
            setting(
                "api_key",
                SettingKind::Secret,
                true,
                None,
                "Exa API key (sent as the x-api-key header)",
            ),
            setting(
                "base_url",
                SettingKind::Url,
                false,
                Some(DEFAULT_BASE_URL),
                "Exa API base URL (api.eu.exa.ai for EU data residency)",
            ),
        ],
        hosts: vec!["api.exa.ai".to_string()],
        dependencies: vec![],
        catalog_ttl_s: 0,
        oauth: None,
    }
}

fn provider_error(status: u16, code: &str, message: impl Into<String>) -> ProviderError {
    ProviderError {
        status,
        code: code.to_string(),
        message: message.into(),
    }
}

fn setting_nonempty(name: &str) -> Option<String> {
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

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

/// Validates the settings `install()` sees. Absent values are tolerated (D87); a present
/// empty `api_key` or a non-http(s) `base_url` is `invalid_setting`.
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

pub(crate) fn request_headers(api_key: &str, has_body: bool) -> Vec<(String, String)> {
    let mut headers = vec![
        ("x-api-key".to_string(), api_key.to_string()),
        ("accept".to_string(), "application/json".to_string()),
    ];
    if has_body {
        headers.push(("content-type".to_string(), "application/json".to_string()));
    }
    headers
}

/// The single HTTP seam: production uses `host-api.http-fetch`; unit tests script
/// responses.
pub(crate) trait Transport {
    fn fetch(
        &mut self,
        request: host_api::HttpRequest,
    ) -> Result<host_api::HttpResponse, ProviderError>;
}

pub(crate) struct HostTransport;

/// The clock seam for the `exa_agent_run` poll loop: production reads the host clock;
/// unit tests pass a counter.
pub(crate) trait Clock {
    fn now_ms(&self) -> u64;
}

pub(crate) struct HostClock;

impl Clock for HostClock {
    fn now_ms(&self) -> u64 {
        host_api::now_ms()
    }
}

impl Transport for HostTransport {
    fn fetch(
        &mut self,
        request: host_api::HttpRequest,
    ) -> Result<host_api::HttpResponse, ProviderError> {
        host_api::http_fetch(&request).map_err(transport_error)
    }
}

fn transport_error(message: String) -> ProviderError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("timeout") || lower.contains("timed out") {
        provider_error(504, "upstream_timeout", truncate(&message, 512))
    } else {
        provider_error(502, "upstream_error", truncate(&message, 512))
    }
}

fn parse_envelope(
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

pub(crate) fn parse_json_body(body: &[u8]) -> Result<Value, ProviderError> {
    serde_json::from_slice(body).map_err(|error| {
        provider_error(
            502,
            "upstream_error",
            format!("Exa returned invalid JSON: {error}"),
        )
    })
}

pub(crate) fn json_bytes(value: &Value) -> Result<Vec<u8>, ProviderError> {
    serde_json::to_vec(value)
        .map_err(|error| provider_error(500, "internal", format!("serialize response: {error}")))
}

/// Percent-encodes a URL path segment (unreserved `[A-Za-z0-9-._~]` kept).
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
    json_text_block(text)
}

pub(crate) fn json_text_block(text: String) -> Value {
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
                "exa: api_key is not set; set it before invoking",
            );
        }
        Ok(InstallReport { message: None })
    }

    fn sync() -> Result<SyncReport, ProviderError> {
        Ok(SyncReport { message: None })
    }

    async fn invoke(call: Invocation) -> Result<CallResult, ProviderError> {
        match call.surface {
            Surface::Tool => {}
            _ => {
                return Err(provider_error(
                    400,
                    "unsupported_surface",
                    "exa supports tool entries only",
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
        let clock = HostClock;
        tools::opaque_with(&mut transport, &clock, &call, &api_key, &base_url).await
    }
}

atomic_router_provider_sdk::export!(Component);

/// Mirrors `shared::validate::skill_frontmatter_valid` (the guest crate depends only on
/// the provider SDK): `---` fenced `name` and `description`, non-empty.
#[cfg(test)]
pub(crate) fn skill_frontmatter_valid_mirror(contents: &str) -> bool {
    let mut lines = contents.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return false;
    }
    let mut has_name = false;
    let mut has_description = false;
    for line in lines {
        let line = line.trim_end();
        if line == "---" {
            return has_name && has_description;
        }
        if let Some((key, value)) = line.split_once(':') {
            let value = value.trim().trim_matches('"').trim_matches('\'');
            if value.is_empty() {
                continue;
            }
            match key.trim() {
                "name" => has_name = true,
                "description" => has_description = true,
                _ => {}
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_timeouts_use_the_upstream_timeout_code() {
        let timeout = transport_error("request timed out".to_string());
        assert_eq!(
            (timeout.status, timeout.code.as_str()),
            (504, "upstream_timeout")
        );
        let other = transport_error("connection reset".to_string());
        assert_eq!((other.status, other.code.as_str()), (502, "upstream_error"));
    }

    #[test]
    fn sync_is_a_keyless_noop_and_catalog_is_static() {
        use atomic_router_provider_sdk::exports::atomic_router::provider::provider::Guest;
        let descriptor = descriptor();
        assert_eq!(descriptor.catalog_ttl_s, 0);
        assert_eq!(descriptor.entries.len(), 6);
        let report = crate::Component::sync().expect("exa sync is a no-op ok");
        assert!(report.message.is_none());
    }

    #[test]
    fn descriptor_has_settings_entries_hosts_and_skill() {
        let descriptor = descriptor();
        assert_eq!(descriptor.contract, CONTRACT);
        assert!(descriptor.models.is_empty());
        assert_eq!(descriptor.hosts, vec!["api.exa.ai".to_string()]);
        assert_eq!(descriptor.entries.len(), 6);
        assert!(
            descriptor
                .entries
                .iter()
                .all(|entry| entry.kind == EntryKind::Tool)
        );
        let names: Vec<&str> = descriptor
            .entries
            .iter()
            .map(|entry| entry.manifest.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "exa_search",
                "exa_answer",
                "exa_contents",
                "exa_find_similar",
                "exa_agent_run",
                "exa_agent_run_get"
            ]
        );
        for entry in &descriptor.entries {
            let input: Value =
                serde_json::from_str(&entry.manifest.input_schema).expect("input schema JSON");
            assert!(input.get("properties").is_some(), "input schema properties");
            assert!(input.get("type").and_then(Value::as_str) == Some("object"));
            assert!(!entry.manifest.description.is_empty());
            assert!(!entry.manifest.tags.is_empty());
            // Actual cost is reported as `measures.usd`; a zero `calls` rule gives a finite
            // `sort_price` of 0 for tool entries.
            assert_eq!(entry.manifest.price.rules.len(), 2);
            assert_eq!(entry.manifest.price.rules[0].measure, "calls");
            assert_eq!(entry.manifest.price.rules[0].rate, 0.0);
            assert_eq!(entry.manifest.price.rules[1].measure, "usd");
            assert_eq!(entry.manifest.price.rules[1].rate, 1.0);
        }
        assert_eq!(descriptor.settings.len(), 2);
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

        assert_eq!(descriptor.skills.len(), 1);
        let skill = &descriptor.skills[0];
        assert_eq!(skill.name, "exa");
        assert!(!skill.description.is_empty());
        assert_eq!(skill.files.len(), 1);
        assert_eq!(skill.files[0].path, "SKILL.md");
        assert_eq!(
            skill.description,
            skill.files[0]
                .contents
                .lines()
                .find_map(|line| line.strip_prefix("description:"))
                .map(|value| value.trim().to_string())
                .expect("frontmatter description")
        );
        assert!(skill_frontmatter_valid_mirror(&skill.files[0].contents));
        assert!(skill.files[0].contents.starts_with("---\nname: exa\n"));
        for tool in names {
            assert!(
                skill.files[0].contents.contains(tool),
                "skill must name {tool}"
            );
        }
        assert!(skill.files[0].contents.len() <= 128 * 1024);
    }

    #[test]
    fn settings_validation_accepts_defaults_and_rejects_bad_values() {
        assert!(validate_settings(None, None).is_ok());
        assert!(validate_settings(Some("key"), Some(DEFAULT_BASE_URL)).is_ok());
        assert!(validate_settings(Some("key"), Some("https://api.eu.exa.ai")).is_ok());
        assert!(validate_settings(Some("key"), Some("http://127.0.0.1:8080")).is_ok());
        assert_eq!(
            validate_settings(Some("  "), None)
                .expect_err("empty key")
                .code,
            "invalid_setting"
        );
        for bad in ["", "ftp://x", "https://", "not a url"] {
            assert_eq!(
                validate_settings(None, Some(bad))
                    .expect_err("bad base")
                    .code,
                "invalid_setting"
            );
        }
    }

    #[test]
    fn request_headers_carry_api_key_and_content_type() {
        let headers = request_headers("secret", true);
        assert!(headers.contains(&("x-api-key".to_string(), "secret".to_string())));
        assert!(headers.contains(&("accept".to_string(), "application/json".to_string())));
        assert!(headers.contains(&("content-type".to_string(), "application/json".to_string())));
        assert!(!headers.iter().any(|(name, _)| name == "authorization"));
        let headers = request_headers("secret", false);
        assert!(!headers.iter().any(|(name, _)| name == "content-type"));
    }

    #[test]
    fn http_url_validation() {
        assert!(valid_http_url("https://api.exa.ai"));
        assert!(valid_http_url("http://127.0.0.1:8080/base"));
        assert!(valid_http_url("https://[::1]:8443"));
        assert!(!valid_http_url("ftp://x"));
        assert!(!valid_http_url("https://"));
        assert!(!valid_http_url("https://x:port"));
        assert!(!valid_http_url("not a url"));
    }

    #[test]
    fn truncate_keeps_short_text_and_caps_long_text() {
        assert_eq!(truncate("short", 10), "short");
        let long = "x".repeat(20);
        assert_eq!(truncate(&long, 5), "xxxxx…");
    }

    #[test]
    fn percent_encode_keeps_unreserved_and_encodes_the_rest() {
        assert_eq!(percent_encode("agent_run_abc-1.2"), "agent_run_abc-1.2");
        assert_eq!(percent_encode("a/b c"), "a%2Fb%20c");
    }
}
