use std::sync::Arc;
use tokio::sync::Mutex;

use anyhow::{Context, Result};
use tracing_subscriber::EnvFilter;

mod config;
mod db;
mod dbus_interface;
mod engine;
mod rate_limiter;
mod store;

use config::Config;
use dbus_interface::{AppState, VisageService};
use engine::spawn_engine;
use rate_limiter::RateLimiter;
use store::FaceModelStore;

#[tokio::main]
async fn main() -> Result<()> {
    // Colour only on a terminal. Under systemd stdout is the journal, where
    // ANSI codes arrive as raw escape bytes: `journalctl -o json` then encodes
    // every message as a byte array, and `journalctl -g` has to match around
    // them.
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();

    tracing::info!("visaged starting");

    // 1. Load configuration
    let config = Config::from_env();
    tracing::info!(
        camera = %config.camera_device,
        model_dir = %config.model_dir.display(),
        db_path = %config.db_path.display(),
        threshold = config.similarity_threshold,
        inference_device = ?config.inference.device,
        cpu_threads = config.inference.cpu_threads,
        session_bus = config.session_bus,
        "configuration loaded"
    );

    visage_models::verify_models_dir(&config.model_dir)
        .map_err(anyhow::Error::from)
        .with_context(|| {
            format!(
                "model integrity verification failed for {}; run `sudo visage setup` to download verified ONNX models",
                config.model_dir.display()
            )
        })?;

    // 2. Spawn engine (opens camera, loads models — fail-fast)
    let engine = spawn_engine(
        &config.camera_device,
        &config.scrfd_model_path(),
        &config.arcface_model_path(),
        &config.inference,
        config.warmup_frames,
        config.emitter_enabled,
    )?;
    tracing::info!("engine started");

    // 3. Open face model store (creates DB if needed)
    let store = FaceModelStore::open(&config.db_path).await?;
    let model_count = store.count_all().await.unwrap_or(0);
    tracing::info!(db = %config.db_path.display(), models = model_count, "store opened");

    // 4. Register D-Bus service on system bus (or session bus in development mode).
    //    Set VISAGE_SESSION_BUS=1 to use the session bus without elevated privileges.
    let session_bus = config.session_bus;
    // Kept so `main` can stop the engine on shutdown, below.
    let engine_ctl = engine.clone();
    let state = Arc::new(Mutex::new(AppState {
        config,
        engine,
        store,
        rate_limiter: RateLimiter::new(),
    }));

    let service = VisageService { state };

    let _conn = if session_bus {
        zbus::connection::Builder::session()?
    } else {
        zbus::connection::Builder::system()?
    }
    .name("org.freedesktop.Visage1")?
    .serve_at("/org/freedesktop/Visage1", service)?
    .build()
    .await?;

    let bus_name = if session_bus { "session" } else { "system" };
    tracing::info!(
        bus = bus_name,
        "visaged ready — listening on org.freedesktop.Visage1"
    );

    // 5. Wait for shutdown signal (SIGINT or SIGTERM).
    // systemd's `systemctl stop|restart` sends SIGTERM, which `tokio::signal::ctrl_c`
    // does not catch — so a ctrl_c-only handler stalls until `TimeoutStopSec` (default
    // 90s) elapses and systemd escalates to SIGKILL. See issue #26.
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm =
            signal(SignalKind::terminate()).context("failed to install SIGTERM handler")?;
        let mut sigint =
            signal(SignalKind::interrupt()).context("failed to install SIGINT handler")?;
        tokio::select! {
            _ = sigterm.recv() => tracing::info!(signal = "SIGTERM", "received shutdown signal"),
            _ = sigint.recv()  => tracing::info!(signal = "SIGINT",  "received shutdown signal"),
        }
    }
    tracing::info!("visaged shutting down");

    // Stop the engine before returning, so the models are freed before the
    // process exits and not during it (see `EngineHandle::shutdown`). Bounded,
    // so a verify that hangs cannot hold `systemctl stop` until systemd's own
    // timeout.
    match tokio::time::timeout(std::time::Duration::from_secs(10), engine_ctl.shutdown()).await {
        Ok(Ok(())) => tracing::info!("engine stopped"),
        Ok(Err(e)) => tracing::warn!(error = %e, "engine was already gone"),
        Err(_) => tracing::warn!("engine did not stop within 10 s; exiting anyway"),
    }

    Ok(())
}
