//! `registry-gen` — generates and validates `registry.json` (schema 1) for
//! `aimlapi/atomic-router-plugins`.
//!
//! The index is generated from workspace metadata: `[workspace.metadata.atomic-router]`
//! supplies `contract` and `min_router_version`, each provider crate's
//! `[package.metadata.atomic-router]` supplies the display metadata, and the built
//! `atomic_router_provider_<id>.wasm` in `--wasm-dir` supplies `sha256` and
//! `size_bytes`. The plugin `id` is derived from the package name
//! (`atomic-router-provider-atomic-mail-agentic` → `atomic_mail_agentic`), which is also the asset name
//! `atomic_router_provider_<id>.wasm` and the router's `short_plugin_name` rule.
//!
//! Every plugin entry carries its own release tag `<id>-v<X.Y.Z>`, derived from the
//! crate's `[package].version` (each provider crate owns its version); a legacy plain
//! `vX.Y.Z` tag is still accepted by validation.
//!
//! Modes:
//! - `registry-gen --wasm-dir DIR --out registry.json` writes the index (every plugin,
//!   each at its own `<id>-v<crate version>` tag).
//! - `registry-gen --plugin ID --wasm-dir DIR --out registry.json` updates just that
//!   plugin's entry in the existing index (the per-plugin release workflow builds only
//!   the tagged crate; other entries are kept as-is).
//! - `registry-gen --tag TAG` (optional) asserts every generated entry's version equals
//!   TAG — the release workflow passes the pushed tag.
//! - `... --check` is the strict check: the committed file must match the generated one
//!   in every field except `generated_at` (including `sha256` and `size_bytes`; with
//!   `--plugin`, just that entry). Use it where the wasm bytes are the canonical ones
//!   (the release workflow, against the uploaded asset).
//! - `... --check-metadata` compares platform-independent metadata only: everything
//!   except `generated_at` and each plugin's `sha256` and `size_bytes`. Use it on a build
//!   host whose compiled wasm bytes are not expected to equal the released assets (PR CI).
//! - `registry-gen --validate registry.json` validates a file against schema 1 rules.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::Parser;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const REGISTRY_NAME: &str = "atomic-router-plugins";
const REGISTRY_DESCRIPTION: &str = "Official atomic-router provider plugins";
const REGISTRY_HOMEPAGE: &str = "https://github.com/aimlapi/atomic-router-plugins";
const REGISTRY_MAX_PLUGINS: usize = 256;
const MAX_DEPENDENCIES: usize = 16;
const MAX_TAGS: usize = 8;

#[derive(Parser, Debug)]
#[command(
    name = "registry-gen",
    about = "Generate, check and validate the atomic-router-plugins registry.json (schema 1)"
)]
struct Cli {
    /// Optional release tag assertion: every generated entry's version (`<id>-v<X.Y.Z>`)
    /// must equal it
    #[arg(long)]
    tag: Option<String>,
    /// Only generate / update the entry for this plugin id (merges into the existing
    /// --out registry; used by the per-plugin release workflow)
    #[arg(long)]
    plugin: Option<String>,
    /// Directory containing the built atomic_router_provider_<id>.wasm files
    #[arg(long)]
    wasm_dir: Option<PathBuf>,
    /// Output (or --check comparison) path for registry.json
    #[arg(long)]
    out: Option<PathBuf>,
    /// Strict check against the existing --out file: every field must match except
    /// generated_at (including per-plugin sha256 and size_bytes); exit 1 on drift
    #[arg(long)]
    check: bool,
    /// Platform-independent check against the existing --out file: compare all metadata
    /// (ids, versions, contracts, min_router_version, names, descriptions, tags, category,
    /// dependencies, homepage, author, asset) but ignore generated_at, sha256 and
    /// size_bytes; exit 1 on drift
    #[arg(long, conflicts_with = "check")]
    check_metadata: bool,
    /// Validate an existing registry.json against schema 1 rules and exit
    #[arg(long, value_name = "FILE")]
    validate: Option<PathBuf>,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    if let Some(path) = &cli.validate {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let value: Value = serde_json::from_str(&text)
            .with_context(|| format!("parse {} as JSON", path.display()))?;
        let plugins = validate_registry(&value)
            .with_context(|| format!("{} is not a valid schema 1 registry", path.display()))?;
        println!(
            "{} is valid (schema 1, {plugins} plugin{})",
            path.display(),
            if plugins == 1 { "" } else { "s" }
        );
        return Ok(());
    }
    let wasm_dir = cli.wasm_dir.as_deref().context("--wasm-dir is required")?;
    let out = cli.out.as_deref().context("--out is required")?;
    if let Some(tag) = cli.tag.as_deref()
        && !is_version_tag(tag)
    {
        bail!("--tag must look like <id>-vX.Y.Z (got {tag:?})");
    }

