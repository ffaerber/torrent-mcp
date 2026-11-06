//! torrent-mcp: a BitTorrent client for agents. No web UI; agents drive it over
//! MCP (streamable HTTP at /mcp, bearer token), people watch it in Grafana via
//! /metrics.

mod metrics;
mod seed;
mod tools;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use librqbit::dht::DhtPersistenceConfig;
use librqbit::{Api, DhtSessionConfig, ListenerOptions, Session, SessionOptions, SessionPersistenceConfig};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};

use seed::{Policy, Store};
use tools::{Engine, Tools};

struct Config {
    listen: SocketAddr,
    download_dir: PathBuf,
    state_dir: PathBuf,
    token: String,
    peer_port: u16,
    bind_device: Option<String>,
    seed_default: Policy,
    seed_check: Duration,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn env_parse<T: std::str::FromStr>(name: &str) -> anyhow::Result<Option<T>> {
    env(name).map(|v| v.parse().map_err(|_| anyhow::anyhow!("{name}={v:?} is not valid"))).transpose()
}

impl Config {
    fn from_env() -> anyhow::Result<Config> {
        // The token comes from a docker secret; refuse to run without one.
        let token = match env("MCP_TOKEN_FILE") {
            Some(f) => std::fs::read_to_string(&f).with_context(|| format!("reading MCP_TOKEN_FILE {f}"))?,
            None => env("MCP_TOKEN").unwrap_or_default(),
        };
        let token = token.trim().to_string();
        if token.len() < 16 {
            bail!("set MCP_TOKEN_FILE (or MCP_TOKEN) to a token of at least 16 characters");
        }
        Ok(Config {
            listen: env_parse("LISTEN")?.unwrap_or(([0, 0, 0, 0], 8080).into()),
            download_dir: env("DOWNLOAD_DIR").unwrap_or("/downloads".into()).into(),
            state_dir: env("STATE_DIR").unwrap_or("/state".into()).into(),
            token,
            peer_port: env_parse("PEER_PORT")?.unwrap_or(6881),
            bind_device: env("BIND_DEVICE"),
            seed_default: Policy { ratio: env_parse("SEED_RATIO")?, hours: env_parse("SEED_HOURS")? },
            seed_check: Duration::from_secs(env_parse("SEED_CHECK_SECS")?.unwrap_or(30)),
        })
    }
}

/// Constant-time comparison, so the token can't be guessed byte by byte.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn auth(State(token): State<Arc<String>>, req: Request, next: Next) -> Response {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match given {
        Some(t) if same(t.trim().as_bytes(), token.as_bytes()) => next.run(req).await,
        _ => (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Bearer")], "unauthorized\n").into_response(),
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Pauses finished torrents that have seeded enough.
async fn seed_loop(engine: Arc<Engine>, every: Duration) {
    let mut tick = tokio::time::interval(every);
    loop {
        tick.tick().await;
        let rows = engine.rows();
        let mut stop = Vec::new();
        {
            let mut s = engine.seed.lock().unwrap();
            for r in rows {
                if let Some(why) = s.check(&r.info_hash, r.finished, r.state == "live", r.uploaded_bytes, r.total_bytes, now()) {
                    stop.push((r.id, r.name, why));
                }
            }
            s.save();
        }
        for (id, name, why) in stop {
            tracing::info!("torrent {id} ({name}): {why}, pausing");
            if let Err(e) = engine.api.api_torrent_action_pause(id.into()).await {
                tracing::warn!("pausing torrent {id}: {e}");
            }
        }
    }
}

fn router(engine: Arc<Engine>, token: String) -> Router {
    let mcp_engine = engine.clone();
    let mcp = StreamableHttpService::new(
        move || Ok(Tools::new(mcp_engine.clone())),
        Arc::new(LocalSessionManager::default()),
        // Host checks guard browsers against DNS rebinding; this API has no
        // browser clients and every call needs the bearer token.
        StreamableHttpServerConfig::default().disable_allowed_hosts(),
    );
    let protected = Router::new()
        .nest_service("/mcp", mcp)
        .layer(middleware::from_fn_with_state(Arc::new(token), auth));
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route(
            "/metrics",
            get(move || async move {
                let mut out = metrics::render(&engine.rows());
                engine.api.session().stats_snapshot().as_prometheus(&mut out);
                ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], out)
            }),
        )
        .merge(protected)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,librqbit=warn,librqbit_dht=warn".into()),
        )
        .init();
    let cfg = Config::from_env()?;
    std::fs::create_dir_all(&cfg.state_dir).with_context(|| format!("creating {}", cfg.state_dir.display()))?;

    let session = Session::new_with_opts(
        cfg.download_dir.clone(),
        SessionOptions {
            // Every peer, tracker and DHT socket is bound to this device (the
            // VPN tunnel), so nothing leaks out another way if it goes down.
            bind_device_name: cfg.bind_device.clone(),
            fastresume: true,
            persistence: Some(SessionPersistenceConfig::Json { folder: Some(cfg.state_dir.join("session")) }),
            dht: Some(DhtSessionConfig {
                port: Some(cfg.peer_port),
                persistence: Some(DhtPersistenceConfig {
                    config_filename: Some(cfg.state_dir.join("dht.json")),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            listen: Some(ListenerOptions {
                listen_addr: ([0, 0, 0, 0], cfg.peer_port).into(),
                ipv4_only: true,
                ..Default::default()
            }),
            ipv4_only: true,
            client_name_and_version: Some(format!("torrent-mcp {}", env!("CARGO_PKG_VERSION"))),
            ..Default::default()
        },
    )
    .await
    .context("starting the torrent session")?;

    let engine = Arc::new(Engine {
        api: Api::new(session, None),
        seed: Mutex::new(Store::load(cfg.state_dir.join("seed.json"), cfg.seed_default)),
    });
    tokio::spawn(seed_loop(engine.clone(), cfg.seed_check));

    let listener = tokio::net::TcpListener::bind(cfg.listen).await.with_context(|| format!("binding {}", cfg.listen))?;
    tracing::info!(
        "listening on {} (MCP at /mcp), peers on {}{}, downloads in {}",
        cfg.listen,
        cfg.peer_port,
        cfg.bind_device.as_deref().map(|d| format!(" via {d}")).unwrap_or_default(),
        cfg.download_dir.display()
    );
    axum::serve(listener, router(engine, cfg.token)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_compare() {
        assert!(same(b"abcdefgh", b"abcdefgh"));
        assert!(!same(b"abcdefgh", b"abcdefgx"));
        assert!(!same(b"abc", b"abcdefgh"));
    }
}
