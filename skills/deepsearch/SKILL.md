---
name: deepsearch
description: Search, read and research the web with the deepsearch MCP, for free and without paid AI models. Use it whenever you need to search the internet, read a page, check a current fact, compare options, gather sources or research a topic in depth (for example "search", "look up", "what is out there about", "find sources", "deep research"). Search with `search`, read with `fetch`, and for long background research use `research_start` with queries you plan yourself; the engine returns a dossier of verbatim quotes and you write the synthesis.
---

# DeepSearch

Use the `deepsearch` MCP to search and read the web. Pass this rule on to any subagent you delegate research to. Keep the browser for visually inspecting or interacting with pages when the task needs it.

DeepSearch is free: it searches a self-hosted SearXNG, GitHub and public catalogs, and reads pages over direct HTTP. It uses no paid search APIs and no language models. The engine does not plan or write: **you** choose the queries and write the synthesis from the quotes it returns.

## Tools

| Tool | Arguments and use |
|---|---|
| `search` | `query` required; `mode`, `limit` (1–50), `site`, `lang`, `freshness` optional. Quick lookups in seconds. |
| `fetch` | `url` (HTTP/HTTPS); `max_chars` optional (500–50000). Reads the text of a page. |
| `health` | No arguments. Engine status, free providers, usage and alerts. |
| `research_start` | `question`; optional `queries` (up to 24, 1–180 characters each), `max_minutes` (up to 20) and `notify`. Returns `job_id`, `status: queued`, `eta` and `deadline_at`. |
| `research_status` | `job_id`. Shows `stage`, `round`, `sources_read`, `claims_count`, `remaining_seconds`, `degraded`, `usage` and `notification_status`. |
| `research_result` | `job_id`. Returns `available`, `status`, `report` (Markdown dossier), `citations` with their `quotes`, `coverage`, `gaps` and `stop_reason`. |
| `research_cancel` | `job_id`. Cancels the job and returns the evidence gathered so far. |

## Choosing a search

| Need | Mode |
|---|---|
| A specific fact or an official source | `web` |
| Discovering options you cannot name yet | `deep` |
| Current events | `news` |
| Repositories and examples | `github` |

Write **short, concrete** queries: 3 to 6 terms, with full names, dates or source types. A long list of words rarely matches all at once in a metasearch engine; split it into several queries. Use `site:` only with domains you know exist. Search in the language of the sources you expect. Run at least two different queries before concluding that something does not exist. For people, cross-check name, role and date; do not merge people with similar names. Read the relevant sources with `fetch` and cite their original pages.

## Researching in depth

For broad questions, the main approach is to drive the search from your session: several `search` queries, reading with `fetch`, and a synthesis you write with verified quotes.

Use `research_start` when it helps to have the engine read many sources in the background (up to 8 pages per query, 6 queries per round, 8 rounds and 150 sources per job):

1. Plan the queries yourself and pass them in `queries`: several short queries covering the different angles of the question. Without `queries`, the engine only derives keywords from the question, with worse coverage.
2. Keep the `job_id`, say that the job is still running and check `research_status` at reasonable intervals based on `eta` and the remaining time. Do not invent a report while `available` is false.
3. The result is a **dossier**: up to three verbatim excerpts per source, picked by overlap with the question and queries, and verified against the text that was read. It is not an answer. Read the `quotes`, drop the irrelevant ones and write the synthesis yourself, citing the URLs. If angles are missing, start another job or use `search` and `fetch`.
4. Check `stop_reason` and `degraded` and explain the relevant limitations. `done` means there are verified excerpts; `partial` with `insufficient_evidence` means no evidence was found and the queries should be reworded. `failed` with `providers_unavailable` means the search engines failed even after a retry.
5. `notify` (default `false`) asks the engine to send the report to the Telegram chat configured on the engine. Use it only if the user wants it. Check `notification_status` and do not promise a delivery that has not been confirmed.

If a search fails, the engine retries it once when the provider recovers instead of closing the job.

## Reading responses

| Status | Action |
|---|---|
| `ok` | Use the results and review the sources. |
| `empty` | Providers answered with no results. Reword the query; do not call it a failure. |
| `degraded` | Use the available results and check `providers`, `engine_failures` and `detail`. |
| `unavailable` | Check `detail` and `health`; retry once if it looks transient and report the block if it persists. |
| `invalid` / `rejected` | Fix the arguments or the URL. |

`engine_unavailable: true` means the engine cannot be reached. Only `search` has a reduced fallback straight to SearXNG; it does not count usage or send alerts, and it approximates the advanced modes with literal search. Failures of SearXNG's internal engines show up in `engine_failures`. Do not read a block, a CAPTCHA or an external engine timeout as "no results". HTTP errors from the engine (auth, limits, server) do not trigger the fallback. `fetch` and research jobs need the engine and fail explicitly without it.

Never show tokens or keys. On HTTP errors, read the message; on connection errors, check that the engine service is running. Do not confuse a 404 for an unknown job with an engine outage, and do not start another job to replace it automatically.

If the engine is published with Tailscale Serve, connect by DNS name: Tailscale Serve needs that name in the Host header, and a numeric IP can return 404 even when the service is up.
