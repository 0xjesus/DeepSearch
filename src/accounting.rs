use chrono::{Datelike, Utc};
use serde_json::{json, Map, Value};
pub const MAX_NUM: u64 = 1_000_000_000_000_000;
pub fn month() -> String {
    Utc::now().format("%Y-%m").to_string()
}
pub fn object(v: &mut Value) -> &mut Map<String, Value> {
    if !v.is_object() {
        *v = json!({});
    }
    v.as_object_mut().unwrap()
}
pub fn child<'a>(v: &'a mut Value, k: &str) -> &'a mut Value {
    let a = object(v).entry(k).or_insert_with(|| json!({}));
    object(a);
    a
}
pub fn count(v: &Value) -> u64 {
    v.as_u64()
        .or_else(|| {
            v.as_f64()
                .filter(|x| *x >= 0.0 && *x <= MAX_NUM as f64 && x.fract() == 0.0)
                .map(|x| x as u64)
        })
        .filter(|x| *x <= MAX_NUM)
        .unwrap_or(0)
}
fn month_index(s: &str) -> Option<i64> {
    let d = chrono::NaiveDate::parse_from_str(&format!("{s}-01"), "%Y-%m-%d").ok()?;
    if s.len() != 7 {
        return None;
    }
    Some(d.year() as i64 * 12 + d.month0() as i64)
}
pub fn record(state: &mut Value, name: &str, units: u64, month: &str) {
    let now = month_index(month).unwrap_or(0);
    let newest = ["months", "notified"]
        .iter()
        .flat_map(|k| state[*k].as_object().into_iter().flat_map(|m| m.keys()))
        .filter_map(|s| month_index(s))
        .max();
    let reference = newest.map(|n| now.min(n + 1)).unwrap_or(now);
    for k in ["months", "notified"] {
        object(child(state, k))
            .retain(|m, _| month_index(m).map(|i| i >= reference - 2).unwrap_or(false));
    }
    let row = child(child(child(state, "months"), month), name);
    let n = count(&row["units"]);
    let usd = row["usd"]
        .as_f64()
        .filter(|v| *v >= 0.0 && *v <= MAX_NUM as f64)
        .unwrap_or(0.0);
    *row = json!({"units":n.saturating_add(units).min(MAX_NUM),"usd":usd});
}
pub fn usage(state: &Value, month: &str) -> Value {
    let mut out = Map::new();
    if let Some(m) = state["months"][month].as_object() {
        for (n, r) in m {
            if r.is_object() {
                out.insert(n.clone(),json!({"units":count(&r["units"]),"usd":r["usd"].as_f64().filter(|v|*v>=0.0&&*v<=MAX_NUM as f64).unwrap_or(0.0)}));
            }
        }
    }
    Value::Object(out)
}
pub fn exhausted(state: &Value, name: &str, month: &str) -> bool {
    state["notified"][month][name]
        .as_array()
        .is_some_and(|a| a.iter().any(|v| v == "exhausted"))
}
fn mark(state: &mut Value, name: &str, month: &str, levels: &[&str]) {
    let map = child(child(state, "notified"), month);
    let a = object(map).entry(name).or_insert_with(|| json!([]));
    if !a.is_array() {
        *a = json!([]);
    }
    let a = a.as_array_mut().unwrap();
    for l in levels {
        if !a.iter().any(|v| v == l) {
            a.push(json!(l));
        }
    }
}
pub fn evaluate(
    state: &mut Value,
    name: &str,
    limit: &Value,
    thresholds: &Value,
    month: &str,
) -> Option<Value> {
    let limit = limit
        .as_f64()
        .filter(|v| *v >= 1.0 && *v <= MAX_NUM as f64)?;
    let used = count(&state["months"][month][name]["units"]);
    let ratio = used as f64 / limit;
    let reached = ["warn", "urgent"].into_iter().rfind(|l| {
        thresholds[*l]
            .as_f64()
            .is_some_and(|v| v >= 0.0 && v <= MAX_NUM as f64 && ratio >= v)
    })?;
    if state["notified"][month][name]
        .as_array()
        .is_some_and(|a| a.iter().any(|v| v == reached))
    {
        return None;
    }
    mark(
        state,
        name,
        month,
        if reached == "urgent" {
            &["warn", "urgent"]
        } else {
            &["warn"]
        },
    );
    Some(json!({"level":reached,"used":used,"limit":limit,"pct":(ratio*1000.0).round()/10.0}))
}
pub fn alert_state(status: &str) -> Option<&'static str> {
    match status {
        // Partial results still answer; alerting on them only produced
        // degraded/recovered flaps whenever one SearXNG engine timed out.
        "ok" | "empty" | "degraded" => Some("ok"),
        "not_configured" | "disabled" => None,
        "auth_failed" => Some("llave_muerta"),
        "no_credit" => Some("sin_creditos"),
        "rate_limited" => Some("limitado"),
        "http_error" | "network_error" | "malformed" => Some("caido"),
        _ => None,
    }
}
pub fn transition(
    state: &mut Value,
    name: &str,
    status: &str,
    detail: &str,
    now: f64,
    month: &str,
) -> Option<String> {
    let next = alert_state(status)?;
    if next == "sin_creditos" && crate::providers::NAMES.contains(&name) {
        mark(state, name, month, &["exhausted"]);
    }
    let row = child(child(state, "providers"), name);
    // Search sources time out, hit CAPTCHAs or rate limits on their own and
    // recover without anyone acting, so their outages never alert; health
    // still shows them. Only the engine itself ("motor") alerts when down,
    // and only after two consecutive failed checks.
    let transient = |s: &str| matches!(s, "caido" | "limitado");
    let silent = name != "motor" && transient(next);
    let confirmed = !transient(next) || row["current"] == next;
    let mut emitted = row["emitted"].as_str().unwrap_or("ok").to_owned();
    if name != "motor" && next == "ok" && transient(&emitted) {
        // Settle outages alerted before this rule without a "Recuperado".
        emitted = "ok".to_owned();
    }
    let emitted_at = row["emitted_at"].as_f64().unwrap_or(0.0);
    row["current"] = json!(next);
    row["detail"] = json!(crate::providers::trim(detail, 160));
    row["emitted"] = json!(emitted);
    row["emitted_at"] = json!(emitted_at);
    if silent || !confirmed || next == emitted || (-5.0..900.0).contains(&(now - emitted_at)) {
        return None;
    }
    row["emitted"] = json!(next);
    row["emitted_at"] = json!(now);
    Some(match next {
        "ok" => format!("DeepSearch · {name}\nRecuperado."),
        "llave_muerta" => format!("DeepSearch · {name}\nLlave rechazada. {detail}"),
        "sin_creditos" => format!("DeepSearch · {name}\nSin crédito. {detail}"),
        "limitado" => format!("DeepSearch · {name}\nLímite de solicitudes del proveedor. {detail}"),
        _ => format!("DeepSearch · {name}\nNo responde. {detail}"),
    })
}
pub fn dropped(state: &mut Value, n: u64) {
    let d = count(&state["pending_dropped"]);
    state["pending_dropped"] = json!(d.saturating_add(n).min(MAX_NUM));
}
pub fn queue(state: &mut Value, message: &str, now: f64) {
    if !state.get("pending").is_some_and(Value::is_array) {
        if state.get("pending").is_some() {
            dropped(state, 1);
        }
        state["pending"] = json!([]);
    }
    state["pending"].as_array_mut().unwrap().push(json!({"id":uuid::Uuid::new_v4().to_string(),"message":crate::providers::trim(message,1000),"queued_at":now,"error":"pendiente de entrega"}));
    let n = state["pending"]
        .as_array()
        .unwrap()
        .len()
        .saturating_sub(50);
    if n > 0 {
        state["pending"].as_array_mut().unwrap().drain(..n);
        dropped(state, n as u64);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_outages_and_rate_limits_never_alert() {
        let mut s = json!({});
        for (i, status) in [
            "rate_limited",
            "rate_limited",
            "network_error",
            "network_error",
            "ok",
        ]
        .iter()
        .enumerate()
        {
            let t = 10000.0 + 1000.0 * i as f64;
            assert!(transition(&mut s, "searxng", status, "CAPTCHA", t, "2026-10").is_none());
            if i == 1 {
                assert_eq!(s["providers"]["searxng"]["current"], "limitado");
            }
        }
        assert_eq!(s["providers"]["searxng"]["emitted"], "ok");
    }
    #[test]
    fn source_outage_alerted_before_the_rule_settles_without_recovery() {
        let mut s = json!({"providers":{"internetarchive":{"current":"ok","emitted":"caido","emitted_at":1.0}}});
        assert!(transition(&mut s, "internetarchive", "ok", "", 5000.0, "2026-10").is_none());
        assert_eq!(s["providers"]["internetarchive"]["emitted"], "ok");
    }
    #[test]
    fn engine_rate_limit_alert_is_distinct_from_outage() {
        let mut s = json!({});
        assert!(transition(
            &mut s,
            "motor",
            "rate_limited",
            "HTTP 429",
            10000.0,
            "2026-10"
        )
        .is_none());
        let message = transition(
            &mut s,
            "motor",
            "rate_limited",
            "HTTP 429",
            10060.0,
            "2026-10",
        )
        .unwrap();
        assert!(message.contains("Límite de solicitudes"));
        assert!(!message.contains("No responde"));
    }
    #[test]
    fn thresholds_jump_to_urgent_once() {
        let mut state = json!({});
        record(&mut state, "github", 99, "2026-10");
        let t = json!({"warn":0.8,"urgent":0.95});
        assert_eq!(
            evaluate(&mut state, "github", &json!(100), &t, "2026-10").unwrap()["level"],
            "urgent"
        );
        assert!(evaluate(&mut state, "github", &json!(100), &t, "2026-10").is_none());
        assert_eq!(
            state["notified"]["2026-10"]["github"],
            json!(["warn", "urgent"])
        );
    }
    #[test]
    fn retention_preserves_clock_reversal() {
        let mut s = json!({});
        record(&mut s, "crossref", 1, "2026-11");
        record(&mut s, "crossref", 1, "2026-10");
        assert_eq!(s["months"]["2026-11"]["crossref"]["units"], 1);
    }
    #[test]
    fn cooldown_suppresses_flaps_then_reports_the_settled_state() {
        let mut s = json!({});
        assert!(transition(&mut s, "github", "auth_failed", "bad", 1000.0, "2026-10").is_some());
        assert!(transition(&mut s, "github", "ok", "", 1100.0, "2026-10").is_none());
        assert_eq!(s["providers"]["github"]["current"], "ok");
        assert!(transition(&mut s, "github", "ok", "", 2000.0, "2026-10").is_some());
    }
    #[test]
    fn partial_results_never_alert_or_flap() {
        let mut s = json!({});
        for (i, status) in ["ok", "degraded", "ok", "degraded"].iter().enumerate() {
            let t = 1000.0 + 1000.0 * i as f64;
            assert!(
                transition(&mut s, "searxng", status, "seznam timeout", t, "2026-10").is_none()
            );
        }
        assert_eq!(s["providers"]["searxng"]["current"], "ok");
    }
    #[test]
    fn a_single_outage_blip_sends_neither_alert_nor_recovery() {
        let mut s = json!({});
        assert!(transition(
            &mut s,
            "motor",
            "network_error",
            "timeout",
            1000.0,
            "2026-10"
        )
        .is_none());
        assert!(transition(&mut s, "motor", "ok", "", 2000.0, "2026-10").is_none());
        assert!(transition(&mut s, "motor", "ok", "", 4000.0, "2026-10").is_none());
        assert!(transition(
            &mut s,
            "motor",
            "network_error",
            "timeout",
            5000.0,
            "2026-10"
        )
        .is_none());
        assert!(transition(
            &mut s,
            "motor",
            "network_error",
            "timeout",
            5100.0,
            "2026-10"
        )
        .unwrap()
        .contains("No responde"));
    }
    #[test]
    fn queue_cap_preserves_newest_and_counts_loss() {
        let mut s = json!({});
        for n in 0..55 {
            queue(&mut s, &n.to_string(), 1.0);
        }
        assert_eq!(s["pending"].as_array().unwrap().len(), 50);
        assert_eq!(s["pending"][0]["message"], "5");
        assert_eq!(s["pending_dropped"], 5);
    }
}
