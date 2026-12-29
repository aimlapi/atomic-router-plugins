---
name: jobs
description: Run a job hunt end to end through the jobs_* tools — interview into a verified profile, write and validate a truthful resume, estimate and search live jobs grouped by company, match jobs with Jev, find hiring contacts, and show-then-confirm before sending an application email.
---

# Jobs — the job-hunt workflow

Seven `jobs_*` tools compose five plugins through the router: **Hirebase** (live job and
company data, market insights, resume upload, hiring contacts), **Jev / TypeSafe** (the
decision model that scores a resume against jobs), **AnyAPI** (X hiring posts and
LinkedIn jobs/posts, LinkedIn email lookup), **Apollo** (People Search + People
Enrichment: verified email, LinkedIn, X handle) and **Atomic Mail** (the email send
through the OAuth-connected `atomic_mail_agentic` plugin). The plugin stores its own state
under `/data`; the `/data` copies are the source of truth for the tools:

- `/data/profile.json` — the interview profile (`jobs_profile`).
- `/data/resume.md` — the saved resume (`jobs_create_resume`); `/data/resumes/<job_id>.md`
  for tailored copies.
- `/data/applications.jsonl` — every send made by `jobs_send_resume`.

You can also keep working files (`profile.md`, `resume.md`, `out/*.json`) for the user to
inspect, but the tools read and write their `/data` copies. **No model runs inside the
plugin:** you conduct the interview, write the prose, and decide what to call.

## Keys and settings (before the first call)

`jobs` has no settings of its own — it calls five installed plugins through the router
(`admin_plugins_list` shows them: ids are `github:aimlapi/atomic-router-plugins:<version>:atomic_router_provider_<id>.wasm`).
Each dependency needs its own setting before the tool that uses it works:

| Dependency plugin | Setting | Used by | Where to get it |
| --- | --- | --- | --- |
| `hirebase` | `api_key` (`HIREBASE_API_KEY`) | `jobs_profile` ingest/embed, `jobs_find_companies`, `jobs_match` job refetch, `jobs_get_contacts` (hirebase path) | <https://app.hirebase.org/user/settings?section=api> |
| `jev` | `api_key` (`JEV_API_KEY`) | `jobs_match` (decision surface) | TypeSafe console |
| `anyapi` | `api_key` (`ANYAPI_API_KEY`) | `jobs_find_social` (X / LinkedIn), `jobs_get_contacts` `enrich:true` email lookup | <https://getanyapi.com/dashboard> |
| `apollo` | `api_key` (`APOLLO_API_KEY`) | `jobs_get_contacts` (apollo / auto path) | Apollo API keys (developer.apollo.io) |
| `atomic_mail_agentic` | `oauth` (OAuth connection — not a key) | `jobs_send_resume` | Admin UI → Plugins → atomic_mail_agentic → OAuth |

Set a key with `admin_settings_set` `{"plugin_id": "<plugin id>", "name": "api_key",
"value": "<key>"}`, the Admin UI (**Plugins → the plugin → Settings**), or
`PUT /api/v1/admin/settings/<urlencoded plugin id>/api_key` with `{"value":"<key>"}`.
`admin_settings_list` shows which are set; `admin_plugins_list` gives the plugin ids. A
missing setting is reported by the first call that needs it as a `provider-error` with
`code: "missing_setting"` and a message naming the plugin and the setting, for example
“missing required setting `api_key` for plugin
github:aimlapi/atomic-router-plugins:atomic_router_provider_anyapi.wasm; set it in the
admin UI (Plugins) or PUT /api/v1/admin/settings/…/api_key with {"value":"<your key>"}”
— read it, set the key, and retry. Never put keys in tool arguments or files.

## Order of work

