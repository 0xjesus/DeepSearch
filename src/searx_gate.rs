//! Shared upstream budget for searches, research jobs and health probes.
use serde_json::{json, Value};
use std::{collections::VecDeque, future::Future, time::Duration};
use tokio::{sync::Mutex, time::Instant};

type Reply = (Vec<Value>, Value);
struct Entry {
    key: String,
    created: Instant,
    ttl: Duration,
    reply: Reply,
}

#[derive(Default)]
struct State {
    last_start: Option<Instant>,
    cache: VecDeque<Entry>,
}
pub(crate) struct Gate {
    name: &'static str,
    state: Mutex<State>,
    blocked: std::sync::Mutex<Option<(Instant, Value)>>,
    spacing: Duration,
    cooldown: Duration,
    error_cooldown: Duration,
    queue_timeout: Duration,
}
impl Default for Gate {
    fn default() -> Self {
        Self {
            name: "searxng",
            state: Mutex::new(State::default()),
            blocked: std::sync::Mutex::new(None),
            spacing: Duration::from_secs(3),
            cooldown: Duration::from_secs(300),
            error_cooldown: ERROR_COOLDOWN,
            queue_timeout: Duration::from_secs(30),
        }
    }
}
/// How long a provider stays paused after a failed request.
pub(crate) const ERROR_COOLDOWN: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 30 });
fn paused(name: &str, detail: &str, seconds: u64) -> Reply {
    (
        vec![],
        json!({"name":name,"status":"rate_limited","count":0,
        "detail":detail,"skipped":true,"retry_after_seconds":seconds}),
    )
}
impl Gate {
    pub(crate) fn for_provider(name: &'static str) -> Self {
        Self {
            name,
            spacing: Duration::from_secs(if name == "openaire" { 61 } else { 3 }),
            ..Self::default()
        }
    }
    // Record classified failures before asynchronous accounting can be cancelled.
    pub(crate) fn observe(&self, report: &Value) {
        let backoff =
            Duration::from_secs(report["backoff_seconds"].as_u64().unwrap_or(0).min(86400));
        let duration = match report["status"].as_str() {
            Some("rate_limited" | "auth_failed") => self.cooldown.max(backoff),
            Some("network_error" | "http_error" | "malformed") => self.error_cooldown.max(backoff),
            _ if !backoff.is_zero() => backoff,
            _ => return,
        };
        let mut paused_report = report.clone();
        if !backoff.is_zero() {
            paused_report["status"] = json!("rate_limited");
            paused_report["detail"] = json!("upstream requested backoff or daily quota exhausted");
        }
        let until = Instant::now() + duration;
        let mut blocked = self.blocked.lock().unwrap();
        // Concurrent local timeouts must not shorten an upstream rate limit.
        if !blocked
            .as_ref()
            .is_some_and(|(existing, _)| *existing >= until)
        {
            *blocked = Some((until, paused_report));
        }
    }
    fn blocked_reply(&self) -> Option<Reply> {
        let now = Instant::now();
        let blocked = self.blocked.lock().unwrap().clone();
        let (until, mut report) = blocked.filter(|(until, _)| *until > now)?;
        report["name"] = json!(self.name);
        report["count"] = json!(0);
        report["skipped"] = json!(true);
        report["circuit_open"] = json!(true);
        report["retry_after_seconds"] = json!((until - now).as_secs() + 1);
        Some((vec![], report))
    }
    pub(crate) async fn run<F, Fut>(&self, key: String, request: F) -> Reply
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Reply>,
    {
        // Holding this guard through dispatch also coalesces concurrent duplicates.
        let mut state = if let Ok(state) = self.state.try_lock() {
            state
        } else {
            // An already-paused provider must not wait behind unfinished work.
            // When unlocked, the cache below still takes precedence over pause.
            if let Some(reply) = self.blocked_reply() {
                return reply;
            }
            let Ok(state) = tokio::time::timeout(self.queue_timeout, self.state.lock()).await
            else {
                return paused(
                    self.name,
                    "local search queue busy; no upstream request sent",
                    3,
                );
            };
            state
        };
        let now = Instant::now();
        state
            .cache
            .retain(|e| now.duration_since(e.created) < e.ttl);
        if let Some(entry) = state.cache.iter().find(|e| e.key == key) {
            let mut reply = entry.reply.clone();
            reply.1["cache_hit"] = json!(true);
            reply.1["cache_age_seconds"] = json!(now.duration_since(entry.created).as_secs());
            return reply;
        }
        if let Some(reply) = self.blocked_reply() {
            return reply;
        }
        if let Some(start) = state.last_start {
            let remaining = (start + self.spacing).saturating_duration_since(Instant::now());
            if self.spacing > self.queue_timeout && !remaining.is_zero() {
                return paused(
                    self.name,
                    "local provider quota; no upstream request sent",
                    remaining.as_secs() + 1,
                );
            }
            tokio::time::sleep_until(start + self.spacing).await;
        }
        state.last_start = Some(Instant::now());
        let mut reply = request().await;
        self.observe(&reply.1);
        if let Some((until, _)) = self
            .blocked
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(until, _)| *until > Instant::now())
        {
            reply.1["retry_after_seconds"] =
                json!(until.saturating_duration_since(Instant::now()).as_secs() + 1);
        }
        let ttl = match reply.1["status"].as_str() {
            Some("ok" | "empty") => Some(Duration::from_secs(300)),
            Some("degraded") if !reply.0.is_empty() => Some(Duration::from_secs(60)),
            _ => None,
        };
        // Bound both count and bytes; never retain failed or non-durable attempts.
        if let Some(ttl) = ttl.filter(|_| reply.1["persistence_error"] != true) {
            let bytes = key.len() + serde_json::to_vec(&reply).map_or(usize::MAX / 2, |v| v.len());
            if bytes <= 128 * 1024 {
                if state.cache.len() >= 16 {
                    state.cache.pop_front();
                }
                state.cache.push_back(Entry {
                    key,
                    created: Instant::now(),
                    ttl,
                    reply: reply.clone(),
                });
            }
        }
        reply
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fast_gate() -> Gate {
        Gate {
            spacing: Duration::from_millis(20),
            cooldown: Duration::from_millis(40),
            error_cooldown: Duration::from_millis(20),
            queue_timeout: Duration::from_millis(20),
            ..Gate::default()
        }
    }
    fn ok() -> Reply {
        (
            vec![json!({"url":"https://example.org"})],
            json!({"status":"ok"}),
        )
    }
    #[tokio::test]
    async fn openaire_quota_skips_new_requests_without_delaying_cached_evidence() {
        let gate = Gate::for_provider("openaire");
        assert_eq!(gate.spacing, Duration::from_secs(61));
        gate.run("first".into(), || async { ok() }).await;
        let reply = tokio::time::timeout(
            Duration::from_millis(100),
            gate.run("second".into(), || async {
                panic!("provider quota must prevent a second upstream request")
            }),
        )
        .await
        .expect("quota should skip immediately, not consume the search deadline");
        assert_eq!(reply.1["status"], "rate_limited");
        assert_eq!(reply.1["skipped"], true);
        assert!(reply.1["retry_after_seconds"].as_u64().unwrap() >= 60);
        let cached = gate
            .run("first".into(), || async {
                panic!("cache should remain usable")
            })
            .await;
        assert_eq!(cached.1["cache_hit"], true);
    }
    #[tokio::test]
    async fn distinct_requests_are_spaced_and_failures_are_not_cached() {
        let gate = fast_gate();
        let first = Instant::now();
        gate.run("a".into(), || async {
            (vec![], json!({"status":"network_error"}))
        })
        .await;
        let paused = gate
            .run("a".into(), || async {
                panic!("outage must pause dispatch")
            })
            .await;
        assert_eq!(paused.1["circuit_open"], true);
        tokio::time::sleep(gate.error_cooldown).await;
        let next = gate.run("a".into(), || async { ok() }).await;
        assert_eq!(next.1["status"], "ok");
        assert!(first.elapsed() >= gate.spacing);
        let second = Instant::now();
        gate.run("b".into(), || async { ok() }).await;
        assert!(second.elapsed() >= gate.spacing);
    }
    #[tokio::test]
    async fn cooldown_serves_cache_then_allows_recovery() {
        let gate = fast_gate();
        gate.run("cached".into(), || async { ok() }).await;
        gate.run("blocked".into(), || async {
            (vec![], json!({"status":"rate_limited"}))
        })
        .await;
        let hit = gate
            .run("cached".into(), || async {
                panic!("cache must prevent dispatch")
            })
            .await;
        assert_eq!(hit.1["cache_hit"], true);
        let skipped = gate
            .run("next".into(), || async {
                panic!("cooldown must prevent dispatch")
            })
            .await;
        assert_eq!(skipped.1["skipped"], true);
        tokio::time::sleep(gate.cooldown).await;
        assert_eq!(
            gate.run("next".into(), || async { ok() }).await.1["status"],
            "ok"
        );
    }
    #[tokio::test]
    async fn busy_queue_exits_without_dispatch() {
        let gate = fast_gate();
        let _guard = gate.state.lock().await;
        let reply = gate
            .run("busy".into(), || async {
                panic!("busy queue must not dispatch")
            })
            .await;
        assert_eq!(reply.1["skipped"], true);
        assert_eq!(reply.1["status"], "rate_limited");
    }
    #[tokio::test]
    async fn large_responses_are_not_retained() {
        let gate = fast_gate();
        gate.run("large".into(), || async {
            (vec![json!("x".repeat(128 * 1024))], json!({"status":"ok"}))
        })
        .await;
        let reply = gate.run("large".into(), || async { ok() }).await;
        assert!(reply.1["cache_hit"].is_null());
        assert_eq!(reply.0[0]["url"], "https://example.org");
    }
}

