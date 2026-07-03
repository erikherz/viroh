//! viroh-wt-sender — **Type A**: a WebTransport server that streams the viroh
//! Motion-JPEG protocol *straight to a browser*, with **no relay or gateway in
//! the path**. The browser pins our self-signed cert via `serverCertificateHashes`,
//! so the connection is direct and there is no third party that can see or MITM
//! the video.
//!
//! Use this when the sender is reachable (public IP, or a port you control). For
//! senders behind NAT, use `viroh-relay` instead. See `docs/browser-transport.md`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::Engine;
use clap::Parser;
use tokio::io::AsyncWriteExt;
use tokio::time::sleep;
use wtransport::endpoint::IncomingSession;
use wtransport::tls::Sha256DigestFmt;
use wtransport::{Endpoint, Identity, ServerConfig};

use viroh::{video, video::TimecodeSource, StreamMeta, FPS, HEIGHT, WIDTH};

#[derive(Parser, Debug, Clone)]
#[command(about = "Stream synthetic timecode video directly to browsers over WebTransport")]
struct Args {
    /// Agent name, sent to the browser in the stream metadata.
    #[arg(long, default_value = "viroh-wt")]
    name: String,
    /// UDP port to serve WebTransport (HTTP/3) on.
    #[arg(long, default_value_t = 4433)]
    port: u16,
    /// Hostname/IP(s) the cert is valid for and that the browser will dial.
    /// Include the public DNS name or IP the browser actually connects to.
    #[arg(long = "san", default_values_t = [String::from("localhost")])]
    sans: Vec<String>,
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

    // ECDSA P-256, <=2 week validity: exactly what a browser's
    // `serverCertificateHashes` requires.
    let identity = Identity::self_signed(&args.sans).context("generating self-signed identity")?;

    // SHA-256 of the leaf certificate is what the browser pins.
    let leaf = &identity.certificate_chain().as_slice()[0];
    let hash = leaf.hash();
    let hash_b64 = base64::engine::general_purpose::STANDARD.encode(hash.as_ref());
    let hash_hex = hash.fmt(Sha256DigestFmt::DottedHex);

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

    let config = ServerConfig::builder()
        .with_bind_default(args.port)
        .with_identity(identity)
        .build();
    let server = Endpoint::server(config).context("starting WebTransport endpoint")?;

    let host = args.sans.first().cloned().unwrap_or_else(|| "localhost".into());
    println!("viroh WebTransport sender ready (Type A: direct, no relay).");
    println!("  name     : {}", args.name);
    println!("  listen   : udp/{}  (HTTP/3)", args.port);
    println!("  url      : https://{host}:{}", args.port);
    println!("  certhash : {hash_b64}   (base64 sha-256 — the browser pins this)");
    println!("  certhex  : {hash_hex}");
    println!(
        "  source   : {}x{} @ {}fps jpeg q{}",
        args.width, args.height, args.fps, args.quality
    );
    println!("  player   : open wt_player.html?url=https://{host}:{}&hash={hash_b64}", args.port);
    println!("  NOTE     : cert valid <=14 days (browser rule) — restart to rotate.");
    println!("  NOTE     : this UDP port must be reachable by the browser (open the AWS SG for public use).");
    println!();
    println!("Waiting for browsers (Ctrl-C to quit)...");

    loop {
        let incoming = server.accept().await;
        let meta = meta.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(incoming, cfg, meta).await {
                eprintln!("- session ended: {e}");
            }
        });
    }
}

/// Accepts one browser WebTransport session and streams meta + frames until it
/// disconnects.
async fn handle(incoming: IncomingSession, cfg: FrameCfg, meta: Arc<StreamMeta>) -> Result<()> {
    let request = incoming.await?;
    let conn = request.accept().await?;
    let peer = conn.remote_address();
    println!("+ browser connected: {peer}");

    // Server-initiated unidirectional stream carries the video to the browser.
    let opening = conn.open_uni().await?;
    let mut stream = opening.await?;

    // Reuse the exact viroh wire protocol: StreamMeta then [u32 len][jpeg] frames.
    viroh::write_meta(&mut stream, &meta).await?;

    let mut src = TimecodeSource::new(cfg.width, cfg.height, cfg.fps);
    let start = Instant::now();
    let frame_dur = Duration::from_secs_f64(1.0 / cfg.fps.max(1) as f64);
    let mut next = Instant::now();

    loop {
        let frame = src.render(start.elapsed().as_millis());
        let jpeg = video::encode_jpeg(&frame, cfg.quality)?;

        // A write error means the browser hung up; that's a normal exit.
        if viroh::write_frame(&mut stream, &jpeg).await.is_err() {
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

    let _ = stream.flush().await;
    println!("- browser {peer} disconnected");
    Ok(())
}
