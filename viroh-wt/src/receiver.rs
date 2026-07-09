//! `viroh-receiver` — dials a sender and renders its Motion-JPEG stream as colored
//! ASCII art in the terminal. Two ways to reach a sender:
//!
//!  * **native iroh** — `viroh-receiver <node-id>` dials the sender by its iroh
//!    EndpointId (works across NATs via a relay/directory).
//!  * **WebTransport** — `viroh-receiver --wt <url> [--hash <b64>]` connects the way
//!    a browser does: to a WebTransport-direct sender (`viroh-sender --wt`) or to the
//!    relay bridge, pinning a self-signed cert by hash.
//!
//! Either way it speaks the demand-driven protocol (ALPN `/2`): it fetches the
//! catalog, subscribes to one track, and renders it. Number keys `1..N` switch
//! rendition live (green `hi` → amber `mid` → red `lo`) without reconnecting.

use std::io::{self, Write};
use std::str::FromStr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::Engine;
use clap::Parser;
use crossterm::{cursor, event, execute, terminal};
use iroh::address_lookup::{PkarrPublisher, PkarrResolver};
use iroh::{endpoint::presets, Endpoint, EndpointId, RelayMap, RelayMode};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use url::Url;
use web_transport_quinn::ClientBuilder;

use viroh::{
    read_frame, read_json, read_meta, render, render::ColorMode, video, write_json, ClientControl,
    SourceCatalog, SourceControl, StreamMeta, ALPN,
};

