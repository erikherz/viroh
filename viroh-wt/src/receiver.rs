//! `viroh-receiver` — dials a sender and renders its Motion-JPEG stream as colored
//! ASCII art in the terminal. Two ways to reach a sender:
//!
//!  * **native iroh** — `viroh-receiver <node-id>` dials the sender by its iroh
//!    EndpointId (works across NATs via a relay/directory).
//!  * **WebTransport** — `viroh-receiver --wt <url> [--hash <b64>]` connects the way
//!    a browser does: to a WebTransport-direct sender (`viroh-sender --wt`) or to the
//!    relay bridge (`.../watch/<node-id>`), pinning a self-signed cert by hash.
//!
//! Either way the frames are the same `[u32 len][jpeg]` protocol, so the decode +
//! terminal renderer are shared.

use std::io::{self, Write};
use std::str::FromStr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::Engine;
use clap::Parser;
use crossterm::{cursor, event, execute, terminal};
use iroh::address_lookup::{PkarrPublisher, PkarrResolver};
use iroh::{endpoint::presets, Endpoint, EndpointId, RelayMap, RelayMode};
use tokio::io::AsyncReadExt;
use url::Url;
use web_transport_quinn::ClientBuilder;

use viroh::{read_frame, read_meta, render, render::ColorMode, video, StreamMeta, ALPN};

#[derive(Parser, Debug)]
#[command(about = "Render a viroh sender's video as terminal ASCII art (iroh or WebTransport)")]
struct Args {
    /// The sender's iroh node id (printed by viroh-sender). Omit when using --wt.
    node_id: Option<String>,
    /// Connect over WebTransport to this URL instead of iroh, e.g.
    /// https://192.168.1.50:4433 (a --wt sender) or https://relay:4433/watch/<id>.
    #[arg(long)]
    wt: Option<String>,
    /// base64 SHA-256 of the server cert (the sender's `certhash`), for a self-signed
    /// WebTransport server. Omit to validate a real CA cert via system roots.
    #[arg(long)]
    hash: Option<String>,
    /// Use a custom iroh relay (e.g. https://server.viroh.net) instead of n0's.
    #[arg(long)]
    relay_url: Option<String>,
    /// Use a custom discovery directory — a pkarr relay URL, e.g.
    /// https://directory.viroh.net/pkarr — instead of n0's.
    #[arg(long)]
    pkarr_relay: Option<String>,
    /// Color output mode. `auto` uses 24-bit if $COLORTERM advertises it, else
    /// 256-color (correct on macOS Terminal, which lacks 24-bit support).
    #[arg(long, value_enum, default_value_t = ColorArg::Auto)]
    color: ColorArg,
    /// Use the ASCII character ramp instead of half-block pixels. Half-blocks
    /// (the default) have double the vertical resolution and read much better.
    #[arg(long)]
    ascii: bool,
}

#[derive(Copy, Clone, Debug, clap::ValueEnum)]
enum ColorArg {
    /// Detect from $COLORTERM; fall back to 256-color.
    Auto,
    /// 24-bit truecolor (iTerm2, Ghostty, kitty, WezTerm).
    Truecolor,
    /// 256-color palette (works in macOS Terminal).
    #[value(name = "256")]
    C256,
    /// No color, characters only (works anywhere).
    Mono,
}

