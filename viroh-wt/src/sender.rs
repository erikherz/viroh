//! `viroh-sender` — one sender, up to **two doors**, one demand-driven encoder pool:
//!
//!  * **native iroh** (QUIC + `viroh/mjpeg/2` ALPN) — for `viroh-receiver`, the
//!    fleet/relay bridge, and remote viewers (NAT-traversed via a relay/directory).
//!  * **direct WebTransport** (HTTP/3) — for a browser that can already *reach* the
//!    sender (same LAN, a public port), trusting it via a self-signed cert hash.
//!
//! Both doors speak the **same demand-driven protocol** (ALPN `/2`): a client opens
//! a bidi stream and sends `Hello` (→ catalog) or `Subscribe{track}` (→ that
//! rendition's frames). A rendition is encoded only while ≥1 client is subscribed
//! to it. The source never opens streams to the client (so WebTransport's
//! server-initiated-stream limit is never hit) — clients open every stream.
//!
//! By default it serves **native iroh only** (the fleet / peer-to-peer case). Add
//! `--wt` to also serve browsers directly, or `--wt` alone for WebTransport only.
//!
//! Optional `--register-url` self-registers the sender with a fleet so it shows up
//! in the dashboard alongside fleet-managed agents.

use std::collections::HashMap;
use std::net::{Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use iroh::address_lookup::{PkarrPublisher, PkarrResolver};
use iroh::{endpoint::presets, endpoint::Connection, Endpoint, RelayMap, RelayMode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast;
use tokio::time::sleep;
use url::Url;
use web_transport_quinn::Session;

use viroh::{
    read_json, video, video::TimecodeSource, write_frame, write_json, write_meta, ClientControl,
    SourceCatalog, SourceControl, StreamDesc, StreamMeta, ALPN, FPS, HEIGHT, WIDTH,
};

#[derive(Parser, Debug, Clone)]
#[command(about = "viroh sender: demand-driven multi-track over native iroh and/or WebTransport")]
struct Args {
    /// Agent name, sent to every viewer in the stream metadata and catalog.
    #[arg(long, default_value = "viroh")]
    name: String,

    // ----- transport doors (neither given => native iroh only) -----
    /// Serve native iroh receivers (QUIC + ALPN). This is the default door.
    #[arg(long)]
    iroh: bool,
    /// Also serve browsers directly over WebTransport (HTTP/3).
    #[arg(long)]
    wt: bool,

    // ----- iroh door -----
    /// Custom iroh relay URL (e.g. https://server.viroh.net) instead of n0's.
    #[arg(long)]
    relay_url: Option<String>,
    /// Custom discovery directory (pkarr relay URL, e.g.
    /// https://directory.viroh.net/pkarr) instead of n0's. Publishes + resolves ONLY there.
    #[arg(long)]
    pkarr_relay: Option<String>,

    // ----- WebTransport door -----
    /// UDP port for direct WebTransport (HTTP/3).
    #[arg(long = "wt-port", default_value_t = 4433)]
    wt_port: u16,
    /// Hostname/IP(s) the cert is valid for. On a LAN, set this to the sender's LAN
    /// IP so the browser can reach it (e.g. --san 192.168.1.50).
    #[arg(long = "san", default_values_t = [String::from("localhost")])]
    sans: Vec<String>,
    /// TLS fullchain PEM. With --key, the browser validates normally (no hash).
    /// Omit both for a self-signed cert the browser pins via serverCertificateHashes.
    #[arg(long)]
    cert: Option<String>,
    /// TLS private key PEM (paired with --cert).
    #[arg(long)]
    key: Option<String>,

    // ----- fleet self-registration (optional; requires the iroh door) -----
    /// Fleet base URL to self-register with, e.g. https://server.viroh.net:8443.
    #[arg(long)]
    register_url: Option<String>,
    /// Bearer token for the fleet's /api/register endpoint.
    #[arg(long)]
    register_token: Option<String>,

    // ----- frame generation -----
    /// Frames per second.
    #[arg(long, default_value_t = FPS)]
    fps: u32,
    /// JPEG quality (1-100).
    #[arg(long, default_value_t = 90)]
    quality: u8,
    /// Frame width of the top ("hi") rendition; mid/lo are derived from it.
    #[arg(long, default_value_t = WIDTH)]
    width: usize,
    /// Frame height of the top ("hi") rendition; mid/lo are derived from it.
    #[arg(long, default_value_t = HEIGHT)]
    height: usize,
}

/// One rendition the source can produce: id, label, background tint, and the
/// fraction of the base resolution it renders at.
struct RenditionSpec {
    id: &'static str,
    label: &'static str,
    bg: [u8; 3],
    num: usize,
    den: usize,
}

/// The colour stand-in for real multi-resolution encoding: three renditions that
/// differ in size *and* colour so a viewer can see which track it received.
const RENDITIONS: &[RenditionSpec] = &[
    RenditionSpec { id: "hi", label: "high", bg: [40, 170, 90], num: 1, den: 1 },
    RenditionSpec { id: "mid", label: "medium", bg: [210, 150, 40], num: 2, den: 3 },
    RenditionSpec { id: "lo", label: "low", bg: [200, 70, 70], num: 1, den: 2 },
];

/// Resolved per-source rendition parameters (concrete pixel dimensions).
#[derive(Clone)]
struct Rend {
    id: String,
    bg: [u8; 3],
    width: usize,
    height: usize,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    let args = Args::parse();

    // Default door is native iroh (fleet / P2P). `--wt` adds (or, alone, selects) the
    // browser-direct door.
    let (mut do_iroh, do_wt) = (args.iroh, args.wt);
    if !do_iroh && !do_wt {
        do_iroh = true;
    }

    // Build the concrete renditions (even dimensions keep JPEG chroma happy) and
    // the catalog advertised to every client, then the shared demand-driven pool.
    let renditions: Vec<Rend> = RENDITIONS
        .iter()
        .map(|r| Rend {
            id: r.id.to_string(),
            bg: r.bg,
            width: (args.width * r.num / r.den) & !1,
            height: (args.height * r.num / r.den) & !1,
        })
        .collect();
    let catalog = SourceCatalog {
        source: args.name.clone(),
        streams: RENDITIONS
            .iter()
            .zip(&renditions)
            .map(|(r, rd)| StreamDesc {
                id: r.id.to_string(),
                kind: "video".to_string(),
                codec: "mjpeg".to_string(),
                width: rd.width,
                height: rd.height,
                fps: args.fps,
                default: r.id == "hi",
                label: r.label.to_string(),
            })
            .collect(),
    };
    let pool = Arc::new(Pool {
        quality: args.quality,
        fps: args.fps,
        name: args.name.clone(),
        started_at: chrono::Utc::now().to_rfc3339(),
        renditions: renditions.into_iter().map(|r| (r.id.clone(), r)).collect(),
        catalog: catalog.clone(),
        live: Mutex::new(HashMap::new()),
        start: Instant::now(),
    });

    println!("viroh sender ready.");
    println!("  name   : {}", args.name);
    println!(
        "  tracks : {}",
        catalog
            .streams
            .iter()
            .map(|s| format!("{}({}x{})", s.id, s.width, s.height))
            .collect::<Vec<_>>()
            .join("  ")
    );

    let mut handles = Vec::new();
    let mut node_id_opt: Option<String> = None;
    let mut wt_url: Option<String> = None;
    let mut wt_hash: Option<String> = None;

    // -------------------- native iroh door --------------------
    if do_iroh {
        let mut builder = Endpoint::builder(presets::N0).alpns(vec![ALPN.to_vec()]);
        if let Some(url) = &args.relay_url {
            let map = RelayMap::try_from_iter([url.as_str()])
                .map_err(|e| anyhow::anyhow!("invalid --relay-url {url}: {e}"))?;
            builder = builder.relay_mode(RelayMode::Custom(map));
        }
        if let Some(pkarr) = &args.pkarr_relay {
            let url: Url = pkarr
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid --pkarr-relay {pkarr}: {e}"))?;
            builder = builder
                .clear_address_lookup()
                .address_lookup(PkarrPublisher::builder(url.clone()))
                .address_lookup(PkarrResolver::builder(url));
        }
        let ep = builder.bind().await?;
        ep.online().await;
        let node_id = ep.id().to_string();

        // NOTE: the fleet sniffs "node id:" from this line — keep the substring.
        println!("  node id: {node_id}");
        match &args.relay_url {
            Some(url) => println!("  relay  : {url} (custom)"),
            None => println!("  relay  : n0 default"),
        }
        match &args.pkarr_relay {
            Some(url) => println!("  dir    : {url} (custom)"),
            None => println!("  dir    : n0 default"),
        }
        println!("  receiver: viroh-receiver {node_id}");
        node_id_opt = Some(node_id);

        let pool = pool.clone();
        handles.push(tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                let pool = pool.clone();
                tokio::spawn(async move {
                    match incoming.await {
                        Ok(conn) => {
                            let peer = conn.remote_id();
                            println!("+ [iroh] viewer connected: {peer}");
                            iroh_serve(conn, pool).await;
                            println!("- [iroh] viewer {peer} disconnected");
                        }
                        Err(e) => eprintln!("[iroh] incoming failed: {e}"),
                    }
                });
            }
        }));
    }

    // -------------------- direct WebTransport door --------------------
    if do_wt {
        let (chain, key, hash_b64) = match (&args.cert, &args.key) {
            (Some(cert), Some(key)) => {
                let (chain, key) = viroh_wt::load_pem(cert, key)?;
                (chain, key, None)
            }
            _ => {
                let id = viroh_wt::self_signed(&args.sans).context("generating self-signed identity")?;
                (id.chain, id.key, Some(id.hash_b64))
            }
        };
        let endpoint = viroh_wt::wt_server_endpoint(
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, args.wt_port)),
            chain,
            key,
        )
        .context("starting WebTransport endpoint")?;

        let host = args.sans.first().cloned().unwrap_or_else(|| "localhost".into());
        println!("  [wt]   listen : udp/{} (HTTP/3)", args.wt_port);
        println!("  [wt]   url    : https://{host}:{}", args.wt_port);
        match &hash_b64 {
            Some(hash) => {
                println!("  [wt]   cert   : self-signed (browser pins the hash)");
                println!("  [wt]   certhash: {hash}");
                println!("  [wt]   player : https://viroh.net/wt?url=https://{host}:{}&hash={hash}", args.wt_port);
                println!("  [wt]   NOTE   : self-signed cert valid <=14 days — restart to rotate.");
            }
            None => {
                println!("  [wt]   cert   : CA-trusted (browser validates normally)");
                println!("  [wt]   player : https://viroh.net/wt?url=https://{host}:{}", args.wt_port);
            }
        }
        println!("  [wt]   NOTE   : this UDP port must be reachable by the browser.");
        wt_url = Some(format!("https://{host}:{}", args.wt_port));
        wt_hash = hash_b64;

        let pool = pool.clone();
        handles.push(tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let pool = pool.clone();
                tokio::spawn(async move {
                    let session = match viroh_wt::wt_accept(incoming).await {
                        Ok(request) => match request.ok().await {
                            Ok(session) => session,
                            Err(e) => {
                                eprintln!("- [wt] session rejected: {e}");
                                return;
                            }
                        },
                        Err(e) => {
                            eprintln!("- [wt] accept failed: {e}");
                            return;
                        }
                    };
                    println!("+ [wt] browser connected");
                    wt_serve(session, pool).await;
                    println!("- [wt] browser disconnected");
                });
            }
        }));
    }

    // Self-register with a fleet (either door — the iroh node id and/or WT url+hash).
    if let Some(base) = args.register_url.clone() {
        if node_id_opt.is_some() || wt_url.is_some() {
            let mut transports = Vec::new();
            if node_id_opt.is_some() {
                transports.push("iroh".to_string());
            }
            if let Some(u) = &wt_url {
                transports.push(format!("wt-direct:{u}"));
            }
            println!("  reg    : registering with fleet {base} (heartbeat 20s)");
            tokio::spawn(register_loop(
                base,
                args.register_token.clone(),
                args.name.clone(),
                node_id_opt.clone(),
                wt_url.clone(),
                wt_hash.clone(),
                transports,
            ));
        } else {
            eprintln!("[reg] nothing to register — enable a door with --iroh and/or --wt");
        }
    } else if args.register_token.is_some() {
        eprintln!("[reg] --register-token given without --register-url; skipping registration");
    }

    println!();
    println!("Serving (Ctrl-C to quit)...");

    for h in handles {
        let _ = h.await;
    }
    Ok(())
}

