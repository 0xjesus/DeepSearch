use crate::{engine::Engine, net};
use anyhow::Result;
use fs2::FileExt;
use reqwest::Method;
use serde_json::{json, Value};
use std::{fs, path::PathBuf, sync::Arc, time::Duration};
pub async fn run(config: Arc<Value>, state_dir: PathBuf) -> Result<()> {
    fs::create_dir_all(&state_dir)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(state_dir.join("watchdog.lock"))?;
    if lock.try_lock_exclusive().is_err() {
        return Ok(());
    }
    let dir = state_dir.join("watchdog");
    fs::create_dir_all(&dir)?;
    if !dir.join("state.json").exists() && state_dir.join("watchdog.json").exists() {
        fs::copy(state_dir.join("watchdog.json"), dir.join("state.json"))?;
    }
    let monitor = Engine::new(config.clone(), dir)?;
    let path = state_dir.join("watchdog-cadence.json");
    let mut cadence: Value = fs::read(&path)
        .ok()
        .and_then(|v| serde_json::from_slice(&v).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| {
            fs::read(state_dir.join("watchdog.json"))
                .ok()
                .and_then(|v| serde_json::from_slice(&v).ok())
                .filter(Value::is_object)
                .unwrap_or(json!({}))
        });
    let client = net::client()?;
    let base = format!(
        "http://{}:{}",
        config["listen"]["host"].as_str().unwrap_or("127.0.0.1"),
        config["listen"]["port"].as_u64().unwrap_or(7295)
    );
    let headers = [(
        "Authorization".into(),
        format!("Bearer {}", config["token"].as_str().unwrap_or_default()),
    )];
    let health = net::request(
        &client,
        Method::GET,
        &format!("{base}/health"),
        &headers,
        None,
        Duration::from_secs(10),
    )
    .await;
    let up = matches!(&health,Ok((200,v)) if v["providers"].is_array());
    monitor.observe(json!({"name":"motor","status":if up{"ok"}else{"network_error"},"detail":if up{""}else{"sin respuesta válida del motor"}})).await;
    monitor.maintenance().await;
    // No upstream search here: a periodic SearXNG probe fanned out to every
    // engine all day, triggering CAPTCHAs, timeouts and recovery alerts while
    // nobody was searching. Provider health is observed on real use only.
    cadence
        .as_object_mut()
        .map(|m| m.remove("last_searx_at"));
    let temp = state_dir.join("watchdog-cadence.tmp");
    fs::write(&temp, serde_json::to_vec(&cadence)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(temp, path)?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn watchdog_never_searches_or_calls_a_model_endpoint() {
        let (probes, model_calls) =
            watchdog_calls(json!({"allow_paid_apis":true,"allow_paid_llm":true})).await;
        assert!(probes.is_empty(), "{probes:?}");
        assert_eq!(model_calls, 0);
    }
    async fn watchdog_calls(policy: Value) -> (Vec<Value>, usize) {
        use axum::{
            routing::{get, post},
            Json, Router,
        };
        let requests = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
        let recorded = requests.clone();
        let openai_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let paid_calls = openai_calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new()
            .route("/health", get(|| async { Json(json!({"providers":[]})) }))
            .route(
                "/probe",
                post(move |Json(body): Json<Value>| {
                    let recorded = recorded.clone();
                    async move {
                        recorded.lock().await.push(body);
                        Json(json!({"providers":[]}))
                    }
                }),
            )
            .route(
                "/models",
                get(move || {
                    let paid_calls = paid_calls.clone();
                    async move {
                        paid_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        Json(json!({}))
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let mut config = json!({"listen":{"host":"127.0.0.1","port":port},"research":{"openai_key":"existing-key","openai_url":format!("http://127.0.0.1:{port}")},"telegram":{"enabled":false}});
        for (k, v) in policy.as_object().unwrap() {
            config[k] = v.clone();
        }
        run(Arc::new(config), dir.path().to_path_buf())
            .await
            .unwrap();
        server.abort();
        let probes = requests.lock().await.clone();
        (
            probes,
            openai_calls.load(std::sync::atomic::Ordering::Relaxed),
        )
    }
}