    let generated = generate(wasm_dir, cli.plugin.as_deref())?;
    if let Some(tag) = cli.tag.as_deref() {
        let versions: Vec<String> = generated["plugins"]
            .as_array()
            .map(|plugins| {
                plugins
                    .iter()
                    .filter_map(|plugin| plugin["version"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if versions.iter().any(|version| version != tag) {
            bail!(
                "--tag {tag:?} does not match the generated version(s) {} — a tag is <id>-v<crate version>",
                versions.join(", ")
            );
        }
    }
    // With --plugin the generated fragment is merged into the existing index (if any);
    // without it the generated registry is the whole index.
    let output = if cli.plugin.is_some() {
        merge_plugin(&generated, out)?
    } else {
        generated.clone()
    };
    let plugins = validate_registry(&output)?;
    if cli.check || cli.check_metadata {
        let mode = if cli.check_metadata {
            "metadata check"
        } else {
            "check"
        };
        let existing_text = std::fs::read_to_string(out)
            .with_context(|| format!("read {} for --{mode}", out.display()))?;
        let existing: Value = serde_json::from_str(&existing_text)
            .with_context(|| format!("parse {} as JSON", out.display()))?;
        validate_registry(&existing)
            .with_context(|| format!("{} is not a valid registry", out.display()))?;
        let up_to_date = if let Some(id) = &cli.plugin {
            match (plugin_by_id(&existing, id), plugin_by_id(&generated, id)) {
                (Some(existing), Some(generated)) if cli.check_metadata => {
                    equivalent_plugin_metadata(existing, generated)
                }
                (Some(existing), Some(generated)) => existing == generated,
                _ => false,
            }
        } else if cli.check_metadata {
            equivalent_metadata(&existing, &generated)
        } else {
            equivalent_ignoring_generated_at(&existing, &generated)
        };
        if up_to_date {
            println!("{} is up to date ({plugins} plugins)", out.display());
            return Ok(());
        }
        bail!(
            "{} is out of date ({mode}) — regenerate it with: registry-gen --wasm-dir {} --out {}",
            out.display(),
            wasm_dir.display(),
            out.display()
        );
    }
    std::fs::write(out, render(&output)).with_context(|| format!("write {}", out.display()))?;
    println!("wrote {} ({plugins} plugins)", out.display());
    Ok(())
}

fn plugin_by_id<'a>(registry: &'a Value, id: &str) -> Option<&'a Value> {
    registry
        .get("plugins")
        .and_then(Value::as_array)?
        .iter()
        .find(|plugin| plugin.get("id").and_then(Value::as_str) == Some(id))
}

/// Compares one entry's metadata (ignores `sha256` and `size_bytes`).
fn equivalent_plugin_metadata(a: &Value, b: &Value) -> bool {
    let mut a = a.clone();
    let mut b = b.clone();
    for value in [&mut a, &mut b] {
        if let Some(object) = value.as_object_mut() {
            object.remove("sha256");
            object.remove("size_bytes");
        }
    }
    a == b
}

/// Replaces (or inserts) the generated plugin entry in the existing `--out` registry,
/// keeping every other entry untouched; a missing registry starts a fresh root.
fn merge_plugin(generated: &Value, out: &Path) -> Result<Value> {
    let entry = generated["plugins"]
        .as_array()
        .and_then(|plugins| plugins.first())
        .cloned()
        .context("generated registry has no plugin entry")?;
    let id = entry
        .get("id")
        .and_then(Value::as_str)
        .context("generated plugin entry has no id")?
        .to_string();
    let existing = match std::fs::read_to_string(out) {
        Ok(text) => Some(
            serde_json::from_str::<Value>(&text)
                .with_context(|| format!("parse {} as JSON", out.display()))?,
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).with_context(|| format!("read {}", out.display())),
    };
    let mut root = match existing {
        Some(Value::Object(object)) => object,
        Some(_) => bail!("{} must be a JSON object", out.display()),
        None => {
            let mut root = Map::new();
            root.insert("schema".to_string(), json!(1));
            root.insert("name".to_string(), json!(REGISTRY_NAME));
            root.insert("description".to_string(), json!(REGISTRY_DESCRIPTION));
            root.insert("homepage".to_string(), json!(REGISTRY_HOMEPAGE));
            root
        }
    };
    let mut plugins: Vec<Value> = root
        .get("plugins")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    plugins.retain(|plugin| plugin.get("id").and_then(Value::as_str) != Some(id.as_str()));
    plugins.push(entry);
    plugins.sort_by(|a, b| {
        a.get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("id").and_then(Value::as_str).unwrap_or(""))
    });
    root.insert(
        "generated_at".to_string(),
        generated
            .get("generated_at")
            .cloned()
            .unwrap_or(Value::Null),
    );
    root.insert("plugins".to_string(), Value::Array(plugins));
    Ok(Value::Object(root))
}

fn render(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).expect("serialize registry");
    text.push('\n');
    text
}

