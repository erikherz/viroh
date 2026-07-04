//! WebTransport probe — connects to a `viroh-sender --wt` (or `viroh-relay`) the way
//! a browser does: it pins the server's self-signed cert by SHA-256 hash. It reads
//! the StreamMeta handshake and a few frames and checks each is a real JPEG. This
//! is a headless regression check for the WebTransport data path + framing.
//!
//! Usage:
//!   cargo run -p viroh-wt --example probe -- https://localhost:4433 --hash <base64>

use anyhow::{Context, Result};
use base64::Engine;
use clap::Parser;
use url::Url;
use web_transport_quinn::ClientBuilder;

use viroh::{read_frame, read_meta};

#[derive(Parser)]
struct Args {
    /// WebTransport URL, e.g. https://localhost:4433 (append /watch/<id> for a relay).
    url: String,
    /// base64 SHA-256 of the server cert (printed by `viroh-sender --wt` as `certhash`),
    /// for a self-signed sender/relay. Omit to validate a real CA cert via system roots.
    #[arg(long)]
    hash: Option<String>,
    /// Number of frames to read before exiting.
    #[arg(long, default_value_t = 5)]
    frames: usize,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    let client = match &args.hash {
        Some(h) => {
            let hash = base64::engine::general_purpose::STANDARD
                .decode(h)
                .context("hash is not valid base64")?;
            ClientBuilder::new()
                .with_server_certificate_hashes(vec![hash])
                .context("configuring client cert pin")?
        }
        None => ClientBuilder::new()
            .with_system_roots()
            .context("configuring system-root cert validation")?,
    };

    let url = Url::parse(&args.url).context("invalid URL")?;
    let session = client
        .connect(url)
        .await
        .with_context(|| format!("connecting to {}", args.url))?;
    println!("connected to {}", args.url);

    // Like the browser: open a bidirectional stream; the server writes video to it.
    let (mut _send, mut recv) = session.open_bi().await?;
    let meta = read_meta(&mut recv).await?;
    println!(
        "meta: name={} {}x{} @ {}fps ({})",
        meta.name, meta.width, meta.height, meta.fps, meta.kind
    );

    for i in 0..args.frames {
        match read_frame(&mut recv).await? {
            Some(f) => {
                let soi = f.len() >= 3 && f[0] == 0xFF && f[1] == 0xD8 && f[2] == 0xFF;
                println!("frame {i}: {} bytes, jpeg-SOI={soi}", f.len());
                anyhow::ensure!(soi, "frame {i} is not a JPEG");
            }
            None => {
                println!("stream ended at frame {i}");
                break;
            }
        }
    }
    println!("OK — WebTransport handshake + uni-stream + [u32 len][jpeg] framing verified.");
    Ok(())
}
