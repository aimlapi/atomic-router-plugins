# AGENTS.md — atomic-router-plugins

Workspace for the official atomic-router provider plugins and the registry index. Read
`RELEASING.md` before cutting a release.

## Layout

- `sdk/` — vendored copy of atomic-router's `crates/provider-sdk` (`wit-bindgen` bindings
  for `atomic-router:provider@0.4.0`; its `wit_bindgen::generate!` path is `../wit`).
- `wit/provider.wit` + `wit/deps/` — vendored provider contract 0.4.0 (`wasi:clocks`,
  `wasi:random`, `wasi:filesystem` imports). Do not edit by hand; the contract is owned
  by atomic-router.
- `crates/provider-<id>/` — one wasm guest crate per plugin, named
  `atomic-router-provider-<id>` (`crate-type = ["cdylib"]`, wasm
  `atomic_router_provider_<id>.wasm` where `id` uses `_` for `-`). Each crate has
  `[package.metadata.atomic-router]` (`display_name`, `description`, `category`, `tags`,
  `homepage`, `author`, optional `dependencies`).
- `crates/registry-gen/` — host binary that generates, checks and validates
  `registry.json` (schema 1).
- `registry.json` — generated index at the repo root; **never edit by hand**.
- `registry.schema.json` — JSON Schema 2020-12 for `registry.json`.
- `.github/workflows/ci.yml`, `release.yml` — CI and release automation.

## Catalog (v0.2.0)

All plugins use contract `0.4.0` and require atomic-router >= `0.6.0`. Full-catalog sizes
synced from each provider (snapshot v2, per-entry 16 KiB input-schema cap, 64 MiB descriptor
cap): `openrouter` 625 models across six surfaces + 133 entries; `fal` 1,497 catalog
entries (0 models; 1,435 media, 62 tool; 1,465 own schemas, 1,447 priced) +
`fal_schema`/`fal_request_get`; `monid` 5,300 entries (5,292 pinned + 8 static; 5,285 own
schemas) + 9 embedding models. `atomic_mail_agentic` is the only mail
plugin (OAuth; the API-key `atomic_mail` from v0.1.0 was removed in v0.2.0, D301) and
`jobs` depends on it. `anyapi` syncs the full AnyAPI catalog (622 SKUs) into pinned `anyapi_<sku>` entries + 6 static tools (`anyapi` skill); `apollo` syncs the Apollo OpenAPI document (87 operations) into pinned `apollo_<operation>` entries (`apollo` skill); `exa` has six static web-search tools (`exa_search`, `exa_answer`,
`exa_contents`, `exa_find_similar`, `exa_agent_run`, `exa_agent_run_get`) + an `exa` skill;
the router's bundled `aimlapi` provider covers 448 models + 1,348
entries (router repo, `crates/provider-aimlapi`).

## How to add a plugin

1. Create `crates/provider-<id>/` named `atomic-router-provider-<id>` (use `-` in the
   package name; the registry id and asset use `_`). Depend on
   `atomic-router-provider-sdk = { path = "../../sdk" }`, set `crate-type = ["cdylib"]`,
   `[lints] workspace = true`, and add the crate to `[workspace].members` in `Cargo.toml`.
2. Add `[package.metadata.atomic-router]` with `display_name`, `description`, `category`,
   `tags`, `homepage`, `author` (and `dependencies = ["<id>", ...]` if the plugin calls
   other registry plugins). Registry ids are `^[a-z0-9][a-z0-9_]{0,31}$`; asset names are
   `atomic_router_provider_<id>.wasm`.
3. Implement the `atomic_router_provider_sdk::exports::atomic_router::provider::provider::Guest`
   trait (`describe`, `install`, `sync`, `invoke`) and call
   `atomic_router_provider_sdk::export!(Component)`. Set `CONTRACT` to
   `atomic-router:provider@0.4.0`.
4. Add unit tests (host target, mocked `Transport`). Skills live next to the crate as
   `SKILL.md` and are embedded with `include_str!("../SKILL.md")`.
5. Set the crate's own `[package].version` (e.g. `0.1.0`; never `version.workspace`),
   run the verification commands below, then regenerate `registry.json`
   (`registry-gen --wasm-dir target/wasm32-wasip2/release --out registry.json`) — the
   entry's `version` is derived as `<id>-v<crate version>` and the release workflow
   refreshes it against the uploaded asset anyway.
