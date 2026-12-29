//! torrent-mcp: a BitTorrent client for agents. No web UI; agents drive it over
//! MCP (streamable HTTP at /mcp, bearer token), people watch it in Grafana via
//! /metrics.

mod metrics;
mod queue;
mod search;
mod seed;
mod tools;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

use queue::Queues;
use search::Search;
use seed::{Policy, Store};
use tools::{Engine, Tools};

struct Config {
    listen: SocketAddr,
    incomplete_dir: PathBuf,
    queues: Queues,
    state_dir: PathBuf,
    token: String,
    peer_port: u16,
    bind_device: Option<String>,
    seed_default: Policy,
    seed_check: Duration,
    apibay_url: String,
    yts_url: String,
    huggingbay_url: String,
    search_providers: Vec<String>,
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
        let download_dir: PathBuf = env("DOWNLOAD_DIR").unwrap_or("/downloads".into()).into();
        let queues = match env("QUEUES_FILE") {
            Some(f) => Queues::load(f.as_ref())?,
            None => Queues::builtin(&download_dir),
        };
        Ok(Config {
            listen: env_parse("LISTEN")?.unwrap_or(([0, 0, 0, 0], 8080).into()),
            incomplete_dir: env("INCOMPLETE_DIR").map(PathBuf::from).unwrap_or_else(|| download_dir.join("incomplete")),
            queues,
            state_dir: env("STATE_DIR").unwrap_or("/state".into()).into(),
            token,
            peer_port: env_parse("PEER_PORT")?.unwrap_or(6881),
            bind_device: env("BIND_DEVICE"),
            seed_default: Policy { ratio: env_parse("SEED_RATIO")?, hours: env_parse("SEED_HOURS")? },
            seed_check: Duration::from_secs(env_parse("SEED_CHECK_SECS")?.unwrap_or(30)),
            apibay_url: env("APIBAY_URL").unwrap_or("https://apibay.org".into()),
            yts_url: env("YTS_URL").unwrap_or("https://movies-api.accel.li".into()),
            huggingbay_url: env("HUGGINGBAY_URL").unwrap_or("https://thehuggingbay.io".into()),
            // Not env(): set but empty means no search, unset means all.
            search_providers: search::enabled(std::env::var("SEARCH_PROVIDERS").ok().as_deref())
                .map_err(|e| anyhow::anyhow!("SEARCH_PROVIDERS: {e}"))?,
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

/// Moves finished torrents to their queues and stops the ones that seeded enough.
async fn seed_loop(engine: Arc<Engine>, every: Duration) {
    let mut tick = tokio::time::interval(every);
    loop {
        tick.tick().await;
        engine.tick().await;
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
                out.push_str(&metrics::render_moved(&engine.seed.lock().unwrap().moved_total));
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
    for dir in [&cfg.state_dir, &cfg.incomplete_dir] {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }

    // Torrents download into the incomplete folder; finished, they move to their queue's folder.
    let session = Session::new_with_opts(
        cfg.incomplete_dir.clone(),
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
        search: Search::new(
            cfg.bind_device.as_deref(),
            cfg.apibay_url.clone(),
            cfg.yts_url.clone(),
            cfg.huggingbay_url.clone(),
            cfg.search_providers.clone(),
        )?,
        incomplete: cfg.incomplete_dir.clone(),
        queues: cfg.queues.clone(),
    });
    for (name, q) in &engine.queues.queues {
        tracing::info!("queue {name}: {} ({})", q.path.display(), if q.seed { "seeds" } else { "no seeding" });
    }
    match cfg.search_providers.as_slice() {
        [] => tracing::info!("search is off"),
        on => tracing::info!("search: {}", on.join(", ")),
    }
    tokio::spawn(seed_loop(engine.clone(), cfg.seed_check));

    let listener = tokio::net::TcpListener::bind(cfg.listen).await.with_context(|| format!("binding {}", cfg.listen))?;
    tracing::info!(
        "listening on {} (MCP at /mcp), peers on {}{}, downloading into {}",
        cfg.listen,
        cfg.peer_port,
        cfg.bind_device.as_deref().map(|d| format!(" via {d}")).unwrap_or_default(),
        cfg.incomplete_dir.display()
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