fn equivalent_ignoring_generated_at(a: &Value, b: &Value) -> bool {
    let mut a = a.clone();
    let mut b = b.clone();
    if let Some(object) = a.as_object_mut() {
        object.remove("generated_at");
    }
    if let Some(object) = b.as_object_mut() {
        object.remove("generated_at");
    }
    a == b
}

/// Platform-independent comparison: ignores `generated_at` at the root and each plugin's
/// build-host-dependent `sha256` and `size_bytes`; every other field must match.
fn equivalent_metadata(a: &Value, b: &Value) -> bool {
    let mut a = a.clone();
    let mut b = b.clone();
    for value in [&mut a, &mut b] {
        if let Some(object) = value.as_object_mut() {
            object.remove("generated_at");
        }
        if let Some(plugins) = value.get_mut("plugins").and_then(Value::as_array_mut) {
            for plugin in plugins {
                if let Some(object) = plugin.as_object_mut() {
                    object.remove("sha256");
                    object.remove("size_bytes");
                }
            }
        }
    }
    a == b
}

#[derive(Debug, Clone)]
struct WorkspaceMeta {
    contract: String,
    min_router_version: String,
}

#[derive(Debug, Clone)]
struct PluginPackage {
    id: String,
    name: String,
    description: String,
    author: String,
    homepage: Option<String>,
    category: Option<String>,
    tags: Vec<String>,
    dependencies: Vec<String>,
}

fn generate(wasm_dir: &Path, plugin: Option<&str>) -> Result<Value> {
    let metadata = cargo_metadata()?;
    let workspace_root = metadata
        .get("workspace_root")
        .and_then(Value::as_str)
        .context("cargo metadata has no workspace_root")?;
    let workspace_meta = metadata
        .pointer("/metadata/atomic-router")
        .context("missing [workspace.metadata.atomic-router]")?;
    let meta = WorkspaceMeta {
        contract: required_string(workspace_meta, "contract")?,
        min_router_version: required_string(workspace_meta, "min_router_version")?,
    };
    if !is_contract(&meta.contract) {
        bail!(
            "workspace metadata contract {:?} must be X.Y.Z",
            meta.contract
        );
    }
    if !is_semver(&meta.min_router_version) {
        bail!(
            "workspace metadata min_router_version {:?} must be SemVer 2.0.0",
            meta.min_router_version
        );
    }

    let packages = metadata
        .get("packages")
        .and_then(Value::as_array)
        .context("cargo metadata has no packages array")?;
    let mut plugins: BTreeMap<String, Value> = BTreeMap::new();
    for package in packages {
        let manifest = package
            .get("manifest_path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let manifest_path = Path::new(manifest);
        let in_crates_dir = manifest_path
            .parent()
            .and_then(Path::parent)
            .map(|dir| dir == Path::new(workspace_root).join("crates"))
            .unwrap_or(false);
        if !in_crates_dir {
            continue;
        }
        let Some(plugin_meta) = package.pointer("/metadata/atomic-router") else {
            continue;
        };
        if !plugin_meta.is_object() {
            bail!(
                "{}: [package.metadata.atomic-router] must be a table",
                manifest
            );
        }
        let package_name = required_string(package, "name")?;
        let suffix = package_name
            .strip_prefix("atomic-router-provider-")
            .with_context(|| {
                format!("{package_name}: plugin packages must be named atomic-router-provider-<id>")
            })?;
        let id = suffix.replace('-', "_");
        if !is_plugin_id(&id) {
            bail!("{package_name}: derived plugin id {id:?} is not a valid registry id");
        }
        if plugin.is_some_and(|plugin| plugin != id) {
            continue;
        }
        let crate_version = required_string(package, "version")?;
        let tag = plugin_tag(&id, &crate_version);
        let plugin = PluginPackage {
            id: id.clone(),
            name: required_string(plugin_meta, "display_name")?,
            description: required_string(plugin_meta, "description")?,
            author: required_string(plugin_meta, "author")?,
            homepage: optional_string(plugin_meta, "homepage")?,
            category: optional_string(plugin_meta, "category")?,
            tags: optional_string_array(plugin_meta, "tags")?,
            dependencies: optional_string_array(plugin_meta, "dependencies")?,
        };
        let asset = format!("atomic_router_provider_{id}.wasm");
        let wasm_path = wasm_dir.join(&asset);
        let bytes = std::fs::read(&wasm_path)
            .with_context(|| format!("read wasm asset {} (build it first)", wasm_path.display()))?;
        if bytes.is_empty() {
            bail!("{} is empty", wasm_path.display());
        }
        let sha256 = sha256_hex(&bytes);
        let entry = plugin_entry(&plugin, &tag, &meta, &asset, &sha256, bytes.len());
        plugins.insert(id, entry);
    }
    if plugins.is_empty() {
        match plugin {
            Some(id) => bail!(
                "plugin {id:?} not found (no crates/provider-* package with that registry id)"
            ),
            None => bail!("no provider crates with [package.metadata.atomic-router] found"),
        }
    }
    let generated_at = generated_at();
    let mut root = Map::new();
    root.insert("schema".to_string(), json!(1));
    root.insert("name".to_string(), json!(REGISTRY_NAME));
    root.insert("description".to_string(), json!(REGISTRY_DESCRIPTION));
    root.insert("homepage".to_string(), json!(REGISTRY_HOMEPAGE));
    root.insert("generated_at".to_string(), json!(generated_at));
    root.insert(
        "plugins".to_string(),
        Value::Array(plugins.into_values().collect()),
    );
    Ok(Value::Object(root))
}

/// The per-plugin release tag: `<id>-v<X.Y.Z>` — every crate owns its `[package].version`.
fn plugin_tag(id: &str, version: &str) -> String {
    format!("{id}-v{version}")
}

fn plugin_entry(
    plugin: &PluginPackage,
    tag: &str,
    meta: &WorkspaceMeta,
    asset: &str,
    sha256: &str,
    size_bytes: usize,
) -> Value {
    let mut entry = Map::new();
    entry.insert("id".to_string(), json!(plugin.id));
    entry.insert("name".to_string(), json!(plugin.name));
    entry.insert("description".to_string(), json!(plugin.description));
    entry.insert("author".to_string(), json!(plugin.author));
    if let Some(homepage) = &plugin.homepage {
        entry.insert("homepage".to_string(), json!(homepage));
    }
    if let Some(category) = &plugin.category {
        entry.insert("category".to_string(), json!(category));
    }
    entry.insert("tags".to_string(), json!(plugin.tags));
    entry.insert("version".to_string(), json!(tag));
    entry.insert("contract".to_string(), json!(meta.contract));
    entry.insert(
        "min_router_version".to_string(),
        json!(meta.min_router_version),
    );
    entry.insert("asset".to_string(), json!(asset));
    entry.insert("sha256".to_string(), json!(sha256));
    entry.insert("size_bytes".to_string(), json!(size_bytes));
    entry.insert("dependencies".to_string(), json!(plugin.dependencies));
    Value::Object(entry)
}

fn cargo_metadata() -> Result<Value> {
    let output = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .output()
        .context("run cargo metadata")?;
    if !output.status.success() {
        bail!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    serde_json::from_slice(&output.stdout).context("parse cargo metadata JSON")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn generated_at() -> String {
    let epoch = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0)
        });
    format_utc(epoch)
}

