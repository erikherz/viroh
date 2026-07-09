//! viroh-relay — **Type B**: a self-hosted relay that lets browsers watch a viroh
//! sender behind NAT (a DHCP camera / IoT device). The sender dials the relay over
//! iroh; the browser connects to the relay over WebTransport.
//!
//! Runs on the **customer's** box with the **customer's own** Let's Encrypt cert —
//! no third-party service in the path. Built on `web-transport-quinn` (MoQ stack).
//!
//! Browser URL: `https://<relay-host>:<port>/watch/<sender-node-id>`

use std::net::{Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use iroh::address_lookup::{PkarrPublisher, PkarrResolver};
use iroh::{endpoint::presets, Endpoint, EndpointId, RelayMap, RelayMode};
use tokio::io::AsyncWriteExt;
use url::Url;
use web_transport_quinn::Request;

use viroh::{read_frame, read_meta, write_json, ClientControl, ALPN};

#[derive(Parser, Debug)]
#[command(about = "Self-hosted relay: browsers watch NAT'd viroh senders over WebTransport")]
struct Args {
    /// UDP port for browser WebTransport (HTTP/3).
    #[arg(long, default_value_t = 4433)]
    port: u16,
    /// Path to TLS fullchain PEM (e.g. Let's Encrypt fullchain.pem). If omitted, a
    /// self-signed cert is generated and its hash printed (local testing only).
    #[arg(long)]
    cert: Option<String>,
    /// Path to TLS private key PEM (e.g. Let's Encrypt privkey.pem).
    #[arg(long)]
    key: Option<String>,
    /// SAN(s) for the self-signed fallback cert (when --cert is not given).
    #[arg(long = "san", default_values_t = [String::from("localhost")])]
    sans: Vec<String>,
    /// Custom iroh relay URL for dialing senders (e.g. https://server.viroh.net).
    /// Use the SAME relay the senders are homed on so discovery/connectivity works.
    #[arg(long)]
    relay_url: Option<String>,
    /// Custom discovery directory (pkarr relay URL, e.g.
    /// https://directory.viroh.net/pkarr) for resolving senders. Use the SAME
    /// directory the senders publish to, instead of n0's.
    #[arg(long)]
    pkarr_relay: Option<String>,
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

    // iroh client used to dial senders by node id. Mirror the fleet's endpoint:
    // n0 presets (for DNS discovery) plus, optionally, the same custom relay the
    // senders are homed on.
    let mut ep_builder = Endpoint::builder(presets::N0);
    if let Some(url) = &args.relay_url {
        let map = RelayMap::try_from_iter([url.as_str()])
            .map_err(|e| anyhow!("invalid --relay-url {url}: {e}"))?;
        ep_builder = ep_builder.relay_mode(RelayMode::Custom(map));
    }
    if let Some(pkarr) = &args.pkarr_relay {
        // Resolve senders through our own directory instead of n0 — must match
        // the directory the senders publish to.
        let url: Url = pkarr
            .parse()
            .map_err(|e| anyhow!("invalid --pkarr-relay {pkarr}: {e}"))?;
        ep_builder = ep_builder
            .clear_address_lookup()
            .address_lookup(PkarrPublisher::builder(url.clone()))
            .address_lookup(PkarrResolver::builder(url));
    }
    let iroh_ep = ep_builder.bind().await?;
    iroh_ep.online().await;
    let iroh_ep = Arc::new(iroh_ep);

    let (chain, key) = match (&args.cert, &args.key) {
        (Some(cert), Some(key)) => viroh_wt::load_pem(cert, key)?,
        _ => {
            let id = viroh_wt::self_signed(&args.sans)?;
            println!("  (no --cert given) using SELF-SIGNED cert; browser certhash: {}", id.hash_b64);
            (id.chain, id.key)
        }
    };

    let endpoint = viroh_wt::wt_server_endpoint(
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, args.port)),
        chain,
        key,
    )
    .context("starting WebTransport endpoint")?;

    println!("viroh-relay ready (Type B: self-hosted, no external service in the path).");
    println!("  listen : udp/{} (HTTP/3 WebTransport, web-transport-quinn)", args.port);
    println!("  browse : https://<this-host>:{}/watch/<sender-node-id>", args.port);
    println!("  NOTE   : open this UDP port to the internet (AWS security group etc.).");
    println!();
    println!("Waiting for browsers (Ctrl-C to quit)...");

    while let Some(incoming) = endpoint.accept().await {
        let iroh_ep = iroh_ep.clone();
        tokio::spawn(async move {
            let request = match viroh_wt::wt_accept(incoming).await {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("- accept failed: {e}");
                    return;
                }
            };
            if let Err(e) = handle(request, iroh_ep).await {
                eprintln!("- session ended: {e}");
            }
        });
    }

    Ok(())
}

