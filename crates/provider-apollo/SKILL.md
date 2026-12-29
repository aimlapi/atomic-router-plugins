---
name: apollo
description: Apollo.io B2B people and company data through the full apollo_* OpenAPI catalog — people search (free), people enrichment (email, LinkedIn, Twitter), company search and enrichment, job postings.
---

# Apollo — people and company data

Apollo's REST API at `https://api.apollo.io/api/v1` (auth `x-api-key`) is exposed as the
full OpenAPI catalog: every operation has a pinned `apollo_<operation>` tool entry, synced
from `https://docs.apollo.io/openapi/apollo-rest-api.json`. The entry name is the
operation id with dashes as underscores: `apollo_people_api_search`, `apollo_people_enrichment`,
`apollo_organization_enrichment`, `apollo_organization_search`, `apollo_bulk_people_enrichment`,
`apollo_organization_jobs_postings`, and so on. Every tool is the full OpenAPI operation: its input schema is the operation's query/path parameters plus JSON body.

## The important ones

- `apollo_people_api_search` — **People Search, free** (`POST /mixed_people/api_search`):
  find people by `person_titles[]` (e.g. `["hiring manager", "engineering manager"]`),
  `include_similar_titles`, `q_organization_domains_list[]` (company domains),
  `organization_ids[]`, `person_locations[]`, `person_seniorities[]`, `q_keywords`,
  `per_page`, `page`. Returns previews: `id`, `first_name`, `last_name_obfuscated`,
  `title`, `has_email`, `organization.name` — no email or full name yet.
- `apollo_people_enrichment` — **People Enrichment, 1 credit** (`POST /people/match`): pass
  the preview `id` (or email / linkedin_url / name + domain / organization_name) → the
  complete `person`: `name`, `title`, `email`, `email_status` (verified/…), `linkedin_url`,
  `twitter_url`, `github_url`, `city`, `state`, `country`, `organization`,
  `employment_history`, `match_confidence`. Count an email verified only when
  `email_status` is `verified`.
- `apollo_bulk_people_enrichment` — up to 10 people per call (`POST /people/bulk_match`).
- `apollo_organization_search` — company search (`POST /mixed_companies/search`,
  `q_organization_name`, `q_organization_domains_list[]`).
- `apollo_organization_enrichment` — company enrichment (`GET /organizations/enrich`,
  `domain`, `name`, `linkedin_url`) → `organization` incl. `primary_domain`.
- `apollo_organization_jobs_postings` — a company's job postings.

## Conventions

- Parameters are sent as query parameters (`person_titles[]`, `q_organization_domains_list[]`
  keep their brackets) or as a JSON body for operations that declare a request body; path
  parameters (`{id}`) go in the URL.
- Apollo bills in **credits**, not USD: People Search is free, People Enrichment costs 1
  credit per person even when no email is returned — check `has_email` on the preview
  before enriching. Skip previews with `has_email: false` when you only need emails.
- Results are wrapped in the API's own shape (`people`, `pagination`, `organization`,
  `person`, …); errors come back as `{error_code, message}` with HTTP 400/401/403/422/429.
  Read the message, fix the input; `429` is a rate limit (respect `retry-after`).