/// Formats a Unix timestamp as RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SSZ`) without a date crate.
fn format_utc(epoch: u64) -> String {
    let days = (epoch / 86_400) as i64;
    let secs_of_day = epoch % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn required_string(value: &Value, key: &str) -> Result<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .with_context(|| format!("missing required string `{key}`"))
}

fn optional_string(value: &Value, key: &str) -> Result<Option<String>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(item) => item
            .as_str()
            .map(|text| Some(text.to_string()))
            .with_context(|| format!("`{key}` must be a string")),
    }
}

fn optional_string_array(value: &Value, key: &str) -> Result<Vec<String>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(vec![]),
        Some(item) => {
            let array = item
                .as_array()
                .with_context(|| format!("`{key}` must be an array of strings"))?;
            let mut out = Vec::with_capacity(array.len());
            for entry in array {
                out.push(
                    entry
                        .as_str()
                        .with_context(|| format!("`{key}` entries must be strings"))?
                        .to_string(),
                );
            }
            Ok(out)
        }
    }
}

/// Validates a registry value against schema 1 rules (mirrors the router validator).
/// Returns the plugin count on success.
fn validate_registry(value: &Value) -> Result<usize> {
    let root = value
        .as_object()
        .context("registry must be a JSON object")?;
    match root.get("schema") {
        Some(schema) if schema.as_i64() == Some(1) => {}
        Some(schema) if schema.as_i64().is_some_and(|number| number > 1) => {
            bail!(
                "registry index invalid: schema {} is newer than this router supports (schema 1) — update atomic-router",
                schema
            );
        }
        Some(schema) => bail!("schema must be the integer 1 (got {schema})"),
        None => bail!("missing required field `schema`"),
    }
    for key in ["name", "description", "homepage", "generated_at"] {
        if let Some(field) = root.get(key) {
            let text = field
                .as_str()
                .with_context(|| format!("`{key}` must be a string"))?;
            if text.chars().count() > 256 {
                bail!("`{key}` must be at most 256 characters");
            }
        }
    }
    let plugins = root
        .get("plugins")
        .and_then(Value::as_array)
        .context("`plugins` must be an array")?;
    if plugins.len() > REGISTRY_MAX_PLUGINS {
        bail!(
            "`plugins` has {} entries (max {REGISTRY_MAX_PLUGINS})",
            plugins.len()
        );
    }
    let mut ids = BTreeSet::new();
    for (index, plugin) in plugins.iter().enumerate() {
        let id = validate_plugin(plugin).with_context(|| format!("plugins[{index}]"))?;
        if !ids.insert(id.clone()) {
            bail!("duplicate plugin id `{id}`");
        }
    }
    for (index, plugin) in plugins.iter().enumerate() {
        if let Some(dependencies) = plugin.get("dependencies").and_then(Value::as_array) {
            for dependency in dependencies {
                let dependency = dependency.as_str().unwrap_or_default();
                if !ids.contains(dependency) {
                    bail!(
                        "plugins[{index}].dependencies references `{dependency}`, which is not in the index"
                    );
                }
            }
        }
    }
    Ok(plugins.len())
}