/// Human-readable description of how iroh is currently reaching the sender: a
/// holepunched direct UDP path, or traffic relayed through the iroh relay server
/// (the fallback that keeps a symmetric-NAT sender — one that never knew its own
/// public IP — reachable). A connection can briefly hold both during migration.
fn describe_path(conn: &iroh::endpoint::Connection) -> String {
    use iroh::TransportAddr;
    let paths = conn.paths();
    if paths.is_empty() {
        return "no path yet".to_string();
    }
    let mut parts = Vec::new();
    for p in paths.iter() {
        parts.push(match p.remote_addr() {
            TransportAddr::Ip(s) => format!("DIRECT (holepunched) -> {s}"),
            TransportAddr::Relay(url) => format!("RELAYED via iroh relay {url}"),
            TransportAddr::Custom(_) => "custom transport".to_string(),
            _ => "unknown transport".to_string(),
        });
    }
    parts.join(" + ")
}

/// Bridges one browser session to the sender named in its request path. The track
/// (rendition) comes from `?stream=hi|mid|lo`; omitted ⇒ the source's default.
async fn handle(request: Request, iroh_ep: Arc<Endpoint>) -> Result<()> {
    // Path is like `/watch/<node_id>`; take the last non-empty segment.
    let url = request.url.clone();
    let path = url.path().to_string();
    let node_id = path
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or("");
    let id = EndpointId::from_str(node_id)
        .map_err(|_| anyhow!("bad or missing sender node id in path {path:?}"))?;
    let track = url
        .query_pairs()
        .find(|(k, _)| k == "stream")
        .map(|(_, v)| v.to_string())
        .unwrap_or_default();

    let session = request.ok().await?;
    println!("+ browser -> sender {id} (track {track:?})");

    // Dial the sender over iroh. The sender never told us (or itself) its public IP
    // — iroh reaches it by node id, via a holepunched DIRECT path or by RELAYING
    // through the iroh relay server.
    let sender_conn = iroh_ep
        .connect(id, ALPN)
        .await
        .with_context(|| format!("dialing sender {id}"))?;
    println!("  iroh path to {id}: {}", describe_path(&sender_conn));

    // Demand-driven subscribe: open a media bidi and ask for the track. `ctl` (the
    // send half) is kept alive for the whole bridge so the subscription persists;
    // dropping it when the browser leaves stops the source's encoder.
    let (mut ctl, mut recv) = sender_conn.open_bi().await?;
    write_json(&mut ctl, &ClientControl::Subscribe { track }).await?;
    let _ = ctl.flush().await;
    let meta = read_meta(&mut recv).await?;

    // The browser opens a bidirectional stream once its session is ready; we write
    // the replayed wire protocol to our send half. (Server-initiated streams get
    // buffered pre-handshake by Chrome and kill the session — see sender.rs.)
    let (mut out, _recv) = session.accept_bi().await?;
    viroh::write_meta(&mut out, &meta).await?;

    // iroh usually starts on the relay and upgrades to a direct path once
    // holepunching completes; log the path again a little way into the stream.
    let mut n: u64 = 0;
    let mut logged_upgrade = false;
    while let Some(frame) = read_frame(&mut recv).await? {
        if !logged_upgrade && n == 60 {
            println!("  iroh path to {id} (settled): {}", describe_path(&sender_conn));
            logged_upgrade = true;
        }
        n += 1;
        if viroh::write_frame(&mut out, &frame).await.is_err() {
            break;
        }
    }

    println!("- browser (sender {id}) disconnected");
    Ok(())
}
