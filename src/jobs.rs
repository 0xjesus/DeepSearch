//! A single WAL connection; no database guard crosses an await.
use crate::net::now;
use anyhow::{anyhow, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{path::Path, sync::Mutex};
use unicode_normalization::UnicodeNormalization;

pub fn terminal(job: &Value) -> bool {
    matches!(
        job["status"].as_str(),
        Some("done" | "partial" | "failed" | "cancelled")
    )
}
pub fn normalized(s: &str) -> String {
    s.nfkc()
        .collect::<String>()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
pub fn canonical(raw: &str) -> Option<String> {
    if raw.len() > 8192 {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    crate::providers::canonical_url(raw).filter(|url| url.len() <= 8192)
}
pub struct JobStore {
    db: Mutex<Connection>,
}
impl JobStore {
    pub fn new(path: &Path) -> Result<Self> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_millis(250))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;
    CREATE TABLE IF NOT EXISTS jobs(id TEXT PRIMARY KEY,status TEXT NOT NULL,created REAL NOT NULL,deadline REAL NOT NULL,data TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS queries(job TEXT NOT NULL REFERENCES jobs(id),normalized TEXT NOT NULL,data TEXT NOT NULL,PRIMARY KEY(job,normalized));
    CREATE TABLE IF NOT EXISTS sources(job TEXT NOT NULL REFERENCES jobs(id),canonical TEXT NOT NULL,id TEXT NOT NULL,data TEXT NOT NULL,PRIMARY KEY(job,canonical),UNIQUE(job,id));
    CREATE TABLE IF NOT EXISTS claims(job TEXT NOT NULL REFERENCES jobs(id),normalized TEXT NOT NULL,data TEXT NOT NULL,PRIMARY KEY(job,normalized));
    CREATE TABLE IF NOT EXISTS operations(id TEXT PRIMARY KEY,job TEXT NOT NULL REFERENCES jobs(id),kind TEXT NOT NULL,data TEXT NOT NULL,observed INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE IF NOT EXISTS outbox(job TEXT PRIMARY KEY REFERENCES jobs(id),status TEXT NOT NULL,attempts INTEGER NOT NULL DEFAULT 0,next_attempt REAL NOT NULL DEFAULT 0,error TEXT NOT NULL DEFAULT '',message_id TEXT);
    CREATE INDEX IF NOT EXISTS jobs_status ON jobs(status,created);
    CREATE INDEX IF NOT EXISTS operations_pending ON operations(observed,kind);")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(Self { db: Mutex::new(db) })
    }
    fn with<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        {
            let mut db = self.db.lock().map_err(|_| anyhow!("jobs lock poisoned"))?;
            f(&mut db)
        }
    }
    fn read(db: &Connection, id: &str) -> Result<Value> {
        let text: Option<String> = db
            .query_row("SELECT data FROM jobs WHERE id=?", [id], |r| r.get(0))
            .optional()?;
        Ok(serde_json::from_str(
            &text.ok_or_else(|| anyhow!("not_found"))?,
        )?)
    }
    fn write(db: &Connection, job: &Value) -> Result<()> {
        db.execute(
            "UPDATE jobs SET status=?,data=? WHERE id=?",
            params![
                job["status"].as_str(),
                job.to_string(),
                job["job_id"].as_str()
            ],
        )?;
        Ok(())
    }
    pub fn create(
        &self,
        question: &str,
        budget: f64,
        notify: bool,
        max: usize,
    ) -> Result<Option<Value>> {
        self.create_requested(question, budget, notify, max, None, &[])
    }
    /// `planned` holds search queries written by the caller, used before derived ones.
    pub fn create_requested(
        &self,
        question: &str,
        budget: f64,
        notify: bool,
        max: usize,
        request_id: Option<&str>,
        planned: &[String],
    ) -> Result<Option<Value>> {
        use sha2::{Digest, Sha256};
        let id = request_id
            .map(|key| format!("request-{}", hex::encode(Sha256::digest(key.as_bytes()))))
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        self.with(|db| {
            let tx = db.transaction()?;
            let existing: Option<String> = tx.query_row("SELECT data FROM jobs WHERE id=?", [&id], |r| r.get(0)).optional()?;
            if let Some(data) = existing {
                let job: Value = serde_json::from_str(&data)?;
                let same_plan = job["planned_queries"].as_array().map_or(planned.is_empty(), |a| *a == json!(planned).as_array().unwrap().clone());
                if job["question"] != question || job["budget_seconds"] != budget || job["notify"] != notify || !same_plan {
                    return Err(anyhow!("request_id_conflict"));
                }
                return Ok(Some(job));
            }
            let count: i64 = tx.query_row("SELECT COUNT(*) FROM jobs WHERE status IN ('queued','running')", [], |r| r.get(0))?;
            if count >= max as i64 { return Ok(None); }
            let t = now();
            let job = json!({"job_id":id,"question":question,"status":"queued","stage":"queued","created_at":t,"deadline_at":t+budget,"budget_seconds":budget,"started_at":null,"finished_at":null,"round":0,"cancel_requested":false,"stop_reason":null,"gaps":[question],"degraded":[],"notify":notify,"report":null,"in_flight_queries":[],"planned_queries":planned,"heartbeat_at":t});
            tx.execute("INSERT INTO jobs VALUES(?,?,?,?,?)", params![id, "queued", t, t+budget, job.to_string()])?;
            tx.commit()?;
            Ok(Some(job))
        })
    }
    pub fn get(&self, id: &str) -> Result<Value> {
        self.with(|db| Self::read(db, id))
    }
    pub fn active(&self) -> Result<Vec<Value>> {
        self.with(|db| {
            let mut s = db.prepare(
                "SELECT data FROM jobs WHERE status IN ('queued','running') ORDER BY created",
            )?;
            let rows = s.query_map([], |r| r.get::<_, String>(0))?;
            rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
        })
    }
    pub fn update(&self, id: &str, patch: Value) -> Result<()> {
        self.with(|db| {
            let mut j = Self::read(db, id)?;
            if !terminal(&j) {
                if let Some(p) = patch.as_object() {
                    j.as_object_mut().unwrap().extend(p.clone());
                }
                j["heartbeat_at"] = json!(now());
                Self::write(db, &j)?;
            }
            Ok(())
        })
    }
    pub fn degrade(&self, id: &str, reason: &str) -> Result<()> {
        self.with(|db| {
            let mut j = Self::read(db, id)?;
            if !terminal(&j) {
                let mut list = j["degraded"].as_array().cloned().unwrap_or_default();
                if !list.iter().any(|x| x == reason) {
                    list.push(json!(reason));
                    j["degraded"] = json!(list);
                    Self::write(db, &j)?;
                }
            }
            Ok(())
        })
    }
    pub fn recover(&self) -> Result<()> {
        self.with(|db| {
            let tx = db.transaction()?;
            let rows = {
                let mut s = tx.prepare("SELECT id,data FROM jobs WHERE status='running'")?;
                let x = s
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                x
            };
            for (_, raw) in rows {
                let mut j: Value = serde_json::from_str(&raw)?;
                j["status"] = json!("queued");
                j["stage"] = json!("recovered");
                j["in_flight_queries"] = json!([]);
                let mut d = j["degraded"].as_array().cloned().unwrap_or_default();
                if !d.contains(&json!("engine_restarted")) {
                    d.push(json!("engine_restarted"));
                }
                j["degraded"] = json!(d);
                Self::write(&tx, &j)?;
            }
            // Retrying a search is safe. Reserved URLs remain reserved: they are never downloaded twice.
            let rows = {
                let mut s = tx.prepare("SELECT job,normalized,data FROM queries")?;
                let x = s
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                x
            };
            for (job, key, raw) in rows {
                let mut q: Value = serde_json::from_str(&raw)?;
                if q["status"] == "in_flight" {
                    q["status"] = json!("accepted");
                    tx.execute(
                        "UPDATE queries SET data=? WHERE job=? AND normalized=?",
                        params![q.to_string(), job, key],
                    )?;
                }
            }
            let rows = {
                let mut s = tx.prepare("SELECT id,data FROM operations WHERE observed=0")?;
                let x = s
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                x
            };
            for (id, raw) in rows {
                let mut e: Value = serde_json::from_str(&raw)?;
                if e["status"] == "running" {
                    e["status"] = json!("interrupted");
                    e["accounting_status"] = json!("unknown");
                    tx.execute(
                        "UPDATE operations SET data=? WHERE id=?",
                        params![e.to_string(), id],
                    )?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }
    pub fn rows(&self, table: &str, id: &str) -> Result<Vec<Value>> {
        if !matches!(table, "sources" | "claims" | "queries") {
            return Err(anyhow!("invalid table"));
        }
        self.with(|db| {
            let mut s = db.prepare(&format!(
                "SELECT data FROM {table} WHERE job=? ORDER BY rowid"
            ))?;
            let rows = s
                .query_map([id], |r| r.get::<_, String>(0))?
                .map(|r| Ok(serde_json::from_str(&r?)?))
                .collect();
            rows
        })
    }
    pub fn query(&self, id: &str, text: &str) -> Result<bool> {
        self.with(|db| {
            if terminal(&Self::read(db, id)?) {
                return Ok(false);
            }
            let key = normalized(text);
            Ok(db.execute(
                "INSERT OR IGNORE INTO queries VALUES(?,?,?)",
                params![
                    id,
                    key,
                    json!({"text":text,"normalized":key,"status":"accepted"}).to_string()
                ],
            )? > 0)
        })
    }
    pub fn query_status(&self, id: &str, text: &str, status: &str) -> Result<()> {
        self.with(|db| {
            let key = normalized(text);
            let raw: Option<String> = db
                .query_row(
                    "SELECT data FROM queries WHERE job=? AND normalized=?",
                    params![id, key],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(raw) = raw {
                let mut q: Value = serde_json::from_str(&raw)?;
                q["status"] = json!(status);
                db.execute(
                    "UPDATE queries SET data=? WHERE job=? AND normalized=?",
                    params![q.to_string(), id, key],
                )?;
            }
            Ok(())
        })
    }
    pub fn reserve(&self, id: &str, c: &Value) -> Result<Option<Value>> {
        self.reserve_within(id, c, 150)
    }
    /// Reserves a source unless the job already holds `limit` of them.
    pub fn reserve_within(&self, id: &str, c: &Value, limit: usize) -> Result<Option<Value>> {
        let Some(key) = c["url"].as_str().and_then(canonical) else {
            return Ok(None);
        };
        self.with(|db|{if terminal(&Self::read(db,id)?){return Ok(None);}let n:i64=db.query_row("SELECT COUNT(*) FROM sources WHERE job=?",[id],|r|r.get(0))?;if n>=limit as i64{return Ok(None);}let mut source=json!({"source_id":format!("s{}",n+1),"url":c["url"],"canonical_url":key,"title":c["title"].as_str().unwrap_or("").chars().take(1000).collect::<String>(),"status":"reserved","text":"","truncated":false,"extracted":false,"evidence_text":c["evidence_text"].as_str().unwrap_or("").chars().take(4000).collect::<String>(),"evidence_kind":c["evidence_kind"],"evidence_url":c["evidence_url"]});source["media"]=json!(crate::extraction::normalize_media(c["media"].as_array().map(Vec::as_slice).unwrap_or(&[]), c["url"].as_str().unwrap(), source["source_id"].as_str().unwrap()));let changed=db.execute("INSERT OR IGNORE INTO sources VALUES(?,?,?,?)",params![id,key,source["source_id"].as_str(),source.to_string()])?;Ok((changed>0).then_some(source))})
    }
    pub fn source(&self, id: &str, sid: &str, patch: Value) -> Result<()> {
        self.with(|db| {
            if terminal(&Self::read(db, id)?) {
                return Ok(());
            }
            let raw: String = db.query_row(
                "SELECT data FROM sources WHERE job=? AND id=?",
                params![id, sid],
                |r| r.get(0),
            )?;
            let mut s: Value = serde_json::from_str(&raw)?;
            let mut media = s["media"].as_array().cloned().unwrap_or_default();
            media.extend(patch["media"].as_array().cloned().unwrap_or_default());
            if let Some(p) = patch.as_object() {
                s.as_object_mut().unwrap().extend(p.clone());
            }
            s["media"] = json!(crate::extraction::normalize_media(
                &media,
                s["url"].as_str().unwrap_or(""),
                sid
            ));
            if let Some(text) = patch["text"].as_str() {
                use sha2::{Digest, Sha256};
                s["content_hash"] = json!(hex::encode(Sha256::digest(text.as_bytes())));
            }
            db.execute(
                "UPDATE sources SET data=? WHERE job=? AND id=?",
                params![s.to_string(), id, sid],
            )?;
            Ok(())
        })
    }
    pub fn claim(&self, id: &str, mut claim: Value) -> Result<()> {
        self.with(|db| {
            if terminal(&Self::read(db, id)?) {
                return Ok(());
            }
            let n: i64 = db.query_row("SELECT COUNT(*) FROM claims WHERE job=?", [id], |r| {
                r.get(0)
            })?;
            if n >= 1000 {
                return Ok(());
            }
            let key = normalized(claim["text"].as_str().unwrap_or(""));
            claim["claim_id"] = json!(format!("c{}", n + 1));
            db.execute(
                "INSERT OR IGNORE INTO claims VALUES(?,?,?)",
                params![id, key, claim.to_string()],
            )?;
            Ok(())
        })
    }
    pub fn operation(&self, id: &str, kind: &str, mut e: Value) -> Result<()> {
        if e["accounting_status"].is_null() {
            e["accounting_status"] = json!(if matches!(
                e["status"].as_str(),
                Some("running" | "interrupted" | "network_error" | "timeout")
            ) {
                "unknown"
            } else {
                "known"
            });
        }
        self.with(|db|{db.execute("INSERT INTO operations(id,job,kind,data) VALUES(?,?,?,?) ON CONFLICT(id) DO UPDATE SET data=excluded.data WHERE operations.job=excluded.job AND operations.observed=0",params![e["operation_id"].as_str().ok_or_else(||anyhow!("missing operation id"))?,id,kind,e.to_string()])?;Ok(())})
    }
    pub fn usage(&self, id: &str) -> Result<Value> {
        self.with(|db| {
            let mut statement = db.prepare("SELECT data FROM operations WHERE job=?")?;
            let mut usage = json!({"providers":{},"usd":0,"cost":"free_only","unknown_operations":0});
            for raw in statement.query_map([id], |r| r.get::<_, String>(0))? {
                let event: Value = serde_json::from_str(&raw?)?;
                let name = event["name"].as_str().unwrap_or("unknown");
                if usage["providers"][name].is_null() {
                    usage["providers"][name] = json!({"calls":0});
                }
                usage["providers"][name]["calls"] = json!(usage["providers"][name]["calls"].as_u64().unwrap_or(0).saturating_add(1));
                if event["accounting_status"] == "unknown" {
                    usage["unknown_operations"] = json!(usage["unknown_operations"].as_u64().unwrap_or(0) + 1);
                }
            }
            Ok(usage)
        })
    }
    pub fn finish(&self, id: &str, status: &str, reason: &str, report: Value) -> Result<()> {
        self.with(|db| {
            let tx = db.transaction()?;
            let mut j = Self::read(&tx, id)?;
            if terminal(&j) {
                return Ok(());
            }
            if j["cancel_requested"] == true && status != "cancelled" {
                return Ok(());
            }
            tx.execute("UPDATE operations SET data=json_set(data,'$.status','interrupted','$.accounting_status','unknown') WHERE job=? AND json_extract(data,'$.status')='running'", [id])?;
            j["status"] = json!(status);
            j["stage"] = json!("finished");
            j["stop_reason"] = json!(reason);
            j["report"] = report;
            j["finished_at"] = json!(now());
            j["in_flight_queries"] = json!([]);
            Self::write(&tx, &j)?;
            if j["notify"] == true {
                tx.execute(
                    "INSERT OR IGNORE INTO outbox(job,status) VALUES(?,'pending')",
                    [id],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }
    pub fn notification_status(&self, id: &str) -> Result<String> {
        self.with(|db| {
            Ok(db
                .query_row("SELECT status FROM outbox WHERE job=?", [id], |r| r.get(0))
                .optional()?
                .unwrap_or_else(|| "not_requested".to_string()))
        })
    }
    pub fn notifications(&self) -> Result<Vec<Value>> {
        self.with(|db|{let mut s=db.prepare("SELECT job,attempts FROM outbox WHERE status='pending' AND next_attempt<=? ORDER BY next_attempt LIMIT 4")?;let x=s.query_map([now()],|r|Ok(json!({"job":r.get::<_,String>(0)?,"attempts":r.get::<_,u32>(1)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;Ok(x)})
    }
    pub fn notified(&self, id: &str, status: &str, message: Option<String>) -> Result<()> {
        self.with(|db|{db.execute("UPDATE outbox SET status=?,attempts=attempts+1,next_attempt=?+min(3600,(1 << min(attempts+1,11))),error=?,message_id=? WHERE job=?",params![status,now(),if matches!(status,"pending"|"failed"){"telegram_delivery_failed"}else{""},message,id])?;Ok(())})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reservation_limit_follows_the_configured_maximum() {
        let dir = tempfile::tempdir().unwrap();
        let store = JobStore::new(&dir.path().join("limit.sqlite3")).unwrap();
        let job = store.create("Limit?", 60., true, 3).unwrap().unwrap();
        let id = job["job_id"].as_str().unwrap();
        let url = |i: usize| json!({"url":format!("https://example.com/{i}")});
        for i in 0..151 {
            assert!(
                store.reserve_within(id, &url(i), 160).unwrap().is_some(),
                "{i}"
            );
        }
        assert!(store.reserve(id, &url(999)).unwrap().is_none());
        for i in 151..160 {
            assert!(
                store.reserve_within(id, &url(i), 160).unwrap().is_some(),
                "{i}"
            );
        }
        assert!(store.reserve_within(id, &url(1000), 160).unwrap().is_none());
    }
    #[test]
    fn media_survives_source_storage_and_report_with_authoritative_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let store = JobStore::new(&dir.path().join("media.sqlite3")).unwrap();
        let job = store.create("Evidence?", 60., true, 3).unwrap().unwrap();
        let id = job["job_id"].as_str().unwrap();
        let source = store.reserve(id, &json!({"url":"https://example.com/article", "title":"Article", "media":[
            {"kind":"image","url":"https://cdn.example.com/chart.jpg","source_id":"forged","source_url":"https://wrong.example/"},
            {"kind":"image","url":"http://127.0.0.1/private"}
        ]})).unwrap().unwrap();
        assert_eq!(source["media"][0]["source_id"], "s1");
        assert_eq!(
            source["media"][0]["source_url"],
            "https://example.com/article"
        );
        assert_eq!(source["media"].as_array().unwrap().len(), 1);
        let html = "<article><h1>Evidence</h1><p>Durable source evidence. Engineers record reservoir water levels throughout the year to measure changes in water supply. These observations support maintenance decisions and provide a reliable record of seasonal differences for local communities.</p><video src='/movie.mp4' poster='/poster.jpg'></video></article>";
        let (text, media) =
            crate::extraction::extract_with_media(html, "https://example.com/article").unwrap();
        store
            .source(id, "s1", json!({"status":"read","text":text,"media":media}))
            .unwrap();
        let sources = store.rows("sources", id).unwrap();
        assert_eq!(sources[0]["media"].as_array().unwrap().len(), 2);
        assert!(sources[0]["text"]
            .as_str()
            .unwrap()
            .contains("Durable source evidence"));
        let claims = vec![
            json!({"claim_id":"c1","source_id":"s1","text":"Evidence exists.","quote":"Durable source evidence"}),
        ];
        let report =
            crate::report::build_report(&job, &sources, &claims, "completed", "complete");
        assert_eq!(report["media"].as_array().unwrap().len(), 2);
        assert_eq!(report["citations"][0]["media"], sources[0]["media"]);
        assert_eq!(
            report["media"][1]["thumbnail_url"],
            "https://example.com/poster.jpg"
        );
    }
    #[test]
    fn recovery_preserves_evidence_queries_and_unknown_operations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.sqlite3");
        let store = JobStore::new(&path).unwrap();
        let job = store.create("Evidence?", 60., true, 3).unwrap().unwrap();
        let id = job["job_id"].as_str().unwrap();
        store.update(id, json!({"status":"running"})).unwrap();
        store.query(id, "A QUESTION").unwrap();
        store.query_status(id, "A QUESTION", "in_flight").unwrap();
        let source = store
            .reserve(
                id,
                &json!({"url":"https://example.com/doc?utm_source=test","title":"Evidence"}),
            )
            .unwrap()
            .unwrap();
        store
            .source(
                id,
                source["source_id"].as_str().unwrap(),
                json!({"status":"read","text":"Durable source evidence."}),
            )
            .unwrap();
        store
            .operation(
                id,
                "search",
                json!({"operation_id":"interrupted-op","name":"searxng","status":"running"}),
            )
            .unwrap();
        drop(store);
        let store = JobStore::new(&path).unwrap();
        store.recover().unwrap();
        assert_eq!(store.get(id).unwrap()["status"], "queued");
        assert_eq!(store.rows("queries", id).unwrap()[0]["status"], "accepted");
        assert_eq!(
            store.rows("sources", id).unwrap()[0]["text"],
            "Durable source evidence."
        );
        assert!(store
            .reserve(id, &json!({"url":"https://example.com/doc#fragment"}))
            .unwrap()
            .is_none());
        assert!(!store.query(id, "a   question").unwrap());
        assert_eq!(store.usage(id).unwrap()["unknown_operations"], 1);
    }
    #[test]
    fn terminal_and_outbox_are_atomic_durable_and_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.sqlite3");
        let store = JobStore::new(&path).unwrap();
        let job = store.create("Question", 30., true, 1).unwrap().unwrap();
        let id = job["job_id"].as_str().unwrap();
        assert!(store.create("Full queue", 30., true, 1).unwrap().is_none());
        store
            .finish(
                id,
                "partial",
                "time_limit",
                json!({"report":"Full report\n"}),
            )
            .unwrap();
        store
            .finish(id, "done", "complete", json!({"report":"Overwrite"}))
            .unwrap();
        drop(store);
        let store = JobStore::new(&path).unwrap();
        assert_eq!(store.get(id).unwrap()["report"]["report"], "Full report\n");
        assert_eq!(store.notifications().unwrap().len(), 1);
        store.notified(id, "pending", None).unwrap();
        assert!(store.notifications().unwrap().is_empty());
        store.notified(id, "sent", Some("42".into())).unwrap();
        assert_eq!(store.notification_status(id).unwrap(), "sent");
    }
    #[test]
    fn cancellation_wins_terminal_race() {
        let dir = tempfile::tempdir().unwrap();
        let store = JobStore::new(&dir.path().join("jobs.sqlite3")).unwrap();
        let job = store.create("q", 30., false, 1).unwrap().unwrap();
        let id = job["job_id"].as_str().unwrap();
        store.update(id, json!({"cancel_requested":true})).unwrap();
        store.finish(id, "done", "complete", json!({})).unwrap();
        assert_eq!(store.get(id).unwrap()["status"], "queued");
        store
            .finish(id, "cancelled", "cancelled", json!({}))
            .unwrap();
        assert_eq!(store.get(id).unwrap()["status"], "cancelled");
    }
    #[test]
    fn oversize_source_urls_are_not_reserved() {
        let dir = tempfile::tempdir().unwrap();
        let store = JobStore::new(&dir.path().join("jobs.sqlite3")).unwrap();
        let job = store.create("q", 30., false, 1).unwrap().unwrap();
        let id = job["job_id"].as_str().unwrap();
        let url = format!("https://example.com/{}", "a".repeat(8192));
        assert!(store.reserve(id, &json!({"url":url})).unwrap().is_none());
        let encoded = format!("https://example.com/{}", "ñ".repeat(2000));
        assert!(store
            .reserve(id, &json!({"url":encoded}))
            .unwrap()
            .is_none());
        assert!(store.rows("sources", id).unwrap().is_empty());
    }
}
