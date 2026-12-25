//! RuWa: several WhatsApp accounts behind one REST API, MCP server and dashboard.

mod app;
mod config;
mod content;
mod device;
mod error;
mod events;
mod http;
mod jid;
mod mcp;
mod media;
mod ops;
mod proxy;
mod schedule;
mod store;
mod webhook;

use clap::Parser;
use std::{process::ExitCode, time::Duration};

#[tokio::main]
async fn main() -> ExitCode {
    let _ = dotenvy::dotenv();
    let cfg = config::Config::parse();
    let level = if cfg.debug { "ruwa=debug,whatsapp_rust=info,warn" } else { "ruwa=info,warn" };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(level)).init();
    match serve(cfg).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("RuWa could not start: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn serve(cfg: config::Config) -> Result<(), String> {
    let cfg = cfg.checked()?;
    // The address first: a second server on the same data would fight over the accounts.
    let listener = tokio::net::TcpListener::bind((cfg.host.as_str(), cfg.port)).await.map_err(|e| format!("cannot use {}:{}: {e}", cfg.host, cfg.port))?;
    let address = format!("http://{}{}/", listener.local_addr().map_err(|e| e.to_string())?, cfg.base_path);
    let app = app::App::open(cfg).await.map_err(|e| e.to_string())?;

    for dev in app.devices().into_iter().filter(|d| !d.info().jid.is_empty()) {
        let app = app.clone();
        tokio::spawn(async move {
            if let Err(err) = dev.start(&app).await {
                log::error!("{}: could not connect: {err}", dev.id);
            }
        });
    }
    tokio::spawn(schedule::work(app.clone()));
    tokio::spawn(ops::newsletter::keep_live(app.clone()));

    log::info!("RuWa {} is ready at {address}", config::VERSION);
    let server = axum::serve(listener, http::router(app.clone()));
    // Open websockets would keep a graceful shutdown waiting forever, so stop taking part instead.
    tokio::select! {
        result = server => result.map_err(|e| e.to_string())?,
        _ = stop_signal() => log::info!("stopping"),
    }
    let accounts = app.devices().into_iter().map(|dev| async move { dev.stop().await });
    let _ = tokio::time::timeout(Duration::from_secs(12), futures::future::join_all(accounts)).await;
    Ok(())
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
