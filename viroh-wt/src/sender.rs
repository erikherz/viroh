//! `viroh-sender` — one sender, up to **two doors**, one encoder:
//!
//!  * **native iroh** (QUIC + `viroh/mjpeg/1` ALPN) — for `viroh-receiver`, the
//!    WebTransport bridge, and remote viewers (NAT-traversed via a relay/directory).
//!  * **direct WebTransport** (HTTP/3) — for a browser that can already *reach* the
//!    sender (same LAN, a public port), trusting it via a self-signed cert hash.
//!
//! By default it serves **native iroh only** (the fleet / peer-to-peer case). Add
//! `--wt` to also serve browsers directly, or `--wt` alone for WebTransport only.
//! On a LAN the WebTransport door is the best path: no NAT, so no relay, no
//! directory, no hole-punch — the video never leaves the network.
//!
//! Optional `--register-url` self-registers the sender with a fleet so it shows up
//! in the dashboard alongside fleet-managed agents.

use std::net::{Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use iroh::address_lookup::{PkarrPublisher, PkarrResolver};
use iroh::{endpoint::presets, endpoint::Connection, Endpoint, RelayMap, RelayMode};
use tokio::io::AsyncWriteExt;
use tokio::time::sleep;
use url::Url;
use web_transport_quinn::Session;

use viroh::{video, video::TimecodeSource, StreamMeta, ALPN, FPS, HEIGHT, WIDTH};

#[derive(Parser, Debug, Clone)]
#[command(about = "viroh sender: native iroh and/or direct WebTransport, one encoder")]
struct Args {
    /// Agent name, sent to every viewer in the stream metadata.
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
    /// The fleet lists this sender as an (unmanaged) source it can serve to browsers.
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
    /// Frame width in pixels.
    #[arg(long, default_value_t = WIDTH)]
    width: usize,
    /// Frame height in pixels.
    #[arg(long, default_value_t = HEIGHT)]
    height: usize,
}

/// Frame-generation parameters (the `Copy` subset of [`Args`]).
#[derive(Clone, Copy)]
struct FrameCfg {
    fps: u32,
    quality: u8,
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

    let cfg = FrameCfg {
        fps: args.fps,
        quality: args.quality,
        width: args.width,
        height: args.height,
    };
    let meta = Arc::new(StreamMeta {
        name: args.name.clone(),
        started_at: chrono::Utc::now().to_rfc3339(),
        kind: "video only".to_string(),
        width: args.width,
        height: args.height,
        fps: args.fps,
    });

    println!("viroh sender ready.");
    println!("  name   : {}", args.name);
    println!(
        "  source : {}x{} @ {}fps jpeg q{}",
        args.width, args.height, args.fps, args.quality
    );

    let mut handles = Vec::new();
    // Collected across the two doors, then handed to the fleet registration below.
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

        let meta = meta.clone();
        handles.push(tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                let meta = meta.clone();
                tokio::spawn(async move {
                    match incoming.await {
                        Ok(conn) => {
                            let peer = conn.remote_id();
                            println!("+ [iroh] receiver connected: {peer}");
                            match iroh_serve(conn, cfg, meta).await {
                                Ok(()) => println!("- [iroh] receiver {peer} disconnected"),
                                Err(e) => println!("- [iroh] receiver {peer} ended: {e}"),
                            }
                        }
                        Err(e) => eprintln!("[iroh] incoming failed: {e}"),
                    }
                });
            }
        }));
    }

    // -------------------- direct WebTransport door --------------------
    if do_wt {
        // Real CA cert when --cert/--key given; otherwise self-signed + hash pin.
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

        let meta = meta.clone();
        handles.push(tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let meta = meta.clone();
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
                    match wt_serve(session, cfg, meta).await {
                        Ok(()) => println!("- [wt] browser disconnected"),
                        Err(e) => println!("- [wt] browser ended: {e}"),
                    }
                });
            }
        }));
    }

    // Self-register with a fleet (works with either door — the iroh node id and/or
    // the WebTransport-direct url+hash, whichever we have).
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

    // Run every enabled door until it stops.
    for h in handles {
        let _ = h.await;
    }
    Ok(())
}

/// Serves one native iroh receiver over a fresh uni-stream.
async fn iroh_serve(conn: Connection, cfg: FrameCfg, meta: Arc<StreamMeta>) -> Result<()> {
    let mut send = conn.open_uni().await?;
    stream_video(&mut send, cfg, meta).await
}

/// Serves one browser over the WebTransport session's browser-initiated bi-stream.
async fn wt_serve(session: Session, cfg: FrameCfg, meta: Arc<StreamMeta>) -> Result<()> {
    // The browser opens the stream once its session is ready (a server-initiated
    // stream would trip Chrome's buffered-streams limit — see the relay/browser notes).
    let (mut send, _recv) = session.accept_bi().await?;
    stream_video(&mut send, cfg, meta).await
}

/// The one encoder: metadata handshake, then `[u32 len][jpeg]` frames, over any
/// writer (iroh uni-stream or WebTransport send-half — both are `AsyncWrite`).
async fn stream_video<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    cfg: FrameCfg,
    meta: Arc<StreamMeta>,
) -> Result<()> {
    viroh::write_meta(w, &meta).await?;

    let mut src = TimecodeSource::new(cfg.width, cfg.height, cfg.fps);
    let start = Instant::now();
    let frame_dur = Duration::from_secs_f64(1.0 / cfg.fps.max(1) as f64);
    let mut next = Instant::now();

    loop {
        let frame = src.render(start.elapsed().as_millis());
        let jpeg = video::encode_jpeg(&frame, cfg.quality)?;

        // A write error means the viewer hung up; that's a normal exit.
        if viroh::write_frame(w, &jpeg).await.is_err() {
            break;
        }

        next += frame_dur;
        let now = Instant::now();
        if next > now {
            sleep(next - now).await;
        } else {
            next = now;
        }
    }
    Ok(())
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
        // wt-direct address + (self-signed) cert hash the browser pins.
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
