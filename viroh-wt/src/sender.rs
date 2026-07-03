//! viroh-wt-sender — **Type A**: a WebTransport server that streams the viroh
//! Motion-JPEG protocol *straight to a browser*, with **no relay or gateway in
//! the path**. The browser pins our self-signed cert via `serverCertificateHashes`.
//!
//! Built on the MoQ-ecosystem `web-transport-quinn` stack, which tracks the current
//! WebTransport-over-HTTP/3 draft that browsers speak. See `docs/browser-transport.md`.

use std::net::{Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use tokio::time::sleep;
use web_transport_quinn::Session;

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
    /// Hostname/IP(s) the cert is valid for. With `serverCertificateHashes` the
    /// browser pins by hash, so this is informational, but include the real host.
    #[arg(long = "san", default_values_t = [String::from("localhost")])]
    sans: Vec<String>,
    /// TLS fullchain PEM (e.g. Let's Encrypt). If given with --key, the browser
    /// validates the cert normally and NO cert hash is needed. Preferred when the
    /// sender has a real cert for its hostname (like moq relays on :443).
    #[arg(long)]
    cert: Option<String>,
    /// TLS private key PEM (paired with --cert).
    #[arg(long)]
    key: Option<String>,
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

    // Real CA cert (browser validates normally, no hash) when --cert/--key given;
    // otherwise a self-signed cert the browser pins via serverCertificateHashes.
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

    let endpoint = viroh_wt::wt_server_endpoint(
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, args.port)),
        chain,
        key,
    )
    .context("starting WebTransport endpoint")?;

    let host = args.sans.first().cloned().unwrap_or_else(|| "localhost".into());
    println!("viroh WebTransport sender ready (Type A: direct, no relay).");
    println!("  name     : {}", args.name);
    println!("  listen   : udp/{}  (HTTP/3, web-transport-quinn)", args.port);
    println!("  url      : https://{host}:{}", args.port);
    println!(
        "  source   : {}x{} @ {}fps jpeg q{}",
        args.width, args.height, args.fps, args.quality
    );
    match &hash_b64 {
        Some(hash) => {
            println!("  cert     : self-signed (browser pins the hash)");
            println!("  certhash : {hash}");
            println!("  player   : https://viroh.net/wt?url=https://{host}:{}&hash={hash}", args.port);
            println!("  NOTE     : self-signed cert valid <=14 days — restart to rotate.");
        }
        None => {
            println!("  cert     : CA-trusted (real cert; browser validates normally)");
            println!("  player   : https://viroh.net/wt?url=https://{host}:{}", args.port);
        }
    }
    println!("  NOTE     : this UDP port must be reachable by the browser (open the AWS SG for public use).");
    println!();
    println!("Waiting for browsers (Ctrl-C to quit)...");

    while let Some(incoming) = endpoint.accept().await {
        let meta = meta.clone();
        tokio::spawn(async move {
            let session = match viroh_wt::wt_accept(incoming).await {
                Ok(request) => match request.ok().await {
                    Ok(session) => session,
                    Err(e) => {
                        eprintln!("- session rejected: {e}");
                        return;
                    }
                },
                Err(e) => {
                    eprintln!("- accept failed: {e}");
                    return;
                }
            };
            println!("+ browser connected");
            if let Err(e) = serve(session, cfg, meta).await {
                println!("- browser ended: {e}");
            } else {
                println!("- browser disconnected");
            }
        });
    }

    Ok(())
}

/// Streams metadata then synthetic frames to one browser until it goes away.
async fn serve(session: Session, cfg: FrameCfg, meta: Arc<StreamMeta>) -> Result<()> {
    // The BROWSER opens a bidirectional stream once its WebTransport session is
    // fully established; we write video to our send half. Opening a *server*-initiated
    // stream here instead makes Chrome buffer it before the handshake completes,
    // trip WEBTRANSPORT_BUFFERED_STREAMS_LIMIT, and fail with "Opening handshake
    // failed" ~4s later. moq-relay works because its data flow is client-initiated.
    let (mut send, _recv) = session.accept_bi().await?;

    // Reuse the exact viroh wire protocol: StreamMeta then [u32 len][jpeg] frames.
    viroh::write_meta(&mut send, &meta).await?;

    let mut src = TimecodeSource::new(cfg.width, cfg.height, cfg.fps);
    let start = Instant::now();
    let frame_dur = Duration::from_secs_f64(1.0 / cfg.fps.max(1) as f64);
    let mut next = Instant::now();

    loop {
        let frame = src.render(start.elapsed().as_millis());
        let jpeg = video::encode_jpeg(&frame, cfg.quality)?;

        // A write error means the browser hung up; that's a normal exit.
        if viroh::write_frame(&mut send, &jpeg).await.is_err() {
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