/// Accepts bidi streams from one iroh viewer and serves each one on demand.
async fn iroh_serve(conn: Connection, pool: Arc<Pool>) {
    loop {
        match conn.accept_bi().await {
            Ok((send, recv)) => {
                let pool = pool.clone();
                tokio::spawn(async move {
                    let _ = serve_stream(send, recv, pool).await;
                });
            }
            Err(_) => break, // connection closed
        }
    }
}

/// Accepts bidi streams from one WebTransport browser and serves each on demand.
async fn wt_serve(session: Session, pool: Arc<Pool>) {
    loop {
        match session.accept_bi().await {
            Ok((send, recv)) => {
                let pool = pool.clone();
                tokio::spawn(async move {
                    let _ = serve_stream(send, recv, pool).await;
                });
            }
            Err(_) => break, // session closed
        }
    }
}

/// Handles one client-opened bidi stream, transport-agnostically. The first
/// message says what the stream is for: `Hello` → send the catalog; `Subscribe`
/// → stream that rendition until the client goes away.
async fn serve_stream<S, R>(mut send: S, mut recv: R, pool: Arc<Pool>) -> Result<()>
where
    S: AsyncWriteExt + Unpin,
    R: AsyncReadExt + Unpin,
{
    match read_json::<_, ClientControl>(&mut recv).await? {
        Some(ClientControl::Hello) => {
            write_json(
                &mut send,
                &SourceControl::Catalog {
                    catalog: pool.catalog.clone(),
                },
            )
            .await?;
            let _ = send.flush().await;
            let _ = send.shutdown().await; // clean finish so the client sees EOF
        }
        Some(ClientControl::Subscribe { track }) => {
            // An empty/unknown track means "the source's default rendition".
            let resolved = if pool.renditions.contains_key(&track) {
                track
            } else {
                match pool.catalog.default_stream() {
                    Some(d) => d.id.clone(),
                    None => return Ok(()),
                }
            };
            let Some(mut rx) = pool.subscribe(&resolved) else {
                return Ok(());
            };
            let desc = pool.catalog.find(&resolved).cloned().unwrap();
            let meta = StreamMeta {
                name: pool.name.clone(),
                started_at: pool.started_at.clone(),
                kind: "video only".to_string(),
                width: desc.width,
                height: desc.height,
                fps: desc.fps,
                stream: Some(resolved.clone()),
            };
            let r = stream_media(&mut send, &mut recv, &meta, &mut rx).await;
            pool.unsubscribe(&resolved);
            r?;
        }
        // Unsubscribe on a fresh stream is a no-op; None = client opened then closed.
        _ => {}
    }
    Ok(())
}