impl ColorArg {
    /// Resolves `Auto` against the environment into a concrete render mode.
    fn resolve(self) -> ColorMode {
        match self {
            ColorArg::Truecolor => ColorMode::Truecolor,
            ColorArg::C256 => ColorMode::Ansi256,
            ColorArg::Mono => ColorMode::Mono,
            ColorArg::Auto => match std::env::var("COLORTERM").as_deref() {
                Ok("truecolor") | Ok("24bit") => ColorMode::Truecolor,
                _ => ColorMode::Ansi256,
            },
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let color_mode = args.color.resolve();

    match (&args.node_id, &args.wt) {
        (Some(_), Some(_)) => anyhow::bail!("pass either a node id (iroh) or --wt <url>, not both"),
        (None, None) => anyhow::bail!("pass a sender node id, or --wt <url> for WebTransport"),
        // ---- native iroh ----
        (Some(node_id), None) => {
            let id = EndpointId::from_str(node_id.trim()).context("invalid node id")?;
            let mut builder = Endpoint::builder(presets::N0);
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
            eprintln!("connecting to {id} ...");
            let conn = ep.connect(id, ALPN).await?;
            let mut recv = conn.accept_uni().await?;
            let meta = read_meta(&mut recv).await.context("reading stream metadata")?;
            render_stream(recv, meta, color_mode, args.ascii).await
        }
        // ---- WebTransport ----
        (None, Some(wt_url)) => {
            let client = match &args.hash {
                Some(h) => {
                    let hash = base64::engine::general_purpose::STANDARD
                        .decode(h)
                        .context("--hash is not valid base64")?;
                    ClientBuilder::new()
                        .with_server_certificate_hashes(vec![hash])
                        .context("configuring cert pin")?
                }
                None => ClientBuilder::new()
                    .with_system_roots()
                    .context("configuring system-root cert validation")?,
            };
            let url = Url::parse(wt_url).context("invalid --wt URL")?;
            eprintln!("connecting to {url} (WebTransport) ...");
            let session = client
                .connect(url)
                .await
                .with_context(|| format!("connecting to {wt_url}"))?;
            // Like the browser: we open the stream; the server writes video to it.
            let (mut _send, mut recv) = session.open_bi().await?;
            let meta = read_meta(&mut recv).await.context("reading stream metadata")?;
            render_stream(recv, meta, color_mode, args.ascii).await
        }
    }
}

/// Reads `[u32 len][jpeg]` frames from `recv` and renders them as ASCII to the
/// terminal until the stream ends or the user quits. Works over any byte stream
/// (iroh uni-stream or WebTransport recv-half).
async fn render_stream<R: AsyncReadExt + Unpin>(
    mut recv: R,
    meta: StreamMeta,
    color_mode: ColorMode,
    ascii: bool,
) -> Result<()> {
    eprintln!(
        "stream from \"{}\" ({}), started {}",
        meta.name, meta.kind, meta.started_at
    );

    // From here on the terminal is in raw / alternate-screen mode; the guard
    // restores it on any exit path (including panics).
    let _guard = TerminalGuard::enter()?;

    let mut stdout = io::stdout();
    let mut frames: u64 = 0;
    let mut bytes_total: u64 = 0;
    let mut last_dims = (0u16, 0u16);
    let started = Instant::now();
    let mut fps_window_start = Instant::now();
    let mut fps_window_frames: u64 = 0;
    let mut shown_fps = 0.0f64;

    loop {
        if should_quit()? {
            break;
        }

        let jpeg = match read_frame(&mut recv).await? {
            Some(j) => j,
            None => break, // sender closed the stream
        };
        bytes_total += jpeg.len() as u64;
        frames += 1;
        fps_window_frames += 1;

        let frame = match video::decode_jpeg(&jpeg) {
            Ok(f) => f,
            Err(_) => continue, // skip a corrupt frame rather than dying
        };

        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        if (cols, rows) != last_dims {
            execute!(stdout, terminal::Clear(terminal::ClearType::All))?;
            last_dims = (cols, rows);
        }
        // Reserve the bottom row for a status line.
        let (gc, gr) = render::fit_grid(frame.width, frame.height, cols as usize, rows.saturating_sub(1) as usize);
        // Half-blocks need color; fall back to the ASCII ramp for --ascii or mono.
        let art = if ascii || color_mode == ColorMode::Mono {
            render::to_ascii(&frame, gc, gr, color_mode)
        } else {
            render::to_half_blocks(&frame, gc, gr, color_mode)
        };

        // Update the rolling FPS estimate roughly twice a second.
        if fps_window_start.elapsed() >= Duration::from_millis(500) {
            shown_fps = fps_window_frames as f64 / fps_window_start.elapsed().as_secs_f64();
            fps_window_start = Instant::now();
            fps_window_frames = 0;
        }

        let mbps = (bytes_total as f64 * 8.0 / 1_000_000.0) / started.elapsed().as_secs_f64().max(0.001);
        let status = format!(
            "{} ({})  {gc}x{gr}  {:.1} fps  {} frames  {:.1} KiB/f  {:.2} Mbps  {:.0}s  [q]",
            meta.name,
            meta.kind,
            shown_fps,
            frames,
            jpeg.len() as f64 / 1024.0,
            mbps,
            started.elapsed().as_secs_f64(),
        );

        // Home the cursor, paint the frame, then the status line.
        let _ = write!(stdout, "\x1b[H{art}");
        execute!(stdout, cursor::MoveTo(0, rows.saturating_sub(1)))?;
        let _ = write!(stdout, "\x1b[7m{:width$}\x1b[0m", status, width = cols as usize);
        stdout.flush()?;
    }

    Ok(())
}

/// Non-blocking check for a quit keypress (`q`, `Esc`, or `Ctrl-C`).
fn should_quit() -> Result<bool> {
    if event::poll(Duration::from_millis(0))? {
        if let event::Event::Key(k) = event::read()? {
            use event::{KeyCode, KeyModifiers};
            let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
            if ctrl_c || matches!(k.code, KeyCode::Char('q') | KeyCode::Esc) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Puts the terminal into raw mode on the alternate screen, restoring it on drop.
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        execute!(io::stdout(), terminal::EnterAlternateScreen, cursor::Hide)?;
        Ok(TerminalGuard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), cursor::Show, terminal::LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}
