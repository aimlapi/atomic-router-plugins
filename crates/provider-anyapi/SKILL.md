---
name: anyapi
description: Run AnyAPI's 600+ data APIs (X search, LinkedIn jobs and posts, people search, email finding and more) through the pinned anyapi_<sku> tools or the generic anyapi_* tools — schemas, prices, failover and error handling.
---

# AnyAPI — 600+ data APIs behind one key

AnyAPI (`https://api.getanyapi.com`) puts many scraping and data APIs behind one key and one
USD wallet. Every SKU is one call: `POST /v1/run/{sku}` with the SKU's normalized JSON input,
returning `{output, costUsd, items, ...}`.

## Tools

Static tools (always present):

- `anyapi_catalog` — search or browse the catalog (free, no key): `q`, `category`, `platform`,
  `limit` → ranked SKUs with price (`from.maxUsd`) and `failover`.
- `anyapi_describe` — `{sku}` → `inputSchema`, `outputSchema`, pricing, lanes (free).
- `anyapi_quote` — `{sku, input}` → price + validation of an exact input (free, nothing runs).
- `anyapi_run` — `{sku, input, fields?, max_items?, summary?}` → run any SKU (generic fallback;
  optional query params trim the response, not the bill).
- `anyapi_result` — `{id}` → re-read a prior run's result (free ~15 min).
- `anyapi_balance` — remaining wallet balance in USD.

Pinned entries: after the catalog syncs, each SKU has its own tool entry named
`anyapi_<sku with dots as underscores>` — e.g. `anyapi_twitter_search` (`twitter.search`),
`anyapi_linkedin_jobs` (`linkedin.jobs`), `anyapi_linkedin_web_search_posts`
(`linkedin.web_search_posts`), `anyapi_linkedin_email` (`linkedin.email`),
`anyapi_linkedin_search_profiles_email` (`linkedin.search_profiles_email`). Pass the SKU's
normalized input as the tool arguments. If a pinned entry's input schema is generic, call
`anyapi_describe` for the real schema first.

## Useful SKUs (prices change; `anyapi_describe` is the source of truth)

- `twitter.search` — X advanced search (`from:`, `since:`, `until:`, `min_faves:`, quotes, OR;
  bare terms are ANDed), up to ~20 posts per page with `nextCursor`; about $0.0004/call.
- `linkedin.jobs` — LinkedIn job search with description, salary, seniority, applicants
  (up to 25 per call; ~$0.0195); `linkedin.jobs_thin` is the cheap index
  (~$0.00035, title/company/location/URL only).
- `linkedin.web_search_posts` / `linkedin.search_posts` — LinkedIn post search
  (`datePosted`: last-hour, last-day, last-week, last-month, last-year).
- `linkedin.email` — LinkedIn profile URL → deliverability-validated work email (~$0.012).
- `linkedin.search_profiles_email` — profile search + verified work email per hit.
- `linkedin.profile` — one public LinkedIn profile.

## Errors and billing

- Success responses carry `costUsd` (reported as `measures.usd`) and `items`; a legitimate
  "not found" is `output: {found:false, data:null, reason}` and is often free.
- Failures: `402 insufficient_balance` (wallet empty), `402 trial_cap_reached` (trial key
  budget), `401 unauthorized` (bad key), `422` validation (bad SKU input), `429` rate limits.
  Read the message, fix the input, never retry blindly.
- `anyapi_quote` prices an exact input before spending; `anyapi_catalog` shows the from-price.
- Never print API keys. Check the bill (`costUsd`) and report it when a task spends.