fn validate_plugin(plugin: &Value) -> Result<String> {
    let entry = plugin
        .as_object()
        .context("plugin entry must be an object")?;
    let id = entry
        .get("id")
        .and_then(Value::as_str)
        .context("missing required string `id`")?
        .to_string();
    if !is_plugin_id(&id) {
        bail!("`id` {id:?} must match ^[a-z0-9][a-z0-9_]{{0,31}}$");
    }
    for (key, max) in [("name", 64usize), ("description", 200), ("author", 64)] {
        let text = entry
            .get(key)
            .and_then(Value::as_str)
            .with_context(|| format!("missing required string `{key}`"))?;
        if text.is_empty() || text.chars().count() > max {
            bail!("`{key}` must be 1..={max} characters");
        }
    }
    if let Some(homepage) = entry.get("homepage") {
        let text = homepage.as_str().context("`homepage` must be a string")?;
        if text.chars().count() > 256 || !text.starts_with("https://") {
            bail!("`homepage` must be an https:// URL of at most 256 characters");
        }
    }
    if let Some(category) = entry.get("category") {
        let text = category.as_str().context("`category` must be a string")?;
        if !is_slug(text, 32) {
            bail!("`category` {text:?} must match ^[a-z0-9-]{{1,32}}$");
        }
    }
    if let Some(tags) = entry.get("tags") {
        let tags = tags.as_array().context("`tags` must be an array")?;
        if tags.len() > MAX_TAGS {
            bail!("`tags` must have at most {MAX_TAGS} entries");
        }
        for tag in tags {
            let tag = tag.as_str().context("`tags` entries must be strings")?;
            if !is_slug(tag, 24) {
                bail!("tag {tag:?} must match ^[a-z0-9-]{{1,24}}$");
            }
        }
    }
    let version = entry
        .get("version")
        .and_then(Value::as_str)
        .context("missing required string `version`")?;
    if !is_version_tag(version) {
        bail!("`version` {version:?} must be a release tag <id>-vX.Y.Z (or legacy vX.Y.Z)");
    }
    if let Some((Some(prefix), _)) = tag_parts(version)
        && prefix != id
    {
        bail!("`version` {version:?} must be prefixed with the plugin id: {id}-vX.Y.Z");
    }
    let contract = entry
        .get("contract")
        .and_then(Value::as_str)
        .context("missing required string `contract`")?;
    if !is_contract(contract) {
        bail!("`contract` {contract:?} must match ^\\d+\\.\\d+\\.\\d+$");
    }
    if let Some(min_router_version) = entry.get("min_router_version") {
        let text = min_router_version
            .as_str()
            .context("`min_router_version` must be a string")?;
        if !is_semver(text) {
            bail!("`min_router_version` {text:?} must be SemVer 2.0.0");
        }
    }
    let asset = entry
        .get("asset")
        .and_then(Value::as_str)
        .context("missing required string `asset`")?;
    let expected_asset = format!("atomic_router_provider_{id}.wasm");
    if asset != expected_asset || !is_asset(asset) {
        bail!("`asset` {asset:?} must equal {expected_asset:?}");
    }
    let sha256 = entry
        .get("sha256")
        .and_then(Value::as_str)
        .context("missing required string `sha256`")?;
    if sha256.len() != 64
        || !sha256
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        bail!("`sha256` must be 64 lowercase hex characters");
    }
    if let Some(size_bytes) = entry.get("size_bytes")
        && size_bytes.as_u64().is_none()
    {
        bail!("`size_bytes` must be a non-negative integer");
    }
    if let Some(dependencies) = entry.get("dependencies") {
        let dependencies = dependencies
            .as_array()
            .context("`dependencies` must be an array")?;
        if dependencies.len() > MAX_DEPENDENCIES {
            bail!("`dependencies` must have at most {MAX_DEPENDENCIES} entries");
        }
        for dependency in dependencies {
            let dependency = dependency
                .as_str()
                .context("`dependencies` entries must be strings")?;
            if !is_plugin_id(dependency) {
                bail!("dependency {dependency:?} is not a registry plugin id");
            }
        }
    }
    Ok(id)
}