1. **Interview the user one question at a time → `jobs_profile`.** Call
   `jobs_profile {"action":"get"}`; it returns `{profile, complete, missing:[{field,
   question}], next_question}`. Ask the user `next_question` (the first missing field) and
   nothing else until it is answered; then call `jobs_profile {"action":"set","patch":
   {...}}` with the answer and repeat. Never invent a fact; if an answer is vague, ask a
   follow-up. The fixed fields are full name, email, phone, location, links (optional —
   `[]`, `"none"` or `null` are all accepted, and `links` never appears in `missing`),
   summary, experience[], education[], skills[] and preferences{target_titles, locations,
   work_arrangement, seniority, salary_floor, visa} (14 required fields). `set`
   type-checks known fields and returns 400 `invalid_request` on a bad value:
   `work_arrangement` is `Remote`/`Hybrid`/`In-Person`, `seniority` is
   `Entry`/`Junior`/`Mid`/`Senior`/`Executive`, `salary_floor` is a number ≥ 0 (never a
   string), and enum values are stored canonicalized (case-insensitive input accepted);
   `reset` clears the profile.
   - **Old resume:** if the user has a resume file or text, `jobs_profile {"action":
     "ingest", "text": "..."}` (or `file_base64` + `filename` + `mime_type` for PDF/DOCX/
     text, ≤ 5 MB) parses it into profile-shaped suggestions. **Uploads to Hirebase: ask
     first** — the resume text/file leaves the machine to Hirebase. Call `ingest` without
     `consent_upload:true` to get the privacy prompt, show it to the user, then call again
     with `consent_upload:true`. It costs $0.002 and needs pay-as-you-go balance on a
     Free plan (which includes **0 resume embeds**, meter `m_resume_embeds`; top up at
     `https://api.hirebase.org/v2/billing/portal`). When the embed is unavailable:
     - **`text` ingest stays usable:** the tool parses the text locally (name, email,
       phone, links, summary and skills) and returns `{parsed, applied:false,
       parsed_locally:true, uploaded:false, note, embed_error, costs}` with
       `is_error:false`; review `parsed` and apply it as below. It does not upload or
       spend.
     - **`file_base64` ingest** (PDF/DOCX) returns an actionable `is_error:true`
       `embed_failed` result with the plan/meter explanation, the full https top-up URL
       and the `jobs_profile set` alternative — fill the profile manually with
       `jobs_profile {"action":"set","patch":{...}}`.
     On success it returns `{parsed, applied:false}`: show the parsed fields to the
     user, fix anything wrong, then call `jobs_profile {"action":"set","apply":true}` (or
     pass a corrected `patch` alongside `apply:true`) to merge the confirmed values.
2. **Check the allowance before spending (free).** Hirebase meters are per account:
   jobs ($0.005 each), companies ($0.01 each), insights ($0.01), salary benchmarks
   ($0.25), resume embeds ($0.002); `hirebase_estimate`, `hirebase_task_status`,
   `hirebase_job_categories` and `hirebase_industries` are free. Free plan included
   allowance (lifetime): **1,000 jobs, 100 companies, 25 insights, 5 salary benchmarks,
   0 resume embeds**, and 5 Hiring Manager free lookups. Read the live remaining allowance
   with the `hirebase_usage` tool if you need exact numbers, and tell the user before
   spending. Never retry a quota 429; lower the limit or tell the user to top up.