#[cfg(test)]
mod backoff_tests {
    use super::*;
    #[tokio::test]
    async fn local_timeout_never_shortens_an_existing_upstream_pause() {
        for report in [
            json!({"status":"rate_limited"}),
            json!({"status":"auth_failed"}),
            json!({"status":"ok","backoff_seconds":600}),
        ] {
            let gate = Gate::for_provider("stackexchange");
            gate.observe(&report);
            let original = gate.blocked.lock().unwrap().clone().unwrap();
            gate.observe(&json!({"status":"network_error","detail":"local time budget exceeded"}));
            let reply = gate
                .run("queued".into(), || async {
                    panic!("the upstream pause must remain active")
                })
                .await;
            assert_eq!(reply.1["status"], original.1["status"]);
            assert!(reply.1["retry_after_seconds"].as_u64().unwrap() >= 299);
            assert_eq!(gate.blocked.lock().unwrap().as_ref().unwrap().0, original.0);

            // A longer subsequent backoff still extends protection.
            gate.observe(&json!({"status":"ok","backoff_seconds":3600}));
            let extended = gate
                .run("later".into(), || async {
                    panic!("the extended pause must remain active")
                })
                .await;
            assert!(extended.1["retry_after_seconds"].as_u64().unwrap() >= 3599);
        }
    }
    #[tokio::test]
    async fn successful_response_backoff_pauses_new_queries_but_keeps_evidence() {
        let gate = Gate::for_provider("stackexchange");
        let reply = gate
            .run("one".into(), || async {
                (
                    vec![json!({"url":"https://example.org"})],
                    json!({"name":"stackexchange","status":"ok","backoff_seconds":600}),
                )
            })
            .await;
        assert_eq!(reply.0.len(), 1);
        let reply = gate
            .run("two".into(), || async { (vec![], json!({"status":"ok"})) })
            .await;
        assert_eq!(reply.1["circuit_open"], true);
        assert_eq!(reply.1["status"], "rate_limited");
        assert!(reply.1["retry_after_seconds"].as_u64().unwrap() >= 599);
        let cached = gate
            .run("one".into(), || async {
                panic!("cached result should survive")
            })
            .await;
        assert_eq!(cached.0.len(), 1);
    }
}
