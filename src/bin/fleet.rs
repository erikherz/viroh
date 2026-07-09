//! viroh-fleet: a small web app to start, stop, and monitor a fleet of
//! `viroh-sender` agents on one host.
//!
//! It spawns each agent as a child process, captures its node id and logs, and
//! exposes a JSON API plus a single-page UI. Optionally serves HTTPS using a
//! TLS certificate (e.g. Let's Encrypt) and guards the API with a bearer token.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use clap::Parser;
use iroh::address_lookup::{PkarrPublisher, PkarrResolver};
use iroh::{endpoint::presets, Endpoint, EndpointId, RelayMap, RelayMode};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::oneshot;
use url::Url;

use viroh::{read_frame, read_json, read_meta, write_json, ClientControl, SourceControl, ALPN};

const LOG_CAP: usize = 300;
const UI_HTML: &str = include_str!("../fleet_ui.html");
const SOURCE_PAGE_HTML: &str = include_str!("../source_page.html");
/// WebTransport player (Type A direct / Type B relay). Served over HTTPS so the
/// browser treats it as a secure context. Reads `?url=` and `?hash=` client-side.
const WT_PLAYER_HTML: &str = include_str!("../wt_player.html");
/// Multipart boundary for the browser MJPEG bridge.
const BOUNDARY: &str = "virohframe";

#[derive(Parser, Debug)]
#[command(about = "Web fleet manager for viroh sender agents")]
struct Args {
    /// Address to listen on.
    #[arg(long, default_value = "0.0.0.0:8080")]
    bind: SocketAddr,
    /// Path to the viroh-sender binary (defaults to one next to this binary).
    #[arg(long)]
    sender_bin: Option<PathBuf>,
    /// TLS certificate chain (PEM). Enables HTTPS when set together with --tls-key.
    #[arg(long)]
    tls_cert: Option<PathBuf>,
    /// TLS private key (PEM).
    #[arg(long)]
    tls_key: Option<PathBuf>,
    /// If set, API requests must present `Authorization: Bearer <token>`.
    #[arg(long, env = "VIROH_FLEET_TOKEN")]
    token: Option<String>,
    /// Custom iroh relay URL passed to every agent (e.g. https://server.viroh.net).
    #[arg(long)]
    relay_url: Option<String>,
    /// Custom discovery directory (pkarr relay URL, e.g.
    /// https://directory.viroh.net/pkarr) passed to every agent. When set, agents
    /// publish and resolve node info ONLY through this directory instead of n0's.
    #[arg(long)]
    pkarr_relay: Option<String>,
    /// Base URL of a `viroh-relay` that bridges senders to browsers over
    /// WebTransport (e.g. https://public.viroh.net:4433). When set, the dashboard
    /// shows a "watch (wt)" button linking to `<url>/watch/<node-id>`. Omit to hide it.
    #[arg(long)]
    wt_relay_url: Option<String>,
    /// base64 `serverCertificateHashes` for the relay's cert, needed only when the
    /// relay uses a self-signed cert. Omit when the relay has a real (CA) cert.
    #[arg(long)]
    wt_relay_hash: Option<String>,
}

/// Per-agent runtime state, shared with the reader/monitor tasks.
struct Runtime {
    status: String, // "running" | "stopped" | "exited"
    node_id: Option<String>,
    pid: Option<u32>,
    logs: VecDeque<String>,
    kill: Option<oneshot::Sender<()>>,
}

