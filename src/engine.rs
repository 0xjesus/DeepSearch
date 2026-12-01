use crate::{accounting as acct, net, providers};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;

/// Paid APIs and models removed from DeepSearch; old state files may still name them.
const RETIRED: [&str; 9] = [
    "brave",
    "exa",
    "tavily",
    "openai",
    "opencode",
    "agy",
    "local_llm",
    "embeddings",
    "bge",
];

#[derive(Clone)]
pub struct Engine {
    config: Arc<Value>,
    client: reqwest::Client,
    state: Arc<Mutex<Value>>,
    state_path: PathBuf,
    writer: Arc<Mutex<()>>,
    flusher: Arc<Mutex<()>>,
    search_gates: HashMap<&'static str, Arc<crate::searx_gate::Gate>>,
    started: f64,
}
impl Engine {
    pub fn new(config: Arc<Value>, state_dir: PathBuf) -> anyhow::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&state_dir)?;
        let path = state_dir.join("state.json");
        let mut state: Value = std::fs::read(&path)
            .ok()
            .and_then(|s| serde_json::from_slice(&s).ok())
            .filter(|v: &Value| v.is_object())
            .unwrap_or_else(|| json!({}));
        if let Some(rows) = state.get_mut("pending").and_then(Value::as_array_mut) {
            for row in rows {
                if row.is_object() && row["id"].as_str().is_none() {
                    row["id"] = json!(uuid::Uuid::new_v4().to_string());
                }
            }
        }
        Ok(Self {
            config,
            client: net::client()?,
            state: Arc::new(Mutex::new(state)),
            state_path: path,
            writer: Arc::new(Mutex::new(())),
            flusher: Arc::new(Mutex::new(())),
            search_gates: ["searxng", "searxtor", "freeserp", "mwmbl", "wiby"]
                .into_iter()
                .chain(providers::public_sources::NAMES)
                .map(|name| (name, Arc::new(crate::searx_gate::Gate::for_provider(name))))
                .collect(),
            started: net::now(),
        })
    }
    fn safe(&self, text: &str) -> String {
        let mut s = text.to_owned();
        let mut keys = vec![
            self.config["token"].as_str(),
            self.config["telegram"]["botToken"].as_str(),
        ];
        if let Some(ps) = self.config["providers"].as_object() {
            keys.extend(ps.values().map(|p| p["key"].as_str()));
        }
        for k in keys.into_iter().flatten().filter(|k| !k.is_empty()) {
            s = s.replace(k, "***");
        }
        if let Ok(re) = regex::Regex::new(r#"/bot[^/\s'"]*|bot[0-9]+:[\w-]+"#) {
            s = re.replace_all(&s, "bot***").into_owned();
        }
        providers::trim(&s, 1000)
    }
    async fn persist(&self) -> bool {
        let writer = self.writer.clone().lock_owned().await;
        let mut state = self.state.lock().await.clone();
        state.as_object_mut().unwrap().remove("persistence_error");
        let path = self.state_path.clone();
        let result = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let _writer = writer;
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let dir = path.parent().unwrap();
            let temp = dir.join(format!(".pending-{}", uuid::Uuid::new_v4()));
            let result = (|| {
                let mut f = std::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&temp)?;
                serde_json::to_writer(&mut f, &state)?;
                f.write_all(b"\n")?;
                f.sync_all()?;
                std::fs::rename(&temp, &path)?;
                std::fs::File::open(dir)?.sync_all()?;
                Ok(())
            })();
            if result.is_err() {
                let _ = std::fs::remove_file(temp);
            }
            result
        })
        .await;
        let ok = matches!(result, Ok(Ok(())));
        if !ok {
            self.state.lock().await["persistence_error"] = json!("state write failed");
        } else {
            self.state
                .lock()
                .await
                .as_object_mut()
                .unwrap()
                .remove("persistence_error");
        }
        ok
    }
    fn enqueue(&self, state: &mut Value, msg: &str) {
        if self.config["telegram"]["enabled"] != false {
            acct::queue(state, &self.safe(msg), net::now());
        }
    }
    // Units are locally initiated attempts, not confirmed provider billing.
    // An unresolved marker survives cancellation or process loss without inventing a status.
    async fn begin_attempt(&self, name: &str) -> Result<String, Value> {
        let id = uuid::Uuid::new_v4().to_string();
        let month = acct::month();
        let now = net::now();
        {
            let mut state = self.state.lock().await;
            if acct::exhausted(&state, name, &month) {
                return Err(
                    json!({"name":name,"status":"no_credit","detail":"credito agotado este mes","count":0,"skipped":true}),
                );
            }
            acct::record(&mut state, name, 1, &month);
            acct::child(&mut state, "provider_attempts")[&id] =
                json!({"name":name,"month":month,"started_at":now,"outcome":"pending"});
            if let Some(a) = acct::evaluate(
                &mut state,
                name,
                &self.config["providers"][name]["monthly_limit"],
                &self.config["thresholds"],
                &month,
            ) {
                self.enqueue(
                    &mut state,
                    &format!(
                        "DeepSearch · créditos\n{name} al {}% del mes ({}/{}).",
                        a["pct"], a["used"], a["limit"]
                    ),
                );
            }
        }
        // No HTTP is dispatched unless the attempt checkpoint is durable.
        if self.persist().await {
            Ok(id)
        } else {
            Err(
                json!({"name":name,"status":"network_error","detail":"state persistence unavailable; HTTP not dispatched","count":0,"skipped":true,"persistence_error":true}),
            )
        }
    }
    async fn complete_attempt(&self, id: &str, row: &Value) -> bool {
        let engine = self.clone();
        let id = id.to_owned();
        let row = row.clone();
        // The completion owns its checkpoint: dropping a search/fetch future cannot
        // cancel it while it waits for the state mutex or serialized disk writer.
        tokio::spawn(async move {
            let now = net::now();
            let month = acct::month();
            {
                let mut state = engine.state.lock().await;
                let attempts = acct::child(&mut state, "provider_attempts");
                if acct::object(attempts).remove(&id).is_none() {
                    return true;
                }
                let name = row["name"].as_str().unwrap_or("unknown");
                let status = row["status"].as_str().unwrap_or("network_error");
                let detail = engine.safe(row["detail"].as_str().unwrap_or(""));
                if let Some(message) =
                    acct::transition(&mut state, name, status, &detail, now, &month)
                {
                    engine.enqueue(&mut state, &message);
                }
            }
            engine.persist().await
        })
        .await
        .unwrap_or(false)
    }
    async fn exhausted(&self, name: &str) -> bool {
        acct::exhausted(&*self.state.lock().await, name, &acct::month())
    }
    /// Only keyless public services exist; there is no paid provider to enable.
    fn provider_allowed(&self, name: &str) -> bool {
        providers::NAMES.contains(&name)
    }
    async fn query(
        &self,
        name: &str,
        query: &str,
        limit: usize,
        opts: &Value,
    ) -> (Vec<Value>, Value) {
        if let Some(gate) = self.search_gates.get(name) {
            if let Ok(request) =
                providers::build(name, &self.config["providers"][name], query, limit, opts)
            {
                return gate
                    .run(request.url, || self.query_direct(name, query, limit, opts))
                    .await;
            }
        }
        self.query_direct(name, query, limit, opts).await
    }
    async fn query_direct(
        &self,
        name: &str,
        query: &str,
        limit: usize,
        opts: &Value,
    ) -> (Vec<Value>, Value) {
        if !self.provider_allowed(name) {
            return (
                vec![],
                json!({"name":name,"status":"disabled","detail":"proveedor no admitido","count":0,"skipped":true}),
            );
        }
        if self.exhausted(name).await {
            return (
                vec![],
                json!({"name":name,"status":"no_credit","detail":"credito agotado este mes","count":0,"skipped":true}),
            );
        }
        let request = match providers::build(
            name,
            &self.config["providers"][name],
            query,
            limit,
            opts,
        ) {
            Ok(r) => r,
            Err(d) => {
                return (
                    vec![],
                    json!({"name":name,"status":"not_configured","detail":self.safe(&d),"count":0}),
                )
            }
        };
        let attempt = match self.begin_attempt(name).await {
            Ok(id) => id,
            Err(report) => return (vec![], report),
        };
        let mut upstream_failures = vec![];
        let mut backoff_seconds = 0;
        let mut tries = 0;
        let (rows, status, detail) = loop {
            tries += 1;
            upstream_failures.clear();
            let outcome = match net::request(
                &self.client,
                request.method.clone(),
                &request.url,
                &request.headers,
                request.body.clone(),
                Duration::from_secs(
                    if matches!(name, "mwmbl" | "wiby")
                        || providers::public_sources::NAMES.contains(&name)
                    {
                        5
                    } else {
                        15
                    },
                ),
            )
            .await
            {
                Err(e) => (vec![], "network_error", e),
                Ok((code, payload)) if code != 200 => (
                    vec![],
                    providers::classify(code, &payload),
                    format!("HTTP {code}"),
                ),
                Ok((_, payload)) => {
                    if name == "stackexchange" {
                        backoff_seconds = payload["backoff"].as_u64().unwrap_or(0).min(86400);
                        if payload["quota_remaining"] == 0 {
                            backoff_seconds = 86400;
                        }
                    }
                    match providers::normalize(name, &payload) {
                        Err(e)
                            if name == "stackexchange"
                                && (payload["error_id"] == 502 || payload["error_id"] == 503) =>
                        {
                            backoff_seconds = backoff_seconds.max(300);
                            (vec![], "rate_limited", e)
                        }
                        Err(e) => (vec![], "malformed", e),
                        Ok(r) => {
                            if matches!(name, "searxng" | "searxtor") {
                                upstream_failures = providers::searxng_failures(&payload);
                            }
                            // When its page index is busy FreeSerp answers from its
                            // homepage index instead, which only lists whole sites.
                            if name == "freeserp" && payload["engine_fallback"] == true {
                                upstream_failures = vec![json!({"engine":"freeserp global","error":"page index unavailable; homepage index only"})];
                            }
                            if !upstream_failures.is_empty() {
                                let detail =
                                    serde_json::to_string(&upstream_failures).unwrap_or_default();
                                let status = if r.is_empty() {
                                    if upstream_failures.iter().any(|f| {
                                        let error =
                                            f["error"].as_str().unwrap_or("").to_ascii_lowercase();
                                        error.contains("too many requests") || error.contains("429")
                                    }) {
                                        "rate_limited"
                                    } else {
                                        "network_error"
                                    }
                                } else {
                                    "degraded"
                                };
                                (r, status, detail)
                            } else {
                                let status = if r.is_empty() { "empty" } else { "ok" };
                                (r, status, String::new())
                            }
                        }
                    }
                }
            };
            // After hours idle SearXNG's outbound connections are cold and every
            // engine can time out on the first query; one immediate retry is warm.
            let cold = name == "searxng"
                && tries == 1
                && outcome.1 == "network_error"
                && !upstream_failures.is_empty()
                && upstream_failures
                    .iter()
                    .all(|f| f["error"].as_str().unwrap_or("").contains("timeout"));
            if !cold {
                break outcome;
            }
        };
        let count = rows.len();
        let mut report =
            json!({"name":name,"status":status,"detail":self.safe(&detail),"count":count});
        if backoff_seconds > 0 {
            report["backoff_seconds"] = json!(backoff_seconds);
        }
        if providers::public_sources::NAMES.contains(&name) {
            report["coverage"] = json!("specialist_catalog");
            report["limitations"] = json!([
                "catalog metadata, abstracts or community content; not guaranteed full text",
                "no news or time-range filtering",
                if name == "wikipedia" {
                    "language selects the Wikipedia edition"
                } else {
                    "language preference is not guaranteed"
                }
            ]);
        }
        if !upstream_failures.is_empty() {
            report["unresponsive_engines"] = json!(upstream_failures);
        }
        if name == "freeserp" {
            report["coverage"] = json!("independent_index");
            report["limitations"] = json!([
                "crawl refreshed in batches: weak on breaking news and local results",
                "anonymous operator without published terms"
            ]);
        }
        if matches!(name, "mwmbl" | "wiby") {
            report["coverage"] = json!("limited_index");
            report["limitations"] = json!([
                "language preference is not guaranteed",
                "no news or time-range filtering"
            ]);
        }
        if let Some(gate) = self.search_gates.get(name) {
            gate.observe(&report);
        }
        if !self.complete_attempt(&attempt, &report).await {
            report["persistence_error"] = json!(true);
        }
        (rows, report)
    }
    pub async fn search(&self, args: Value) -> Value {
        let invalid = || json!({"status":"invalid","results":[],"providers":[],"detail":"consulta vacia u opciones invalidas"});
        let Some(query) = args["query"]
            .as_str()
            .map(str::trim)
            .filter(|q| !q.is_empty())
        else {
            return invalid();
        };
        let limit = if args["limit"].is_null() {
            20
        } else if let Some(n) = args["limit"].as_u64() {
            n as usize
        } else if let Some(s) = args["limit"]
            .as_str()
            .filter(|s| s.len() <= 2 && s.bytes().all(|b| b.is_ascii_digit()))
        {
            s.parse().unwrap_or(0)
        } else {
            return invalid();
        };
        if !(1..=50).contains(&limit) {
            return invalid();
        }
        if !args["freshness"].is_null()
            && !matches!(
                args["freshness"].as_str(),
                Some("day" | "week" | "month" | "year")
            )
        {
            return invalid();
        }
        if args["mode"] == "similar" {
            return json!({"status":"invalid","results":[],"providers":[],"detail":"el modo similar se retiró con Exa; usa web con una consulta descriptiva"});
        }
        let mode = match args["mode"].as_str() {
            Some("deep") => "deep",
            Some("news") => "news",
            Some("github") => "github",
            _ => "web",
        };
        let names: &[&str] = if mode == "github" {
            &["github"]
        } else {
            &["searxng"]
        };
        let mut opts = args.clone();
        opts["mode"] = json!(mode);
        let supplements = providers::public_sources::select_enabled(query, &opts, |name| {
            self.config["providers"][name].is_object()
                && self.config["providers"][name]["enabled"] != false
        });
        let names: Vec<_> = names
            .iter()
            .copied()
            .chain(supplements.into_iter().filter(|name| {
                self.config["providers"][name].is_object()
                    && self.config["providers"][name]["enabled"] != false
            }))
            .collect();
        let mut responses = futures::future::join_all(names.iter().map(|name| {
            let opts = &opts;
            async move {
                if providers::public_sources::NAMES.contains(name) {
                    tokio::time::timeout(
                        Duration::from_secs(12),
                        self.query(name, query, limit.min(8), opts),
                    ).await.unwrap_or_else(|_| {
                        let report = json!({"name":name,"status":"network_error","detail":"supplementary source local time budget exceeded; attempt outcome may be unknown","count":0});
                        // Cancellation bypasses query_direct/Gate::run completion.
                        // Pause locally without inventing an upstream outcome or
                        // marking any still-pending accounting attempt complete.
                        if let Some(gate) = self.search_gates.get(name) {
                            gate.observe(&report);
                        }
                        (vec![], report)
                    })
                } else {
                    self.query(name, query, limit, opts).await
                }
            }
        })).await;
        let sites = providers::SiteFilter::new(query, args["site"].as_str());
        let usable = |rows: &Vec<Value>| {
            rows.iter().any(|r| {
                r["url"]
                    .as_str()
                    .is_some_and(|u| sites.allows(u) && providers::canonical_url(u).is_some())
            })
        };
        let mut fallback_used = false;
        // Each fallback fails for a different reason than the one before it:
        // searxtor leaves through another IP when the home IP is blocked,
        // FreeSerp is an API with its own index when SearXNG itself is down,
        // and MWMBL and Wiby are small indexes of last resort.
        let chain: &[&str] = if mode == "news" || !args["freshness"].is_null() {
            &["searxtor", "freeserp"]
        } else {
            &["searxtor", "freeserp", "mwmbl", "wiby"]
        };
        if matches!(mode, "web" | "deep" | "news")
            // Catalog metadata cannot replace a functioning general-web search.
            // Keep recovering the web even when a supplementary catalog succeeds.
            && !responses.iter().any(|(rows, report)| {
                !report["name"].as_str().is_some_and(|name| {
                    providers::public_sources::NAMES.contains(&name)
                }) && usable(rows)
            })
        {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            for &name in chain {
                if !self.config["providers"][name].is_object() {
                    continue;
                }
                fallback_used = true;
                let budget = Duration::from_secs(if name == "searxtor" { 10 } else { 6 })
                    .min(deadline.saturating_duration_since(tokio::time::Instant::now()));
                let reply = tokio::time::timeout(budget, self.query(name, query, limit, &opts)).await.unwrap_or_else(|_| (vec![], json!({"name":name,"status":"network_error","detail":"fallback time budget exceeded","count":0})));
                let found = usable(&reply.0);
                responses.push(reply);
                if found {
                    break;
                }
            }
        }
        let mut reports = vec![];
        let mut candidates = vec![];
        for (rows, report) in responses {
            let priority = match report["name"].as_str() {
                Some("searxng" | "searxtor") => 0,
                _ => 1,
            };
            reports.push(report);
            for (i, row) in rows.into_iter().enumerate() {
                candidates.push((i, priority, row));
            }
        }
        candidates.sort_by_key(|(i, p, _)| (*i, *p));
        let mut seen = HashSet::new();
        let mut results: Vec<_> = candidates
            .into_iter()
            .filter_map(|(_, _, r)| {
                if !sites.allows(r["url"].as_str()?) {
                    return None;
                }
                let key = providers::canonical_url(r["url"].as_str()?)?;
                seen.insert(key).then_some(r)
            })
            .collect();
        // Keep upstream ordering for ties, but do not let unrelated early hits
        // consume the limit before more relevant evidence can be considered.
        if matches!(mode, "web" | "deep") && query.split_whitespace().take(2).count() > 1 {
            crate::report::rank(query, &mut results);
        }
        results.truncate(limit);
        let healthy = reports
            .iter()
            .any(|r| matches!(r["status"].as_str(), Some("ok" | "empty" | "degraded")));
        let failed = reports.iter().any(|r| {
            !matches!(
                r["status"].as_str(),
                Some("ok" | "empty" | "not_configured" | "disabled")
            )
        });
        let status = if !healthy {
            "unavailable"
        } else if failed {
            "degraded"
        } else if results.is_empty() {
            "empty"
        } else {
            "ok"
        };
        let persisted = !reports.iter().any(|r| r["persistence_error"] == true);
        let mut result = json!({"status":status,"results":results,"providers":reports});
        if fallback_used {
            result["fallback_used"] = json!(true);
            result["coverage"] = json!("limited_fallback");
        }
        if !persisted {
            result["status"] = json!("degraded");
            result["detail"] = json!("state persistence unavailable");
        }
        result
    }
    pub async fn probe(&self, args: Value) -> Value {
        let names = if args["providers"].is_null() {
            providers::NAMES
                .iter()
                // Catalogs are checked on use or explicit probe; daily free quotas
                // must not be consumed by the unattended watchdog.
                .filter(|n| !providers::public_sources::NAMES.contains(n))
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
        } else {
            let Some(a) = args["providers"].as_array().filter(|a| !a.is_empty()) else {
                return json!({"status":"invalid","providers":[],"detail":"proveedores invalidos"});
            };
            if a.iter()
                .any(|v| !v.as_str().is_some_and(|s| providers::NAMES.contains(&s)))
            {
                return json!({"status":"invalid","providers":[],"detail":"proveedores invalidos"});
            }
            let mut seen = HashSet::new();
            a.iter()
                .filter_map(|v| {
                    let n = v.as_str().unwrap();
                    seen.insert(n).then(|| n.to_string())
                })
                .collect()
        };
        let opts = json!({});
        let reports: Vec<_> =
            futures::future::join_all(names.iter().map(|n| self.query(n, "SearXNG", 1, &opts)))
                .await
                .into_iter()
                .map(|(_, r)| r)
                .collect();
        let ok = reports.iter().all(|r| {
            r["persistence_error"] != true
                && matches!(
                    r["status"].as_str(),
                    Some("ok" | "empty" | "not_configured" | "disabled")
                )
        });
        json!({"status":if ok{"ok"}else{"degraded"},"providers":reports,"checked_at":net::now()})
    }
    pub async fn observe(&self, args: Value) -> Value {
        let invalid = || json!({"status":"invalid","detail":"observacion invalida"});
        let Some(name) = args["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.chars().count() <= 60)
        else {
            return invalid();
        };
        let Some(status) = args["status"]
            .as_str()
            .filter(|s| acct::alert_state(s).is_some() || *s == "not_configured")
        else {
            return invalid();
        };
        let units = if args["units"].is_null() {
            0
        } else {
            let Some(n) = args["units"].as_u64().filter(|n| *n <= acct::MAX_NUM) else {
                return invalid();
            };
            n
        };
        let month = acct::month();
        let detail = self.safe(args["detail"].as_str().unwrap_or(""));
        {
            let mut state = self.state.lock().await;
            if providers::NAMES.contains(&name) && status != "not_configured" {
                acct::record(&mut state, name, units, &month);
            }
            if let Some(msg) =
                acct::transition(&mut state, name, status, &detail, net::now(), &month)
            {
                self.enqueue(&mut state, &msg);
            }
            if providers::NAMES.contains(&name) {
                if let Some(a) = acct::evaluate(
                    &mut state,
                    name,
                    &self.config["providers"][name]["monthly_limit"],
                    &self.config["thresholds"],
                    &month,
                ) {
                    self.enqueue(
                        &mut state,
                        &format!(
                            "DeepSearch · créditos\n{name} al {}% del mes ({}/{}).",
                            a["pct"], a["used"], a["limit"]
                        ),
                    );
                }
            }
        }
        if self.persist().await {
            json!({"status":"ok"})
        } else {
            json!({"status":"unavailable","detail":"state persistence unavailable"})
        }
    }
    pub async fn notify(&self, message: &str) {
        if message.trim().is_empty() {
            return;
        }
        {
            let mut state = self.state.lock().await;
            self.enqueue(&mut state, message);
        }
        self.persist().await;
    }
    pub async fn health(&self) -> Value {
        let state = self.state.lock().await.clone();
        let mut names: Vec<String> = self.config["providers"]
            .as_object()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        if let Some(m) = state["providers"].as_object() {
            for n in m.keys() {
                if !names.contains(n) {
                    names.push(n.clone());
                }
            }
        }
        // Historical state may still name retired paid APIs and models.
        names.retain(|n| !RETIRED.contains(&n.as_str()));
        let providers: Vec<_> = names.into_iter().map(|name| {
            let enabled = !providers::public_sources::NAMES.contains(&name.as_str())
                || self.config["providers"][&name]["enabled"] != false;
            let configured = if providers::public_sources::NAMES.contains(&name.as_str()) {
                self.config["providers"][&name].is_object()
            } else {
                self.provider_allowed(&name) || name == "motor"
            };
            let (state_name, detail) = if enabled {
                (state["providers"][&name]["current"].as_str().unwrap_or("desconocido").to_owned(),
                 self.safe(state["providers"][&name]["detail"].as_str().unwrap_or("")))
            } else {
                ("disabled".into(), "public source disabled in configuration".into())
            };
            json!({"name":name,"state":state_name,"detail":detail,"configured":configured,"enabled":enabled,"monthly_limit":self.config["providers"][&name]["monthly_limit"]})
        }).collect();
        let month = acct::month();
        let mut usage = acct::usage(&state, &month);
        if let Some(m) = usage.as_object_mut() {
            m.retain(|n, _| !RETIRED.contains(&n.as_str()));
        }
        let mut pending_attempts = serde_json::Map::<String, Value>::new();
        if let Some(attempts) = state["provider_attempts"].as_object() {
            for attempt in attempts.values() {
                if let Some(name) = attempt["name"].as_str().filter(|n| !RETIRED.contains(n)) {
                    let count = pending_attempts
                        .get(name)
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    pending_attempts.insert(name.to_owned(), json!(count.saturating_add(1)));
                }
            }
        }
        let mut result = json!({"cost":"free_only","providers":providers,"usage":usage,"pending_alerts":state["pending"].as_array().map(Vec::len).unwrap_or(0),"pending_provider_attempts":pending_attempts,"uptime_s":((net::now()-self.started).max(0.0)*10.0).round()/10.0});
        if !state["persistence_error"].is_null() {
            result["persistence_error"] = state["persistence_error"].clone();
        }
        result
    }
    pub async fn fetch(&self, args: Value) -> Value {
        let url = args["url"].as_str().unwrap_or("");
        let mut out = json!({"status":"unavailable","url":url,"text":"","media":[],"via":null,"detail":"","providers":[],"truncated":false});
        if providers::canonical_url(url).is_none() {
            out["status"] = json!("rejected");
            out["detail"] = json!("solo se admiten URLs http o https");
            return out;
        }
        let chars = if args["max_chars"].is_null() {
            12000
        } else {
            args["max_chars"].as_u64().unwrap_or(0)
        };
        if !(1..=100000).contains(&chars) {
            out["status"] = json!("rejected");
            out["detail"] = json!("max_chars debe ser entero entre 1 y 100000");
            return out;
        }
        let problem = match crate::public_web::fetch(url).await {
            Err(e) => e,
            Ok(page) => {
                out["final_url"] = json!(page.url);
                out["content_type"] = json!(page.content_type);
                out["fetched_at"] = json!(net::now());
                let html = matches!(
                    page.content_type.as_str(),
                    "text/html" | "application/xhtml+xml"
                );
                let extracted = if html {
                    tokio::task::spawn_blocking(move || {
                        crate::extraction::extract_with_media(&page.body, &page.url)
                    })
                    .await
                    .unwrap_or_else(|_| Err("extraction_failed".into()))
                } else if page.body.trim().chars().count() >= 100 {
                    Ok((page.body, Vec::new()))
                } else {
                    Err("insufficient_content".into())
                };
                out["extractor"] = json!(if html { "dom_smoothie" } else { "text" });
                match extracted {
                    Ok((text, media)) if !text.is_empty() => {
                        out["media"] = json!(media);
                        out["status"] = json!("ok");
                        out["text"] = json!(providers::trim(&text, chars as usize));
                        out["via"] = json!("raw");
                        out["truncated"] = json!(text.chars().count() > chars as usize);
                        return out;
                    }
                    Ok(_) => "sin texto util".into(),
                    Err(e) => e,
                }
            }
        };
        out["detail"] = json!(self.safe(&providers::trim(&format!("raw: {problem}"), 300)));
        out
    }
    pub async fn maintenance(&self) {
        let Ok(_flush) = self.flusher.try_lock() else {
            return;
        };
        let token = self.config["telegram"]["botToken"].as_str().unwrap_or("");
        let chat = &self.config["telegram"]["chatId"];
        if self.config["telegram"]["enabled"] != true
            || token.is_empty()
            || !(chat.as_str().is_some_and(|s| !s.trim().is_empty())
                || chat.is_i64()
                || chat.is_u64())
        {
            return;
        }
        {
            let mut state = self.state.lock().await;
            if state.get("pending").is_some_and(|v| !v.is_array()) {
                state["pending"] = json!([]);
                acct::dropped(&mut state, 1);
            }
            let excess = state["pending"]
                .as_array()
                .map(|a| a.len().saturating_sub(50))
                .unwrap_or(0);
            if excess > 0 {
                state["pending"].as_array_mut().unwrap().drain(..excess);
                acct::dropped(&mut state, excess as u64);
            }
        }
        if !self.persist().await {
            return;
        }
        let base = self.config["telegram"]["base_url"]
            .as_str()
            .unwrap_or("https://api.telegram.org");
        for _ in 0..50 {
            let (entry, dropped) = {
                let s = self.state.lock().await;
                (
                    s["pending"].as_array().and_then(|a| a.first()).cloned(),
                    acct::count(&s["pending_dropped"]),
                )
            };
            let Some(entry) = entry else {
                break;
            };
            // Persist each selected entry before delivery, including concurrent enqueues.
            if !self.persist().await {
                break;
            }
            let message = entry["message"].as_str().filter(|s| !s.trim().is_empty());
            let mut delivered = false;
            let mut permanent = message.is_none();
            let mut error = String::new();
            if let Some(message) = message {
                let mut text = self.safe(message);
                if dropped > 0 {
                    text.push_str(&format!(
                        "\n\n(Se descartaron {dropped} alertas anteriores sin entregarse.)"
                    ));
                }
                for attempt in 0..3 {
                    let response = net::request(
                        &self.client,
                        reqwest::Method::POST,
                        &format!("{}/bot{token}/sendMessage", base.trim_end_matches('/')),
                        &[],
                        Some(json!({"chat_id":chat,"text":text,"disable_web_page_preview":true})),
                        Duration::from_secs(10),
                    )
                    .await;
                    match response {
                        Ok((200, p)) if p["ok"] == true => {
                            delivered = true;
                            break;
                        }
                        Ok((code, _)) => {
                            error = format!("HTTP {code}");
                            if matches!(code, 400 | 413) {
                                permanent = true;
                                break;
                            }
                            if matches!(code, 401 | 403 | 404) {
                                break;
                            }
                        }
                        Err(e) => error = e,
                    }
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                    }
                }
            }
            {
                let mut s = self.state.lock().await;
                let id = entry["id"].clone();
                if let Some(a) = s["pending"].as_array_mut() {
                    if let Some(index) = a.iter().position(|r| {
                        if id.is_null() {
                            r == &entry
                        } else {
                            r["id"] == id
                        }
                    }) {
                        if delivered || permanent {
                            a.remove(index);
                        } else {
                            a[index]["error"] = json!(self.safe(&error));
                        }
                    }
                }
                if delivered {
                    s["pending_dropped"] =
                        json!(acct::count(&s["pending_dropped"]).saturating_sub(dropped));
                } else if permanent {
                    acct::dropped(&mut s, 1);
                }
            }
            self.persist().await;
            if !delivered && !permanent {
                break;
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    #[tokio::test]
    async fn disabled_public_catalogs_are_disabled_in_health() {
        let d = tempfile::tempdir().unwrap();
        let e = Engine::new(
            Arc::new(json!({"providers":{"crossref":{"enabled":false}}})),
            d.path().into(),
        )
        .unwrap();
        let h = e.health().await;
        let p = h["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "crossref")
            .unwrap();
        assert_eq!(p["enabled"], false);
        assert_eq!(p["state"], "disabled");
    }
    #[tokio::test]
    async fn deep_research_adds_scholarly_sources_with_cache_and_domain_filters() {
        use axum::{extract::Request, routing::any, Json, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let count = Arc::new(AtomicUsize::new(0));
        let calls = count.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(any(move |req: Request| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move {
                Json(if req.uri().path() == "/works" {
                    json!({"message":{"items":[{"title":["A study"],"DOI":"10.1234/evidence"}]}})
                } else {
                    json!({"results":[{"title":"Primary","url":"https://example.org/evidence"}]})
                })
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(Arc::new(json!({"telegram":{"enabled":false},"providers":{"searxng":{"base_url":base},"crossref":{"base_url":base}}})), dir.path().into()).unwrap();
        let args = json!({"query":"clinical evidence","mode":"deep"});
        let result = engine.search(args.clone()).await;
        assert!(
            result["results"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["source"] == "crossref"),
            "{result}"
        );
        assert_eq!(count.load(Ordering::SeqCst), 2);
        let filtered = engine
            .search(json!({"query":"clinical evidence","mode":"deep","site":"example.org"}))
            .await;
        assert!(filtered["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["source"] != "crossref"));
        let cached = engine.search(args).await;
        assert!(cached["providers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["cache_hit"] == true));
        assert_eq!(count.load(Ordering::SeqCst), 3);
        server.abort();
    }
    #[tokio::test]
    async fn supplementary_budget_expiry_pauses_following_catalog_queries() {
        let (base, calls, server) = counting_searx(json!({
            "results":[{"url":"https://example.org/washers","title":"Washing machines"}],
            "query":{"pages":[]}
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(
            Arc::new(json!({
                "telegram":{"enabled":false},
                "providers":{"searxng":{"base_url":base},"wikipedia":{"base_url":base}}
            })),
            dir.path().into(),
        )
        .unwrap();
        // An occupied gate models queued catalog work. A slow HTTP response alone
        // cannot reach the outer deadline because its own timeout is five seconds.
        let gate = engine.search_gates["wikipedia"].clone();
        let entered = Arc::new(tokio::sync::Notify::new());
        let started = entered.clone();
        let blocker = tokio::spawn(async move {
            gate.run("occupied-catalog".into(), || async move {
                started.notify_one();
                std::future::pending::<(Vec<Value>, Value)>().await
            })
            .await
        });
        entered.notified().await;
        let args = json!({"query":"washing machines","mode":"deep"});
        let first = engine.search(args.clone()).await;
        let first_catalog = first["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "wikipedia")
            .unwrap();
        assert_eq!(first_catalog["status"], "network_error", "{first}");
        assert!(first_catalog["detail"]
            .as_str()
            .unwrap()
            .contains("time budget exceeded"));
        let second = tokio::time::timeout(Duration::from_secs(1), engine.search(args))
            .await
            .expect("a paused catalog must not delay cached web results");
        let catalog = second["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "wikipedia")
            .unwrap();
        assert_eq!(catalog["circuit_open"], true, "{second}");
        assert_eq!(catalog["skipped"], true, "{second}");
        assert!(catalog["retry_after_seconds"].as_u64().unwrap_or(0) > 0);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            engine.health().await["usage"].get("wikipedia").is_none(),
            "queue cancellation must not invent an HTTP attempt"
        );
        blocker.abort();
        let _ = blocker.await;
        server.abort();
    }
    #[tokio::test]
    async fn multiword_search_ranks_relevant_candidates_before_result_limit() {
        for mode in ["web", "deep"] {
            let (base, _, server) = counting_searx(json!({"results":[
                {
                    "url":"https://example.org/phones","title":"Mejores móviles en México",
                    "content":"Opiniones de teléfonos baratos y económicos"
                },
                {
                    "url":"https://example.org/washers","title":"Lavadora frontal Midea: opiniones",
                    "content":"Precios de lavadoras económicas Midea y Hisense en México"
                }
            ]}))
            .await;
            let dir = tempfile::tempdir().unwrap();
            let engine = Engine::new(
                Arc::new(json!({
                    "telegram":{"enabled":false},
                    "providers":{"searxng":{"base_url":base}}
                })),
                dir.path().into(),
            )
            .unwrap();
            let result = engine
                .search(json!({
                    "query":"lavadora frontal económica México Midea Hisense opiniones",
                    "mode":mode,"limit":1
                }))
                .await;
            assert_eq!(
                result["results"][0]["url"], "https://example.org/washers",
                "{result}"
            );
            server.abort();
        }
    }
    #[tokio::test]
    async fn catalog_success_does_not_hide_general_web_outage() {
        use axum::{extract::Request, http::StatusCode, routing::any, Json, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let calls = fallback_calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(any(move |req: Request| {
            let calls = calls.clone();
            async move {
                match req.uri().path() {
                    "/works" => (StatusCode::OK, Json(json!({"message":{"items":[{
                        "title":["Clinical evidence"],"DOI":"10.1234/evidence"
                    }]}}))),
                    "/api/v2/search/" => {
                        calls.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, Json(json!({"results":[{
                            "url":"https://example.org/clinical-guideline","title":"Clinical guideline"
                        }]})))
                    }
                    _ => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({}))),
                }
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(
            Arc::new(json!({
                "telegram":{"enabled":false},
                "providers":{
                    "searxng":{"base_url":base},
                    "crossref":{"base_url":base},
                    "mwmbl":{"base_url":base}
                }
            })),
            dir.path().into(),
        )
        .unwrap();
        let result = engine
            .search(json!({"query":"clinical evidence","mode":"deep"}))
            .await;
        let sources: HashSet<_> = result["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["source"].as_str())
            .collect();
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1, "{result}");
        assert!(
            sources.contains("crossref") && sources.contains("mwmbl"),
            "{result}"
        );
        assert_eq!(result["fallback_used"], true);
        assert_eq!(result["status"], "degraded");
        server.abort();
    }
    #[tokio::test]
    async fn deep_search_uses_searxng() {
        let (base, calls, server) = counting_searx(json!({"results":[{
            "url":"https://example.org/evidence","title":"Evidence"
        }]}))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(
            Arc::new(json!({
                "telegram":{"enabled":false},
                "providers":{"searxng":{"base_url":base}}
            })),
            dir.path().into(),
        )
        .unwrap();
        let result = engine
            .search(json!({"query":"evidence","mode":"deep"}))
            .await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{result}"
        );
        assert_eq!(result["results"][0]["source"], "searxng");
        assert_eq!(result["status"], "ok");
        server.abort();
    }
    #[tokio::test]
    async fn fallback_chain_tries_tor_then_freeserp_and_covers_news() {
        use axum::{extract::Request, http::StatusCode, routing::any, Json, Router};
        use std::sync::{atomic::{AtomicUsize, Ordering}, Mutex as StdMutex};
        // (mode, tor answers, freeserp answers, expected source, expected calls)
        for (mode, tor_ok, freeserp_ok, expected, order) in [
            ("web", true, true, "searxtor", vec!["searxng", "searxtor"]),
            ("web", false, true, "freeserp", vec!["searxng", "searxtor", "freeserp"]),
            ("web", false, false, "mwmbl", vec!["searxng", "searxtor", "freeserp", "mwmbl"]),
            ("news", true, true, "searxtor", vec!["searxng", "searxtor"]),
            ("news", false, true, "freeserp", vec!["searxng", "searxtor", "freeserp"]),
            ("news", false, false, "", vec!["searxng", "searxtor", "freeserp"]),
        ] {
            let calls = Arc::new(StdMutex::new(Vec::<&'static str>::new()));
            let hits = Arc::new(AtomicUsize::new(0));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let app = Router::new().fallback(any({
                let (calls, hits) = (calls.clone(), hits.clone());
                move |req: Request| {
                    let query = req.uri().query().unwrap_or("").to_owned();
                    let who = match req.uri().path() {
                        "/api.php" => "freeserp",
                        "/api/v2/search/" => "mwmbl",
                        "/json/" => "wiby",
                        _ if query.contains("categories=tor") => "searxtor",
                        _ => "searxng",
                    };
                    calls.lock().unwrap().push(who);
                    hits.fetch_add(1, Ordering::SeqCst);
                    let ok = match who {
                        "searxtor" => tor_ok,
                        "freeserp" => freeserp_ok,
                        "mwmbl" => true,
                        _ => false,
                    };
                    async move {
                        if ok {
                            // News exercises FreeSerp answering from its homepage index.
                            let homepage_only = who == "freeserp" && mode == "news";
                            (StatusCode::OK, Json(json!({"engine_fallback":homepage_only,"results":[{"url":format!("https://example.org/{who}"),"title":who}]})))
                        } else if who == "searxng" {
                            // Every engine blocked: SearXNG answers 200 with nothing.
                            (StatusCode::OK, Json(json!({"results":[],"unresponsive_engines":[["duckduckgo","CAPTCHA"]]})))
                        } else {
                            (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})))
                        }
                    }
                }
            }));
            let srv = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let dir = tempfile::tempdir().unwrap();
            let e = Engine::new(
                Arc::new(json!({"telegram":{"enabled":false},"providers":{
                    "searxng":{"url":base},"searxtor":{"url":base},"freeserp":{"base_url":base},
                    "mwmbl":{"base_url":base},"wiby":{"base_url":base}}})),
                dir.path().into(),
            )
            .unwrap();
            let result = e.search(json!({"query":"topic","mode":mode,"limit":3})).await;
            if expected.is_empty() {
                assert!(result["results"].as_array().unwrap().is_empty(), "{result}");
            } else {
                assert_eq!(result["results"][0]["source"], expected, "{mode}: {result}");
                assert_eq!(result["fallback_used"], true);
                if expected == "freeserp" {
                    let report = result["providers"].as_array().unwrap().iter()
                        .find(|r| r["name"] == "freeserp").unwrap().clone();
                    let want = if mode == "news" { "degraded" } else { "ok" };
                    assert_eq!(report["status"], want, "{report}");
                }
            }
            assert_eq!(*calls.lock().unwrap(), order, "{mode} tor={tor_ok} freeserp={freeserp_ok}");
            srv.abort();
        }
    }
    #[tokio::test]
    async fn free_fallbacks_recover_outage_and_preserve_search_constraints() {
        use axum::{extract::Request, http::StatusCode, routing::any, Json, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        for (mode, freshness, primary_ok, mwmbl_status, expected_source) in [
            ("web", Value::Null, false, "outside", "wiby"),
            ("deep", Value::Null, false, "limited", "wiby"),
            ("web", Value::Null, false, "ok", "mwmbl"),
            ("web", Value::Null, true, "ok", "searxng"),
            ("news", Value::Null, false, "ok", ""),
            ("web", json!("week"), false, "ok", ""),
        ] {
            let calls = Arc::new([
                AtomicUsize::new(0),
                AtomicUsize::new(0),
                AtomicUsize::new(0),
            ]);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let app = Router::new().fallback(any({ let calls=calls.clone(); move |req:Request| {
                let index=match req.uri().path() { "/api/v2/search/"=>1,"/json/"=>2,_=>0 };
                calls[index].fetch_add(1,Ordering::SeqCst);
                async move { match index {
                    0 if primary_ok => (StatusCode::OK,Json(json!({"results":[{"url":"https://example.org/primary","title":"Primary"}]}))),
                    0 => (StatusCode::SERVICE_UNAVAILABLE,Json(json!({}))),
                    1 if mwmbl_status == "ok" => (StatusCode::OK,Json(json!({"results":[{"url":"https://example.org/mwmbl","title":"Evidence"}]}))),
                    1 if mwmbl_status == "limited" => (StatusCode::TOO_MANY_REQUESTS,Json(json!({}))),
                    1 => (StatusCode::OK,Json(json!({"results":[{"url":"https://example.org.evil.test/outside","title":"Outside"}]}))),
                    _ => (StatusCode::OK,Json(json!([{"URL":"https://example.org/evidence","Title":"Evidence","Snippet":"Read this source"}])))
                }}
            }}));
            let srv = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let dir = tempfile::tempdir().unwrap();
            let e=Engine::new(Arc::new(json!({"telegram":{"enabled":false},"providers":{"searxng":{"url":base},"mwmbl":{"base_url":base},"wiby":{"base_url":base}}})),dir.path().into()).unwrap();
            let args = json!({"query":"topic","mode":mode,"freshness":freshness,"site":"example.org","limit":1});
            let result = e.search(args.clone()).await;
            if expected_source.is_empty() {
                assert!(result["results"].as_array().unwrap().is_empty());
                assert_eq!(calls[1].load(Ordering::SeqCst), 0);
                assert_eq!(calls[2].load(Ordering::SeqCst), 0);
            } else {
                assert_eq!(result["results"][0]["source"], expected_source, "{result}");
                if primary_ok {
                    assert_eq!(calls[1].load(Ordering::SeqCst), 0);
                } else {
                    assert_eq!(result["status"], "degraded");
                    assert_eq!(result["fallback_used"], true);
                    let second = e.search(args).await;
                    assert_eq!(second["results"][0]["source"], expected_source);
                    assert_eq!(calls[0].load(Ordering::SeqCst), 1);
                    assert_eq!(calls[1].load(Ordering::SeqCst), 1);
                    assert_eq!(
                        calls[2].load(Ordering::SeqCst),
                        usize::from(expected_source == "wiby")
                    );
                }
            }
            srv.abort();
        }
    }
    async fn counting_searx(
        payload: Value,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::{routing::any, Json, Router};
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let requests = count.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(any(move || {
            requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let response = payload.clone();
            async move { Json(response) }
        }));
        (
            base,
            count,
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
        )
    }
    #[tokio::test]
    async fn searx_parallel_duplicates_send_one_upstream_request() {
        let (base, count, srv) = counting_searx(
            json!({"results":[{"url":"https://example.org/page","title":"Example"}]}),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(
            Arc::new(json!({"telegram":{"enabled":false},"providers":{"searxng":{"url":base}}})),
            dir.path().into(),
        )
        .unwrap();
        let queries = [
            json!({"query":"same","limit":1}),
            json!({"query":"same","limit":2}),
            json!({"query":"same","limit":3}),
        ];
        let replies = futures::future::join_all(queries.into_iter().map(|q| e.search(q))).await;
        assert!(replies.iter().all(|r| r["status"] == "ok"));
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(e.health().await["usage"]["searxng"]["units"], 1);
        srv.abort();
    }
    #[tokio::test]
    async fn searx_cold_timeouts_are_retried_once_immediately() {
        use axum::{routing::any, Json, Router};
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let requests = count.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(any(move || {
            let n = requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                Json(if n == 0 {
                    json!({"results":[],"unresponsive_engines":[["duckduckgo","timeout"],["yep","timeout"]]})
                } else {
                    json!({"results":[{"url":"https://example.org/warm","title":"Warm"}]})
                })
            }
        }));
        let srv = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(
            Arc::new(json!({"telegram":{"enabled":false},"providers":{"searxng":{"url":base}}})),
            dir.path().into(),
        )
        .unwrap();
        let reply = e.search(json!({"query":"cold start","limit":1})).await;
        assert_eq!(reply["status"], "ok", "{reply}");
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
        srv.abort();
    }
    #[tokio::test]
    async fn searx_upstream_limit_pauses_following_queries() {
        let (base, count, srv) = counting_searx(json!({"results":[],"unresponsive_engines":[["google cse","Suspended: too many requests"]]})).await;
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(
            Arc::new(json!({"telegram":{"enabled":false},"providers":{"searxng":{"url":base}}})),
            dir.path().into(),
        )
        .unwrap();
        let first = e.search(json!({"query":"first"})).await;
        let next = e.search(json!({"query":"different"})).await;
        assert_eq!(first["providers"][0]["status"], "rate_limited");
        assert_eq!(next["providers"][0]["skipped"], true);
        assert!(
            next["providers"][0]["retry_after_seconds"]
                .as_u64()
                .unwrap_or(0)
                > 0
        );
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        srv.abort();
    }
    #[tokio::test]
    async fn searxng_failures_are_not_reported_as_empty_or_healthy() {
        for has_results in [false, true] {
            let results = if has_results {
                json!([{"title":"Source","url":"https://example.org/article"}])
            } else {
                json!([])
            };
            let (base, srv) = server(200, json!({"results":results,"unresponsive_engines":[["duckduckgo","unexpected crash"]]}), 0).await;
            let d = tempfile::tempdir().unwrap();
            let cfg = Arc::new(
                json!({"telegram":{"enabled":false},"providers":{"searxng":{"url":base}}}),
            );
            let e = Engine::new(cfg, d.path().into()).unwrap();
            let r = e.search(json!({"query":"SearXNG"})).await;
            assert_eq!(
                r["status"],
                if has_results {
                    "degraded"
                } else {
                    "unavailable"
                },
                "{r}"
            );
            assert!(r["providers"][0]["detail"]
                .as_str()
                .unwrap()
                .contains("duckduckgo"));
            let p = e.probe(json!({"providers":["searxng"]})).await;
            assert_eq!(p["status"], "degraded");
            srv.abort();
        }
    }
    #[tokio::test]
    async fn retired_paid_providers_are_never_contacted() {
        use axum::{routing::any, Json, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let app = Router::new().fallback(any(move || {
            let c = count.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Json(json!({"results":[]}))
            }
        }));
        let srv = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let d = tempfile::tempdir().unwrap();
        let mut cfg = (*config("http://127.0.0.1:1")).clone();
        cfg["allow_paid_apis"] = json!(true);
        for n in ["brave", "exa", "tavily"] {
            cfg["providers"][n] = json!({"key":"fixture","base_url":base});
        }
        cfg["providers"]["searxng"] = json!({"url":"http://127.0.0.1:1"});
        let e = Engine::new(Arc::new(cfg), d.path().into()).unwrap();
        for mode in ["web", "deep", "news"] {
            e.search(json!({"query":"q","mode":mode})).await;
        }
        assert_eq!(
            e.search(json!({"query":"https://example.com","mode":"similar"}))
                .await["status"],
            "invalid"
        );
        assert_eq!(
            e.probe(json!({"providers":["exa","tavily","brave"]})).await["status"],
            "invalid"
        );
        e.fetch(json!({"url":"http://127.0.0.1:1/private"})).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let h = e.health().await;
        assert_eq!(h["cost"], "free_only");
        let names = h["providers"].to_string();
        for retired in ["brave", "exa", "tavily", "openai"] {
            assert!(!names.contains(retired), "{retired}");
        }
        srv.abort();
    }
    fn config(base: &str) -> Arc<Value> {
        Arc::new(
            json!({"token":"private","telegram":{"enabled":false},"providers":{"github":{"key":"gh-private","base_url":base}},"thresholds":{"warn":0.8,"urgent":0.95}}),
        )
    }
    async fn server(
        code: u16,
        payload: Value,
        delay: u64,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use axum::{http::StatusCode, response::IntoResponse, routing::any, Json, Router};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let app = Router::new().fallback(any(move || {
            let p = payload.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                (StatusCode::from_u16(code).unwrap(), Json(p)).into_response()
            }
        }));
        (
            format!("http://{addr}"),
            tokio::spawn(async move { axum::serve(l, app).await.unwrap() }),
        )
    }
    #[tokio::test]
    async fn regression_search_enforces_site_before_limit() {
        let (base, srv) = server(
            200,
            json!({"results":[
                {"url":"https://other.shop/product","title":"off site"},
                {"url":"https://fahorro.com.evil.test/product","title":"lookalike"},
                {"url":"https://ads.fahorro.com/product","title":"excluded"},
                {"url":"https://www.fahorro.com/product","title":"wanted"}
            ]}),
            0,
        )
        .await;
        let d = tempfile::tempdir().unwrap();
        let mut cfg = (*config(&base)).clone();
        cfg["providers"]["searxng"] = json!({"base_url":base});
        let e = Engine::new(Arc::new(cfg), d.path().into()).unwrap();
        for args in [
            json!({"query":"shampoo site:fahorro.com -site:ads.fahorro.com","limit":1}),
            json!({"query":"shampoo -site:ads.fahorro.com","site":"fahorro.com","limit":1}),
            json!({"query":"shampoo SITE:\"fahorro.com\" -site:ads.fahorro.com","limit":1}),
        ] {
            let r = e.search(args).await;
            assert_eq!(
                r["results"][0]["url"], "https://www.fahorro.com/product",
                "{r}"
            );
        }
        let empty = e
            .search(json!({"query":"shampoo","site":"absent.test"}))
            .await;
        assert_eq!(empty["status"], "empty");
        srv.abort();
    }
    #[tokio::test]
    async fn concurrent_network_never_blocks_health_or_loses_accounting() {
        let (base, server) = server(200, json!({"items":[]}), 200).await;
        let dir = tempfile::tempdir().unwrap();
        let e = Arc::new(Engine::new(config(&base), dir.path().into()).unwrap());
        let start = Instant::now();
        let a = {
            let e = e.clone();
            tokio::spawn(async move { e.search(json!({"query":"q","mode":"github"})).await })
        };
        let b = {
            let e = e.clone();
            tokio::spawn(async move { e.search(json!({"query":"q","mode":"github"})).await })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(tokio::time::timeout(Duration::from_millis(80), e.health())
            .await
            .is_ok());
        assert_eq!(a.await.unwrap()["status"], "empty");
        assert_eq!(b.await.unwrap()["status"], "empty");
        assert!(start.elapsed() < Duration::from_millis(380));
        assert_eq!(e.health().await["usage"]["github"]["units"], 2);
        server.abort();
    }
    #[tokio::test]
    async fn quota_exhaustion_survives_restart_and_is_not_rebilled() {
        let (base, server) = server(429, json!({"error":{"code":"insufficient_quota"}}), 0).await;
        let d = tempfile::tempdir().unwrap();
        let e = Engine::new(config(&base), d.path().into()).unwrap();
        assert_eq!(
            e.search(json!({"query":"q","mode":"github"})).await["providers"][0]["status"],
            "no_credit"
        );
        let e = Engine::new(config(&base), d.path().into()).unwrap();
        let r = e.search(json!({"query":"q","mode":"github"})).await;
        assert_eq!(r["providers"][0]["skipped"], true);
        assert_eq!(e.health().await["usage"]["github"]["units"], 1);
        server.abort();
    }
    #[tokio::test]
    async fn invalid_inputs_never_spend() {
        let d = tempfile::tempdir().unwrap();
        let e = Engine::new(config("http://127.0.0.1:1"), d.path().into()).unwrap();
        for args in [
            json!({"query":" "}),
            json!({"query":"q","limit":true}),
            json!({"query":"q","freshness":[]}),
        ] {
            assert_eq!(e.search(args).await["status"], "invalid");
        }
        assert_eq!(e.health().await["usage"], json!({}));
        assert_eq!(
            e.observe(json!({"name":"github","status":"ok","units":-1}))
                .await["status"],
            "invalid"
        );
    }
    #[tokio::test]
    async fn failed_alert_preserved_auth_retained_and_poison_dropped() {
        let d = tempfile::tempdir().unwrap();
        let (base, srv) = server(401, json!({"ok":false}), 0).await;
        let mut c = (*config(&base)).clone();
        c["telegram"] =
            json!({"enabled":true,"botToken":"123456:private-bot","chatId":"1","base_url":base});
        let e = Engine::new(Arc::new(c.clone()), d.path().into()).unwrap();
        e.notify("first gh-private private").await;
        e.maintenance().await;
        assert_eq!(e.health().await["pending_alerts"], 1);
        let disk = std::fs::read_to_string(d.path().join("state.json")).unwrap();
        assert!(!disk.contains("private"));
        srv.abort();
        let (base, srv) = server(400, json!({"ok":false}), 0).await;
        c["telegram"]["base_url"] = json!(base);
        let e = Engine::new(Arc::new(c), d.path().into()).unwrap();
        e.maintenance().await;
        assert_eq!(e.health().await["pending_alerts"], 0);
        assert_eq!(e.state.lock().await["pending_dropped"], 1);
        srv.abort();
    }
    #[tokio::test]
    async fn slow_telegram_never_blocks_search_and_concurrent_enqueue_survives() {
        let (base, srv) = server(200, json!({"ok":true}), 200).await;
        let d = tempfile::tempdir().unwrap();
        let mut c = (*config("http://127.0.0.1:1")).clone();
        c["telegram"] =
            json!({"enabled":true,"botToken":"test-token","chatId":"1","base_url":base});
        let e = Arc::new(Engine::new(Arc::new(c), d.path().into()).unwrap());
        e.notify("old").await;
        let flush = {
            let e = e.clone();
            tokio::spawn(async move { e.maintenance().await })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(tokio::time::timeout(Duration::from_millis(80), e.health())
            .await
            .is_ok());
        assert!(
            tokio::time::timeout(Duration::from_millis(80), e.notify("new"))
                .await
                .is_ok()
        );
        assert_eq!(e.health().await["pending_alerts"], 2);
        flush.await.unwrap();
        assert_eq!(e.health().await["pending_alerts"], 0);
        srv.abort();
    }
    #[tokio::test]
    async fn observation_requires_a_durable_ack() {
        let d = tempfile::tempdir().unwrap();
        let e = Engine::new(config("http://127.0.0.1:1"), d.path().into()).unwrap();
        std::fs::create_dir(d.path().join("state.json")).unwrap();
        let a = json!({"name":"github","status":"ok","units":1});
        assert_eq!(e.observe(a.clone()).await["status"], "unavailable");
        std::fs::remove_dir(d.path().join("state.json")).unwrap();
        assert_eq!(e.observe(a).await["status"], "ok");
        let restored = Engine::new(config("http://127.0.0.1:1"), d.path().into()).unwrap();
        assert_eq!(restored.health().await["usage"]["github"]["units"], 2);
    }
    #[tokio::test]
    async fn corrupt_pending_is_dropped_and_counted() {
        let (base, srv) = server(200, json!({"ok":true}), 0).await;
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("state.json"),
            json!({"pending":"broken"}).to_string(),
        )
        .unwrap();
        let mut c = (*config("http://127.0.0.1:1")).clone();
        c["telegram"] =
            json!({"enabled":true,"botToken":"test-token","chatId":"1","base_url":base});
        let e = Engine::new(Arc::new(c), d.path().into()).unwrap();
        e.maintenance().await;
        assert_eq!(e.state.lock().await["pending_dropped"], 1);
        assert_eq!(e.state.lock().await["pending"], json!([]));
        srv.abort();
    }
    #[tokio::test]
    async fn all_modes_dedup_by_priority_and_typed_provider_failures() {
        let(base,srv)=server(200,json!({"results":[{"title":"same","url":"http://www.example.com/x/?utm_source=search","content":"text"}],"items":[{"full_name":"a/b","html_url":"http://www.example.com/x/?utm_source=search","description":"text"}]}),0).await;
        let d = tempfile::tempdir().unwrap();
        let mut c = (*config(&base)).clone();
        for name in ["searxng", "github"] {
            c["providers"][name] = json!({"key":"test-key","base_url":base});
        }
        let e = Engine::new(Arc::new(c), d.path().into()).unwrap();
        for (mode, names, source) in [
            ("web", vec!["searxng"], "searxng"),
            ("deep", vec!["searxng"], "searxng"),
            ("news", vec!["searxng"], "searxng"),
            ("github", vec!["github"], "github"),
        ] {
            let r = e
                .search(json!({"query":"q","mode":mode,"limit":"50"}))
                .await;
            assert_eq!(r["status"], "ok");
            assert_eq!(r["results"].as_array().unwrap().len(), 1);
            assert_eq!(r["results"][0]["source"], source);
            assert_eq!(
                r["providers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| p["name"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                names
            );
        }
        srv.abort();
    }
    #[tokio::test]
    async fn permanent_poison_never_blocks_the_next_alert() {
        use axum::{http::StatusCode, routing::post, Json, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/bottest-token/sendMessage",
            post(|Json(p): Json<Value>| async move {
                if p["text"].as_str().unwrap().starts_with("poison") {
                    (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"ok":false})))
                } else {
                    assert!(p["text"].as_str().unwrap().contains("descartaron 1"));
                    (StatusCode::OK, Json(json!({"ok":true})))
                }
            }),
        );
        let srv = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let d = tempfile::tempdir().unwrap();
        let mut c = (*config("http://127.0.0.1:1")).clone();
        c["telegram"] =
            json!({"enabled":true,"botToken":"test-token","chatId":"1","base_url":base});
        let e = Engine::new(Arc::new(c), d.path().into()).unwrap();
        e.notify("poison").await;
        e.notify("good").await;
        e.maintenance().await;
        assert_eq!(e.health().await["pending_alerts"], 0);
        assert_eq!(e.state.lock().await["pending_dropped"], 0);
        srv.abort();
    }
    #[tokio::test]
    async fn health_excludes_retired_models_and_paid_apis() {
        let d = tempfile::tempdir().unwrap();
        let s = json!({"providers":{"embeddings":{"current":"caido"},"local_llm":{"current":"ok"},"openai":{"current":"ok"},"exa":{"current":"ok"},"opencode":{"current":"ok"}},"provider_attempts":{"x":{"name":"tavily","outcome":"pending"}}});
        std::fs::write(d.path().join("state.json"), s.to_string()).unwrap();
        let e = Engine::new(config("http://127.0.0.1:1"), d.path().into()).unwrap();
        let h = e.health().await.to_string();
        for retired in RETIRED {
            assert!(!h.contains(&format!("\"{retired}\"")), "{retired}: {h}");
        }
    }
    async fn wait_for_provider_state(e: &Engine, name: &str, expected: &str) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let h = e.health().await;
                if h["providers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|p| p["name"] == name && p["state"] == expected)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("provider completion never reached accounting");
    }
    #[tokio::test]
    async fn search_and_probe_cancel_keep_completed_and_unknown_attempts_durable() {
        for probe in [true] {
            let (fast, fast_server) = server(401, json!({}), 0).await;
            let (slow, slow_server) = server(200, json!({"results":[]}), 10_000).await;
            let d = tempfile::tempdir().unwrap();
            let c = Arc::new(
                json!({"telegram":{"enabled":true},"providers":{"github":{"key":"fixture","base_url":fast},"searxng":{"url":slow}},"thresholds":{"warn":0.8,"urgent":0.95}}),
            );
            let e = Arc::new(Engine::new(c.clone(), d.path().into()).unwrap());
            let task = {
                let e = e.clone();
                tokio::spawn(async move {
                    if probe {
                        e.probe(json!({"providers":["github","searxng"]})).await
                    } else {
                        e.search(json!({"query":"q"})).await
                    }
                })
            };
            wait_for_provider_state(&e, "github", "llave_muerta").await;
            task.abort();
            let _ = task.await;
            // A caller abort must not cancel an already received response's checkpoint.
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let persisted: Value = serde_json::from_slice(
                        &std::fs::read(d.path().join("state.json")).unwrap(),
                    )
                    .unwrap();
                    if persisted["providers"]["github"]["current"] == "llave_muerta" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            let restored = Engine::new(c, d.path().into()).unwrap();
            let h = restored.health().await;
            assert_eq!(h["usage"]["github"]["units"], 1);
            assert_eq!(h["usage"]["searxng"]["units"], 1);
            assert_eq!(h["pending_provider_attempts"]["searxng"], 1);
            assert!(h["pending_provider_attempts"].get("github").is_none());
            assert_eq!(h["pending_alerts"], 1);
            fast_server.abort();
            slow_server.abort();
        }
    }
    #[tokio::test]
    async fn completion_checkpoint_survives_abort_waiting_for_state_or_writer() {
        use axum::{http::StatusCode, routing::any, Json, Router};
        for block_state in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let app = Router::new().fallback(any({
                let entered = entered.clone();
                let release = release.clone();
                move || {
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        (StatusCode::UNAUTHORIZED, Json(json!({})))
                    }
                }
            }));
            let srv = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let d = tempfile::tempdir().unwrap();
            let c = config(&base);
            let e = Arc::new(Engine::new(c.clone(), d.path().into()).unwrap());
            let task = {
                let e = e.clone();
                tokio::spawn(async move { e.search(json!({"query":"q","mode":"github"})).await })
            };
            tokio::time::timeout(Duration::from_secs(2), entered.notified())
                .await
                .unwrap();
            let state_guard = if block_state {
                Some(e.state.clone().lock_owned().await)
            } else {
                None
            };
            let writer_guard = if block_state {
                None
            } else {
                Some(e.writer.clone().lock_owned().await)
            };
            release.notify_one();
            if block_state {
                tokio::time::sleep(Duration::from_millis(100)).await;
            } else {
                wait_for_provider_state(&e, "github", "llave_muerta").await;
            }
            task.abort();
            let _ = task.await;
            drop(state_guard);
            drop(writer_guard);
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let persisted: Value = serde_json::from_slice(
                        &std::fs::read(d.path().join("state.json")).unwrap(),
                    )
                    .unwrap();
                    if persisted["providers"]["github"]["current"] == "llave_muerta" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("completed response lost after caller abort");
            let restored = Engine::new(c, d.path().into()).unwrap();
            let h = restored.health().await;
            assert_eq!(h["usage"]["github"]["units"], 1);
            assert!(h["pending_provider_attempts"].get("github").is_none());
            srv.abort();
        }
    }
    #[tokio::test]
    async fn searx_cooldown_survives_abort_during_checkpoint() {
        use axum::{http::StatusCode, routing::any, Json, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let count = Arc::new(AtomicUsize::new(0));
        let app = Router::new().fallback(any({
            let entered = entered.clone();
            let release = release.clone();
            let count = count.clone();
            move || {
                let entered = entered.clone();
                let release = release.clone();
                let count = count.clone();
                async move {
                    if count.fetch_add(1, Ordering::SeqCst) == 0 {
                        entered.notify_one();
                        release.notified().await;
                    }
                    (StatusCode::TOO_MANY_REQUESTS, Json(json!({})))
                }
            }
        }));
        let srv = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let e = Arc::new(
            Engine::new(
                Arc::new(
                    json!({"telegram":{"enabled":false},"providers":{"searxng":{"url":base}}}),
                ),
                dir.path().into(),
            )
            .unwrap(),
        );
        let task = {
            let e = e.clone();
            tokio::spawn(async move { e.search(json!({"query":"first"})).await })
        };
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        let writer = e.writer.clone().lock_owned().await;
        release.notify_one();
        wait_for_provider_state(&e, "searxng", "limitado").await;
        task.abort();
        let _ = task.await;
        drop(writer);
        let reply = e.search(json!({"query":"different"})).await;
        assert_eq!(reply["providers"][0]["skipped"], true);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        srv.abort();
    }
}
