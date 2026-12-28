---
name: exa
description: Search the web with Exa through the exa_* tools — exa_search (neural web search with highlights/text/summary), exa_answer (cited answers), exa_contents (page contents for known URLs), exa_find_similar (pages like a URL) and exa_agent_run / exa_agent_run_get (asynchronous deep research) — with costs and argument guidance.
---

# Exa — web search for agents

Six `exa_*` tools wrap the Exa API (`https://api.exa.ai`, `x-api-key`) as opaque JSON
tools. Every tool returns Exa's JSON as a text block and reports `measures.usd` from the
response's `costDollars.total`. Failures carry Exa's HTTP status and its `tag` lowercased
as the error code (`invalid_api_key`, `no_more_credits`, `rate_limit_exceeded`,
`invalid_request_body`, …).

## Pick the tool

- `exa_search` — find pages for a natural-language `query`. Default `type: "auto"`.
  Add `highlights: true` (or `{query, max_characters}`) for query-relevant excerpts,
  `text: true` (or `{max_characters, verbosity}`) for full page text, `summary: true`
  (or `{query}`) for an LLM summary. Filter with `include_domains` / `exclude_domains`
  (`example.com`, `example.com/docs`, `*.example.com`), `start_published_date` /
  `end_published_date`, `category` (`company`, `publication`, `news`, `personal site`,
  `financial report`, `people`; legacy), `num_results` (1–100, default 10), `moderation`,
  `additional_queries`, `objective`, `system_prompt`, `max_age_hours` (0 = live fetch,
  -1 = cache only, default cache of any age).
  Types: `auto` (balanced), `lite` (cheap, fast; only query, num_results, domains,
  dates, category, moderation, highlights/text contents), `deep-lite` and `deep`
  (multi-step research with synthesized output; slower, $12–15 / 1k requests).
- `exa_answer` — a direct answer to a question with `citations` (`{title, url,
  publishedDate, …}`). Options: `model` (`exa` default, `exa-pro`, `exa-research`,
  `exa-fast`), `text: true` (full source text in citations), `system_prompt`,
  `output_schema` (JSON Schema → structured `answer`). $5 / 1k requests.
- `exa_contents` — extract contents for known URLs: `urls` (1–100) or `ids` (from a
  previous search result). Choose `text`, `highlights`, `summary` (or leave them off for
  metadata only); `max_age_hours` controls cache freshness. Per-URL failures come back in
  `statuses` while the request succeeds. $1 / 1k pages per content type.
- `exa_find_similar` — pages similar to a `url` (`num_results`, `exclude_source_domain`,
  domain/date filters, `category`, `text`/`highlights`/`summary`). Deprecated upstream:
  prefer `exa_search` with a query describing the source page.
- `exa_agent_run` — start an asynchronous Exa Agent run for multi-step research, list
  building or enrichment (`query` required; `effort`: `minimal` $0.012, `low` $0.025,
  `medium` $0.10, `high` $0.50, `xhigh` $1.00, `auto` (cap $5) or `ultra` (cap $20);
  `output_schema` for structured `output.structured`, `system_prompt`, `previous_run_id`,
  `input: {data, exclusion}`, `max_cost_dollars`, `browse`, `wait_ms` default and max
  55000). Polls until the run is terminal within `wait_ms`; a terminal run returns
  `output: {text, structured, grounding}`; a pending run returns the run object with
  `status` and `id` — call `exa_agent_run_get` later.
- `exa_agent_run_get` — read an Exa Agent run by `run_id` (poll a pending run; terminal
  reads report `measures.usd`; pending reads report only `measures.calls = 1`).

## Costs (list, from Exa's pricing)

- `/search`: $4 / 1k requests (`lite`), $7 / 1k (`auto`); +$1 / 1k results above 10, +$1
  / 1k page summaries; `deep` $12–15 / 1k. `/answer`: $5 / 1k. `/contents`: $1 / 1k pages
  per content type. `/findSimilar`: neural search pricing.
- Agent: fixed `effort` prices above, or metered `auto`/`ultra` (ACU $0.10, search
  $0.005, email $0.02, phone $0.07, up to the `budget` cap).
- Every result carries Exa's `costDollars.total`, reported as `measures.usd`; the
  router's records show that actual cost.

## Tips

- Write the query as a description of the ideal page ("Exa search API pricing page"),
  not keywords; use `objective` for what to rank first.
- Start cheap: `exa_search` with `highlights: true`; switch to `exa_contents` for full
  text only on the URLs you need, and `exa_answer` when you want one cited answer.
- `exa_search` results include an `id` (the URL) you can pass to `exa_contents.ids`.
- Keep `num_results` small (3–10); each extra result above 10 is billed.
- Long research: `exa_agent_run` with `effort: "medium"`/`"high"` and an `output_schema`;
  take the pending `id` to `exa_agent_run_get` until `status` is `completed`.
