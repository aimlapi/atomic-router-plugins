---
name: monid
description: Discover, inspect and run Monid's pay-per-call endpoints through the monid_* tools — pinned entries with their own schema and price, the discover → inspect → run fallback loop, cost caps, run status, embeddings and error handling.
---

# Monid — the tool gateway

Monid is a pay-per-call gateway for third-party data and AI endpoints: one key, one wallet.
Every endpoint is addressed by `provider` + `endpoint` (for example `litescrape` +
`/greenhouse/jobs`) and has its own input schema and price.

## Pinned endpoint entries (preferred)

Every endpoint in the public catalog is also a pinned entry of this plugin, named
monid_<provider>_<endpoint-slug> (for example the litescrape `/greenhouse/jobs` entry is
monid_litescrape_greenhouse_jobs; names are lowercase, ≤128 chars, unique). Each pinned
entry:

- carries its **own input schema** from Monid's `POST /v1/inspect` (single-location
  endpoints flatten their body / queryParams / pathParams fields to the top level; endpoints
  with 2–3 locations keep a composite `{body?, queryParams?, pathParams?}`) plus optional
  controls `max_cost_usd`, `tag`, `wait_ms`;
- carries its **listed price** (`calls` headline + a mapped unit rule where Monid prices per
  token/character/second/image/result/page/url/step/credit/cent + `usd 1/1` actual cost);
- pins `provider` and `endpoint` — do not pass them;
- generators, image/video/3D enhancement and TTS/STT/speech endpoints are `media` entries
  (300 s attempt deadline, `wait_ms` defaults to 290000); everything else is a `tool`
  entry (60 s deadline, `wait_ms` defaults to 55000).

Pick a pinned entry from the catalog or via `monid_catalog` / `monid_discover` and call it
directly — no inspect round trip needed. Entries tagged `schema_unavailable` fell back to
the generic composite input; call `monid_inspect` for their schema.

## Embeddings (9 model rows)

The 3 embedding endpoints' `model` variants are `Model` rows on the `embedding` surface
(Perplexity `pplx-embed-v2-context-0.6b`, `pplx-embed-v2-context-9b`, `pplx-embed-v1-0.6b`,
`pplx-embed-v1-4b`, `pplx-embed-context-v1-0.6b`, `pplx-embed-context-v1-4b`; Octen
`octen-embedding-0.6b`, `octen-embedding-4b`, `octen-embedding-8b`). Call the router's
`/v1/embeddings` with the model name; Perplexity vectors are returned as float arrays
(decoded from base64 int8) and Octen vectors as floats. Perplexity v2 models default
`input_type` to `query`; pass `"input_type": "document"` as an extra request field to embed
documents.

## Generic loop: discover → inspect → run

Use these when you need to search, or when a pinned entry is unavailable:

1. `monid_discover` — describe the need in plain language (`q`, optional `category`,
   `limit`, `readonly`, `tags`). Returns ranked cards with `provider`, `endpoint`,
   `displayName`, `price`, `tags`, `categories`, `metrics`, `score`.
2. `monid_inspect` — pass the card's `provider` and `endpoint`. Returns the input schema
   (`input.queryParams` / `input.body` / `input.pathParams`), `price`, `notes`, `method`,
   `metrics`. Free. Never guess the input shape: inspect first.
3. `monid_run` — pass `provider`, `endpoint` and `input` matching the inspect schema:
   `{"queryParams": {...}}`, `{"body": {...}}`, `{"pathParams": {...}}` (any combination),
   plus optional `max_cost_usd`, `tag`, `wait_ms`.
   - Synchronous endpoint → `COMPLETED` with `output`, `cost.value` and
     `providerResponse.httpStatus` in the result.
   - Async endpoint → `202`: the tool polls until terminal within `wait_ms` (default 55 s;
     media pinned entries default 290 s). If the run is still pending you get
     `{ runId, status, ... }` — call `monid_run_get` with `run_id` later (use
     `output: "slice"` and `output_offset: nextOutputOffset` for large outputs, or
     `output: "link"` for a download link).
   - `BLOCKED` (workspace budget/run cap) is returned as an error 402 `blocked` with
     Monid's reason.