/// One managed agent: immutable config plus shared runtime.
struct Agent {
    id: u64,
    cfg: AgentCfg,
    started_at: String,
    rt: Arc<Mutex<Runtime>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AgentCfg {
    name: String,
    #[serde(default = "default_fps")]
    fps: u32,
    #[serde(default = "default_quality")]
    quality: u8,
    #[serde(default = "default_width")]
    width: usize,
    #[serde(default = "default_height")]
    height: usize,
}
fn default_fps() -> u32 { 30 }
fn default_quality() -> u8 { 90 }
fn default_width() -> usize { 640 }
fn default_height() -> usize { 480 }

#[derive(Serialize)]
struct AgentView {
    id: u64,
    name: String,
    fps: u32,
    quality: u8,
    width: usize,
    height: usize,
    status: String,
    node_id: Option<String>,
    pid: Option<u32>,
    started_at: String,
    log_tail: Vec<String>,
    /// True for fleet-spawned agents (start/stop/delete/logs apply); false for
    /// externally-registered senders, which the fleet can only watch, not control.
    managed: bool,
    /// Advertised transports, e.g. ["iroh", "wt-direct:https://host:4433"].
    transports: Vec<String>,
    /// Direct-WebTransport address a browser can dial (registered senders only).
    wt_url: Option<String>,
    /// SHA-256 cert hash to pin for `wt_url` when it's a self-signed sender.
    wt_hash: Option<String>,
}

/// A WebTransport-direct endpoint a registered sender advertises.
#[derive(Clone, Deserialize)]
struct WtDirect {
    url: String,
    #[serde(default)]
    hash: Option<String>,
}

/// A sender that registered itself with the fleet (unmanaged). Kept alive by
/// heartbeats to `/api/register`; expired after [`EXTERNAL_TTL_SECS`] of silence.
struct ExternalSender {
    name: String,
    node_id: Option<String>,
    wt: Option<WtDirect>,
    transports: Vec<String>,
    tags: Vec<String>,
    first_seen: String,
    last_seen: chrono::DateTime<chrono::Utc>,
}

/// Drop a registered sender this many seconds after its last heartbeat.
const EXTERNAL_TTL_SECS: i64 = 45;

#[derive(Clone)]
struct AppState {
    inner: Arc<Inner>,
}
struct Inner {
    agents: Mutex<HashMap<u64, Agent>>,
    external: Mutex<HashMap<String, ExternalSender>>,
    next_id: AtomicU64,
    sender_bin: PathBuf,
    token: Option<String>,
    relay_url: Option<String>,
    pkarr_relay: Option<String>,
    wt_relay_url: Option<String>,
    wt_relay_hash: Option<String>,
    /// Our own iroh client endpoint, used to dial senders for the browser bridge.
    endpoint: Endpoint,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();

    let sender_bin = match args.sender_bin {
        Some(p) => p,
        None => default_sender_bin().context("locating viroh-sender")?,
    };
    if !sender_bin.exists() {
        anyhow::bail!("viroh-sender not found at {}", sender_bin.display());
    }

    // A client iroh endpoint the gateway uses to dial senders on behalf of
    // browsers. Mirrors the relay config we pass to the agents.
    let mut ep_builder = Endpoint::builder(presets::N0);
    if let Some(url) = &args.relay_url {
        let map = RelayMap::try_from_iter([url.as_str()])
            .map_err(|e| anyhow::anyhow!("invalid --relay-url {url}: {e}"))?;
        ep_builder = ep_builder.relay_mode(RelayMode::Custom(map));
    }
    if let Some(pkarr) = &args.pkarr_relay {
        let url: Url = pkarr
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid --pkarr-relay {pkarr}: {e}"))?;
        ep_builder = ep_builder
            .clear_address_lookup()
            .address_lookup(PkarrPublisher::builder(url.clone()))
            .address_lookup(PkarrResolver::builder(url));
    }
    let endpoint = ep_builder
        .bind()
        .await
        .context("binding gateway iroh endpoint")?;

    let state = AppState {
        inner: Arc::new(Inner {
            agents: Mutex::new(HashMap::new()),
            external: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            sender_bin,
            token: args.token,
            relay_url: args.relay_url,
            pkarr_relay: args.pkarr_relay,
            wt_relay_url: args.wt_relay_url,
            wt_relay_hash: args.wt_relay_hash,
            endpoint,
        }),
    };

    let api = Router::new()
        .route("/agents", get(list_agents).post(create_agent))
        .route("/register", post(register_source))
        .route("/agents/{id}", axum::routing::delete(delete_agent))
        .route("/agents/{id}/start", post(start_agent))
        .route("/agents/{id}/stop", post(stop_agent))
        .route("/agents/{id}/logs", get(agent_logs))
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .with_state(state.clone());

    // `/sources/*` is intentionally public (no token): the whole point is that
    // anyone with the URL can watch a sender's video in a browser.
    let app = Router::new()
        .route("/", get(|| async { Html(UI_HTML) }))
        .route("/config", get(config))
        .route("/sources/{node_id}", get(source_page))
        .route("/sources/{node_id}/catalog", get(source_catalog))
        .route("/sources/{node_id}/stream", get(source_stream))
        .route("/wt", get(|| async { Html(WT_PLAYER_HTML) }))
        .nest("/api", api)
        .with_state(state.clone());