/// Writes the metadata handshake then broadcast frames until the client hangs up
/// (its send half hits EOF / reset) or a write fails.
async fn stream_media<S, R>(
    send: &mut S,
    recv: &mut R,
    meta: &StreamMeta,
    rx: &mut broadcast::Receiver<Arc<Vec<u8>>>,
) -> Result<()>
where
    S: AsyncWriteExt + Unpin,
    R: AsyncReadExt + Unpin,
{
    write_meta(send, meta).await?;
    let mut probe = [0u8; 1];
    loop {
        tokio::select! {
            // The client closing its send half (or the whole stream) means it's
            // done with this track — stop, which drops our subscription.
            _ = recv.read(&mut probe) => break,
            r = rx.recv() => match r {
                Ok(frame) => {
                    if write_frame(send, &frame).await.is_err() {
                        break; // receiver hung up
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            },
        }
    }
    Ok(())
}

/// A shared JPEG frame handed to every subscriber of a track.
type SharedJpeg = Arc<Vec<u8>>;

/// One running encoder, shared by all subscribers of a track. Ref-counted:
/// spawned on the first subscribe, aborted when the last subscriber leaves.
struct Track {
    tx: broadcast::Sender<SharedJpeg>,
    subs: usize,
    task: tokio::task::JoinHandle<()>,
}

/// The demand-driven rendition pool. Encoders exist only while subscribed.
struct Pool {
    quality: u8,
    fps: u32,
    name: String,
    started_at: String,
    renditions: HashMap<String, Rend>,
    catalog: SourceCatalog,
    live: Mutex<HashMap<String, Track>>,
    /// Shared clock so every rendition shows the same timecode.
    start: Instant,
}

impl Pool {
    /// Subscribe to `track`, spawning its encoder if this is the first client.
    fn subscribe(self: &Arc<Self>, track: &str) -> Option<broadcast::Receiver<SharedJpeg>> {
        let rend = self.renditions.get(track)?.clone();
        let mut live = self.live.lock().unwrap();
        if let Some(t) = live.get_mut(track) {
            t.subs += 1;
            return Some(t.tx.subscribe());
        }
        let (tx, rx) = broadcast::channel(8);
        let task = tokio::spawn(encode_loop(rend, self.quality, self.fps, self.start, tx.clone()));
        println!("  ↑ track {track} started (1 subscriber)");
        live.insert(track.to_string(), Track { tx, subs: 1, task });
        Some(rx)
    }

    /// Release one subscription to `track`; stop its encoder when it hits zero.
    fn unsubscribe(&self, track: &str) {
        let mut live = self.live.lock().unwrap();
        if let Some(t) = live.get_mut(track) {
            t.subs -= 1;
            if t.subs == 0 {
                if let Some(t) = live.remove(track) {
                    t.task.abort();
                    println!("  ↓ track {track} stopped (no subscribers)");
                }
            }
        }
    }
}

/// Encodes one rendition continuously into a broadcast channel while it lives.
async fn encode_loop(
    rend: Rend,
    quality: u8,
    fps: u32,
    start: Instant,
    tx: broadcast::Sender<SharedJpeg>,
) {
    let mut src = TimecodeSource::new(rend.width, rend.height, fps).with_background(rend.bg);
    let frame_dur = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
    let mut next = Instant::now();
    loop {
        let frame = src.render(start.elapsed().as_millis());
        match video::encode_jpeg(&frame, quality) {
            Ok(jpeg) => {
                let _ = tx.send(Arc::new(jpeg));
            }
            Err(e) => {
                eprintln!("encode error on track {}: {e}", rend.id);
                break;
            }
        }
        next += frame_dur;
        let now = Instant::now();
        if next > now {
            sleep(next - now).await;
        } else {
            next = now;
        }
    }
}

/// Periodically POSTs this sender to a fleet's `/api/register` so it appears in the
/// dashboard as an unmanaged source. The fleet expires the entry if heartbeats stop.
#[allow(clippy::too_many_arguments)]
async fn register_loop(
    base: String,
    token: Option<String>,
    name: String,
    node_id: Option<String>,
    wt_url: Option<String>,
    wt_hash: Option<String>,
    transports: Vec<String>,
) {
    let url = format!("{}/api/register", base.trim_end_matches('/'));
    let client = match reqwest::Client::builder().build() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[reg] client build failed: {e}");
            return;
        }
    };
    let mut body = serde_json::json!({
        "name": name,
        "transports": transports,
        "tags": [],
    });
    if let Some(nid) = &node_id {
        body["node_id"] = serde_json::json!(nid);
    }
    if let Some(u) = &wt_url {
        body["wt"] = serde_json::json!({ "url": u, "hash": wt_hash });
    }
    loop {
        let mut req = client.post(&url).json(&body);
        if let Some(t) = &token {
            req = req.bearer_auth(t);
        }
        match req.send().await {
            Ok(r) if r.status().is_success() => {}
            Ok(r) => eprintln!("[reg] fleet returned {}", r.status()),
            Err(e) => eprintln!("[reg] {e}"),
        }
        sleep(Duration::from_secs(20)).await;
    }
}
