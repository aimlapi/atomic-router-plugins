# atomic-router-plugins

The official plugin registry for [atomic-router](https://github.com/aimlapi/atomic-router):
eight sandboxed WebAssembly provider plugins (`atomic-router:provider@0.4.0`), built and
released from this repository, plus the generated `registry.json` that atomic-router reads
as its default registry (`github:aimlapi/atomic-router-plugins`).

The provider contract, WIT definition and guest SDK are vendored here (`wit/`, `sdk/`) and
tracked against a pinned atomic-router release tag (`ROUTER_PINNED_TAG` in
`.github/workflows/ci.yml`); a CI job diffs `wit/provider.wit` against the router's copy
and fails on drift. Plugins require atomic-router **>= 0.6.0** (contract **0.4.0**).

## Plugins

v0.3.0 ships eight plugins (all contract `0.4.0`, router >= `0.6.0`):

| id | Crate | Surfaces / catalog | Auth |
| --- | --- | --- | --- |
| `openrouter` | `crates/provider-openrouter` | 625 models across six surfaces (chat 402, embedding 42, decision 56, realtime 28, TTS 56, STT 41) with live pricing; 133 entries (70 image, 37 video, 1 3D, 13 rerank, 11 server tools, `or_video_get`); chat, embedding, decision, realtime, TTS/STT and media/tool invoke | `api_key` |
| `fal` | `crates/provider-fal` | 1,497 endpoint entries (0 model rows; 1,435 media, 62 tool): 1,465 with their own input schema (32 generic + `schema_unavailable`), 1,447 unit-priced (50 unpriced); plus `fal_schema` and `fal_request_get` (1,499 entries total); queue flows with per-entry timeouts | `api_key` |
| `monid` | `crates/provider-monid` | 5,300 tool entries (5,292 pinned from the public catalog: 5,285 own inspect schemas, 7 generic + `schema_unavailable`; all priced, 445 zero/free; + 8 static) and 9 embedding models; `monid` skill | `api_key` |
| `hirebase` | `crates/provider-hirebase` | 16 job-market tools + `hirebase` skill | `api_key` |
| `atomic_mail_agentic` | `crates/provider-atomic-mail-agentic` | 14 hosted Atomic Mail MCP `mail_*` tools + `atomic-mail` skill | OAuth (`oauth` setting, RFC 9728/8414 discovery, DCR, PKCE S256) |
| `jev` | `crates/provider-jev` | decision surface (`choice`, `noul`, `score`, `box`); live models | `api_key` |
| `jobs` | `crates/provider-jobs` | seven `jobs_*` workflow tools (incl. `jobs_find_social` for X/LinkedIn search) + `jobs` skill | none; depends on `hirebase`, `atomic_mail_agentic`, `jev`, `anyapi`, `apollo` |
| `exa` | `crates/provider-exa` | six web-search tools (`exa_search`, `exa_answer`, `exa_contents`, `exa_find_similar`, `exa_agent_run`, `exa_agent_run_get`) + `exa` skill | `api_key` |
| `anyapi` | `crates/provider-anyapi` | full sync catalog: one pinned `anyapi_<sku>` entry per AnyAPI SKU (622) + 6 static tools (`anyapi_catalog`, `anyapi_describe`, `anyapi_quote`, `anyapi_run`, `anyapi_result`, `anyapi_balance`) + `anyapi` skill | `api_key` |
| `apollo` | `crates/provider-apollo` | full OpenAPI catalog: one pinned `apollo_<operation>` entry per Apollo operation (87) + `apollo` skill | `api_key` |

`atomic_mail_agentic` is the only mail plugin: it talks to `https://mcp.atomicmail.ai/mcp`
with an Atomic Mail account OAuth access token injected by the router host. The API-key
`atomic_mail` plugin from v0.1.0 was removed in v0.2.0 (D301): existing `atomic_mail`
installs are not auto-migrated — remove `atomic_mail`, install `atomic_mail_agentic` and
connect an Atomic Mail account via OAuth.

The router's bundled `aimlapi` provider (router repo, `crates/provider-aimlapi`) covers the
full AI/ML API catalog: 448 models (chat 363, decision 12, TTS 24, STT 24, embedding 15,
realtime 10) and 1,348 tools/media entries (371 per-model media + 968 Agent Tools + 9
generic).

## Layout

```
Cargo.toml                     # workspace: sdk + 8 provider crates + crates/registry-gen
rust-toolchain.toml            # pinned toolchain (same as atomic-router)
sdk/                           # vendored atomic-router-provider-sdk (guest bindings)
wit/provider.wit               # vendored provider contract 0.4.0 (+ wit/deps wasi)
crates/provider-<id>/          # the 8 plugins (sources, tests, SKILL.md, metadata)
crates/registry-gen/           # generates / checks / validates registry.json
registry.json                  # generated index (never edit by hand)
registry.schema.json           # JSON Schema 2020-12 for registry.json (schema 1)
scripts/validate_registry.py   # schema + cross-entry validation helper
.github/workflows/{ci,release}.yml
```

## Install

The router reads `https://github.com/aimlapi/atomic-router-plugins/raw/HEAD/registry.json`
by default; add `registry:fal` (or any registry id) to `[plugins] default` or install from
the admin UI / `admin_plugins_install`. Assets are served from GitHub Releases:
`https://github.com/aimlapi/atomic-router-plugins/releases/download/<tag>/<asset>`.

## Development

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2 -p atomic-router-provider-openrouter  # … all 8
cargo run -p atomic-router-registry-gen -- \
  --wasm-dir target/wasm32-wasip2/release --out registry.json
# local/PR check: metadata only (ignores generated_at, sha256, size_bytes — wasm bytes are
# build-host dependent); CI (verify) runs this
cargo run -p atomic-router-registry-gen -- \
  --wasm-dir target/wasm32-wasip2/release --out registry.json --check-metadata
# strict check: every field incl. sha256/size_bytes must match the wasm bytes in --wasm-dir;
# the release workflow runs this against the uploaded release asset
cargo run -p atomic-router-registry-gen -- \
  --wasm-dir target/wasm32-wasip2/release --out registry.json --check
# one plugin only — what a per-plugin release runs: update its entry, then check it
cargo run -p atomic-router-registry-gen -- --plugin exa \
  --wasm-dir target/wasm32-wasip2/release --out registry.json
cargo run -p atomic-router-registry-gen -- --validate registry.json
python3 scripts/validate_registry.py --require-jsonschema registry.json registry.schema.json
cargo machete --skip-target-dir
cargo deny --offline check bans
```

`registry.json` is generated by `registry-gen` from each crate's
`[package.metadata.atomic-router]` and the built wasm bytes — never edit it by hand.
Every provider crate owns its `[package].version` and has its own release cycle: tag
`<id>-v<X.Y.Z>` (e.g. `exa-v0.1.0`), a release holding only that plugin's wasm, and an
entry `version` equal to that tag (`registry-gen` derives it from the crate version).
`--check-metadata` verifies the platform-independent metadata on any build host;
`--check` is strict and must be run against the canonical release wasm bytes (the release
workflow updates and checks just the tagged plugin's entry against the uploaded asset).
See [`AGENTS.md`](./AGENTS.md) for the plugin, release and contract-bump procedures and
[`RELEASING.md`](./RELEASING.md) for the release checklist and branch protection.

## License

Apache-2.0 — see [`LICENSE`](./LICENSE). Security reports: [`SECURITY.md`](./SECURITY.md).
