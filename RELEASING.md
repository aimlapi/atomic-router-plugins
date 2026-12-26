# Releasing

Releases are repo-wide SemVer tags `vX.Y.Z` where `X.Y.Z` equals
`[workspace.package].version` in `Cargo.toml`. Every plugin entry in `registry.json` gets
that tag; all eight wasm assets are uploaded to that one GitHub release. Released tags are
immutable.

## Checklist

1. Make sure `main` is green (CI `verify`, `drift`, `conformance` — drift and conformance
   only run once `ROUTER_PINNED_TAG` exists on atomic-router).
2. Bump `[workspace.package].version` in `Cargo.toml`, run `cargo update -w` so
   `Cargo.lock` records the new version, and update the README/Cargo metadata if needed.
3. Run the full verification list from `AGENTS.md` locally (`registry-gen --check-metadata`
   for the PR check; the release workflow runs the strict `--check` against the uploaded
   assets — wasm `sha256`/`size_bytes` are build-host dependent, so a local wasm build is
   not expected to match the committed hashes).
4. Open a PR to `main` and get it merged (branch protection requires a PR and passing
   checks).
5. Tag and push: `git tag vX.Y.Z && git push origin vX.Y.Z`.
6. The `Release` workflow then:
   - verifies the tag equals the workspace version and that the committed
     `registry.json` plugin versions are uniform and not newer than the tag;
   - builds the 8 wasms (`target/wasm32-wasip2/release/atomic_router_provider_*.wasm`);
   - writes `SHA256SUMS` (and `SHA256SUMS.minisig` when the `MINISIGN_SECRET_KEY` secret
     is configured — optional);
   - uploads the 8 wasms, `SHA256SUMS` (+ signature) and `registry.schema.json` to the
     GitHub release;
   - downloads the uploaded release assets back, runs
     `registry-gen --tag vX.Y.Z --wasm-dir <assets> --out registry.json`, validates the
     index, runs the strict `registry-gen --tag vX.Y.Z --wasm-dir <assets> --out
     registry.json --check` (all fields including `sha256`/`size_bytes`), and checks every
     entry's `sha256`/`size_bytes`/`version` against the uploaded assets;
   - commits `registry.json` to `main` (`registry: vX.Y.Z`) — assets first, then the index
     commit, so a reader never sees a version whose assets are not uploaded yet.
7. Verify the published index: `curl -sS
   https://raw.githubusercontent.com/aimlapi/atomic-router-plugins/main/registry.json | jq
   '.plugins[] | {id, version, sha256}'` and compare with the release's `SHA256SUMS`.

Manual dispatch (`workflow_dispatch`) runs the same jobs for the checked-out ref.

## Minisign

`MINISIGN_SECRET_KEY` is optional: when set, `SHA256SUMS` is signed and
`SHA256SUMS.minisig` is uploaded; when unset the step is skipped and the release is
unsigned. The index itself is sha256-pinned and trusted via GitHub owner (the router does
not verify a signature on `registry.json`).

## Branch protection (set once, by the repository manager/integration)

`main` is protected: pull request required, required status checks `verify`, `drift`,
`conformance`, no force pushes, no deletions. The `Release` workflow commits `registry.json`
to `main` with the workflow token (`permissions: contents: write`); allow the GitHub
Actions app to bypass the PR requirement for that commit (ruleset bypass) or the release job
must open a PR instead. Suggested setup:

```sh
gh api -X PUT repos/aimlapi/atomic-router-plugins/branches/main/protection \
  --input - <<'JSON'
{
  "required_status_checks": {"strict": true, "contexts": ["verify", "drift", "conformance"]},
  "enforce_admins": false,
  "required_pull_request_reviews": {"required_approving_review_count": 1},
  "restrictions": null,
  "allow_force_pushes": false,
  "allow_deletions": false
}
JSON
```