3. **Write a truthful resume → `jobs_create_resume`.** Call `{"action":"brief",
   "target_role", "target_company", "job_id"}` first: it returns your profile, the target,
   the required sections and the anti-slop checklist. Write the resume from the profile
   only. Validate with `{"action":"validate","resume":"..."}` until `ok` is true; fix
   every warning instead of ignoring it. Then `{"action":"save","resume":"...",
   "job_id":"..."}` stores `/data/resume.md` (and the tailored copy); `save` refuses
   (is_error) while validation warnings remain. `{"action":"get"}` returns the saved text.
   - Optional: `{"action":"save", ..., "embed":true, "consent_upload":true}` uploads the
     resume to Hirebase for a 768-dim embedding ($0.002, same consent/privacy rule as
     ingest), which `jobs_find_companies {"use_resume":true}` reuses for semantic search.
     On a Free plan (`0` resume embeds) the resume is still saved and the result is
     `{saved:true, embedded:false, embed_error, note}` explaining the top-up; no embedding
     file is written.
   - **Anti-slop rules (enforced by `validate` and the checklist):** truthful only — every
     fact comes from the profile (or the user's answer); gaps are `[MISSING: …]`, never
     invented. Modern single-column reverse-chronological layout; headline = target role;
     a 2–3 line summary that says what the candidate does and the strongest evidence;
     bullets start with a concrete past-tense verb + object + outcome, one line each
     (≤ ~220 chars), quantifying only numbers from the profile; no
     “passionate / results-driven / detail-oriented / dynamic professional / proven track
     record / leverage / spearhead / synergy / rockstar / ninja / wear many hats”, no
     adjectives without evidence, no first-person pronouns, no buzzword keyword salad;
     ATS-safe headings (`Summary`, `Experience`, `Skills`, `Education`) and no tables,
     columns or graphics; dates as `Mon YYYY – Mon YYYY`; one page per ~10 years.
     Validation warnings: `missing_heading`, `banned_phrase`, `first_person`,
     `long_bullet`, `missing_marker`, `missing_dates`, `no_metric`.
4. **Estimate first, then search by company → `jobs_find_companies`.**
   - `{"estimate":true,"filters":{...},"limit":N}` calls the free `hirebase_estimate` and
     returns `{estimate, total_matches}` (billable job count and USD) without spending.
     Do this before every search over a few jobs (Free accounts: 20 estimates per 24h).
     **Pass `limit:0` in estimate mode to get the total match count** in `total_matches`
     (and `estimate.matching_jobs`) — no jobs are billed. With `limit` 1–25,
     `total_matches` is filled only when Hirebase knows it (matches fewer than `limit`);
     otherwise it is `null` and you need a `limit:0` estimate to learn the total. Outside
     estimate mode `limit` must be 1–25.
   - Filters: `locations` (structured `{city?, region?, country?}` objects),
     `work_arrangement` (`Remote` / `Hybrid` / `In-Person` — work arrangement, not
     geography), `seniority` (`Entry`/`Junior`/`Mid`/`Senior`/`Executive`), `industry`,
     `job_category`, `salary_min`, `days_ago`, `job_board` (Hirebase source board,
     e.g. `linkedin` — ~2M LinkedIn-sourced jobs; also greenhouse, lever, workable…).
     For remote roles give the geography too
     (e.g. `{"work_arrangement":"Remote","locations":[{"country":"Germany"}]}`).
   - A search with `query` or `use_resume:true` uses the semantic `hirebase_neural_search`
     (with the filters as `lexical`); with filters only it uses `hirebase_search_jobs`.
     Every job returned costs 1 Hirebase job ($0.005): keep `limit` at 5–10.
   - Output `{companies:[{name, job_count, open_roles:[{job_id, job_title, company_name,
     location_raw, location_type, salary_range, application_link, date_posted,
     description, requirements}]}], estimate?, total_matches?, costs}` grouped by
     company. Each role carries a compact `description` (up to 6000 chars, from the
     upstream `description`) and `requirements` (up to 4) when the upstream record has
     them — pass the role object straight to `jobs_match` for a no-refetch match. `include_company_profiles:true` additionally
     calls `hirebase_search_companies` ($0.01 per company). Save large output to a file
     and keep only `job_id`s and short summaries in the conversation. Present the
     shortlist with the real fields and the cost; never call a `limit: 25` search without
     an estimate.
4b. **Search X hiring posts and LinkedIn → `jobs_find_social` (AnyAPI).** Pass
   `query` (role keywords), optional `sources` (default `["x","linkedin_jobs"]`; add
   `linkedin_posts`), `location` (LinkedIn), `limit` 1–25 per source, `days_ago`, `remote`
   (LinkedIn jobs). `x` calls `anyapi_twitter_search` ($0.0004/call; the query adds
   hiring-language OR terms, `lang:en -filter:replies` and `since:YYYY-MM-DD` when
   `days_ago` is given), `linkedin_jobs` calls `anyapi_linkedin_jobs` (~$0.0195/call,
   description + salary), `linkedin_posts` calls `anyapi_linkedin_web_search_posts`
   (~$0.0012/call). Output `{results:[{source, job_title, company_name, location_raw,
   application_link, date_posted, description, author?, salary?}], costs}`; pass the
   objects straight to `jobs_match` (description carries the post or job text).
5. **Match with Jev → `jobs_match`.** Pass `job_ids` (each fetched with
   `hirebase_get_job`, $0.005 per job) or `jobs` objects from a previous result: an
   object carrying job text (`description` and `requirements`, as `jobs_find_companies`
   now returns) is used as-is with no refetch; an object **without** job text is
   refetched with `hirebase_get_job` ($0.005 each, added to `costs` with a note and
   listed in `refetched_job_ids`), so both paths score the same job text and give
   equivalent scores. An object with neither text nor a job id is a 400
   `invalid_request`. 1–8 jobs per call; the saved `/data/resume.md` is used unless
   `resume` is passed. The tool makes **one** Jev decision call (model default
   `jev-latest`) with a score question per job (0 no fit, 1 weak, 2 partial, 3 strong, 4
   excellent) and up to 4 `noul` must-have questions per job; it returns `{matches:
   [{job_id, score, confidence, legend, probabilities, must_haves:[{requirement,
   probability}], rank}], model, usage, refetched_job_ids, costs}` ranked by score then
   confidence. **The resume and job text leave
   the machine to TypeSafe (Jev)** — tell the user before the call. Cost is Jev input
   tokens at $0.042/Mtok (typically < $0.001 per batch); the context limit is 64k per
   request, so keep batches small. Use the score and must-haves to pick the top jobs, then
   tailor the resume per job with `jobs_create_resume` (`job_id`).
6. **Find hiring contacts → `jobs_get_contacts` (optional, spendy).** Two sources,
   picked by `source`: `apollo` = Apollo People Search (free) then People Enrichment
   (1 Apollo credit per person: `name`, `title`, `email`, `email_status`, `linkedin_url`,
   `twitter_url`, `x_handle`, `github_url`); `hirebase` = Hirebase Hiring Manager
   (`hirebase_contacts`); `auto` (default) = apollo when a company `domain` is known
   (pass `domain`, e.g. acme.com; otherwise inferred from the Hirebase job's
   `company_link`), else hirebase. Optional `titles` (Apollo search titles, default
   hiring manager / engineering manager / head of engineering / vp of engineering /
   recruiter / talent acquisition / technical recruiter), `roles`, `limit` 1–10,
   `wait_ms` ≤ 55s, `enrich:true` (Apollo path: AnyAPI `linkedin.email` $0.012 when
   Apollo returned no email; hirebase path: Hirebase enrich_contact $0.05 per email).
   The hirebase path submits a `contacts_extraction` task and polls it; a pending task
   returns `{pending:true, task_id}` — call again with `{"task_id": "..."}`. Output
   `{contacts:[{name, title, company, linkedin_url?, email?, email_status?, twitter_url?,
   x_handle?, github_url?, confidence?, source}], pending, costs}`. **Costs:** Apollo
   People Search is free and People Enrichment spends 1 Apollo credit per person (even
   without an email; check `has_email` on the preview first); Hirebase Hiring Manager:
   **5 free lookups**, then **$0.30** per run that finds at least one contact (enrich
   $0.05 per email, $0.40 per phone), nothing when no one is found. Tell the user before
   calling and check the live usage (`hiringbase_usage`).
7. **Send the application — show, then confirm → `jobs_send_resume`.** Build the
   application email (short truthful note, tailored resume attached via
   `attachment: {"resume": true, "format": "markdown"|"text"}` or an explicit
   `{filename, content_type?, data_base64}`, ≤ 1 MB, ≤ 50 recipients). Recipients (`to`
   entries and `reply_to`) must be valid `local@domain.tld` addresses — a malformed
   address such as `name@domain` is a 400 `invalid_request` before any preview. The tool
   **never sends without `confirm:true`:**
   - First call without `confirm` (or `confirm:false`): nothing is sent; the response is
     a **normal result (`is_error:false`)**: `{sent:false, needs_confirmation:true,
     preview_hash, preview:{to, subject, body, attachment{filename, bytes}|null,
     resume_hash, job_id?}, warnings:[...], message:"show this to the user and call
     again with confirm:true and the returned preview_hash"}`. A preview without an attachment has `attachment:null` and a
     `warnings` entry (`no attachment: ...`) — pass `attachment:{"resume":true}` to
     attach the saved resume. **Show the whole preview to the user and get explicit
     confirmation** — recipients, subject, body, attachment. Fix anything they want and
     call again.
   - Then call again with `confirm:true` **and the `preview_hash` returned by the preview**
     (required: a bare `confirm:true`, changed content or a preview older than 30 minutes
     is rejected with `invalid_request`). The tool checks `/data/applications.jsonl` for
     the same `(job_id|company, to, resume_hash)` sent within 24 hours; a duplicate
     returns `is_error:true` with the previous send unless you pass `resend:true`.
     Otherwise it sends through **Atomic Mail** (the email content and attachment leave
     the machine to Atomic Mail; free inbox quota 100 messages/day, 50 recipients/
     message, 1 MB attachment, 100 MB storage), appends the send to `/data/applications.
     jsonl`, and returns `{sent:true, to, subject, message_id?, result}`.
   - Report exactly what was sent and the returned `message_id`; never claim an
     application was submitted unless `sent` is true.

## Data that leaves the machine

- **Hirebase:** `jobs_profile` ingest and `jobs_create_resume` embed upload the resume
  text/file (only with `consent_upload:true`); searches, job details, company lookups,
  contacts tasks and insights send queries and job/company identifiers to Hirebase's API
  (`api.hirebase.org`).
- **TypeSafe (Jev):** `jobs_match` sends the resume and the selected job text
  (description, requirements) to `api.typesafe.ai`.
- **AnyAPI:** `jobs_find_social` sends the search query to `api.getanyapi.com` (X posts,
  LinkedIn jobs/posts); `jobs_get_contacts` (apollo path, `enrich:true`) sends the
  LinkedIn URL to `linkedin.email`.
- **Apollo:** `jobs_get_contacts` (apollo/auto path) sends the company domain and job
  titles to Apollo People Search, then each preview id to People Enrichment
  (`api.apollo.io`).
- **Atomic Mail:** `jobs_send_resume` sends the exact previewed email and attachment
  through the OAuth-connected Atomic Mail account (`atomic_mail_agentic`).
- The plugin's own `/data` (`profile.json`, `resume.md`, `applications.jsonl`) stays on
  this machine. The jobs plugin writes these PII files mode 0600 inside 0700 directories
  when the host filesystem supports POSIX modes (the host process umask narrows wasm
  writes). Ask before `ingest`, `embed`, `jobs_match` and any send.

## Errors

Dependency errors arrive as `provider-error {status, code, message}` (for example 400
`invalid_request` for a bad argument, 429 with `insufficient_balance` / `limit_exceeded`
for a Hirebase quota, `missing_setting` when a dependency key is not configured). Tool
results with `is_error:true` carry a JSON body (consent prompt, duplicate send, failed
task, actionable embed quota error) — read it, fix the input, and never retry a quota
429 blindly or print API keys. The `jobs_send_resume` confirmation preview is a normal
result (`is_error:false`, `needs_confirmation:true`, `sent:false`), not an error.