    match (args.tls_cert, args.tls_key) {
        (Some(cert), Some(key)) => {
            rustls::crypto::ring::default_provider()
                .install_default()
                .ok();
            let config = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key)
                .await
                .context("loading TLS cert/key")?;
            eprintln!("viroh-fleet listening on https://{}", args.bind);
            axum_server::bind_rustls(args.bind, config)
                .serve(app.into_make_service())
                .await?;
        }
        _ => {
            eprintln!("viroh-fleet listening on http://{}", args.bind);
            let listener = tokio::net::TcpListener::bind(args.bind).await?;
            axum::serve(listener, app).await?;
        }
    }
    Ok(())
}

fn default_sender_bin() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("exe has no parent dir")?;
    Ok(dir.join("viroh-sender"))
}

/// Bearer-token gate for `/api/*`. No-op when no token is configured.
async fn auth(State(state): State<AppState>, req: axum::extract::Request, next: Next) -> Response {
    if let Some(expected) = &state.inner.token {
        let ok = req
            .headers()
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(|t| t == expected)
            .unwrap_or(false);
        if !ok {
            return (StatusCode::UNAUTHORIZED, "missing or invalid token").into_response();
        }
    }
    next.run(req).await
}

async fn list_agents(State(state): State<AppState>) -> Json<Vec<AgentView>> {
    let now = chrono::Utc::now();
    let mut views: Vec<AgentView> = {
        let agents = state.inner.agents.lock().unwrap();
        agents.values().map(view_of).collect()
    };
    // Fold in externally-registered senders, pruning any that stopped heart-beating.
    {
        let mut ext = state.inner.external.lock().unwrap();
        ext.retain(|_, e| (now - e.last_seen).num_seconds() < EXTERNAL_TTL_SECS);
        views.extend(ext.values().map(external_view));
    }
    // Managed agents first (by id), then registered senders (by name).
    views.sort_by(|a, b| {
        b.managed
            .cmp(&a.managed)
            .then(a.id.cmp(&b.id))
            .then_with(|| a.name.cmp(&b.name))
    });
    Json(views)
}

#[derive(Deserialize)]
struct RegisterReq {
    name: String,
    #[serde(default)]
    node_id: Option<String>,
    #[serde(default)]
    wt: Option<WtDirect>,
    #[serde(default)]
    transports: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
}

/// Upsert an externally-run sender into the catalog. Token-gated like the rest of
/// `/api/*`, so a sender must present the fleet token to register. Idempotent: the
/// sender re-POSTs on a heartbeat to stay listed. Keyed by node id when present
/// (an iroh sender), else by the wt-direct url (a WebTransport-only sender).
async fn register_source(
    State(state): State<AppState>,
    Json(req): Json<RegisterReq>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let node_id = req.node_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let Some(nid) = &node_id {
        if nid.len() != 64 || !nid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ApiError::BadRequest(
                "node_id must be a 64-char hex EndpointId".into(),
            ));
        }
    }
    // Key: node id if we have one, else the wt-direct url. One of the two is required.
    let key = node_id
        .clone()
        .or_else(|| req.wt.as_ref().map(|w| w.url.clone()));
    let key = match key {
        Some(k) => k,
        None => {
            return Err(ApiError::BadRequest(
                "need a node_id (iroh) or wt.url (WebTransport-direct)".into(),
            ))
        }
    };

    let now = chrono::Utc::now();
    let mut ext = state.inner.external.lock().unwrap();
    let entry = ext.entry(key).or_insert_with(|| ExternalSender {
        name: req.name.clone(),
        node_id: node_id.clone(),
        wt: None,
        transports: Vec::new(),
        tags: Vec::new(),
        first_seen: now.to_rfc3339(),
        last_seen: now,
    });
    entry.name = req.name;
    entry.node_id = node_id;
    entry.wt = req.wt;
    entry.transports = req.transports;
    entry.tags = req.tags;
    entry.last_seen = now;
    Ok(Json(
        serde_json::json!({ "ok": true, "ttl_secs": EXTERNAL_TTL_SECS }),
    ))
}

