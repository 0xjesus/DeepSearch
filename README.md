# DeepSearch

**Web search and research for AI agents (Claude, Codex). Free, and no AI models inside.**

DeepSearch is an MCP server written in Rust. Your agent asks it a question; it searches up to 40 free sources, reads the pages and returns a **dossier of verbatim quotes, each checked against the page text**. It never writes conclusions: your agent writes the synthesis from those quotes and cites them.

- **Cost:** zero. Free services only, no paid API keys.
- **No models:** no OpenAI, no embeddings, no local models.
- **Hard to block:** when search engines block your IP, it retries the same query **through Tor**.
- **Private:** the engine runs on your own network and every request needs a token.

**Contents:** [Why not just SearXNG?](#why-not-just-searxng) · [How it works](#how-it-works) · [A request, end to end](#a-request-end-to-end) · [The Tor lane](#the-tor-lane) · [Quick start](#quick-start) · [Every source](#every-source-it-uses) · [Installation](#installation) · [Limits](#limits)

---

## Why not just SearXNG?

DeepSearch uses SearXNG inside. SearXNG gives you links; DeepSearch handles everything before and after that search.

| | SearXNG alone | DeepSearch |
|---|---|---|
| **What you get** | Links with a snippet | Links, the page text and a dossier of verified verbatim quotes |
| **When your IP is blocked** | Empty results; your agent thinks "nothing exists" | Says it was a block, not an empty search, and retries through **Tor**, then FreeSerp, MWMBL and Wiby |
| **When SearXNG is down** | No search | FreeSerp answers from its own index |
| **Avoiding blocks** | Pauses an engine after it gets blocked | Also prevents the block: one query at a time per source, 3 s apart, and a 5-minute cache for repeated queries |
| **Reading pages** | No | `fetch` downloads and extracts the text, and refuses internal IPs |
| **Long research** | No | Background jobs of up to 20 minutes and 150 sources, with quotes per source |
| **Academic and technical sources** | Some, if you configure them by hand | 24 public catalogs, picked by the topic of each query |
| **For your agent** | You wire it up yourself | An MCP server with 7 tools, health checks, alerts and a replica engine for failover |

In short: with SearXNG alone your agent gets links. With DeepSearch it gets evidence it can cite, and it knows when a search failed instead of believing there was nothing to find.

---

## How it works

```mermaid
flowchart LR
    AI["🤖 Claude / Codex"] -->|MCP| CLI["deepsearch mcp<br/>(client, laptop)"]
    CLI -->|"HTTP + token<br/>(Tailscale)"| ENGINE
    CLI -.->|"if the engine is down"| REP["Replica engine<br/>(second machine)"]

    subgraph ENGINE["deepsearch serve (engine)"]
        direction TB
        S["1. Search"] --> L["2. Read pages"] --> C["3. Extract verbatim quotes"] --> D["4. Dossier"]
    end

    S --> SOURCES["🌐 40 free sources<br/>(table below)"]
    D --> OUT["📄 Markdown dossier<br/>with quotes and sources"]
```

---

## A request, end to end

What happens when your agent calls `search({query: "tokio async runtime", mode: "deep"})`:

```mermaid
sequenceDiagram
    autonumber
    participant AI as 🤖 Agent
    participant C as deepsearch mcp
    participant E as deepsearch serve
    participant S as SearXNG
    participant W as 🌐 Search engines and catalogs

    AI->>C: tools/call search
    C->>E: POST /search with Bearer token
    E->>E: Cached? Source paused? Wait for its 3 s turn
    par Web search
        E->>S: GET /search?q=tokio+async+runtime
        S->>W: DuckDuckGo, Bing, Brave, Mojeek
        W-->>S: results, or CAPTCHA / 429
        S-->>E: results + engines that failed
    and Catalogs (deep mode)
        E->>W: up to 6 catalogs, e.g. Wikipedia
        W-->>E: results
    end
    opt Nothing usable came back
        E->>S: Tor lane, then FreeSerp, MWMBL, Wiby
    end
    E->>E: Drop bad URLs, dedupe, rank by word overlap
    E-->>C: JSON: status, results, providers
    C-->>AI: Text + structuredContent
```

### The request

The agent calls the MCP tool:

```json
{"name": "search", "arguments": {"query": "tokio async runtime", "mode": "deep", "limit": 3}}
```

The client forwards it to the engine:

```http
POST /search
Authorization: Bearer <token>
Content-Type: application/json

{"query": "tokio async runtime", "mode": "deep", "limit": 3}
```

### The response

A real response, shortened. DuckDuckGo had put this IP behind a CAPTCHA, and the response says so:

```jsonc
{
  "status": "degraded",            // ok · empty · degraded · unavailable
  "results": [
    {
      "title": "Tokio - An asynchronous Rust runtime",
      "url": "https://tokio.rs/",
      "snippet": "Tokio is a runtime for writing reliable asynchronous applications with Rust. It provides async I/O, networking, scheduling, timers, and more.",
      "source": "searxng"          // searxng · searxtor (Tor) · freeserp · wikipedia · …
    },
    {
      "title": "Async in depth | Tokio - An asynchronous Rust runtime",
      "url": "https://tokio.rs/tokio/tutorial/async",
      "snippet": "Tokio is a runtime for writing reliable asynchronous applications with Rust. …",
      "source": "searxng"
    }
  ],
  "providers": [
    {
      "name": "searxng", "status": "degraded", "count": 46,
      "unresponsive_engines": [{"engine": "duckduckgo", "error": "CAPTCHA"}]
    },
    {
      "name": "wikipedia", "status": "ok", "count": 3,
      "coverage": "specialist_catalog",
      "limitations": ["catalog metadata, abstracts or community content; not guaranteed full text"]
    }
  ]
}
```

| Field | What it tells the agent |
|---|---|
| `status` | `ok`: use it. `empty`: the engines answered with nothing, so reword the query. `degraded`: there are results, but a source failed. `unavailable`: nothing worked. |
| `results[].source` | Which source found the result. `searxtor` means it came through Tor. |
| `providers[]` | One entry per source asked, with its status and how many results it returned. |
| `unresponsive_engines` | Which engine inside SearXNG failed and why (CAPTCHA, 429, timeout). |
| `fallback_used`, `coverage` | Present when the fallback chain ran: `true` and `limited_fallback`. |

### Reading a page

`fetch({url: "https://tokio.rs/", max_chars: 500})` returns the page text as Markdown, with no browser:

```jsonc
{
  "status": "ok",
  "url": "https://tokio.rs/",
  "final_url": "https://tokio.rs/",          // after redirects
  "content_type": "text/html",
  "extractor": "dom_smoothie",
  "text": "# Build reliable network applications without compromising speed.\n\n…",
  "truncated": true,                         // cut at max_chars
  "media": [{"kind": "image", "url": "https://tokio.rs/img/stack-runtime.svg"}]
}
```

### A research job's result

`research_result({job_id})` returns the dossier. The shape, with example values:

```jsonc
{
  "available": true,
  "status": "done",                 // done · partial · failed
  "stop_reason": "time_limit",      // why it stopped
  "report": "# …Markdown dossier…",
  "citations": [
    {
      "source_id": "s1",
      "url": "https://tokio.rs/tokio/tutorial/async",
      "title": "Async in depth",
      "quotes": ["…up to 3 verbatim excerpts, found in the page text…"]
    }
  ],
  "coverage": {"sources_discovered": 58, "sources_read": 31, "sources_cited": 12, "validated_claims": 30},
  "gaps": []
}
```

---

## What happens in a search

```mermaid
flowchart TD
    Q["Query"] --> SX{"SearXNG<br/>from your IP"}
    SX -->|results| OK["✅ Results"]
    SX -->|"nothing: CAPTCHA, 429, empty"| TOR{"🧅 SearXNG over Tor<br/>from a Tor exit IP · 10 s"}
    TOR -->|results| OK
    TOR -->|nothing| FS{"FreeSerp"}
    FS -->|results| OK
    FS -->|nothing| MW{"MWMBL"}
    MW -->|results| OK
    MW -->|nothing| WB{"Wiby"}
    WB -->|results| OK
    WB -->|nothing| X["❌ unavailable"]

    Q -.->|"deep mode, in parallel"| CAT["Public catalogs<br/>(up to 6 by topic)"]
    CAT -.-> OK

    style TOR fill:#7e4798,stroke:#4a2a5a,color:#fff
```

The chain stops as soon as it finds useful results, so the fallbacks rarely get traffic. The whole chain has a 20-second budget. MWMBL and Wiby are skipped for `news` and date-filtered searches.

### The Tor lane

Search engines block by IP. After a burst of queries, DuckDuckGo shows a CAPTCHA and Brave returns 429, and from then on every search from your IP comes back empty. The Tor lane runs the same query from a different IP: a Tor exit relay's.

It needs no second search engine. The Tor lane is the **same SearXNG instance**, with extra engine entries that route through Tor's SOCKS proxy. DeepSearch selects them with a SearXNG category (`tor` or `tor_news`):

```mermaid
flowchart LR
    E["deepsearch serve"]

    subgraph SX["SearXNG :8888 (one instance)"]
        direction TB
        N["Normal engines<br/>bing · brave · duckduckgo<br/>duckduckgo web · mojeek"]
        T["🧅 Tor engines<br/>duckduckgo tor · duckduckgo web tor<br/>bing news tor"]
    end

    E -->|"① /search?q=…"| N
    E -.->|"② only if ① found nothing<br/>/search?q=… + categories=tor"| T

    N -->|"your IP"| WEB["🌐 DuckDuckGo · Bing · Brave"]

    T -->|"socks5h://127.0.0.1:9050<br/>(DNS resolved inside Tor)"| TD["tor daemon<br/>ClientOnly · local SOCKS"]
    TD --> G["Guard relay"] --> M["Middle relay"] --> X["Exit relay"]
    X -->|"the exit's IP, not yours"| WEB

    style T fill:#7e4798,stroke:#4a2a5a,color:#fff
    style TD fill:#7e4798,stroke:#4a2a5a,color:#fff
    style G fill:#b48cc8,stroke:#4a2a5a
    style M fill:#b48cc8,stroke:#4a2a5a
    style X fill:#b48cc8,stroke:#4a2a5a
```

| Question | Answer |
|---|---|
| When does it run? | Only after normal SearXNG returns no usable results. A normal search never waits on Tor. |
| What goes through Tor? | The search query only, sent by three engines: DuckDuckGo and DuckDuckGo web (`web`, `deep`), Bing News (`news`). |
| What does not? | Page reads (`fetch`, research jobs), the public catalogs and GitHub use direct HTTP. |
| How long can it take? | Up to 10 seconds, out of the chain's 20 (other fallbacks get 6). Tor circuits are slower than a direct connection. |
| Why those engines? | They answered over Tor in testing. Over Tor, Brave returned 429, Bing came back empty and Mojeek timed out. |
| Does DNS leak? | No. `socks5h` makes Tor resolve the hostname, so the DNS lookup does not leave from your IP either. |
| Is my machine a relay? | No. `ClientOnly 1`, with SOCKS listening on `127.0.0.1` only: Tor makes outbound connections and opens nothing inbound. |
| What if Tor gets blocked too? | The Tor lane has its own pause, separate from normal SearXNG, so a CAPTCHA on a Tor exit pauses only the Tor lane. The chain then moves on to FreeSerp. |
| What do I need? | A `tor` service (`infra/tor-searx.torrc`) and the three `… tor` engines from `infra/searxng-engines.yml`. Without them the step fails fast and the chain continues. |

Results that came through Tor have `"source": "searxtor"`, and the response carries `fallback_used: true`, so the calling AI knows where they came from.

---

## Quick start

You use DeepSearch from an AI client with the MCP connected. It has seven tools:

| Tool | What it does | Example |
|---|---|---|
| `search` | Search the web | `search({query: "rust async runtime", mode: "web"})` |
| `fetch` | Read the text of a page | `fetch({url: "https://docs.rs/tokio"})` |
| `research_start` | Start a long background research job | `research_start({question: "...", queries: ["...", "..."], max_minutes: 10})` |
| `research_status` | Check progress | `research_status({job_id})` |
| `research_result` | Get the dossier | `research_result({job_id})` |
| `research_cancel` | Stop and keep what was read | `research_cancel({job_id})` |
| `health` | Engine and per-source status | `health({})` |

### `search` modes

| Mode | Searches |
|---|---|
| `web` | SearXNG (general search engines) |
| `deep` | SearXNG + up to 6 public catalogs picked by topic |
| `news` | SearXNG, news category |
| `github` | GitHub API (repositories) |

`freshness` (`day`, `week`, `month`, `year`) limits results by age. It turns off the MWMBL/Wiby fallbacks and the catalogs, which cannot filter by date.

### A research job, step by step

1. **Start:** call `research_start` with the question and, ideally, your own queries (`queries`, up to 24). Without queries, the engine derives keywords from the question.
2. **Wait:** the job searches in `deep` mode, reads up to 8 new pages per query and keeps up to 3 verbatim quotes per page. It can run for up to 20 minutes.
3. **Collect:** `research_result` returns the dossier with every source, its quotes and the coverage.
4. **Write:** you (or your AI) write the synthesis from the quotes. A verbatim quote proves where the text came from, not that it is true.

With `notify: true`, the engine also sends the dossier as a `.md` file to a Telegram chat, if you set one up (see [Engine configuration](#engine-configuration)).

---

## Every source it uses

40 sources in six layers. None needs a paid key; the only optional key is `GITHUB_TOKEN` (free), for `github` mode.

| Layer | Sources | When it runs | Goes out through |
|---|---|---|---|
| 🔎 Web search | 5 | Every `web` and `deep` search | Your SearXNG, from your IP |
| 📰 News | 4 | `news` mode | Your SearXNG, from your IP |
| 🧅 Tor lane | 3 | Only when the layer above found nothing | Your SearXNG, through Tor |
| 🛟 Backup indexes | 3 | Only when the Tor lane found nothing too | Each one's public API |
| 📚 Public catalogs | 24 | `deep` mode, up to 6 per query, in parallel | Each one's public API |
| 💻 Code | 1 | `github` mode | GitHub REST API |

### Search engines and fallbacks

| Source | Layer | Modes | Notes |
|---|---|---|---|
| DuckDuckGo | 🔎 Web search | `web`, `deep` | |
| DuckDuckGo (web) | 🔎 Web search | `web`, `deep` | A second DuckDuckGo engine; covers the gap when the first is throttled |
| Bing | 🔎 Web search | `web`, `deep` | |
| Brave Search | 🔎 Web search | `web`, `deep` | No key needed. Throttles after about ten queries in a row |
| Mojeek | 🔎 Web search | `web`, `deep` | Independent index. Off by default in SearXNG; enabled here |
| DuckDuckGo News | 📰 News | `news` | |
| Bing News | 📰 News | `news` | |
| Qwant News | 📰 News | `news` | |
| Brave News | 📰 News | `news` | |
| DuckDuckGo over Tor | 🧅 Tor lane | `web`, `deep` | Answered over Tor in testing |
| DuckDuckGo (web) over Tor | 🧅 Tor lane | `web`, `deep` | Answered over Tor in testing |
| Bing News over Tor | 🧅 Tor lane | `news` | |
| [FreeSerp](https://freeserp.ai/docs.php) | 🛟 Backup | `web`, `deep`, `news` | Its own API and index; works even when SearXNG is down |
| [MWMBL](https://github.com/mwmbl/developer) | 🛟 Backup | `web`, `deep` | Small open, community-built index |
| [Wiby](https://wiby.me/about/) | 🛟 Backup | `web`, `deep` | Small index of lightweight sites |
| GitHub | 💻 Code | `github` | Repositories; a free `GITHUB_TOKEN` raises the rate limit |

Left out on purpose: Google, Startpage, Qwant web, Yep, Seznam and Naver. They returned CAPTCHAs, errors or unusable URLs in testing.

### Public catalogs (`deep` mode)

Each `deep` search picks up to 6 of these from the words in the query, and always includes Wikipedia. None are used in `news` mode or with a date filter.

| Source | What it adds | Triggered by topics like |
|---|---|---|
| **Science and health** | | |
| Crossref | Metadata for articles with a DOI | science, studies, data, physics |
| Europe PMC | Biomedical literature | health, medicine, trials |
| ClinicalTrials.gov | Clinical trial registrations | health, treatments, placebo |
| PLOS | Open scientific articles | science, health |
| DOAJ | Open-access journals | science, health, history |
| HAL | French open archive | science, physics, economics |
| Zenodo | Datasets and publications | data, physics, science |
| OpenAIRE | European research (max 60 queries/hour) | science, economics, data |
| DataCite | DOIs for datasets | data, statistics, economics |
| INSPIRE-HEP | High-energy physics | physics, cosmology, space |
| **Technology** | | |
| Stack Exchange | Technical Q&A | software, programming, APIs |
| Hacker News | Tech discussions (via Algolia) | software, startups |
| npm | JavaScript packages | JavaScript, Node, React |
| crates.io | Rust packages | Rust, cargo |
| NuGet | .NET packages | .NET, C# |
| **Reference and books** | | |
| Wikipedia | Encyclopedia, in the requested language | always |
| Wikisource | Original texts | quotes, primary sources |
| Wikibooks | Manuals and tutorials | manuals, textbooks |
| Wikivoyage | Travel guides | travel, tourism |
| Wikiquote | Quotations | quotes, sayings |
| Open Library | Book catalog | books, history |
| Internet Archive | Historical archive | history, archives |
| World Bank Documents | World Bank reports | economics, development, travel |
| NASA Images | NASA images and media | space, astronomy |

### Reading pages (`fetch` and research jobs)

| What | Detail |
|---|---|
| Method | Direct HTTP + the `dom_smoothie` extractor; no browser, no JavaScript |
| Formats | HTML, XHTML, plain text, Markdown, JSON |
| Limits | 2 MiB per response, 20 s per download |
| Safety | Rejects internal IPs, credentials in the URL and redirects to private hosts |
| Cannot read | PDFs, paywalled content, pages that need JavaScript or a CAPTCHA |

---

## Protection against blocks

| Situation | What the engine does |
|---|---|
| Many queries in a row | One query at a time per source, 3 s apart (61 s for OpenAIRE) |
| Same query repeated | Answers from cache (5 minutes) |
| HTTP 429 or CAPTCHA | Pauses that source for 5 minutes (1 hour for a SearXNG CAPTCHA) |
| Network error | Pauses that source for 30 seconds |
| Main engine down | The client switches to the replica engine |
| Engine and replica down | `search` goes straight to SearXNG, with fewer features |

Outages and CAPTCHAs do not raise alerts because they clear on their own. It only alerts when the engine goes down or a key is rejected.

---

## Installation

### Components

| Component | Command | Runs on |
|---|---|---|
| MCP client | `deepsearch mcp` | The machine where the AI works |
| Engine | `deepsearch serve` | A server on your network (Linux or macOS) |
| Watchdog | `deepsearch watchdog` | Next to the engine; checks `/health` every minute |
| SearXNG | separate service | Next to the engine, port `8888` |
| Tor (optional) | separate service | Next to the engine, SOCKS on `127.0.0.1:9050` |

### Build and test

```bash
cargo test --locked
cargo build --locked --release
npm ci --prefix mcp --ignore-scripts
DEEPSEARCH_BIN=target/release/deepsearch npm test --prefix mcp
```

The binary ends up in `target/release/deepsearch`. Copy it to `~/.local/bin/` on the client and on the server.

### Client configuration

In `~/.config/deepsearch/` (mode 600):

| File | Contents |
|---|---|
| `token` | The same token the engine uses |
| `engine-host` | One engine per line: the main one first, then replicas. Example: `motor.example.ts.net` |
| `providers.env` | Optional: `SEARXNG_URL` for the direct fallback |

Without `engine-host`, the client uses `127.0.0.1`.

### Engine configuration

In `~/.config/deepsearch/` on the server:

| File | Contents |
|---|---|
| `config.json` | Token, port (`7295` by default) and the `research` section |
| `providers.env` | Optional: `GITHUB_TOKEN` |

`research` settings in `config.json`:

| Field | Default | Range |
|---|---|---|
| `max_active_jobs` | 1 | 1 to 4 |
| `sources_per_query` | 8 | 1 to 30 |
| `download_slots` | 4 | 1 to 12 |
| `max_sources` | 150 | 10 to 500 |

Optional Telegram alerts and `notify` delivery, also in `config.json`:

```json
"telegram": {"enabled": true, "botToken": "<your bot token>", "chatId": "<your chat id>"}
```

With Telegram enabled, both `botToken` and `chatId` are required. Without it, the engine sends no alerts; `health` still shows the status of every source.

If `config.json` sets `allow_paid_apis` or `allow_paid_llm` to anything other than `false`, the engine refuses to start.

### Services

| System | Files | Note |
|---|---|---|
| Linux (systemd user units) | `units/`, `infra/systemd/` | They use `%h` for the home directory |
| macOS (launchd) | `infra/launchd/` | Replace `/Users/USUARIO` with your user before installing |
| SearXNG | `infra/searxng-engines.yml` | Enabled engines and their pause times |
| SearXNG patch | `infra/searxng-patches/` | Makes DuckDuckGo pause on a CAPTCHA. Reapply it after updating SearXNG |
| Tor | `infra/tor-searx.torrc`, `infra/launchd/tor-searx-macos.torrc` | Replace `USUARIO` with your user |

To expose the engine on your tailnet, use `tailscale serve`. Connect by DNS name, not by IP: with an IP, Tailscale Serve can return 404.

---

## Code layout

| Path | Contents |
|---|---|
| `src/mcp.rs` | MCP client and direct fallback |
| `src/api.rs`, `src/engine.rs` | HTTP engine, search and fallback chain |
| `src/public_sources.rs` | Picks the 24 catalogs by topic |
| `src/scholarly_sources.rs`, `src/reference_sources.rs` | One adapter per catalog |
| `src/public_web.rs`, `src/extraction.rs`, `src/net.rs` | Safe downloads and text extraction |
| `src/research.rs`, `src/jobs.rs`, `src/report.rs` | Research jobs, SQLite queue and dossier |
| `src/searx_gate.rs`, `src/accounting.rs` | Per-source pauses and usage counting |
| `src/watchdog.rs` | Watchdog |
| `mcp/` | MCP protocol tests (Node) |

---

## Limits

- Relevance is not semantic: results are ranked by word overlap.
- The fallbacks (FreeSerp, MWMBL, Wiby) have small indexes. The response marks this with `fallback_used` and `coverage: limited_fallback`.
- It only counts its own usage. It does not know how many queries other programs send from the same IP.
- No service while the server is off. The replica covers one machine failing, not a power or internet outage for the whole network.
- SQLite runs in WAL mode with `synchronous=NORMAL`: a power cut can lose the last few writes.