## Budget rules

- `max_cost_usd` (plugin setting, default 0.50) is sent as `maxCost` on every run; a
  per-call `max_cost_usd` argument overrides it for that run. Monid rejects a run whose
  estimated cost exceeds it with `MAX_COST_EXCEEDED` (400) and charges nothing — raise the
  cap only when the price justifies it.
- `maxCost: 0` allows only endpoints Monid charges nothing for; 23 endpoints are tagged
  `free` (e.g. `sft` `/free/youtube/search`, `/free/youtube/transcript`).
- Metered, per-result, per-unit and matrix/tiered endpoints are billed on actual usage and
  can end above `maxCost`; their headline `calls` price is a "from"/default floor. The
  actual charge is always Monid's reported USD (`usd`), recorded as the call's cost.
- Show the inspected `price` to the user and get agreement before any run estimated above
  a few cents; prefer `tags: ["free"]` or cheap per-call endpoints (litescrape / crawl4ai
  around $0.0001–$0.0002 per call) for exploration.
- The optional `tag` setting (or per-run `tag` argument) labels runs for `GET /v1/runs?tag=`.

## Checking and controlling runs

- `monid_run_get` — one run by `run_id` (status, output, cost, provider status). Pending
  reads are free of `usd`; the call that first sees a terminal run reports the run's actual
  `cost` as `usd` (the same `usd` is never reported by the pending `monid_run` call), so
  the run's cost lands on the attempt that first observes it.
- `monid_run_stop` — ask Monid to stop a running run (only `stoppable` runs; 202 means
  `STOPPING` — poll `monid_run_get` until it ends; 409 when terminal or not stoppable).
- `monid_balance` — wallet `balance` (spendable) and `held` (reserved for runs).
- `monid_catalog` — browse the public endpoint catalog by category/provider/keyword with
  cursor pagination (free).
- `monid_whoami` — check the user, workspace and key scopes.

## Media artifacts

Image, video, 3D and audio outputs carry artifact objects (`{url, content_type,
link_expires_at, file_expires_at}` — Monid's `download_link` is normalised to `url`). Links
expire: `link_expires_at` is when the download link stops working, `file_expires_at` when
the stored file is removed. Video/3D jobs routinely take 1–5 minutes; if a pinned media
entry returns `{runId, status}` pending, poll `monid_run_get` (or `monid_run_get` with
`output: "link"`) until terminal and read `download_link`/`url` from the output. If a link
expired, re-fetch the run with `monid_run_get` (or call the provider's refresh endpoint)
rather than re-running the generation.

Run statuses are UPPERCASE: pending `READY`, `RUNNING`, `STOPPING`; terminal `COMPLETED`
(read `providerResponse.httpStatus` — the provider's own status), `FAILED`, `BLOCKED`,
`STOPPED`, `TIMED_OUT`.

## Errors

Errors from Monid arrive as `{code, message, errorCode}` and are surfaced as tool errors
with the HTTP status, the `errorCode` and the message. Common ones:

- `402 blocked` — workspace budget/run cap refused the run; read `reason`.
- `400 MAX_COST_EXCEEDED` — the estimate is above `maxCost`; inspect the price and raise
  `max_cost_usd` deliberately.
- `410 ENDPOINT_RETIRED` — the endpoint was retired; `monid_discover` for an alternative.
- `429 RATE_LIMITED` — wait `Retry-After` seconds and retry.
- `404 NOT_FOUND` — wrong `provider`/`endpoint` or unknown `run_id`.
- `400 VALIDATION_FAILED` / `BAD_REQUEST` — the input does not match the inspect schema.
- `401` / `403` — API key missing/invalid or lacks a scope; check `monid_whoami`.