async fn create_agent(
    State(state): State<AppState>,
    Json(cfg): Json<AgentCfg>,
) -> Result<Json<AgentView>, ApiError> {
    let id = state.inner.next_id.fetch_add(1, Ordering::SeqCst);
    let rt = spawn_agent(&state, id, &cfg)?;
    let agent = Agent {
        id,
        cfg,
        started_at: chrono::Utc::now().to_rfc3339(),
        rt,
    };
    let view = view_of(&agent);
    state.inner.agents.lock().unwrap().insert(id, agent);
    Ok(Json(view))
}

async fn start_agent(
    State(state): State<AppState>,
    Path(id): Path<u64>,
) -> Result<Json<AgentView>, ApiError> {
    // Read the config and current status without holding the lock across spawn.
    let cfg = {
        let agents = state.inner.agents.lock().unwrap();
        let agent = agents.get(&id).ok_or(ApiError::NotFound)?;
        if agent.rt.lock().unwrap().status == "running" {
            return Err(ApiError::Conflict("agent already running".into()));
        }
        agent.cfg.clone()
    };
    let new_rt = spawn_agent(&state, id, &cfg)?;
    let mut agents = state.inner.agents.lock().unwrap();
    let agent = agents.get_mut(&id).ok_or(ApiError::NotFound)?;
    agent.rt = new_rt;
    agent.started_at = chrono::Utc::now().to_rfc3339();
    Ok(Json(view_of(agent)))
}

async fn stop_agent(
    State(state): State<AppState>,
    Path(id): Path<u64>,
) -> Result<Json<AgentView>, ApiError> {
    let agents = state.inner.agents.lock().unwrap();
    let agent = agents.get(&id).ok_or(ApiError::NotFound)?;
    {
        let mut rt = agent.rt.lock().unwrap();
        if let Some(kill) = rt.kill.take() {
            let _ = kill.send(());
        }
        rt.status = "stopped".into();
    }
    Ok(Json(view_of(agent)))
}