fn is_plugin_id(value: &str) -> bool {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    value.len() <= 32
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn is_slug(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn is_digits(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|c| c.is_ascii_digit())
}

fn is_prerelease(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

/// Splits a release tag into `(plugin id prefix, version after the v)`: `<id>-vX.Y.Z` has
/// a prefix, a legacy plain `vX.Y.Z` has none.
fn tag_parts(value: &str) -> Option<(Option<&str>, &str)> {
    if let Some(rest) = value.strip_prefix('v') {
        return Some((None, rest));
    }
    let (prefix, rest) = value.split_once("-v")?;
    Some((Some(prefix), rest))
}

fn is_version_tag(value: &str) -> bool {
    let Some((prefix, rest)) = tag_parts(value) else {
        return false;
    };
    if let Some(prefix) = prefix
        && !is_plugin_id(prefix)
    {
        return false;
    }
    let (core, pre) = match rest.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (rest, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3 && parts.iter().all(|part| is_digits(part)) && pre.is_none_or(is_prerelease)
}

fn is_contract(value: &str) -> bool {
    let parts: Vec<&str> = value.split('.').collect();
    parts.len() == 3 && parts.iter().all(|part| is_digits(part))
}

fn is_semver(value: &str) -> bool {
    let (without_build, _build) = match value.split_once('+') {
        Some((left, right)) => (left, Some(right)),
        None => (value, None),
    };
    if let Some(build) = _build
        && !is_prerelease(build)
    {
        return false;
    }
    let (core, pre) = match without_build.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (without_build, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3 && parts.iter().all(|part| is_digits(part)) && pre.is_none_or(is_prerelease)
}

fn is_asset(value: &str) -> bool {
    let Some(id) = value
        .strip_prefix("atomic_router_provider_")
        .and_then(|rest| rest.strip_suffix(".wasm"))
    else {
        return false;
    };
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_plugin(id: &str) -> Value {
        json!({
            "id": id,
            "name": "Plugin",
            "description": "A plugin",
            "author": "aimlapi",
            "homepage": "https://example.com",
            "category": "llm",
            "tags": ["chat"],
            "version": "v0.1.0",
            "contract": "0.4.0",
            "min_router_version": "0.5.0",
            "asset": format!("atomic_router_provider_{id}.wasm"),
            "sha256": "a".repeat(64),
            "size_bytes": 1234,
            "dependencies": []
        })
    }

    fn sample_registry(plugins: Vec<Value>) -> Value {
        json!({
            "schema": 1,
            "name": "atomic-router-plugins",
            "description": "Official atomic-router provider plugins",
            "homepage": "https://github.com/aimlapi/atomic-router-plugins",
            "generated_at": "2026-12-27T00:00:00Z",
            "plugins": plugins
        })
    }

    #[test]
    fn accepts_a_valid_registry_with_dependencies() {
        let mut jobs = sample_plugin("jobs");
        jobs["dependencies"] = json!(["hirebase", "atomic_mail_agentic", "jev"]);
        let registry = sample_registry(vec![
            sample_plugin("hirebase"),
            sample_plugin("atomic_mail_agentic"),
            sample_plugin("jev"),
            jobs,
        ]);
        assert_eq!(validate_registry(&registry).expect("valid"), 4);
    }

    #[test]
    fn accepts_unknown_fields_and_optional_fields() {
        let mut plugin = sample_plugin("fal");
        plugin["future_field"] = json!({"anything": true});
        plugin.as_object_mut().expect("object").remove("homepage");
        plugin.as_object_mut().expect("object").remove("category");
        plugin.as_object_mut().expect("object").remove("tags");
        plugin.as_object_mut().expect("object").remove("size_bytes");
        plugin
            .as_object_mut()
            .expect("object")
            .remove("dependencies");
        let mut registry = sample_registry(vec![plugin]);
        registry["future_top_level"] = json!(42);
        assert_eq!(validate_registry(&registry).expect("valid"), 1);
    }

    #[test]
    fn rejects_schema_two_with_the_newer_schema_message() {
        let mut registry = sample_registry(vec![]);
        registry["schema"] = json!(2);
        let error = validate_registry(&registry).expect_err("schema 2");
        assert!(error.to_string().contains("schema 2 is newer"));
    }

    #[test]
    fn rejects_bad_entries() {
        type Mutation = fn(&mut Value);
        let cases: Vec<(&str, Mutation)> = vec![
            ("bad id", |p| p["id"] = json!("OpenRouter")),
            ("bad asset", |p| p["asset"] = json!("provider.wasm")),
            ("asset/id mismatch", |p| {
                p["asset"] = json!("atomic_router_provider_other.wasm")
            }),
            ("short sha", |p| p["sha256"] = json!("abc")),
            ("uppercase sha", |p| p["sha256"] = json!("A".repeat(64))),
            ("bad version", |p| p["version"] = json!("0.1.0")),
            ("version without plugin prefix", |p| {
                p["version"] = json!("other-v0.1.0")
            }),
            ("bad contract", |p| p["contract"] = json!("v0.4.0")),
            ("bad min_router_version", |p| {
                p["min_router_version"] = json!("0.5")
            }),
            ("bad category", |p| p["category"] = json!("LLM")),
            ("bad tag", |p| p["tags"] = json!(["not a tag"])),
            ("too many tags", |p| {
                p["tags"] = json!(["a", "b", "c", "d", "e", "f", "g", "h", "i"])
            }),
            ("bad homepage", |p| {
                p["homepage"] = json!("http://example.com")
            }),
            ("missing dependency", |p| {
                p["dependencies"] = json!(["hirebase"])
            }),
            ("negative size", |p| p["size_bytes"] = json!(-1)),
        ];
        for (name, mutate) in cases {
            let mut plugin = sample_plugin("fal");
            mutate(&mut plugin);
            let registry = sample_registry(vec![plugin]);
            assert!(
                validate_registry(&registry).is_err(),
                "case `{name}` should be rejected"
            );
        }
    }

    #[test]
    fn rejects_duplicate_ids() {
        let registry = sample_registry(vec![sample_plugin("fal"), sample_plugin("fal")]);
        assert!(validate_registry(&registry).is_err());
    }

    #[test]
    fn check_ignores_only_generated_at() {
        let a = sample_registry(vec![sample_plugin("fal")]);
        let mut b = a.clone();
        b["generated_at"] = json!("2030-01-01T00:00:00Z");
        assert!(equivalent_ignoring_generated_at(&a, &b));
        b["plugins"][0]["sha256"] = json!("b".repeat(64));
        assert!(!equivalent_ignoring_generated_at(&a, &b));
    }

    #[test]
    fn metadata_check_ignores_generated_at_hash_and_size_only() {
        let a = sample_registry(vec![sample_plugin("fal")]);
        let mut b = a.clone();
        b["generated_at"] = json!("2030-01-01T00:00:00Z");
        b["plugins"][0]["sha256"] = json!("b".repeat(64));
        b["plugins"][0]["size_bytes"] = json!(999_999);
        assert!(equivalent_metadata(&a, &b));
        // ...but strict check still catches the hash/size change.
        assert!(!equivalent_ignoring_generated_at(&a, &b));

        fn assert_caught(a: &Value, name: &str, mutate: fn(&mut Value)) {
            let mut changed = a.clone();
            mutate(&mut changed["plugins"][0]);
            assert!(
                !equivalent_metadata(a, &changed),
                "metadata check should catch a {name} change"
            );
        }
        assert_caught(&a, "version", |p| p["version"] = json!("v0.2.0"));
        assert_caught(&a, "dependencies", |p| {
            p["dependencies"] = json!(["hirebase"])
        });
        assert_caught(&a, "description", |p| p["description"] = json!("changed"));
        assert_caught(&a, "asset", |p| {
            p["asset"] = json!("atomic_router_provider_other.wasm")
        });
        assert_caught(&a, "contract", |p| p["contract"] = json!("0.5.0"));
    }

    #[test]
    fn entry_has_the_schema_fields_and_derives_id_from_package_name() {
        let plugin = PluginPackage {
            id: "atomic_mail_agentic".to_string(),
            name: "Atomic Mail".to_string(),
            description: "Mail".to_string(),
            author: "aimlapi".to_string(),
            homepage: Some("https://atomicmail.ai".to_string()),
            category: Some("email".to_string()),
            tags: vec!["mail".to_string()],
            dependencies: vec![],
        };
        let meta = WorkspaceMeta {
            contract: "0.4.0".to_string(),
            min_router_version: "0.5.0".to_string(),
        };
        let entry = plugin_entry(
            &plugin,
            &plugin_tag("atomic_mail_agentic", "0.1.0"),
            &meta,
            "atomic_router_provider_atomic_mail_agentic.wasm",
            &"c".repeat(64),
            42,
        );
        assert_eq!(entry["id"], "atomic_mail_agentic");
        assert_eq!(
            entry["asset"],
            "atomic_router_provider_atomic_mail_agentic.wasm"
        );
        assert_eq!(entry["version"], "atomic_mail_agentic-v0.1.0");
        assert_eq!(entry["contract"], "0.4.0");
        assert_eq!(entry["min_router_version"], "0.5.0");
        assert_eq!(entry["size_bytes"], 42);
        let registry = sample_registry(vec![entry]);
        assert_eq!(validate_registry(&registry).expect("valid"), 1);
        let package = "atomic-router-provider-atomic-mail-agentic";
        let suffix = package
            .strip_prefix("atomic-router-provider-")
            .expect("prefix");
        assert_eq!(suffix.replace('-', "_"), "atomic_mail_agentic");
    }

    #[test]
    fn formats_utc_timestamps() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(1_798_329_600), "2026-12-27T00:00:00Z");
        assert_eq!(format_utc(1_709_164_800), "2024-02-29T00:00:00Z");
    }

    #[test]
    fn sha256_hex_is_lowercase_64_hex() {
        let hex = sha256_hex(b"abc");
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn version_tags_accept_plugin_prefix_and_legacy_plain() {
        assert!(is_version_tag("exa-v0.1.0"));
        assert!(is_version_tag("atomic_mail_agentic-v1.2.3-rc.1"));
        assert!(is_version_tag("v0.1.0"));
        assert!(is_version_tag("v1.2.3-beta.2"));
        assert!(!is_version_tag("0.1.0"));
        assert!(!is_version_tag("exa-v0.1"));
        assert!(!is_version_tag("Exa-v0.1.0"));
        assert!(!is_version_tag("exa-v1.2.3_4"));
        assert_eq!(tag_parts("exa-v0.1.0"), Some((Some("exa"), "0.1.0")));
        assert_eq!(tag_parts("v0.1.0"), Some((None, "0.1.0")));
        assert_eq!(tag_parts("exa-0.1.0"), None);
        assert_eq!(plugin_tag("exa", "0.1.0"), "exa-v0.1.0");
    }

    #[test]
    fn prefixed_version_must_match_the_entry_id() {
        let mut plugin = sample_plugin("fal");
        plugin["version"] = json!("fal-v0.2.0");
        let registry = sample_registry(vec![plugin.clone()]);
        assert!(validate_registry(&registry).is_ok());
        plugin["version"] = json!("monid-v0.2.0");
        let registry = sample_registry(vec![plugin]);
        let error = validate_registry(&registry).expect_err("prefix mismatch");
        assert!(format!("{error:#}").contains("prefixed with the plugin id"));
    }

    #[test]
    fn merge_plugin_replaces_one_entry_and_keeps_the_rest() {
        let dir = std::env::temp_dir().join(format!("registry-gen-merge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let out = dir.join("registry.json");
        let existing = sample_registry(vec![sample_plugin("fal"), sample_plugin("monid")]);
        std::fs::write(&out, render(&existing)).expect("write");
        let mut fresh = sample_plugin("monid");
        fresh["version"] = json!("monid-v0.3.0");
        fresh["sha256"] = json!("b".repeat(64));
        fresh["size_bytes"] = json!(77);
        let generated = sample_registry(vec![fresh]);
        let merged = merge_plugin(&generated, &out).expect("merged");
        let ids: Vec<&str> = merged["plugins"]
            .as_array()
            .expect("plugins")
            .iter()
            .map(|plugin| plugin["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, vec!["fal", "monid"]);
        assert_eq!(merged["plugins"][0]["version"], "v0.1.0");
        assert_eq!(merged["plugins"][1]["version"], "monid-v0.3.0");
        assert_eq!(merged["plugins"][1]["size_bytes"], 77);
        assert!(validate_registry(&merged).is_ok());

        // A new plugin id is inserted; a missing registry starts a fresh root.
        let mut exa = sample_plugin("exa");
        exa["version"] = json!("exa-v0.1.0");
        let merged = merge_plugin(&sample_registry(vec![exa]), &out).expect("merged");
        let ids: Vec<&str> = merged["plugins"]
            .as_array()
            .expect("plugins")
            .iter()
            .map(|plugin| plugin["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, vec!["exa", "fal", "monid"]);
        let fresh_path = dir.join("fresh.json");
        let _ = std::fs::remove_file(&fresh_path);
        let mut exa = sample_plugin("exa");
        exa["version"] = json!("exa-v0.1.0");
        let merged = merge_plugin(&sample_registry(vec![exa]), &fresh_path).expect("fresh");
        assert_eq!(merged["schema"], 1);
        assert_eq!(merged["plugins"].as_array().expect("plugins").len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn plugin_metadata_comparison_ignores_hash_and_size_only() {
        let a = sample_plugin("exa");
        let mut b = a.clone();
        b["sha256"] = json!("b".repeat(64));
        b["size_bytes"] = json!(9);
        assert!(equivalent_plugin_metadata(&a, &b));
        b["version"] = json!("exa-v0.1.0");
        assert!(!equivalent_plugin_metadata(&a, &b));
        b["version"] = a["version"].clone();
        b["description"] = json!("changed");
        assert!(!equivalent_plugin_metadata(&a, &b));
        assert_eq!(
            plugin_by_id(&sample_registry(vec![a.clone()]), "exa"),
            Some(&a)
        );
        assert_eq!(plugin_by_id(&sample_registry(vec![a]), "fal"), None);
    }
}
