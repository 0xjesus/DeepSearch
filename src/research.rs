//! Bounded async research with durable checkpoints and a network-independent supervisor.
use crate::{
    engine::Engine,
    jobs::{normalized, terminal, JobStore},
    net, report,
};
use anyhow::{anyhow, Result};
use fs2::FileExt;
use futures::{stream, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{File, OpenOptions},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{sync::Notify, task::JoinHandle, time::Instant};

fn metadata_evidence(source: &Value) -> Option<String> {
    let url = crate::jobs::canonical(source["url"].as_str()?)?;
    let evidence_url = crate::jobs::canonical(source["evidence_url"].as_str()?)?;
    if url != evidence_url
        || !matches!(
            source["evidence_kind"].as_str()?,
            "abstract" | "catalog_metadata" | "encyclopedia_intro" | "community_post"
        )
    {
        return None;
    }
    let text = source["evidence_text"].as_str()?.trim();
    (!text.is_empty()).then(|| text.chars().take(4000).collect())
}

pub struct Research {
    config: Arc<Value>,
    store: JobStore,
    engine: Arc<Engine>,
    client: reqwest::Client,
    active: Mutex<HashMap<String, JoinHandle<()>>>,
    deadlines: Mutex<HashMap<String, Instant>>,
    stopped: AtomicBool,
    started: AtomicBool,
    wake: Notify,
    max_active: usize,
    max_pending: usize,
    _process_lock: File,
}
impl Research {
    pub fn new(config: Arc<Value>, db_path: PathBuf, engine: Arc<Engine>) -> Result<Arc<Self>> {
        if let Some(p) = db_path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let lock_path = PathBuf::from(format!("{}.lock", db_path.display()));
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(&lock_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600))?;
        }
        lock.try_lock_exclusive()
            .map_err(|_| anyhow!("another research supervisor owns this database"))?;
        let store = JobStore::new(&db_path)?;
        store.recover()?;
        let max_active = config["research"]["max_active_jobs"]
            .as_u64()
            .unwrap_or(1)
            .clamp(1, 4) as usize;
        let max_pending = config["research"]["max_queued_jobs"]
            .as_u64()
            .unwrap_or(32)
            .clamp(1, 256) as usize
            + max_active;
        Ok(Arc::new(Self {
            client: net::client()?,
            config,
            store,
            engine,
            active: Mutex::new(HashMap::new()),
            deadlines: Mutex::new(HashMap::new()),
            stopped: AtomicBool::new(false),
            started: AtomicBool::new(false),
            wake: Notify::new(),
            max_active,
            max_pending,
            _process_lock: lock,
        }))
    }
    pub async fn start(&self, args: Value) -> Value {
        if self.stopped.load(Ordering::Acquire) {
            return json!({"status":"unavailable","error":"research_closed"});
        }
        let Some(question) = args["question"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.chars().count() <= 10000)
        else {
            return json!({"status":"invalid","error":"question must contain 1 to 10000 characters"});
        };
        let minutes = args.get("max_minutes").and_then(Value::as_f64).unwrap_or(
            if args.get("max_minutes").is_some() {
                f64::NAN
            } else {
                20.
            },
        );
        if !minutes.is_finite()
            || minutes <= 0.
            || minutes > 20.
            || args.get("notify").is_some_and(|v| !v.is_boolean())
        {
            return json!({"status":"invalid","error":"max_minutes must be >0 and <=20; notify must be boolean"});
        }
        let request_id = args.get("request_id").and_then(Value::as_str);
        if args.get("request_id").is_some()
            && !request_id.is_some_and(|s| {
                !s.is_empty()
                    && s.len() <= 128
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
        {
            return json!({"status":"invalid","error":"invalid request_id"});
        }
        let planned = match args.get("queries") {
            None | Some(Value::Null) => Some(Vec::new()),
            Some(v) => v.as_array().filter(|a| a.len() <= 24).and_then(|a| {
                a.iter()
                    .map(|q| {
                        q.as_str()
                            .map(str::trim)
                            .filter(|q| !q.is_empty() && q.chars().count() <= 180)
                            .map(str::to_owned)
                    })
                    .collect::<Option<Vec<_>>>()
            }),
        };
        let Some(planned) = planned else {
            return json!({"status":"invalid","error":"queries must be a list of up to 24 queries of 1 to 180 characters"});
        };
        match self.store.create_requested(
            question.trim(),
            minutes * 60.,
            args["notify"].as_bool().unwrap_or(false),
            self.max_pending,
            request_id,
            &planned,
        ) {
            Ok(Some(j)) => {
                if !terminal(&j) {
                    self.deadlines
                        .lock()
                        .unwrap()
                        .entry(j["job_id"].as_str().unwrap().to_owned())
                        .or_insert_with(|| {
                            Instant::now()
                                + Duration::from_secs_f64(
                                    (j["deadline_at"].as_f64().unwrap_or(0.) - net::now()).max(0.),
                                )
                        });
                }
                self.wake.notify_one();
                json!({"job_id":j["job_id"],"status":j["status"],"deadline_at":j["deadline_at"],"eta":chrono::DateTime::from_timestamp(j["deadline_at"].as_f64().unwrap() as i64,0).map(|d|d.to_rfc3339())})
            }
            Ok(None) => json!({"status":"rejected","error":"research_queue_full"}),
            Err(error) if error.to_string() == "request_id_conflict" => {
                json!({"status":"invalid","error":"request_id_conflict"})
            }
            Err(_) => json!({"status":"unavailable","error":"research_storage_failed"}),
        }
    }
    fn id(args: &Value) -> &str {
        args["job_id"].as_str().unwrap_or("")
    }
    fn snapshot(&self, id: &str) -> Result<Value> {
        let j = self.store.get(id)?;
        let sources = self.store.rows("sources", id)?;
        let t = net::now();
        let remaining = if terminal(&j) {
            0.
        } else {
            self.deadlines
                .lock()
                .unwrap()
                .get(id)
                .map(|d| d.saturating_duration_since(Instant::now()).as_secs_f64())
                .unwrap_or_else(|| (j["deadline_at"].as_f64().unwrap_or(t) - t).max(0.))
        };
        Ok(
            json!({"job_id":id,"status":j["status"],"stage":j["stage"],"round":j["round"],"sources_read":sources.iter().filter(|s|s["status"]=="read").count(),"sources_fully_read":sources.iter().filter(|s|s["status"]=="read"&&s["truncated"]!=true).count(),"sources_attempted":sources.len(),"claims_count":self.store.rows("claims",id)?.len(),"in_flight_queries":j["in_flight_queries"],"elapsed_seconds":(j["finished_at"].as_f64().unwrap_or(t)-j["created_at"].as_f64().unwrap_or(t)).max(0.),"remaining_seconds":remaining,"stop_reason":j["stop_reason"],"degraded":j["degraded"],"usage":self.store.usage(id)?,"notification_status":self.store.notification_status(id)?}),
        )
    }
    pub async fn status(&self, args: Value) -> Value {
        self.snapshot(Self::id(&args))
            .unwrap_or_else(|_| json!({"status":"not_found","error":"job not found"}))
    }
    pub async fn result(&self, args: Value) -> Value {
        let id = Self::id(&args);
        match (self.snapshot(id), self.store.get(id)) {
            (Ok(mut s), Ok(j)) => {
                s["available"] = json!(terminal(&j));
                if terminal(&j) {
                    if let Some(r) = j["report"].as_object() {
                        s.as_object_mut().unwrap().extend(r.clone());
                    }
                }
                s
            }
            _ => json!({"status":"not_found","error":"job not found"}),
        }
    }
    pub async fn cancel(&self, args: Value) -> Value {
        let id = Self::id(&args);
        if self.store.get(id).is_err() {
            return json!({"status":"not_found","error":"job not found"});
        }
        let _ = self.store.update(id, json!({"cancel_requested":true}));
        let handle = { self.active.lock().unwrap().remove(id) };
        if let Some(h) = handle {
            h.abort();
            let _ = h.await;
        }
        let _ = self.finish(id, "cancelled", "cancelled");
        self.wake.notify_one();
        self.status(args).await
    }
    pub async fn health(&self) -> Value {
        match self.store.active() {
            Ok(j) => {
                json!({"queued":j.iter().filter(|j|j["status"]=="queued").count(),"running":j.iter().filter(|j|j["status"]=="running").count(),"max_active_jobs":self.max_active,"max_pending_jobs":self.max_pending,"supervisor_error":null})
            }
            Err(_) => json!({"supervisor_error":"storage_failed"}),
        }
    }
    pub async fn run(self: Arc<Self>) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut interval = tokio::time::interval(Duration::from_millis(25));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut delivery: Option<JoinHandle<()>> = None;
        let mut next_delivery = Instant::now();
        while !self.stopped.load(Ordering::Acquire) {
            tokio::select! {_=interval.tick()=>{},_=self.wake.notified()=>{}}
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            if let Ok(jobs) = self.store.active() {
                for j in jobs {
                    if self.stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let Some(id) = j["job_id"].as_str() else {
                        continue;
                    };
                    let deadline = {
                        let mut d = self.deadlines.lock().unwrap();
                        *d.entry(id.to_owned()).or_insert_with(|| {
                            Instant::now()
                                + Duration::from_secs_f64(
                                    (j["deadline_at"].as_f64().unwrap_or(0.) - net::now()).max(0.),
                                )
                        })
                    };
                    if j["cancel_requested"] == true || Instant::now() >= deadline {
                        let handle = { self.active.lock().unwrap().remove(id) };
                        if let Some(h) = handle {
                            h.abort();
                            let _ = h.await;
                        }
                        let cancelled = j["cancel_requested"] == true;
                        let _ = self.finish(
                            id,
                            if cancelled { "cancelled" } else { "partial" },
                            if cancelled { "cancelled" } else { "time_limit" },
                        );
                        continue;
                    }
                    let completed = {
                        let mut active = self.active.lock().unwrap();
                        if active.get(id).is_some_and(JoinHandle::is_finished) {
                            active.remove(id)
                        } else {
                            None
                        }
                    };
                    if let Some(h) = completed {
                        let failed = h.await.is_err();
                        if self.store.get(id).is_ok_and(|j| !terminal(&j)) {
                            let _ = self.finish(
                                id,
                                "failed",
                                if failed {
                                    "controller_panicked"
                                } else {
                                    "controller_error"
                                },
                            );
                        }
                        continue;
                    }
                    let mut active = self.active.lock().unwrap();
                    if active.len() < self.max_active && !active.contains_key(id) {
                        let _=self.store.update(id,json!({"status":"running","stage":"starting","started_at":j["started_at"].as_f64().unwrap_or_else(net::now)}));
                        let this = self.clone();
                        let jid = id.to_owned();
                        active.insert(
                            id.to_owned(),
                            tokio::spawn(async move {
                                let outcome = tokio::time::timeout_at(
                                    deadline,
                                    this.controller(&jid, deadline),
                                )
                                .await;
                                match outcome {
                                    Err(_) => {
                                        let _ = this.finish(&jid, "partial", "time_limit");
                                    }
                                    Ok(Err(_)) => {
                                        let _ = this.store.degrade(&jid, "controller_error");
                                        let _ = this.finish(&jid, "failed", "controller_error");
                                    }
                                    Ok(Ok(())) => {}
                                }
                                this.wake.notify_one();
                            }),
                        );
                    }
                }
            }
            let finished_ids = {
                let a = self.active.lock().unwrap();
                a.iter()
                    .filter(|(_, h)| h.is_finished())
                    .map(|(id, _)| id.clone())
                    .collect::<Vec<_>>()
            };
            for id in finished_ids {
                let h = { self.active.lock().unwrap().remove(&id) };
                if let Some(h) = h {
                    let _ = h.await;
                }
                if self.store.get(&id).is_ok_and(|j| !terminal(&j)) {
                    let _ = self.finish(&id, "failed", "controller_exited");
                }
                self.deadlines.lock().unwrap().remove(&id);
            }
            if delivery.as_ref().is_some_and(JoinHandle::is_finished) {
                if let Some(h) = delivery.take() {
                    let _ = h.await;
                }
            }
            if delivery.is_none() && Instant::now() >= next_delivery {
                let this = self.clone();
                delivery = Some(tokio::spawn(async move {
                    this.deliver().await;
                }));
                next_delivery = Instant::now() + Duration::from_secs(1);
            }
        }
        if let Some(h) = delivery {
            h.abort();
            let _ = h.await;
        }
        self.abort_active().await;
    }
    async fn abort_active(&self) {
        let handles = { self.active.lock().unwrap().drain().collect::<Vec<_>>() };
        for (id, h) in handles {
            h.abort();
            let _ = h.await;
            let _ = self.store.update(
                &id,
                json!({"status":"queued","stage":"interrupted","in_flight_queries":[]}),
            );
        }
    }
    pub async fn shutdown(&self) {
        self.stopped.store(true, Ordering::Release);
        self.wake.notify_waiters();
        self.abort_active().await;
    }
    fn finish(&self, id: &str, status: &str, reason: &str) -> Result<()> {
        let job = self.store.get(id)?;
        if terminal(&job) {
            self.deadlines.lock().unwrap().remove(id);
            return Ok(());
        }
        // Preserve downloaded evidence even when cancellation interrupts extraction.
        self.extract(id)?;
        let job = self.store.get(id)?;
        let sources = self.store.rows("sources", id)?;
        let claims = self.store.rows("claims", id)?;
        let (status, reason) = if job["cancel_requested"] == true {
            ("cancelled", "cancelled")
        } else {
            match status {
                "done" if claims.is_empty() => ("partial", "insufficient_evidence"),
                "partial" if !claims.is_empty() => ("done", reason),
                other => (other, reason),
            }
        };
        let report = report::build_report(&job, &sources, &claims, status, reason);
        self.store.finish(id, status, reason, report)?;
        if self.store.get(id).is_ok_and(|j| terminal(&j)) {
            self.deadlines.lock().unwrap().remove(id);
        }
        Ok(())
    }

    async fn controller(&self, id: &str, deadline: Instant) -> Result<()> {
        let job = self.store.get(id)?;
        let question = job["question"]
            .as_str()
            .ok_or_else(|| anyhow!("question missing"))?;
        // Only a short margin is kept: the dossier is compiled without a model.
        let budget = job["budget_seconds"].as_f64().unwrap_or(1200.);
        let margin = (budget * 0.05).clamp(1., 30.).min(budget / 4.);
        let research_end = deadline
            .checked_sub(Duration::from_secs_f64(margin))
            .unwrap_or(deadline);
        let mut reason = "round_limit";
        let mut status = "partial";
        let research = tokio::time::timeout_at(research_end, async {
            // Recover evidence before any new request; URL reservations forbid redownloads.
            self.extract(id)?;
            self.store.update(id, json!({"stage":"planning"}))?;
            let planned = job["planned_queries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let mut plan: VecDeque<String> = if planned.is_empty() {
                report::plan_queries(question).into()
            } else {
                planned.into()
            };
            // A query whose search failed is queued again once.
            let mut retried = HashSet::new();
            for round in job["round"].as_u64().unwrap_or(0).saturating_add(1)..=8 {
                if Instant::now() >= research_end {
                    reason = "time_limit";
                    break;
                }
                self.store
                    .update(id, json!({"round":round,"stage":"searching"}))?;
                let before_sources = self.store.rows("sources", id)?.len();
                let before_claims = self.store.rows("claims", id)?.len();
                let mut accepted = self
                    .store
                    .rows("queries", id)?
                    .into_iter()
                    .filter(|q| q["status"] == "accepted")
                    .filter_map(|q| q["text"].as_str().map(str::to_owned))
                    .take(6)
                    .collect::<Vec<_>>();
                while accepted.len() < 6 {
                    let Some(q) = plan.pop_front() else { break };
                    let q = q.trim().chars().take(1000).collect::<String>();
                    if !q.is_empty() && self.store.query(id, &q)? {
                        accepted.push(q);
                    }
                }
                if accepted.is_empty() {
                    reason = if before_claims > 0 {
                        "convergence"
                    } else {
                        "insufficient_evidence"
                    };
                    status = if before_claims > 0 { "done" } else { "partial" };
                    break;
                }
                self.store
                    .update(id, json!({"in_flight_queries":accepted}))?;
                let searches = stream::iter(
                    accepted
                        .into_iter()
                        .map(|q| async move { self.search_one(id, q, research_end).await }),
                )
                .buffer_unordered(3);
                tokio::pin!(searches);
                let mut healthy = false;
                let mut retry_pending = false;
                let mut retry_at = Instant::now();
                let mut candidates = Vec::new();
                while let Some(result) = searches.next().await {
                    let (q, r) = result?;
                    let empty = r["results"].as_array().is_none_or(Vec::is_empty);
                    if r["status"] == "unavailable" || (r["status"] == "degraded" && empty) {
                        self.store.degrade(
                            id,
                            if r["status"] == "unavailable" {
                                "search_unavailable"
                            } else {
                                "search_degraded"
                            },
                        )?;
                        // Retrying cannot help when no provider is configured.
                        let transient = r["providers"].as_array().into_iter().flatten().any(|p| {
                            !matches!(p["status"].as_str(), Some("not_configured" | "disabled"))
                        });
                        if transient && retried.insert(normalized(&q)) {
                            self.store.query_status(id, &q, "accepted")?;
                            retry_pending = true;
                            // A failed provider stays paused; retry after it reopens.
                            let wait = r["providers"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|p| p["retry_after_seconds"].as_u64())
                                .max()
                                .map_or(crate::searx_gate::ERROR_COOLDOWN, Duration::from_secs);
                            retry_at = retry_at.max(Instant::now() + wait);
                        }
                        continue;
                    }
                    healthy = true;
                    if r["status"] == "degraded" {
                        self.store.degrade(id, "search_degraded")?;
                    }
                    let mut ranked = r["results"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|c| {
                            c["url"]
                                .as_str()
                                .is_some_and(|u| report::site_allowed(&q, u))
                        })
                        .take(50)
                        .collect::<Vec<_>>();
                    report::rank(question, &mut ranked);
                    let mut reserved = 0;
                    for c in ranked {
                        if reserved >= self.breadth("sources_per_query", 8) {
                            break;
                        }
                        if let Some(s) =
                            self.store
                                .reserve_within(id, &c, self.breadth("max_sources", 150))?
                        {
                            candidates.push(s);
                            reserved += 1;
                        }
                    }
                }
                self.store
                    .update(id, json!({"stage":"reading","in_flight_queries":[]}))?;
                let fetches = stream::iter(
                    candidates
                        .into_iter()
                        .map(|s| async move { self.fetch_one(id, s, research_end).await }),
                )
                .buffer_unordered(self.breadth("download_slots", 4));
                tokio::pin!(fetches);
                while let Some(result) = fetches.next().await {
                    result?;
                }
                self.extract(id)?;
                let sources = self.store.rows("sources", id)?;
                let claims = self.store.rows("claims", id)?;
                // A search deadline and the enclosing timer can become ready
                // together. Budget exhaustion is not an upstream outage.
                if Instant::now() >= research_end {
                    reason = "time_limit";
                    break;
                }
                if sources.len() >= self.breadth("max_sources", 150) {
                    reason = "source_limit";
                    break;
                }
                let progressed = sources.len() != before_sources || claims.len() != before_claims;
                let pending = retry_pending || !plan.is_empty();
                if !pending && !healthy && sources.is_empty() {
                    reason = "providers_unavailable";
                    status = "failed";
                    break;
                }
                if !pending && !progressed {
                    reason = if claims.is_empty() {
                        "insufficient_evidence"
                    } else {
                        "convergence"
                    };
                    status = if claims.is_empty() { "partial" } else { "done" };
                    break;
                }
                if retry_pending {
                    // Wait for the paused provider, but keep half the remaining time.
                    let now = Instant::now();
                    let latest = now + research_end.saturating_duration_since(now) / 2;
                    tokio::time::sleep_until(retry_at.min(latest)).await;
                }
            }
            Ok::<(), anyhow::Error>(())
        })
        .await;
        match research {
            Err(_) => {
                reason = "time_limit";
                status = "partial";
            }
            Ok(r) => r?,
        }
        self.store
            .update(id, json!({"stage":"compiling","stop_reason":reason}))?;
        self.finish(id, status, reason)
    }
    async fn search_one(&self, id: &str, q: String, cutoff: Instant) -> Result<(String, Value)> {
        self.store.query_status(id, &q, "in_flight")?;
        let op = uuid::Uuid::new_v4().to_string();
        self.store.operation(
            id,
            "search",
            json!({"name":"search","status":"running","operation_id":op}),
        )?;
        let r = tokio::time::timeout_at(
            cutoff,
            self.engine
                .search(json!({"query":q,"mode":"deep","limit":50})),
        )
        .await
        .unwrap_or_else(|_| json!({"status":"unavailable","results":[]}));
        self.store.operation(id,"search",json!({"name":"search","status":r["status"],"operation_id":op,"accounting_status":if r["status"]=="unavailable"{"unknown"}else{"known"}}))?;
        if let Some(providers) = r["providers"].as_array() {
            for p in providers {
                if let Some(name) = p["name"].as_str() {
                    self.store.operation(id,"provider",json!({"name":name,"status":p["status"],"operation_id":format!("{op}:{name}")}))?;
                }
            }
        }
        self.store.query_status(id, &q, "done")?;
        Ok((q, r))
    }
    async fn fetch_one(&self, id: &str, s: Value, cutoff: Instant) -> Result<()> {
        let sid = s["source_id"].as_str().unwrap();
        let op = uuid::Uuid::new_v4().to_string();
        self.store.operation(
            id,
            "fetch",
            json!({"name":"fetch","status":"running","operation_id":op}),
        )?;
        let r = tokio::time::timeout_at(cutoff, self.read_page(s["url"].as_str().unwrap_or("")))
            .await
            .unwrap_or_else(|_| json!({"status":"unavailable"}));
        let raw = r["text"].as_str().unwrap_or("");
        let ok = r["status"] == "ok" && !raw.trim().is_empty();
        if ok {
            self.store.source(id,sid,json!({"text":raw.chars().take(60000).collect::<String>(),"media":r["media"],"status":"read","truncated":r["truncated"]==true||raw.chars().count()>60000,"fetched_at":net::now()}))?;
        } else if let Some(text) = metadata_evidence(&s) {
            self.store.source(id, sid, json!({"text":text,"status":"read","truncated":true,"metadata_only":true,"evidence_kind":s["evidence_kind"],"fetched_at":net::now()}))?;
            self.store.degrade(id, "metadata_only_sources")?;
        } else {
            self.store.source(
                id,
                sid,
                json!({"status":"failed","error":"fetch_unavailable"}),
            )?;
        }
        self.store.operation(
            id,
            "fetch",
            json!({"name":"fetch","status":if ok{"ok"}else{"network_error"},"operation_id":op}),
        )?;
        Ok(())
    }
    async fn read_page(&self, url: &str) -> Value {
        // Public page downloads refuse local addresses, so tests serve fixture
        // pages from a loopback server instead.
        #[cfg(test)]
        if let Some(base) = self.config["test_pages"].as_str() {
            let path = url::Url::parse(url).map(|u| u.path().to_owned()).unwrap_or_default();
            return match self.client.get(format!("{base}{path}")).send().await {
                Ok(r) if r.status().is_success() => {
                    json!({"status":"ok","text":r.text().await.unwrap_or_default(),"media":[]})
                }
                _ => json!({"status":"unavailable"}),
            };
        }
        self.engine.fetch(json!({"url":url,"max_chars":60000})).await
    }
    /// Research breadth setting; defaults match engines built without config validation.
    fn breadth(&self, key: &str, default: usize) -> usize {
        self.config["research"][key]
            .as_u64()
            .map_or(default, |v| v.max(1) as usize)
    }
    /// Store literal excerpts of every read source not yet processed. Relevance
    /// uses the question and the queries, so sources in another language than the
    /// question still match the terms that found them.
    fn extract(&self, id: &str) -> Result<()> {
        let sources = self.store.rows("sources", id)?;
        let pending: Vec<_> = sources
            .iter()
            .filter(|s| s["status"] == "read" && s["extracted"] != true)
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        let job = self.store.get(id)?;
        let mut focus = job["question"].as_str().unwrap_or("").to_owned();
        for q in self.store.rows("queries", id)? {
            focus.push(' ');
            focus.push_str(q["text"].as_str().unwrap_or(""));
        }
        self.store.update(id, json!({"stage":"extracting"}))?;
        for s in pending {
            for quote in report::excerpts(&focus, s["text"].as_str().unwrap_or(""), 3) {
                let claim = json!({"text":format!("Extracto literal: {quote}"),"quote":quote,"source_id":s["source_id"],"kind":"excerpt"});
                match report::validate_claim(&claim, &sources) {
                    Some(c) => self.store.claim(id, c)?,
                    None => self.store.degrade(id, "invalid_excerpt_rejected")?,
                }
            }
            self.store.source(
                id,
                s["source_id"].as_str().unwrap(),
                json!({"extracted":true}),
            )?;
        }
        Ok(())
    }
    async fn deliver(&self) {
        if let Ok(items) = self.store.notifications() {
            for item in items {
                if self.stopped.load(Ordering::Acquire) {
                    return;
                }
                let id = item["job"].as_str().unwrap_or("");
                if self.config["telegram"]["enabled"] == false {
                    let _ = self.store.notified(id, "skipped", None);
                    continue;
                }
                let Ok(job) = self.store.get(id) else {
                    continue;
                };
                let sent = self.send_report(&job).await;
                let attempts = item["attempts"].as_u64().unwrap_or(0);
                match sent {
                    Ok(message) => {
                        let _ = self.store.notified(id, "sent", message);
                    }
                    Err(permanent) => {
                        let _ = self.store.notified(
                            id,
                            if permanent || attempts >= 19 {
                                "failed"
                            } else {
                                "pending"
                            },
                            None,
                        );
                    }
                }
            }
        }
    }
    async fn send_report(&self, job: &Value) -> std::result::Result<Option<String>, bool> {
        let token = self.config["telegram"]["botToken"].as_str().ok_or(false)?;
        let chat = &self.config["telegram"]["chatId"];
        if chat.is_null() || token.is_empty() {
            return Err(false);
        }
        let id = job["job_id"].as_str().ok_or(true)?;
        let markdown = job["report"]["report"].as_str().ok_or(true)?;
        let part = reqwest::multipart::Part::text(markdown.to_owned())
            .file_name(format!("deepsearch-{id}.md"))
            .mime_str("text/markdown; charset=utf-8")
            .map_err(|_| true)?;
        let form = reqwest::multipart::Form::new()
            .text(
                "chat_id",
                chat.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| chat.to_string()),
            )
            .text(
                "caption",
                format!(
                    "DeepSearch {id}\nEstado: {}\nMotivo: {}",
                    job["status"].as_str().unwrap_or(""),
                    job["stop_reason"].as_str().unwrap_or("")
                ),
            )
            .part("document", part);
        let endpoint = self.config["telegram"]["base_url"]
            .as_str()
            .unwrap_or("https://api.telegram.org");
        let request = async {
            let response = self
                .client
                .post(format!(
                    "{}/bot{token}/sendDocument",
                    endpoint.trim_end_matches('/')
                ))
                .multipart(form)
                .send()
                .await
                .map_err(|_| false)?;
            let (code, value) = net::response(response).await.map_err(|_| false)?;
            if code != 200 || value["ok"] != true {
                return Err(matches!(code, 400 | 413));
            }
            Ok(value["result"]["message_id"]
                .as_i64()
                .map(|id| id.to_string()))
        };
        tokio::time::timeout(Duration::from_secs(10), request)
            .await
            .map_err(|_| false)?
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Bytes, extract::State, routing::post, Router};
    use std::sync::atomic::AtomicUsize;
    use tokio::net::TcpListener;

    #[test]
    fn metadata_fallback_requires_matching_provenance() {
        let source = json!({"url":"https://example.com/paper", "evidence_url":"https://example.com/paper", "evidence_kind":"abstract", "evidence_text":"A real abstract with measured outcomes."});
        assert!(metadata_evidence(&source).is_some());
        let mut wrong = source.clone();
        wrong["evidence_url"] = json!("https://news.ycombinator.com/item?id=1");
        assert!(metadata_evidence(&wrong).is_none());
        wrong = source;
        wrong["evidence_kind"] = json!("snippet");
        assert!(metadata_evidence(&wrong).is_none());
    }
    fn config() -> Value {
        json!({"token":"test-token","telegram":{"enabled":false},"providers":{},"research":{}})
    }
    fn manager(dir: &tempfile::TempDir, c: Value) -> Arc<Research> {
        let c = Arc::new(c);
        let e = Arc::new(Engine::new(c.clone(), dir.path().join("engine")).unwrap());
        Research::new(c, dir.path().join("jobs.sqlite3"), e).unwrap()
    }
    async fn server(app: Router) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, task)
    }
    async fn wait_terminal(m: &Research, id: &str, limit: Duration) {
        tokio::time::timeout(limit, async {
            while !terminal(&m.store.get(id).unwrap()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
    /// Serves every fixture page path with the same repeated text.
    fn pages(page: &'static str) -> Router {
        Router::new().route(
            "/{page}",
            axum::routing::get(move || async move { page.repeat(8) }),
        )
    }

    #[tokio::test]
    async fn messaging_start_is_idempotent_and_rejects_key_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let m = manager(&dir, config());
        let args = json!({"question":"Compare documented facts", "notify":false, "max_minutes":10, "request_id":"telegram-123", "queries":["documented facts"]});
        let first = m.start(args.clone()).await;
        let again = m.start(args).await;
        assert_eq!(first["job_id"], again["job_id"]);
        // JSON persistence can round the last bit of a Unix timestamp. Reusing
        // the request must preserve its deadline, allowing sub-microsecond noise.
        assert!(
            (first["deadline_at"].as_f64().unwrap() - again["deadline_at"].as_f64().unwrap()).abs()
                < 0.000001
        );
        assert_eq!(m.store.active().unwrap().len(), 1);
        let conflict = m.start(json!({"question":"Compare documented facts", "notify":false, "max_minutes":10, "request_id":"telegram-123", "queries":["other"]})).await;
        assert_eq!(conflict["status"], "invalid");
        let conflict = m.start(json!({"question":"Different request", "notify":false, "max_minutes":10, "request_id":"telegram-123"})).await;
        assert_eq!(conflict["status"], "invalid");
        let invalid = m.start(json!({"question":"Valid", "request_id":""})).await;
        assert_eq!(invalid["status"], "invalid");
        for bad in [json!("one"), json!([""]), json!(["x".repeat(181)]), json!([1]), json!(vec!["q"; 25])] {
            let r = m.start(json!({"question":"Valid","queries":bad})).await;
            assert_eq!(r["status"], "invalid", "{bad}");
        }
    }
    #[tokio::test]
    async fn fallback_compacts_rhetorical_question_and_reports_no_evidence() {
        let queries = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let recorded = queries.clone();
        let app = Router::new().route(
            "/search",
            axum::routing::get(
                move |axum::extract::Query(args): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| {
                    let recorded = recorded.clone();
                    async move {
                        recorded.lock().await.push(args["q"].clone());
                        axum::Json(json!({"results":[]}))
                    }
                },
            ),
        );
        let (url, server) = server(app).await;
        let dir = tempfile::tempdir().unwrap();
        let mut c = config();
        c["providers"]["searxng"] = json!({"url":url});
        let m = manager(&dir, c);
        let question="¿Qué es SearXNG y cómo se consulta su API JSON? Buscar exclusivamente documentación oficial site:docs.searxng.org.";
        let job = m.store.create(question, 20., false, 1).unwrap().unwrap();
        let id = job["job_id"].as_str().unwrap();
        m.controller(id, Instant::now() + Duration::from_secs(20))
            .await
            .unwrap();
        let qs = queries.lock().await;
        assert!(qs
            .iter()
            .any(|q| q == "SearXNG API JSON site:docs.searxng.org"));
        let j = m.store.get(id).unwrap();
        assert_eq!(j["stop_reason"], "insufficient_evidence");
        assert_eq!(j["status"], "partial");
        assert_eq!(j["report"]["deterministic"], true);
        server.abort();
    }
    #[tokio::test]
    async fn caller_queries_drive_search_and_dossier_needs_no_model() {
        let queries = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = queries.clone();
        let app = pages("Verified topic evidence supports this conclusion. ").route(
            "/search",
            axum::routing::get(
                move |axum::extract::Query(args): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| {
                    let recorded = recorded.clone();
                    async move {
                        recorded.lock().unwrap().push(args["q"].clone());
                        axum::Json(json!({"results":[
                            {"url":"https://example.com/evidence?utm_source=a","title":"Topic evidence"},
                            {"url":"https://example.com/evidence#duplicate","title":"Duplicate"},
                            {"url":"https://example.com.evil.test/evidence","title":"Off site evidence"}
                        ]}))
                    }
                },
            ),
        );
        let (url, server) = server(app).await;
        let dir = tempfile::tempdir().unwrap();
        let mut c = config();
        c["providers"]["searxng"] = json!({"url":url});
        c["test_pages"] = json!(url);
        let m = manager(&dir, c);
        let job = m
            .start(json!({"question":"¿Qué dice la evidencia?","queries":["topic site:example.com"," TOPIC   site:example.com "],"max_minutes":0.3,"notify":false}))
            .await;
        let id = job["job_id"].as_str().unwrap();
        let run = tokio::spawn(m.clone().run());
        wait_terminal(&m, id, Duration::from_secs(15)).await;
        assert_eq!(*queries.lock().unwrap(), vec!["topic site:example.com"]);
        let report = m.result(json!({"job_id":id})).await;
        assert_eq!(report["status"], "done", "{report}");
        assert_eq!(report["deterministic"], true);
        assert_eq!(report["citations"].as_array().unwrap().len(), 1);
        assert!(report["citations"][0]["quotes"][0]
            .as_str()
            .unwrap()
            .contains("Verified topic evidence supports this conclusion."));
        let text = report["report"].as_str().unwrap();
        assert!(text.contains("Dossier de evidencia"));
        assert!(!text.contains("evil.test"));
        assert_eq!(report["usage"]["cost"], "free_only");
        assert!(report["usage"]["providers"].get("openai").is_none());
        m.shutdown().await;
        run.await.unwrap();
        server.abort();
    }
    #[tokio::test]
    async fn failed_search_is_retried_once_instead_of_ending_the_job() {
        use axum::response::IntoResponse;
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let app = pages("Readability evidence preserves article text. ").route(
            "/search",
            axum::routing::get(move || {
                let counted = counted.clone();
                async move {
                    if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                        return (axum::http::StatusCode::BAD_GATEWAY, "down").into_response();
                    }
                    axum::Json(json!({"results":[{"url":"https://example.com/page-0","title":"Readability evidence"}]})).into_response()
                }
            }),
        );
        let (url, server) = server(app).await;
        let dir = tempfile::tempdir().unwrap();
        let mut c = config();
        c["providers"]["searxng"] = json!({"url":url});
        c["test_pages"] = json!(url);
        let m = manager(&dir, c);
        let job = m
            .start(json!({"question":"Readability","queries":["readability evidence"],"max_minutes":0.3,"notify":false}))
            .await;
        let id = job["job_id"].as_str().unwrap();
        let run = tokio::spawn(m.clone().run());
        wait_terminal(&m, id, Duration::from_secs(15)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let report = m.result(json!({"job_id":id})).await;
        assert_eq!(report["status"], "done", "{report}");
        assert!(report["degraded"]
            .as_array()
            .unwrap()
            .contains(&json!("search_unavailable")));
        m.shutdown().await;
        run.await.unwrap();
        server.abort();
    }
    #[tokio::test]
    async fn searches_failing_twice_end_as_providers_unavailable() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let app = Router::new().route(
            "/search",
            axum::routing::get(move || {
                let counted = counted.clone();
                async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    (axum::http::StatusCode::BAD_GATEWAY, "down")
                }
            }),
        );
        let (url, server) = server(app).await;
        let dir = tempfile::tempdir().unwrap();
        let mut c = config();
        c["providers"]["searxng"] = json!({"url":url});
        let m = manager(&dir, c);
        let job = m
            .store
            .create_requested("Q", 20., false, 1, None, &["only query".into()])
            .unwrap()
            .unwrap();
        let id = job["job_id"].as_str().unwrap();
        m.controller(id, Instant::now() + Duration::from_secs(20))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let j = m.store.get(id).unwrap();
        assert_eq!(j["status"], "failed");
        assert_eq!(j["stop_reason"], "providers_unavailable");
        server.abort();
    }
    #[test]
    fn finishing_with_evidence_is_done_and_without_it_partial() {
        let dir = tempfile::tempdir().unwrap();
        let m = manager(&dir, config());
        let empty = m.store.create("Evidence?", 60., false, 1).unwrap().unwrap();
        let id = empty["job_id"].as_str().unwrap();
        m.finish(id, "done", "convergence").unwrap();
        let j = m.store.get(id).unwrap();
        assert_eq!((j["status"].as_str(), j["stop_reason"].as_str()), (Some("partial"), Some("insufficient_evidence")));
        let full = m.store.create("Evidence?", 60., false, 1).unwrap().unwrap();
        let id = full["job_id"].as_str().unwrap();
        let s = m
            .store
            .reserve(id, &json!({"url":"https://example.com/evidence"}))
            .unwrap()
            .unwrap();
        m.store.source(id,s["source_id"].as_str().unwrap(),json!({"status":"read","text":"Verified evidence supports a conclusion about the question."})).unwrap();
        m.finish(id, "partial", "time_limit").unwrap();
        let j = m.store.get(id).unwrap();
        assert_eq!((j["status"].as_str(), j["stop_reason"].as_str()), (Some("done"), Some("time_limit")));
        assert_eq!(j["report"]["citations"].as_array().unwrap().len(), 1);
    }
    #[tokio::test]
    async fn hard_deadline_cancels_stalled_network_and_preserves_report() {
        let (url, server) = server(Router::new().route(
            "/search",
            axum::routing::get(|| async {
                tokio::time::sleep(Duration::from_secs(10)).await;
                axum::Json(json!({"results":[]}))
            }),
        ))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut c = config();
        c["providers"]["searxng"] = json!({"url":url});
        let m = manager(&dir, c);
        let t = Instant::now();
        let j = m
            .start(json!({"question":"Evidence?","max_minutes":0.005,"notify":false}))
            .await;
        let id = j["job_id"].as_str().unwrap();
        let run = tokio::spawn(m.clone().run());
        wait_terminal(&m, id, Duration::from_secs(2)).await;
        assert!(t.elapsed() < Duration::from_millis(700));
        let r = m.result(json!({"job_id":id})).await;
        assert_eq!(r["stop_reason"], "time_limit");
        assert_eq!(r["available"], true);
        assert!(r["report"].as_str().unwrap().contains("Evidence?"));
        assert!(r["usage"]["unknown_operations"].as_u64().unwrap() > 0);
        m.shutdown().await;
        run.await.unwrap();
        server.abort();
    }
    #[tokio::test]
    async fn explicit_cancel_delivers_checkpoint_with_saved_excerpts() {
        let (url, server) = server(Router::new().route(
            "/search",
            axum::routing::get(|| async {
                tokio::time::sleep(Duration::from_secs(10)).await;
                axum::Json(json!({"results":[]}))
            }),
        ))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut c = config();
        c["providers"]["searxng"] = json!({"url":url});
        let m = manager(&dir, c);
        let j = m.start(json!({"question":"Saved evidence?","notify":true})).await;
        let id = j["job_id"].as_str().unwrap();
        let run = tokio::spawn(m.clone().run());
        tokio::time::timeout(Duration::from_secs(2), async {
            while m.store.get(id).unwrap()["stage"] != "searching" {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let source = m
            .store
            .reserve(
                id,
                &json!({"url":"https://example.com/evidence","title":"Evidence"}),
            )
            .unwrap()
            .unwrap();
        m.store
            .source(
                id,
                source["source_id"].as_str().unwrap(),
                json!({"status":"read","text":"Verified saved evidence survives cancellation."}),
            )
            .unwrap();
        let t = Instant::now();
        let result = m.cancel(json!({"job_id":id})).await;
        assert!(t.elapsed() < Duration::from_millis(200));
        assert_eq!(result["status"], "cancelled");
        let report = m.result(json!({"job_id":id})).await;
        assert!(report["report"]
            .as_str()
            .unwrap()
            .contains("Verified saved evidence"));
        assert_eq!(report["citations"].as_array().unwrap().len(), 1);
        m.shutdown().await;
        run.await.unwrap();
        server.abort();
    }
    #[tokio::test]
    async fn shutdown_recovery_preserves_unfinished_job_and_excludes_second_manager() {
        let (url, server) = server(Router::new().route(
            "/search",
            axum::routing::get(|| async { axum::Json(json!({"results":[]})) }),
        ))
        .await;
        let mut config = config();
        config["providers"]["searxng"] = json!({"url":url});
        let dir = tempfile::tempdir().unwrap();
        let m = manager(&dir, config.clone());
        let c = Arc::new(config.clone());
        let e = Arc::new(Engine::new(c.clone(), dir.path().join("engine2")).unwrap());
        assert!(Research::new(c, dir.path().join("jobs.sqlite3"), e).is_err());
        let job = m.start(json!({"question":"q","notify":false})).await;
        let id = job["job_id"].as_str().unwrap().to_owned();
        m.store
            .update(&id, json!({"status":"running","stage":"reading"}))
            .unwrap();
        let source = m
            .store
            .reserve(&id, &json!({"url":"https://example.com/evidence"}))
            .unwrap()
            .unwrap();
        m.store
            .source(
                &id,
                source["source_id"].as_str().unwrap(),
                json!({"status":"read","text":"Checkpoint preserved across process restarts."}),
            )
            .unwrap();
        m.shutdown().await;
        drop(m);
        let m = manager(&dir, config);
        assert_eq!(m.store.get(&id).unwrap()["status"], "queued");
        let run = tokio::spawn(m.clone().run());
        wait_terminal(&m, &id, Duration::from_secs(2)).await;
        assert!(m.result(json!({"job_id":id})).await["report"]
            .as_str()
            .unwrap()
            .contains("Checkpoint preserved"));
        m.shutdown().await;
        run.await.unwrap();
        server.abort();
    }
    #[tokio::test]
    async fn telegram_outbox_sends_full_markdown_once_and_survives_reopen() {
        let seen = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let app = Router::new()
            .route(
                "/bottest-token/sendDocument",
                post(
                    |State(seen): State<Arc<Mutex<Vec<Vec<u8>>>>>, body: Bytes| async move {
                        seen.lock().unwrap().push(body.to_vec());
                        axum::Json(json!({"ok":true,"result":{"message_id":42}}))
                    },
                ),
            )
            .with_state(seen.clone());
        let (url, server) = server(app).await;
        let dir = tempfile::tempdir().unwrap();
        let mut c = config();
        c["telegram"] = json!({"enabled":true,"botToken":"test-token","chatId":"1","base_url":url});
        let m = manager(&dir, c.clone());
        let job = m
            .store
            .create("Long report", 30., true, 1)
            .unwrap()
            .unwrap();
        let id = job["job_id"].as_str().unwrap().to_owned();
        let markdown = "Verified evidence.\n".repeat(1000);
        m.store
            .finish(&id, "done", "complete", json!({"report":markdown}))
            .unwrap();
        drop(m);
        let m = manager(&dir, c);
        m.deliver().await;
        m.deliver().await;
        assert_eq!(m.store.notification_status(&id).unwrap(), "sent");
        let captured = seen.lock().unwrap();
        assert_eq!(captured.len(), 1);
        let body = String::from_utf8_lossy(&captured[0]);
        assert!(body.contains(&markdown));
        assert!(body.contains(".md"));
        server.abort();
    }
    #[tokio::test]
    async fn queue_limit_and_queue_deadline_are_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = config();
        c["research"]["max_queued_jobs"] = json!(1);
        let m = manager(&dir, c);
        let a = m
            .start(json!({"question":"q1","max_minutes":0.001,"notify":false}))
            .await;
        let b = m
            .start(json!({"question":"q2","max_minutes":0.001,"notify":false}))
            .await;
        assert_eq!(
            m.start(json!({"question":"q3"})).await["status"],
            "rejected"
        );
        tokio::time::sleep(Duration::from_millis(90)).await;
        let run = tokio::spawn(m.clone().run());
        tokio::time::sleep(Duration::from_millis(60)).await;
        for job in [a, b] {
            let r = m.result(json!({"job_id":job["job_id"]})).await;
            assert_eq!(r["available"], true);
            assert_eq!(r["stop_reason"], "time_limit");
        }
        assert!(m.deadlines.lock().unwrap().is_empty());
        m.shutdown().await;
        run.await.unwrap();
    }
    struct Breadth {
        reads: usize,
        read: usize,
        distinct: usize,
        fetch_peak: usize,
        stop: Value,
    }
    /// Runs one job against twelve distinct results and measures how many
    /// pages were read and how many downloads overlapped.
    async fn breadth_run(research: Value) -> Breadth {
        let reads = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let observed = (reads.clone(), active.clone(), peak.clone());
        let search = || async {
            let mut results = (0..12).map(|i| json!({"url":format!("https://example.com/source-{i}"),"title":"Readability evidence"})).collect::<Vec<_>>();
            results.insert(1, json!({"url":"https://example.com/source-0?utm_source=duplicate","title":"Duplicate evidence"}));
            axum::Json(json!({"results":results}))
        };
        let app = Router::new()
            .route("/search", axum::routing::get(search))
            .route("/{page}", axum::routing::get(move || {
                let (reads, active, peak) = observed.clone();
                async move {
                    reads.fetch_add(1, Ordering::SeqCst);
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(current, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    "Verified Readability evidence preserves article text. ".repeat(8)
                }
            }));
        let (url, server) = server(app).await;
        let dir = tempfile::tempdir().unwrap();
        let mut c = config();
        for (key, value) in research.as_object().unwrap() {
            c["research"][key] = value.clone();
        }
        c["providers"]["searxng"] = json!({"url":url});
        c["test_pages"] = json!(url);
        let m = manager(&dir, c);
        let job = m
            .store
            .create("Readability", 6.0, false, 1)
            .unwrap()
            .unwrap();
        let id = job["job_id"].as_str().unwrap();
        m.controller(id, Instant::now() + Duration::from_secs(6))
            .await
            .unwrap();
        let sources = m.store.rows("sources", id).unwrap();
        let breadth = Breadth {
            reads: reads.load(Ordering::SeqCst),
            read: sources.iter().filter(|s| s["status"] == "read").count(),
            distinct: sources
                .iter()
                .map(|s| s["url"].as_str().unwrap())
                .collect::<HashSet<_>>()
                .len(),
            fetch_peak: peak.load(Ordering::SeqCst),
            stop: m.store.get(id).unwrap()["stop_reason"].clone(),
        };
        server.abort();
        breadth
    }
    #[tokio::test]
    async fn reads_eight_distinct_sources_per_query_with_four_download_slots() {
        let b = breadth_run(json!({})).await;
        assert_eq!((b.reads, b.read, b.distinct), (8, 8, 8));
        assert!(b.fetch_peak <= 4);
        assert!(b.fetch_peak >= 2);
    }
    #[tokio::test]
    async fn configured_breadth_reads_more_sources_with_more_slots() {
        let b = breadth_run(json!({"sources_per_query":10,"download_slots":6,"max_sources":10})).await;
        assert_eq!((b.reads, b.read, b.distinct), (10, 10, 10));
        assert!(b.fetch_peak > 4, "{}", b.fetch_peak);
        assert!(b.fetch_peak <= 6, "{}", b.fetch_peak);
        assert_eq!(b.stop, "source_limit");
    }
}