async fn delete_agent(
    State(state): State<AppState>,
    Path(id): Path<u64>,
) -> Result<StatusCode, ApiError> {
    let agent = state.inner.agents.lock().unwrap().remove(&id);
    let agent = agent.ok_or(ApiError::NotFound)?;
    if let Some(kill) = agent.rt.lock().unwrap().kill.take() {
        let _ = kill.send(());
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn agent_logs(
    State(state): State<AppState>,
    Path(id): Path<u64>,
) -> Result<Json<Vec<String>>, ApiError> {
    let agents = state.inner.agents.lock().unwrap();
    let agent = agents.get(&id).ok_or(ApiError::NotFound)?;
    let logs = agent.rt.lock().unwrap().logs.iter().cloned().collect();
    Ok(Json(logs))
}

/// Public front-end config: tells the dashboard JS whether a WebTransport relay
/// is available (and its cert hash, if self-signed) so it can show the "watch (wt)"
/// button. Public like `/` — carries no secrets.
#[derive(Serialize)]
struct FrontendConfig {
    wt_relay_url: Option<String>,
    wt_relay_hash: Option<String>,
}

async fn config(State(state): State<AppState>) -> Json<FrontendConfig> {
    Json(FrontendConfig {
        wt_relay_url: state.inner.wt_relay_url.clone(),
        wt_relay_hash: state.inner.wt_relay_hash.clone(),
    })
}

/// Public browser page that plays a sender's live video. We only reflect a
/// syntactically valid node id (hex) into the HTML, so it can't carry markup.
async fn source_page(Path(node_id): Path<String>) -> Response {
    let id = node_id.trim();
    if EndpointId::from_str(id).is_err() {
        return (StatusCode::BAD_REQUEST, "invalid node id").into_response();
    }
    Html(SOURCE_PAGE_HTML.replace("{NODE_ID}", id)).into_response()
}

/// Query string for the MJPEG bridge: `?stream=hi|mid|lo` picks a rendition.
#[derive(Deserialize)]
struct StreamQuery {
    stream: Option<String>,
}

/// Public catalog probe: dials the sender, reads its track catalog without
/// subscribing (no encoder starts), and returns it as JSON so a browser/portal
/// can build a quality selector.
async fn source_catalog(State(state): State<AppState>, Path(node_id): Path<String>) -> Response {
    let id = match EndpointId::from_str(node_id.trim()) {
        Ok(id) => id,
        Err(_) => return (StatusCode::BAD_REQUEST, "invalid node id").into_response(),
    };
    let ep = state.inner.endpoint.clone();
    let conn = match tokio::time::timeout(Duration::from_secs(15), ep.connect(id, ALPN)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => return (StatusCode::BAD_GATEWAY, format!("connect failed: {e}")).into_response(),
        Err(_) => return (StatusCode::GATEWAY_TIMEOUT, "sender did not answer").into_response(),
    };
    let (mut cs, mut cr) = match conn.open_bi().await {
        Ok(p) => p,
        Err(e) => return (StatusCode::BAD_GATEWAY, format!("control open failed: {e}")).into_response(),
    };
    // Hello (not Subscribe) so the source sends the catalog but starts no encoder.
    if write_json(&mut cs, &ClientControl::Hello).await.is_err() {
        return (StatusCode::BAD_GATEWAY, "control write failed").into_response();
    }
    let _ = cs.flush().await;
    match read_json::<_, SourceControl>(&mut cr).await {
        Ok(Some(SourceControl::Catalog { catalog })) => Json(catalog).into_response(),
        _ => (StatusCode::BAD_GATEWAY, "no catalog").into_response(),
    }
}

/// Public MJPEG bridge: dials the sender over iroh, subscribes to the requested
/// track (default if unspecified), and re-emits its JPEG frames as
/// `multipart/x-mixed-replace`, which browsers render natively in an `<img>`.
/// No transcoding — the wire format already is Motion-JPEG.
async fn source_stream(
    State(state): State<AppState>,
    Path(node_id): Path<String>,
    Query(q): Query<StreamQuery>,
) -> Response {
    let id = match EndpointId::from_str(node_id.trim()) {
        Ok(id) => id,
        Err(_) => return (StatusCode::BAD_REQUEST, "invalid node id").into_response(),
    };

    let ep = state.inner.endpoint.clone();
    let conn = match tokio::time::timeout(Duration::from_secs(15), ep.connect(id, ALPN)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            return (StatusCode::BAD_GATEWAY, format!("connect failed: {e}")).into_response()
        }
        Err(_) => return (StatusCode::GATEWAY_TIMEOUT, "sender did not answer").into_response(),
    };

    // Demand-driven subscribe: open a media bidi and ask for the track. `ctl` (the
    // send half) is held for the body's lifetime so the subscription stays open;
    // dropping it when the browser disconnects stops the source's encoder.
    let (mut ctl, mut recv) = match conn.open_bi().await {
        Ok(p) => p,
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, format!("control open failed: {e}")).into_response()
        }
    };
    let track = q.stream.unwrap_or_default();
    if write_json(&mut ctl, &ClientControl::Subscribe { track }).await.is_err() {
        return (StatusCode::BAD_GATEWAY, "subscribe failed").into_response();
    }
    let _ = ctl.flush().await;
    // Consume the metadata handshake before the frames begin.
    if read_meta(&mut recv).await.is_err() {
        return (StatusCode::BAD_GATEWAY, "no stream metadata").into_response();
    }

    let body = Body::from_stream(async_stream::stream! {
        // Hold the connection and the control send half open for the body's
        // lifetime; dropping them when the browser disconnects tears down the
        // subscription and stops the source's encoder.
        let _conn = conn;
        let _ctl = ctl;
        loop {
            match read_frame(&mut recv).await {
                Ok(Some(jpeg)) => {
                    let head = format!(
                        "--{BOUNDARY}\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                        jpeg.len()
                    );
                    let mut part = Vec::with_capacity(head.len() + jpeg.len() + 2);
                    part.extend_from_slice(head.as_bytes());
                    part.extend_from_slice(&jpeg);
                    part.extend_from_slice(b"\r\n");
                    yield Ok::<Bytes, std::io::Error>(Bytes::from(part));
                }
                _ => break, // sender closed or a read error: end the response
            }
        }
    });

    Response::builder()
        .header(
            header::CONTENT_TYPE,
            format!("multipart/x-mixed-replace; boundary={BOUNDARY}"),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .body(body)
        .unwrap()
}

