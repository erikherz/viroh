//! viroh-relay — **Type B**: a self-hosted relay that lets browsers watch a viroh
//! sender that is behind NAT (a DHCP camera / IoT device). The sender dials the
//! relay over iroh; the browser connects to the relay over WebTransport.
//!
//! This runs on the **customer's** box, with the **customer's own** Let's Encrypt
//! cert — there is no Vivoh-operated service in the path. The relay only forwards
//! the already-encrypted iroh stream's frames; it is the single point the customer
//! themselves controls. See `docs/browser-transport.md`.
//!
//! Browser URL: `https://<relay-host>:<port>/watch/<sender-node-id>`

use std::str::FromStr;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use base64::Engine;
use clap::Parser;
use iroh::{endpoint::presets, Endpoint, EndpointId};
use tokio::io::AsyncWriteExt;
use wtransport::endpoint::IncomingSession;
use wtransport::{Endpoint as WtEndpoint, Identity, ServerConfig};

use viroh::{read_frame, read_meta, ALPN};

#[derive(Parser, Debug)]
#[command(about = "Self-hosted relay: browsers watch NAT'd viroh senders over WebTransport")]
struct Args {
    /// UDP port for browser WebTransport (HTTP/3).
    #[arg(long, default_value_t = 4433)]
    port: u16,
    /// Path to TLS fullchain PEM (e.g. Let's Encrypt fullchain.pem). If omitted,
    /// a self-signed cert is generated and its hash printed (local testing only).
    #[arg(long)]
    cert: Option<String>,
    /// Path to TLS private key PEM (e.g. Let's Encrypt privkey.pem).
    #[arg(long)]
    key: Option<String>,
    /// SAN(s) for the self-signed fallback cert (when --cert is not given).
    #[arg(long = "san", default_values_t = [String::from("localhost")])]
    sans: Vec<String>,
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

    // iroh client used to dial senders by node id. Relay-only iroh is fine here —
    // the relay just needs to reach the sender over the iroh network.
    let iroh_ep = Endpoint::builder(presets::N0).bind().await?;
    iroh_ep.online().await;
    let iroh_ep = Arc::new(iroh_ep);

    let identity = match (&args.cert, &args.key) {
        (Some(cert), Some(key)) => Identity::load_pemfiles(cert, key)
            .await
            .with_context(|| format!("loading TLS cert {cert} / key {key}"))?,
        _ => {
            let id = Identity::self_signed(&args.sans).context("self-signed identity")?;
            let hash = id.certificate_chain().as_slice()[0].hash();
            let b64 = base64::engine::general_purpose::STANDARD.encode(hash.as_ref());
            println!("  (no --cert given) using SELF-SIGNED cert; browser certhash: {b64}");
            id
        }
    };

    let config = ServerConfig::builder()
        .with_bind_default(args.port)
        .with_identity(identity)
        .build();
    let server = WtEndpoint::server(config).context("starting WebTransport endpoint")?;

    println!("viroh-relay ready (Type B: self-hosted, no external service in the path).");
    println!("  listen : udp/{} (HTTP/3 WebTransport)", args.port);
    println!("  browse : https://<this-host>:{}/watch/<sender-node-id>", args.port);
    println!("  NOTE   : open this UDP port to the internet (AWS security group etc.).");
    println!();
    println!("Waiting for browsers (Ctrl-C to quit)...");

    loop {
        let incoming = server.accept().await;
        let iroh_ep = iroh_ep.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(incoming, iroh_ep).await {
                eprintln!("- session ended: {e}");
            }
        });
    }
}

/// Bridges one browser session to the sender named in its request path.
async fn handle(incoming: IncomingSession, iroh_ep: Arc<Endpoint>) -> Result<()> {
    let request = incoming.await?;

    // Path is like `/watch/<node_id>`; take the last non-empty segment.
    let path = request.path().to_string();
    let node_id = path
        .split('?')
        .next()
        .unwrap_or("")
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or("");
    let id = EndpointId::from_str(node_id)
        .map_err(|_| anyhow!("bad or missing sender node id in path {path:?}"))?;

    let conn = request.accept().await?;
    let peer = conn.remote_address();
    println!("+ browser {peer} -> sender {id}");

    // Dial the sender over iroh and read its metadata + frames.
    let sender_conn = iroh_ep
        .connect(id, ALPN)
        .await
        .with_context(|| format!("dialing sender {id}"))?;
    let mut recv = sender_conn.accept_uni().await?;
    let meta = read_meta(&mut recv).await?;

    // Open a WebTransport stream to the browser and replay the same wire protocol.
    let opening = conn.open_uni().await?;
    let mut out = opening.await?;
    viroh::write_meta(&mut out, &meta).await?;

    while let Some(frame) = read_frame(&mut recv).await? {
        if viroh::write_frame(&mut out, &frame).await.is_err() {
            break;
        }
    }

    let _ = out.flush().await;
    println!("- browser {peer} disconnected");
    Ok(())
}