#[derive(Parser, Debug)]
#[command(about = "Render a viroh sender's video as terminal ASCII art (iroh or WebTransport)")]
struct Args {
    /// The sender's iroh node id (printed by viroh-sender). Omit when using --wt.
    node_id: Option<String>,
    /// Connect over WebTransport to this URL instead of iroh, e.g.
    /// https://192.168.1.50:4433 (a --wt sender).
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
    /// Which track (rendition) to start on, e.g. `hi` / `mid` / `lo`. Omit for the
    /// source's default. Switch live with number keys once playing.
    #[arg(long)]
    stream: Option<String>,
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

/// Boxed stream halves so the play loop is identical across transports.
type BoxW = Box<dyn AsyncWrite + Send + Unpin>;
type BoxR = Box<dyn AsyncRead + Send + Unpin>;

/// A live connection to a source that can open more bidi streams on demand
/// (one for the catalog, one per subscription, more on each live switch).
enum Dialer {
    Iroh(iroh::endpoint::Connection),
    Wt(web_transport_quinn::Session),
}

impl Dialer {
    /// Open a fresh client-initiated bidi stream (works the same on both transports).
    async fn open_bi(&self) -> Result<(BoxW, BoxR)> {
        match self {
            Dialer::Iroh(c) => {
                let (s, r) = c.open_bi().await?;
                Ok((Box::new(s) as BoxW, Box::new(r) as BoxR))
            }
            Dialer::Wt(s) => {
                let (send, recv) = s.open_bi().await?;
                Ok((Box::new(send) as BoxW, Box::new(recv) as BoxR))
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let color_mode = args.color.resolve();

    let dialer = match (&args.node_id, &args.wt) {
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
            Dialer::Iroh(ep.connect(id, ALPN).await?)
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
            Dialer::Wt(session)
        }
    };

    play(dialer, args.stream, color_mode, args.ascii).await
}

/// Fetch the source's catalog over a throwaway control stream (no encoder starts).
async fn fetch_catalog(dialer: &Dialer) -> Result<SourceCatalog> {
    let (mut s, mut r) = dialer.open_bi().await?;
    write_json(&mut s, &ClientControl::Hello).await?;
    let _ = s.flush().await;
    match read_json::<_, SourceControl>(&mut r).await? {
        Some(SourceControl::Catalog { catalog }) => Ok(catalog),
        _ => anyhow::bail!("source sent no catalog"),
    }
}

/// Subscribe to `track` on a fresh media stream. The returned send half must be
/// kept alive: dropping it closes the stream, which unsubscribes at the source.
async fn subscribe(dialer: &Dialer, track: &str) -> Result<(BoxW, BoxR, StreamMeta)> {
    let (mut s, mut r) = dialer.open_bi().await?;
    write_json(&mut s, &ClientControl::Subscribe { track: track.to_string() }).await?;
    let _ = s.flush().await;
    let meta = read_meta(&mut r).await.context("reading stream metadata")?;
    Ok((s, r, meta))
}

/// Fetches the catalog, subscribes to the initial track, and renders — switching
/// rendition live on number keys until the stream ends or the user quits.
async fn play(dialer: Dialer, want: Option<String>, color_mode: ColorMode, ascii: bool) -> Result<()> {
    let catalog = fetch_catalog(&dialer).await?;
    let track_ids: Vec<String> = catalog.streams.iter().map(|s| s.id.clone()).collect();
    let catalog_line = catalog
        .streams
        .iter()
        .enumerate()
        .map(|(i, s)| format!("{}:{}({}x{})", i + 1, s.id, s.width, s.height))
        .collect::<Vec<_>>()
        .join("  ");
    eprintln!("catalog from \"{}\": {catalog_line}", catalog.source);

    // Subscribe to the requested track (empty ⇒ source default). `_msend` is held
    // for the life of the stream so the subscription stays open.
    let want = want.unwrap_or_default();
    let (mut _msend, mut recv, mut meta) = subscribe(&dialer, &want).await?;
    let mut current = meta.stream.clone().unwrap_or_default();
    eprintln!(
        "stream from \"{}\" track={current}, started {}",
        meta.name, meta.started_at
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
        match poll_input(track_ids.len())? {
            Input::Quit => break,
            Input::Switch(i) => {
                let new = track_ids[i].clone();
                if new != current {
                    // Open the new track first, then drop the old media stream
                    // (which unsubscribes it at the source).
                    let (ns, nr, nm) = subscribe(&dialer, &new).await?;
                    _msend = ns;
                    recv = nr;
                    meta = nm;
                    current = meta.stream.clone().unwrap_or(new);
                    execute!(stdout, terminal::Clear(terminal::ClearType::All))?;
                    last_dims = (0, 0);
                }
            }
            Input::None => {}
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
            "{} [{current}]  {gc}x{gr}  {:.1} fps  {} frames  {:.1} KiB/f  {:.2} Mbps  {:.0}s  [1-{} switch · q quit]",
            meta.name,
            shown_fps,
            frames,
            jpeg.len() as f64 / 1024.0,
            mbps,
            started.elapsed().as_secs_f64(),
            track_ids.len(),
        );

        // Home the cursor, paint the frame, then the status line.
        let _ = write!(stdout, "\x1b[H{art}");
        execute!(stdout, cursor::MoveTo(0, rows.saturating_sub(1)))?;
        let _ = write!(stdout, "\x1b[7m{:width$}\x1b[0m", status, width = cols as usize);
        stdout.flush()?;
    }

    Ok(())
}

/// A user action polled from the keyboard each frame.
enum Input {
    None,
    Quit,
    /// Switch to the track at this catalog index.
    Switch(usize),
}

/// Non-blocking check for a keypress: `q`/`Esc`/`Ctrl-C` quit; number keys
/// `1..=n_tracks` select that rendition.
fn poll_input(n_tracks: usize) -> Result<Input> {
    if event::poll(Duration::from_millis(0))? {
        if let event::Event::Key(k) = event::read()? {
            use event::{KeyCode, KeyModifiers};
            let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
            if ctrl_c || matches!(k.code, KeyCode::Char('q') | KeyCode::Esc) {
                return Ok(Input::Quit);
            }
            if let KeyCode::Char(c) = k.code {
                if let Some(d) = c.to_digit(10) {
                    let idx = d as usize;
                    if idx >= 1 && idx <= n_tracks {
                        return Ok(Input::Switch(idx - 1));
                    }
                }
            }
        }
    }
    Ok(Input::None)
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