6. Update the table in `README.md`.

## Verification (must pass before any commit)

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
# build all 8 wasms (one -p per crate)
for crate in openrouter fal monid hirebase atomic-mail-agentic jev jobs exa; do
  cargo build --release --target wasm32-wasip2 -p "atomic-router-provider-$crate"
done
cargo run -p atomic-router-registry-gen -- \
  --wasm-dir target/wasm32-wasip2/release --out registry.json --check-metadata
# strict (all fields incl. sha256/size_bytes) only when the wasm bytes are the released ones:
cargo run -p atomic-router-registry-gen -- \
  --wasm-dir target/wasm32-wasip2/release --out registry.json --check
# one plugin only (the release workflow's path): update its entry, then check it
cargo run -p atomic-router-registry-gen -- --plugin <id> --tag <id>-v<X.Y.Z> \
  --wasm-dir <release-assets> --out registry.json
cargo run -p atomic-router-registry-gen -- --validate registry.json
python3 scripts/validate_registry.py --require-jsonschema registry.json registry.schema.json
cargo machete --skip-target-dir
cargo deny --offline check bans
```

`registry-gen --check-metadata` compares all platform-independent metadata (ids, versions,
contracts, `min_router_version`, names/descriptions/tags/category/dependencies/homepage/
author/asset) and ignores `generated_at`, `sha256` and `size_bytes` — wasm bytes differ
between build hosts. Each entry's `version` is the per-plugin release tag
`<id>-v<crate version>` (a legacy plain `vX.Y.Z` is still accepted). `--plugin <id>`
restricts generation to one plugin and merges its entry into the existing registry;
`--tag <tag>` asserts the generated version equals the tag. The strict `--check` is for
the release workflow, where `--wasm-dir` holds the uploaded release asset. CI also runs the conformance CLI (`atomic-router-conformance`) on every built wasm and a
WIT drift diff against atomic-router at `ROUTER_PINNED_TAG` (env in
`.github/workflows/ci.yml`, starts `v0.5.0`). Both steps skip gracefully while that tag is
not yet published; it stays `v0.5.0` through the v0.2.0 plugins release (contract 0.4.0
is unchanged, D302) and must be bumped to `v0.6.0` once the atomic-router v0.6.0 tag
exists, then re-run.

## Contract bump procedure

The provider contract is owned by atomic-router; this repo consumes it.

1. Wait for the atomic-router release tag that carries the new contract (e.g. `v0.5.0`).
2. Copy `wit/provider.wit` and `wit/deps/` from that tag into `wit/`, and copy
   `crates/provider-sdk/src/lib.rs` into `sdk/src/lib.rs` with the generate path changed
   from `../../wit` to `../wit` (this repo's `sdk/` sits at the root, so `../wit` is the
   repo-root `wit/`). Update the doc comment's contract version.
3. Bump `[workspace.metadata.atomic-router]` in `Cargo.toml`: `contract` to the new
   contract version (e.g. `0.5.0`) and `min_router_version` to that atomic-router release
   (e.g. `v0.5.0` → `0.5.0`) in the same commit.
4. Bump every plugin's `CONTRACT` constant and descriptor `contract` (and the tests that
   assert it) to `atomic-router:provider@<new>`.
5. Set `ROUTER_PINNED_TAG` in `.github/workflows/ci.yml` to the new tag, run the full
   verification list (the drift and conformance jobs must now run, not skip), and bump the
   workspace version for the next release (see `RELEASING.md`).

Never add a git dependency on atomic-router; the SDK and WIT stay vendored and are
verified by the drift diff.

## Release procedure

See [`RELEASING.md`](./RELEASING.md). Summary: releases are per-plugin tags
`<id>-v<X.Y.Z>` (e.g. `exa-v0.1.0`). Bump the crate's `[package].version` in
`crates/provider-<id>/Cargo.toml` and `Cargo.lock`, commit on `main` via PR, tag
`<id>-vX.Y.Z`, push the tag. The release workflow checks the tag matches the crate
version, builds only that plugin's wasm, uploads it with `SHA256SUMS` (+
`SHA256SUMS.minisig` when `MINISIGN_SECRET_KEY` is set) and `registry.schema.json` to its
own GitHub release, updates just its `registry.json` entry against the uploaded asset,
verifies every sha256, and commits `registry.json` to `main`. `registry.json` is generated
— never edit it by hand.