/// Spawns a `viroh-sender` child and wires up log capture + lifecycle.
fn spawn_agent(state: &AppState, id: u64, cfg: &AgentCfg) -> Result<Arc<Mutex<Runtime>>, ApiError> {
    let mut cmd = Command::new(&state.inner.sender_bin);
    cmd.arg("--name")
        .arg(&cfg.name)
        .arg("--fps")
        .arg(cfg.fps.to_string())
        .arg("--quality")
        .arg(cfg.quality.to_string())
        .arg("--width")
        .arg(cfg.width.to_string())
        .arg("--height")
        .arg(cfg.height.to_string());
    if let Some(url) = &state.inner.relay_url {
        cmd.arg("--relay-url").arg(url);
    }
    if let Some(pkarr) = &state.inner.pkarr_relay {
        cmd.arg("--pkarr-relay").arg(pkarr);
    }
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::Internal(format!("spawn failed: {e}")))?;

    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let rt = Arc::new(Mutex::new(Runtime {
        status: "running".into(),
        node_id: None,
        pid,
        logs: VecDeque::new(),
        kill: None,
    }));

    // Reader tasks: append lines to the ring buffer; sniff the node id.
    if let Some(out) = stdout {
        spawn_reader(rt.clone(), out, true);
    }
    if let Some(err) = stderr {
        spawn_reader(rt.clone(), err, false);
    }

    // Monitor task owns the child: kill on request, otherwise record exit.
    let (kill_tx, kill_rx) = oneshot::channel();
    rt.lock().unwrap().kill = Some(kill_tx);
    let rt_mon = rt.clone();
    tokio::spawn(async move {
        let killed = tokio::select! {
            _ = kill_rx => { let _ = child.start_kill(); true }
            _ = child.wait() => false,
        };
        let _ = child.wait().await;
        let mut rt = rt_mon.lock().unwrap();
        rt.status = if killed { "stopped".into() } else { "exited".into() };
        rt.pid = None;
        rt.kill = None;
        let _ = id; // id captured for clarity in logs/debugging
    });

    Ok(rt)
}

fn spawn_reader<R>(rt: Arc<Mutex<Runtime>>, reader: R, is_stdout: bool)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let mut rt = rt.lock().unwrap();
            if is_stdout {
                if let Some(rest) = line.split("node id:").nth(1) {
                    rt.node_id = Some(rest.trim().to_string());
                }
            }
            rt.logs.push_back(line);
            while rt.logs.len() > LOG_CAP {
                rt.logs.pop_front();
            }
        }
    });
}

fn view_of(agent: &Agent) -> AgentView {
    let rt = agent.rt.lock().unwrap();
    AgentView {
        id: agent.id,
        name: agent.cfg.name.clone(),
        fps: agent.cfg.fps,
        quality: agent.cfg.quality,
        width: agent.cfg.width,
        height: agent.cfg.height,
        status: rt.status.clone(),
        node_id: rt.node_id.clone(),
        pid: rt.pid,
        started_at: agent.started_at.clone(),
        log_tail: rt.logs.iter().rev().take(6).rev().cloned().collect(),
        managed: true,
        transports: vec!["iroh".to_string()],
        wt_url: None,
        wt_hash: None,
    }
}

/// Renders an externally-registered sender as an [`AgentView`] (id 0, unmanaged).
fn external_view(e: &ExternalSender) -> AgentView {
    AgentView {
        id: 0,
        name: e.name.clone(),
        fps: 0,
        quality: 0,
        width: 0,
        height: 0,
        status: "registered".to_string(),
        node_id: e.node_id.clone(),
        pid: None,
        started_at: e.first_seen.clone(),
        log_tail: Vec::new(),
        managed: false,
        transports: e.transports.clone(),
        wt_url: e.wt.as_ref().map(|w| w.url.clone()),
        wt_hash: e.wt.as_ref().and_then(|w| w.hash.clone()),
    }
}

/// API error type that renders as a JSON-ish HTTP error.
enum ApiError {
    NotFound,
    BadRequest(String),
    Conflict(String),
    Internal(String),
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (code, msg) = match self {
            ApiError::NotFound => (StatusCode::NOT_FOUND, "agent not found".to_string()),
            ApiError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            ApiError::Conflict(m) => (StatusCode::CONFLICT, m),
            ApiError::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, m),
        };
        (code, msg).into_response()
    }
}
