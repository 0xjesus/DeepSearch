use crate::net;
use anyhow::Result;
use reqwest::{Client, Method};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{Mutex, Semaphore},
};

pub fn tools() -> Value {
    let job = json!({"job_id":{"type":"string","minLength":1,"description":"job_id devuelto por research_start."}});
    let specs = [
        (
            "search",
            "Búsqueda web gratuita (SearXNG propio, catálogos públicos y respaldos MWMBL/Wiby). Devuelve resultados deduplicados y el estado de cada proveedor: ok, empty, degraded o unavailable.",
            json!({
                "query":{"type":"string","minLength":1,"description":"Consulta concreta con nombres propios, fechas y tipo de fuente. Admite site:dominio y -site:dominio."},
                "mode":{"enum":["web","deep","news","github"],"description":"web: dato puntual o fuente oficial (predeterminado). deep: añade catálogos científicos, de referencia y técnicos según el tema. news: actualidad. github: repositorios."},
                "limit":{"type":"integer","minimum":1,"maximum":50,"description":"Resultados máximos; 20 por defecto."},
                "site":{"type":"string","description":"Restringe a un dominio, por ejemplo docs.rs."},
                "lang":{"type":"string","description":"Idioma preferido como código BCP 47, por ejemplo es o en-US. No está garantizado en todos los motores."},
                "freshness":{"enum":["day","week","month","year"],"description":"Antigüedad máxima. Desactiva los respaldos MWMBL/Wiby y los catálogos, que no filtran por fecha."}
            }),
            vec!["query"],
        ),
        (
            "fetch",
            "Lee una página HTTP/HTTPS pública y devuelve su texto principal (HTML, texto, Markdown o JSON) sin ejecutar JavaScript. No lee PDF, páginas con muro de pago ni redes internas.",
            json!({
                "url":{"type":"string","description":"URL http o https."},
                "max_chars":{"type":"integer","minimum":500,"maximum":50000,"description":"Caracteres máximos devueltos; 12000 por defecto. truncated indica si se recortó."}
            }),
            vec!["url"],
        ),
        (
            "health",
            "Salud del motor, estado y consumo de cada proveedor gratuito, alertas pendientes y cola de investigación.",
            json!({}),
            vec![],
        ),
        (
            "research_start",
            "Inicia una investigación asíncrona de hasta veinte minutos. El motor no usa modelos: ejecuta las consultas, lee las fuentes y guarda extractos literales verificados con su cita. La síntesis la redacta quien llama, a partir de research_result.",
            json!({
                "question":{"type":"string","minLength":1,"description":"Pregunta breve; aparece como título del dossier."},
                "queries":{"type":"array","items":{"type":"string","minLength":1,"maxLength":180},"maxItems":24,"description":"Consultas de búsqueda ya planeadas, cortas y concretas, de seis en seis por ronda. Recomendado: sin ellas el motor deriva consultas de palabras clave de la pregunta."},
                "max_minutes":{"type":"number","exclusiveMinimum":0,"maximum":20,"description":"Duración máxima, incluida la cola."},
                "notify":{"type":"boolean","description":"Envía el dossier al chat de Telegram configurado en el motor al terminar (solo si se pide)."}
            }),
            vec!["question"],
        ),
        (
            "research_status",
            "Etapa, ronda, fuentes leídas, consultas en curso y tiempo restante de una investigación.",
            job.clone(),
            vec!["job_id"],
        ),
        (
            "research_result",
            "Dossier Markdown de extractos literales con citas, fuentes, cobertura, preguntas pendientes y motivo de cierre. available es false mientras el trabajo sigue.",
            job.clone(),
            vec!["job_id"],
        ),
        (
            "research_cancel",
            "Cancela una investigación conservando la evidencia reunida.",
            job,
            vec!["job_id"],
        ),
    ];
    Value::Array(specs.into_iter().map(|(name,description,properties,required)|json!({"name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required}})).collect())
}
fn invalid(detail: &str) -> Value {
    json!({"status":"invalid","detail":detail})
}
pub fn validate(name: &str, args: &Value) -> Option<Value> {
    if !args.is_object() {
        return Some(invalid("arguments debe ser objeto"));
    }
    let text = |key: &str| args[key].as_str().is_some_and(|s| !s.trim().is_empty());
    match name {
        "search" => {
            if !text("query") {
                return Some(invalid("query obligatorio"));
            }
            if let Some(v) = args.get("mode") {
                if !v
                    .as_str()
                    .is_some_and(|s| ["web", "deep", "news", "github"].contains(&s))
                {
                    return Some(invalid("mode inválido"));
                }
            }
            if let Some(v) = args.get("limit") {
                if !v.as_u64().is_some_and(|n| (1..=50).contains(&n)) {
                    return Some(invalid("limit debe estar entre1y50"));
                }
            }
            if let Some(v) = args.get("freshness") {
                if !v
                    .as_str()
                    .is_some_and(|s| ["day", "week", "month", "year"].contains(&s))
                {
                    return Some(invalid("freshness inválido"));
                }
            }
            for key in ["site", "lang"] {
                if args.get(key).is_some_and(|v| !v.is_string()) {
                    return Some(invalid("site y lang deben ser texto"));
                }
            }
        }
        "fetch" => {
            if !args["url"].as_str().is_some_and(navigable) {
                return Some(json!({"status":"rejected","detail":"solo URLs HTTP/HTTPS"}));
            }
            if args
                .get("max_chars")
                .is_some_and(|v| !v.as_u64().is_some_and(|n| (500..=50000).contains(&n)))
            {
                return Some(invalid("max_chars fuera de rango"));
            }
        }
        "research_start" => {
            if !text("question") {
                return Some(invalid("question obligatoria"));
            }
            if args
                .get("max_minutes")
                .is_some_and(|v| !v.as_f64().is_some_and(|n| n > 0.0 && n <= 20.0))
            {
                return Some(invalid("max_minutes debe ser positivo y hasta 20"));
            }
            if args.get("notify").is_some_and(|v| !v.is_boolean()) {
                return Some(invalid("notify debe ser booleano"));
            }
            if args.get("queries").is_some_and(|v| {
                !v.as_array().is_some_and(|a| {
                    a.len() <= 24
                        && a.iter().all(|q| {
                            q.as_str().is_some_and(|q| {
                                !q.trim().is_empty() && q.chars().count() <= 180
                            })
                        })
                })
            }) {
                return Some(invalid(
                    "queries debe ser una lista de hasta 24 consultas de 1 a 180 caracteres",
                ));
            }
        }
        "research_status" | "research_result" | "research_cancel" => {
            if !text("job_id") {
                return Some(invalid("job_id obligatorio"));
            }
        }
        "health" => {}
        _ => return Some(invalid("herramienta desconocida")),
    }
    None
}
/// The engine answered from backup sources because its own SearXNG did not
/// respond at all. Blocks and CAPTCHAs carry engine failures instead, and a
/// replica on the same home IP would hit them too.
fn own_searx_down(v: &Value) -> bool {
    v["fallback_used"] == true
        && v["providers"].as_array().is_some_and(|ps| {
            ps.iter().any(|p| {
                p["name"] == "searxng"
                    && p["status"] == "network_error"
                    && p["engine_failures"]
                        .as_array()
                        .is_none_or(|f| f.is_empty())
            })
        })
}
fn navigable(s: &str) -> bool {
    url::Url::parse(s)
        .is_ok_and(|u| ["http", "https"].contains(&u.scheme()) && u.host_str().is_some())
}
type Reply = Result<(u16, Value), String>;
#[derive(Clone)]
pub struct Remote {
    config: Arc<Value>,
    client: Client,
}
impl Remote {
    pub fn new(config: Value) -> Result<Self> {
        Ok(Self {
            config: Arc::new(config),
            client: net::client()?,
        })
    }
    pub async fn call(&self, name: &str, args: Value) -> Value {
        if let Some(v) = validate(name, &args) {
            return v;
        }
        let path = match name {
            "health" => "/health",
            "search" => "/search",
            "fetch" => "/fetch",
            "research_start" => "/research/start",
            "research_status" => "/research/status",
            "research_result" => "/research/result",
            "research_cancel" => "/research/cancel",
            _ => return invalid("herramienta desconocida"),
        };
        let headers = [(
            "Authorization".into(),
            format!(
                "Bearer {}",
                self.config["token"].as_str().unwrap_or_default()
            ),
        )];
        // Engines in order: the primary first, then replicas. A replica is
        // asked only when the one before it is unreachable, does not know the
        // research job, could not search at all, or answered from backups
        // because its own SearXNG is down.
        let bases = self.bases();
        let job_call = name.starts_with("research_") && name != "research_start";
        let mut result = Err("no engine configured".to_string());
        // A backup-only answer, returned if no replica does better.
        let mut kept: Option<(usize, Reply)> = None;
        for (i, base) in bases.iter().enumerate() {
            result = net::request_bounded(
                &self.client,
                if name == "health" {
                    Method::GET
                } else {
                    Method::POST
                },
                &format!("{base}{path}"),
                &headers,
                if name == "health" {
                    None
                } else {
                    Some(args.clone())
                },
                (
                    Duration::from_secs(65),
                    if name == "research_result" {
                        net::MAX_RESEARCH_RESPONSE_BYTES
                    } else {
                        net::MAX_RESPONSE_BYTES
                    },
                ),
            )
            .await;
            // Tailscale Serve answers 502 while the engine behind it is down,
            // so a 5xx counts as an outage too.
            let try_next = match &result {
                Err(error) => error != "response_too_large",
                Ok((code, _)) if *code >= 500 => true,
                Ok((404, _)) => job_call,
                Ok((code, value)) => {
                    name == "search"
                        && (200..300).contains(code)
                        && (value["status"] == "unavailable" || own_searx_down(value))
                }
            };
            if try_next && i + 1 < bases.len() {
                if kept.is_none()
                    && matches!(&result, Ok((_, v)) if own_searx_down(v) && v["status"] != "unavailable")
                {
                    kept = Some((i, result.clone()));
                }
                continue;
            }
            let good = matches!(&result, Ok((c, v)) if (200..300).contains(c)
                && v["status"] != "unavailable" && !own_searx_down(v));
            let mut chosen = i;
            if !good {
                if let Some((at, saved)) = kept.take() {
                    chosen = at;
                    result = saved;
                }
            }
            if chosen > 0 {
                if let Ok((_, Value::Object(map))) = &mut result {
                    map.insert("engine_replica".into(), json!(chosen));
                }
            }
            break;
        }
        match result {
            Ok((code, value)) if (200..300).contains(&code) && value.is_object() => value,
            Ok((code, _)) => {
                json!({"status":"unavailable","detail":format!("respuesta del motor inválida (HTTP {code})")})
            }
            Err(error) if error == "response_too_large" => {
                json!({"status":"unavailable","detail":"respuesta del motor demasiado grande"})
            }
            Err(_) => {
                if name == "search" {
                    self.fallback(args).await
                } else {
                    json!({"status":"unavailable","engine_unavailable":true,"detail":"herramienta requiere el motor remoto"})
                }
            }
        }
    }
    fn bases(&self) -> Vec<String> {
        let listed: Vec<String> = self.config["base_urls"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        if !listed.is_empty() {
            return listed;
        }
        vec![self.config["base_url"]
            .as_str()
            .unwrap_or_default()
            .to_owned()]
    }
    async fn fallback(&self, args: Value) -> Value {
        let query = format!(
            "{}{}",
            args["query"].as_str().unwrap_or_default().trim(),
            args["site"]
                .as_str()
                .map(|s| format!(" site:{s}"))
                .unwrap_or_default()
        );
        let limit = args["limit"].as_u64().unwrap_or(20) as usize;
        let searx = async {
            let Some(base) = self.config["searxng_url"].as_str() else {
                return (None, Vec::new());
            };
            let Ok(mut u) = url::Url::parse(&format!("{}/search", base.trim_end_matches('/')))
            else {
                return (None, Vec::new());
            };
            u.query_pairs_mut()
                .append_pair("q", &query)
                .append_pair("format", "json");
            if args["mode"] == "news" {
                u.query_pairs_mut().append_pair("categories", "news");
            }
            if let Some(lang) = args["lang"].as_str() {
                u.query_pairs_mut().append_pair("language", lang);
            }
            fallback_part(
                "searxng",
                net::request(
                    &self.client,
                    Method::GET,
                    u.as_str(),
                    &[],
                    None,
                    Duration::from_secs(8),
                )
                .await,
            )
        };
        let (provider, results) = searx.await;
        let providers: Vec<_> = provider.into_iter().collect();
        let mut rows = Vec::new();
        let mut seen = HashSet::new();
        let sites = crate::providers::SiteFilter::new(&query, args["site"].as_str());
        for r in results {
            let raw = r["url"].as_str().unwrap_or_default();
            let Some(key) = crate::providers::canonical_url(raw) else {
                continue;
            };
            if sites.allows(raw) && seen.insert(key) && rows.len() < limit {
                rows.push(r);
            }
        }
        let healthy = providers
            .iter()
            .any(|p| p["status"] == "ok" || p["status"] == "empty" || p["status"] == "degraded");
        json!({"status":if !rows.is_empty(){"degraded"}else if healthy{"empty"}else{"unavailable"},"engine_unavailable":true,"results":rows,"providers":providers,"detail":"Respaldo reducido SearXNG; modos avanzados aproximados con búsqueda literal. Sin contabilidad ni alertas."})
    }
}
fn fallback_part(
    name: &str,
    response: Result<(u16, Value), String>,
) -> (Option<Value>, Vec<Value>) {
    let failures = match &response {
        Ok((200, value)) if name == "searxng" => crate::providers::searxng_failures(value),
        _ => Vec::new(),
    };
    let rows = match response {
        Ok((200, v)) => crate::providers::normalize(name, &v).ok(),
        _ => None,
    };
    let Some(rows) = rows else {
        return (Some(json!({"name":name,"status":"error"})), vec![]);
    };
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|v| v["url"].as_str().is_some_and(navigable))
        .collect();
    (
        Some(
            json!({"name":name,"status":if !failures.is_empty(){if rows.is_empty(){"network_error"}else{"degraded"}}else if rows.is_empty(){"empty"}else{"ok"},"engine_failures":failures}),
        ),
        rows,
    )
}
type Writer = tokio::sync::mpsc::Sender<Value>;
async fn send(writer: &Writer, value: Value) {
    let _ = writer.send(value).await;
}
async fn write_frames(mut frames: tokio::sync::mpsc::Receiver<Value>) {
    let mut output = tokio::io::stdout();
    while let Some(frame) = frames.recv().await {
        let Ok(mut bytes) = serde_json::to_vec(&frame) else {
            continue;
        };
        bytes.push(b'\n');
        if output.write_all(&bytes).await.is_err() || output.flush().await.is_err() {
            break;
        }
    }
}
fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
pub async fn run(config: Value) -> Result<()> {
    let client = Remote::new(config)?;
    let (writer, frames) = tokio::sync::mpsc::channel(1);
    let writer_task = tokio::spawn(write_frames(frames));
    let active: Arc<Mutex<HashMap<String, tokio::task::AbortHandle>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let permits = Arc::new(Semaphore::new(16));
    let mut input = BufReader::new(tokio::io::stdin());
    loop {
        let mut bytes = Vec::new();
        let n = (&mut input)
            .take(65537)
            .read_until(b'\n', &mut bytes)
            .await?;
        if n == 0 {
            break;
        }
        if n > 65536 {
            send(&writer, rpc_error(Value::Null, -32700, "message too large")).await;
            break;
        }
        let request: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => {
                send(&writer, rpc_error(Value::Null, -32700, "invalid JSON")).await;
                continue;
            }
        };
        let method = request["method"].as_str().unwrap_or_default();
        let id = request.get("id").cloned();
        if method == "notifications/cancelled" {
            let key = request["params"]["requestId"].to_string();
            if let Some(handle) = active.lock().await.remove(&key) {
                handle.abort();
            }
            continue;
        }
        let Some(id) = id else {
            continue;
        };
        let result = match method {
            "initialize" => {
                let requested = request["params"]["protocolVersion"]
                    .as_str()
                    .unwrap_or_default();
                let version = if ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"]
                    .contains(&requested)
                {
                    requested
                } else {
                    "2025-06-18"
                };
                Some(
                    json!({"protocolVersion":version,"capabilities":{"tools":{"listChanged":false}},"serverInfo":{"name":"deepsearch","version":env!("CARGO_PKG_VERSION")}}),
                )
            }
            "ping" => Some(json!({})),
            "tools/list" => Some(json!({"tools":tools()})),
            "tools/call" => {
                let name = request["params"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let args = request["params"]
                    .get("arguments")
                    .cloned()
                    .unwrap_or(json!({}));
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    send(
                        &writer,
                        rpc_error(id, -32000, "too many concurrent requests"),
                    )
                    .await;
                    continue;
                };
                let key = id.to_string();
                if active.lock().await.contains_key(&key) {
                    send(&writer, rpc_error(id, -32600, "duplicate request id")).await;
                    continue;
                }
                let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
                let client = client.clone();
                let out = writer.clone();
                let pending = active.clone();
                let finished_key = key.clone();
                let response_id = id.clone();
                let task = tokio::spawn(async move {
                    let _permit = permit;
                    let _ = start_rx.await;
                    let v = client.call(&name, args).await;
                    let is_error = matches!(
                        v["status"].as_str(),
                        Some("invalid" | "rejected" | "unavailable" | "not_found")
                    );
                    let text = serde_json::to_string_pretty(&v).unwrap_or_default();
                    send(&out,json!({"jsonrpc":"2.0","id":response_id,"result":{"content":[{"type":"text","text":text}],"structuredContent":v,"isError":is_error}})).await;
                    pending.lock().await.remove(&finished_key);
                });
                active.lock().await.insert(key, task.abort_handle());
                let _ = start_tx.send(());
                None
            }
            _ => {
                send(&writer, rpc_error(id.clone(), -32601, "method not found")).await;
                None
            }
        };
        if let Some(result) = result {
            send(&writer, json!({"jsonrpc":"2.0","id":id,"result":result})).await;
        }
    }
    for (_, task) in active.lock().await.drain() {
        task.abort();
    }
    drop(writer);
    let _ = writer_task.await;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fallback_reports_searx_engine_failures_and_partial_results() {
        let (provider, rows) = fallback_part(
            "searxng",
            Ok((
                200,
                json!({"results":[],"unresponsive_engines":[["google","blocked"]]}),
            )),
        );
        assert_eq!(provider.unwrap()["status"], "network_error");
        assert!(rows.is_empty());
        let (provider, rows) = fallback_part(
            "searxng",
            Ok((
                200,
                json!({"results":[{"url":"https://example.com/a","title":"source"}],"unresponsive_engines":[["google","blocked"]]}),
            )),
        );
        assert_eq!(provider.unwrap()["status"], "degraded");
        assert_eq!(rows.len(), 1);
    }
    #[tokio::test]
    async fn regression_fallback_also_enforces_site_before_limit() {
        use axum::{routing::get, Json, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route("/search", get(|| async {
            Json(json!({"results":[{"url":"https://other.test/a"},{"url":"https://example.com/a?utm_source=x"},{"url":"https://example.com/a"}]}))
        }));
        let srv = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Remote::new(json!({"searxng_url":base})).unwrap();
        let r = client
            .fallback(json!({"query":"q","site":"example.com","limit":1}))
            .await;
        assert_eq!(r["results"][0]["url"], "https://example.com/a?utm_source=x");
        let r = client
            .fallback(json!({"query":"q site:example.com","limit":5}))
            .await;
        assert_eq!(r["results"].as_array().unwrap().len(), 1);
        srv.abort();
    }
    #[test]
    fn seven_tools_and_no_local_model_tools() {
        assert_eq!(tools().as_array().unwrap().len(), 7);
        assert!(validate("search", &json!({"query":"q","mode":"similar"})).is_some());
        assert!(validate("research_start", &json!({"question":"q","queries":["a","b"]})).is_none());
        for bad in [json!("a"), json!([""]), json!(["x".repeat(181)]), json!(vec!["q"; 25])] {
            assert!(validate("research_start", &json!({"question":"q","queries":bad})).is_some(), "{bad}");
        }
        assert!(validate("search", &json!({"query":"q","limit":50})).is_none());
        assert!(validate("search", &json!({"query":"q","limit":51})).is_some());
        assert!(validate("fetch", &json!({"url":"file:///etc/passwd"})).is_some());
        assert!(validate("research_start", &json!({"question":"q","max_minutes":21})).is_some());
    }
    #[tokio::test]
    async fn complete_large_report_is_retrievable_but_fetch_keeps_small_ceiling() {
        use axum::{routing::post, Json, Router};
        let body = json!({"status":"done","available":true,"report":"e".repeat(3 * 1024 * 1024)});
        let route = post(move || {
            let body = body.clone();
            async move { Json(body) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/research/result", route.clone())
                    .route("/fetch", route),
            )
            .await
            .unwrap()
        });
        let client =
            Remote::new(json!({"base_url":format!("http://{address}"),"token":"test"})).unwrap();
        let result = client
            .call("research_result", json!({"job_id":"large"}))
            .await;
        assert_eq!(result["available"], true);
        assert_eq!(result["report"].as_str().unwrap().len(), 3 * 1024 * 1024);
        let fetch = client
            .call("fetch", json!({"url":"https://example.com"}))
            .await;
        assert_eq!(fetch["status"], "unavailable");
        assert!(fetch.get("engine_unavailable").is_none());
        server.abort();
    }

    #[tokio::test]
    async fn replica_answers_when_primary_is_down_lost_or_cannot_search() {
        use axum::{
            extract::Json as Body,
            http::StatusCode,
            routing::{get, post},
            Json, Router,
        };
        async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", l.local_addr().unwrap());
            (base, tokio::spawn(async move { axum::serve(l, app).await.unwrap() }))
        }
        // A port nobody listens on: the primary machine is off.
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        let (primary, p) = serve(
            Router::new()
                .route("/search", post(|Body(b): Body<Value>| async move {
                    let failures = if b["query"] == "captcha" { json!([{"engine":"duckduckgo"}]) } else { json!([]) };
                    if b["query"] == "down" {
                        Json(json!({"status":"unavailable","results":[]}))
                    } else if b["query"] == "nosearx" || b["query"] == "captcha" {
                        Json(json!({"status":"degraded","fallback_used":true,
                            "providers":[{"name":"searxng","status":"network_error","engine_failures":failures}],
                            "results":[{"url":"https://freeserp.test"}]}))
                    } else {
                        Json(json!({"status":"ok","results":[{"url":"https://primary.test"}]}))
                    }
                }))
                .route("/research/status", post(|| async { StatusCode::NOT_FOUND }))
                .route("/fetch", post(|| async { StatusCode::BAD_GATEWAY }))
                .route("/health", get(|| async { StatusCode::UNAUTHORIZED })),
        )
        .await;
        let (replica, r) = serve(
            Router::new()
                .route("/search", post(|| async {
                    Json(json!({"status":"ok","results":[{"url":"https://replica.test"}]}))
                }))
                .route("/research/status", post(|| async { Json(json!({"status":"running"})) }))
                .route("/fetch", post(|| async { Json(json!({"status":"ok","text":"replica"})) }))
                .route("/health", get(|| async { Json(json!({"status":"ok"})) })),
        )
        .await;
        let client = |bases: Vec<&String>| {
            Remote::new(json!({"base_url":bases[0],"base_urls":bases,"token":"t"})).unwrap()
        };
        let v = client(vec![&dead, &replica]).call("search", json!({"query":"q"})).await;
        assert_eq!(v["results"][0]["url"], "https://replica.test");
        assert_eq!(v["engine_replica"], 1);
        let both = client(vec![&primary, &replica]);
        let v = both.call("search", json!({"query":"q"})).await;
        assert_eq!(v["results"][0]["url"], "https://primary.test");
        assert!(v.get("engine_replica").is_none());
        let v = both.call("search", json!({"query":"down"})).await;
        assert_eq!(v["results"][0]["url"], "https://replica.test");
        // Primary SearXNG is dead: the replica's SearXNG answers instead.
        let v = both.call("search", json!({"query":"nosearx"})).await;
        assert_eq!(v["results"][0]["url"], "https://replica.test");
        // CAPTCHAs would hit the replica too, so the primary's answer stays.
        let v = both.call("search", json!({"query":"captcha"})).await;
        assert_eq!(v["results"][0]["url"], "https://freeserp.test");
        // No replica does better: keep the primary's backup results.
        let v = client(vec![&primary, &primary]).call("search", json!({"query":"nosearx"})).await;
        assert_eq!(v["results"][0]["url"], "https://freeserp.test");
        assert!(v.get("engine_replica").is_none());
        let v = both.call("research_status", json!({"job_id":"j"})).await;
        assert_eq!(v["status"], "running");
        // The gateway is up but the engine behind it is not.
        let v = both.call("fetch", json!({"url":"https://example.com"})).await;
        assert_eq!(v["text"], "replica");
        // An authentication error is the engine's answer, not an outage.
        let v = both.call("health", json!({})).await;
        assert_eq!(v["status"], "unavailable");
        assert!(v.get("engine_replica").is_none());
        p.abort();
        r.abort();
    }

    #[tokio::test]
    async fn http_rejection_never_activates_fallback() {
        use axum::{routing::get, Router};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let s = tokio::spawn(async move {
            axum::serve(
                l,
                Router::new().route(
                    "/health",
                    get(|| async { axum::http::StatusCode::UNAUTHORIZED }),
                ),
            )
            .await
            .unwrap()
        });
        let c = Remote::new(json!({"base_url":format!("http://{addr}"),"token":"x"})).unwrap();
        let v = c.call("health", json!({})).await;
        assert_eq!(v["status"], "unavailable");
        assert!(v.get("engine_unavailable").is_none());
        s.abort();
    }
}
