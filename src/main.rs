use anyhow::{bail, Context, Result};
use deepsearch::{api, config, engine::Engine, research::Research};
use std::{path::PathBuf, sync::Arc, time::Duration};
#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("DeepSearch: {error}");
        std::process::exit(1);
    }
}
async fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "mcp".into());
    if ["--version", "-V", "version"].contains(&mode.as_str()) {
        println!("deepsearch {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let mut cfg = config::default_config_dir()?;
    let mut state = config::default_state_dir()?;
    while let Some(arg) = args.next() {
        let value = args.next().context("option requires a value")?;
        match arg.as_str() {
            "--config-dir" => cfg = PathBuf::from(value),
            "--state-dir" => state = PathBuf::from(value),
            _ => bail!("unknown option"),
        }
    }
    match mode.as_str() {
        "mcp" => deepsearch::mcp::run(config::load_client(&cfg)?).await,
        "watchdog" => deepsearch::watchdog::run(Arc::new(config::load_engine(&cfg)?), state).await,
        "serve" => {
            let c = Arc::new(config::load_engine(&cfg)?);
            std::fs::create_dir_all(&state)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700))?;
            }
            let engine = Arc::new(Engine::new(c.clone(), state.clone())?);
            let research =
                Research::new(c.clone(), state.join("research.sqlite3"), engine.clone())?;
            let addr = format!(
                "{}:{}",
                c["listen"]["host"].as_str().unwrap_or("127.0.0.1"),
                c["listen"]["port"].as_u64().unwrap_or(7295)
            );
            let listener = tokio::net::TcpListener::bind(&addr)
                .await
                .context("cannot bind engine listener")?;
            let app = api::App {
                engine: engine.clone(),
                research: research.clone(),
                token: Arc::new(c["token"].as_str().unwrap_or_default().as_bytes().to_vec()),
            };
            let mut jobs = tokio::spawn(research.clone().run());
            let maintenance = tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(10));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    engine.maintenance().await;
                }
            });
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let server = tokio::spawn(async move {
                axum::serve(listener, api::router(app))
                    .with_graceful_shutdown(async {
                        let _ = rx.await;
                    })
                    .await
            });
            shutdown_signal().await;
            research.shutdown().await;
            if tokio::time::timeout(Duration::from_secs(5), &mut jobs)
                .await
                .is_err()
            {
                jobs.abort();
                let _ = jobs.await;
            }
            maintenance.abort();
            let _ = tx.send(());
            let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
            Ok(())
        }
        _ => bail!("use serve, mcp, watchdog or --version"),
    }
}
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! {_=tokio::signal::ctrl_c()=>{},_=term.recv()=>{}}
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
