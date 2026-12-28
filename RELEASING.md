# Releasing

Releases are per-plugin SemVer tags `<id>-v<X.Y.Z>` (for example `exa-v0.1.0`), where
`X.Y.Z` equals the provider crate's own `[package].version` in
`crates/provider-<id>/Cargo.toml`. A tag builds and uploads only that plugin's wasm
(`atomic_router_provider_<id>.wasm`) to its own GitHub release and updates only its entry
in `registry.json` (the entry's `version` is the tag). Every plugin has its own release
cycle. Released tags are immutable.

Legacy repo-wide tags (`v0.1.0`, `v0.2.0`) carried every wasm in one release and their
registry entries use a plain `vX.Y.Z` version, which the router and validator still
accept. `v0.2.0` was the full-catalog release: 7 plugins on contract 0.4.0 requiring
atomic-router >= 0.6.0, with `atomic_mail_agentic` as the only mail plugin (API-key
`atomic_mail` removed, D301), openrouter 625 models + 133 entries, fal 1,497 catalog
entries (0 models; 1,465 own schemas, 1,447 priced; + `fal_schema`/`fal_request_get`), monid
5,300 entries + 9 embedding models.

## Checklist

1. Make sure `main` is green (CI `verify`, `drift`, `conformance` — drift and conformance
   only run once `ROUTER_PINNED_TAG` exists on atomic-router).
2. Bump the crate's `[package].version` in `crates/provider-<id>/Cargo.toml`, run
   `cargo update -w` so `Cargo.lock` records the new version, and update the README/Cargo
   metadata if needed.
3. Run the full verification list from `AGENTS.md` locally (`registry-gen --check-metadata`
   for the PR check; the release workflow runs the strict `--check` against the uploaded
   asset — wasm `sha256`/`size_bytes` are build-host dependent, so a local wasm build is
   not expected to match the committed hashes). Regenerate the entry in the same PR:
   `registry-gen --plugin <id> --wasm-dir target/wasm32-wasip2/release --out registry.json`.
4. Open a PR to `main` and get it merged (branch protection requires a PR and passing
   checks).
5. Tag and push: `git tag <id>-vX.Y.Z && git push origin <id>-vX.Y.Z` (the tag must equal
   `<id>-v` + the crate version).
6. The `Release` workflow then:
   - parses the tag into `<id>` and `X.Y.Z`, checks the crate's `[package].version`, and
     checks the committed `registry.json` entry is not newer than the tag;
   - builds only `atomic-router-provider-<id>`
     (`target/wasm32-wasip2/release/atomic_router_provider_<id>.wasm`);
   - writes `SHA256SUMS` (and `SHA256SUMS.minisig` when the `MINISIGN_SECRET_KEY` secret
     is configured — optional);
   - uploads the wasm, `SHA256SUMS` (+ signature) and `registry.schema.json` to the
     GitHub release for the tag;
   - downloads the uploaded asset back, runs
     `registry-gen --plugin <id> --tag <tag> --wasm-dir <assets> --out registry.json`
     (updates that entry, keeping the other entries), validates the index, runs the strict
     `registry-gen --plugin <id> --tag <tag> --wasm-dir <assets> --out registry.json --check`,
     and checks the entry's `sha256`/`size_bytes` against the uploaded asset;
   - commits `registry.json` to `main` (`registry: <tag>`) — assets first, then the index
     commit, so a reader never sees a version whose assets are not uploaded yet.
7. Verify the published index: `curl -sS
   https://raw.githubusercontent.com/aimlapi/atomic-router-plugins/main/registry.json | jq
   '.plugins[] | {id, version, sha256}'` and compare with the release's `SHA256SUMS`.

Manual dispatch (`workflow_dispatch`) runs the same jobs for the checked-out tag.

## Minisign

`MINISIGN_SECRET_KEY` is optional: when set, `SHA256SUMS` is signed and
`SHA256SUMS.minisig` is uploaded; when unset the step is skipped and the release is
unsigned. The index itself is sha256-pinned and trusted via GitHub owner (the router does
not verify a signature on `registry.json`).

## Branch protection (set once, by the repository manager/integration)

`main` is protected by the repository ruleset `main`: pull request required (0 approvals)
and required status checks `verify`, `drift`, `conformance`. Bypass actors: repository
admins (`RepositoryRole` 5) and deploy keys (`DeployKey`), so the `Release` workflow can
commit `registry.json` directly to `main`.

The release job pushes with the repository deploy key stored in the
`REGISTRY_DEPLOY_KEY` Actions secret (the GitHub Actions integration cannot be added as a
repo-ruleset bypass actor on this organization — the API returns `Actor GitHub Actions
integration must be part of the ruleset source or owner organization`). If the secret or
deploy key is missing, the job falls back to `GITHUB_TOKEN` and its push to `main` is
rejected by the ruleset.

Applied ruleset (`gh api repos/aimlapi/atomic-router-plugins/rulesets/30590937`):

```json
{
  "name": "main",
  "target": "branch",
  "enforcement": "active",
  "conditions": {"ref_name": {"include": ["refs/heads/main"], "exclude": []}},
  "rules": [
    {"type": "pull_request", "parameters": {"required_approving_review_count": 0,
      "dismiss_stale_reviews_on_push": false, "require_code_owner_review": false,
      "require_last_push_approval": false, "required_review_thread_resolution": false}},
    {"type": "required_status_checks", "parameters": {"strict_required_status_checks_policy": false,
      "required_status_checks": [{"context": "verify"}, {"context": "drift"}, {"context": "conformance"}]}}
  ],
  "bypass_actors": [
    {"actor_id": null, "actor_type": "DeployKey", "bypass_mode": "always"},
    {"actor_id": 5, "actor_type": "RepositoryRole", "bypass_mode": "always"}
  ]
}
```

Suggested setup:

```sh
gh api -X POST repos/aimlapi/atomic-router-plugins/rulesets --input - <<'JSON'
{
  "name": "main",
  "target": "branch",
  "enforcement": "active",
  "conditions": {"ref_name": {"include": ["refs/heads/main"], "exclude": []}},
  "rules": [
    {"type": "pull_request", "parameters": {"required_approving_review_count": 0,
      "dismiss_stale_reviews_on_push": false, "require_code_owner_review": false,
      "require_last_push_approval": false, "required_review_thread_resolution": false}},
    {"type": "required_status_checks", "parameters": {"strict_required_status_checks_policy": false,
      "required_status_checks": [{"context": "verify"}, {"context": "drift"}, {"context": "conformance"}]}}
  ],
  "bypass_actors": [
    {"actor_id": null, "actor_type": "DeployKey", "bypass_mode": "always"},
    {"actor_id": 5, "actor_type": "RepositoryRole", "bypass_mode": "always"}
  ]
}
JSON

# release registry push key (write deploy key) + secret
ssh-keygen -q -t ed25519 -N '' -f /tmp/registry_deploy_key
gh api repos/aimlapi/atomic-router-plugins/keys \
  -f title='release registry push (ruleset bypass)' \
  -f key="$(cat /tmp/registry_deploy_key.pub)" -F read_only=false
gh secret set REGISTRY_DEPLOY_KEY --repo aimlapi/atomic-router-plugins \
  < /tmp/registry_deploy_key
```
