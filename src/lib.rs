//! Shared pieces for the `viroh` synthetic-video sender and ASCII receiver.

pub mod mjsf;
pub mod render;
pub mod video;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// ALPN identifier for the viroh Motion-JPEG stream protocol.
///
/// `/2` is the demand-driven multi-track protocol: a client opens a bidi stream
/// per request — `Hello` fetches the catalog, `Subscribe{track}` streams one
/// rendition. The source produces a track only while ≥1 client wants it. It is a
/// breaking change from `/1`'s single sender-push uni stream. The same protocol
/// runs over both transport doors (native iroh and WebTransport), since both
/// carry client-opened bidi streams.
pub const ALPN: &[u8] = b"viroh/mjpeg/2";

/// Stream metadata sent as the very first message on every media stream, before
/// any video frames. It is a length-prefixed JSON object (see [`write_meta`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamMeta {
    /// Human-friendly agent name (the sender's `--name`).
    pub name: String,
    /// When the sending agent started, as an RFC 3339 timestamp.
    pub started_at: String,
    /// Stream kind, e.g. `"video only"`.
    pub kind: String,
    pub width: usize,
    pub height: usize,
    pub fps: u32,
    /// Which catalog track this media stream carries (multi-track, ALPN `/2`).
    /// Absent on a legacy single-track stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<String>,
}

// ── Multi-track: catalog + demand-driven control channel (ALPN /2) ──────────

/// One selectable track (rendition) a source advertises.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamDesc {
    /// Stable id a client subscribes by, e.g. `"hi"` / `"mid"` / `"lo"`.
    pub id: String,
    /// `"video"` (audio later).
    pub kind: String,
    /// `"mjpeg"`.
    pub codec: String,
    pub width: usize,
    pub height: usize,
    pub fps: u32,
    /// The track served when a client subscribes without naming one.
    #[serde(default)]
    pub default: bool,
    /// Human label for a picker, e.g. `"1080p"`.
    pub label: String,
}

/// The set of tracks a source offers. Sent in reply to [`ClientControl::Hello`]
/// (and by the fleet's catalog probe) so a client knows what it may subscribe to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceCatalog {
    pub source: String,
    pub streams: Vec<StreamDesc>,
}

impl SourceCatalog {
    /// The default track (the one flagged `default`, else the first).
    pub fn default_stream(&self) -> Option<&StreamDesc> {
        self.streams
            .iter()
            .find(|s| s.default)
            .or_else(|| self.streams.first())
    }
    /// Look up a track by id.
    pub fn find(&self, id: &str) -> Option<&StreamDesc> {
        self.streams.iter().find(|s| s.id == id)
    }
}

/// First message a client sends on a freshly-opened bidi stream (length-prefixed
/// JSON). It selects what that stream is for. The source produces a track only
/// while ≥1 client is subscribed to it; closing a `Subscribe` stream unsubscribes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ClientControl {
    /// Discovery: the source replies with its [`SourceControl::Catalog`] on this
    /// same stream and starts no encoder.
    Hello,
    /// Start receiving `track` on this stream — the source writes `StreamMeta`
    /// then frames. An empty/unknown track means "the source's default".
    Subscribe { track: String },
    /// Reserved: with one media stream per subscription, closing the stream is the
    /// unsubscribe. Kept for a possible shared-control-stream client.
    Unsubscribe { track: String },
}

/// A source → client control message (length-prefixed JSON).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SourceControl {
    Catalog { catalog: SourceCatalog },
}

/// Writes any value as one length-prefixed JSON message (control framing).
pub async fn write_json<W, T>(w: &mut W, val: &T) -> Result<()>
where
    W: AsyncWriteExt + Unpin,
    T: Serialize,
{
    write_frame(w, &serde_json::to_vec(val)?).await
}

/// Reads one length-prefixed JSON message. `Ok(None)` on a clean end-of-stream.
pub async fn read_json<R, T>(r: &mut R) -> Result<Option<T>>
where
    R: AsyncReadExt + Unpin,
    T: serde::de::DeserializeOwned,
{
    match read_frame(r).await? {
        Some(msg) => Ok(Some(serde_json::from_slice(&msg)?)),
        None => Ok(None),
    }
}

/// Writes the [`StreamMeta`] handshake as the first length-prefixed message.
pub async fn write_meta<W>(w: &mut W, meta: &StreamMeta) -> Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    let json = serde_json::to_vec(meta)?;
    write_frame(w, &json).await
}

/// Reads the [`StreamMeta`] handshake (the first message on the stream).
pub async fn read_meta<R>(r: &mut R) -> Result<StreamMeta>
where
    R: AsyncReadExt + Unpin,
{
    let msg = read_frame(r)
        .await?
        .ok_or_else(|| anyhow::anyhow!("stream closed before metadata"))?;
    Ok(serde_json::from_slice(&msg)?)
}

/// Default capture resolution.
pub const WIDTH: usize = 640;
pub const HEIGHT: usize = 480;
/// Default frame rate.
pub const FPS: u32 = 30;

/// Reject absurd frame sizes (corruption / wrong protocol) early.
const MAX_FRAME_BYTES: u32 = 16 * 1024 * 1024;

/// Writes one length-prefixed JPEG frame: `[u32 big-endian len][bytes]`.
pub async fn write_frame<W>(w: &mut W, jpeg: &[u8]) -> Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    let len = jpeg.len() as u32;
    w.write_all(&len.to_be_bytes()).await?;
    w.write_all(jpeg).await?;
    Ok(())
}

/// Reads one length-prefixed JPEG frame written by [`write_frame`].
///
/// Returns `Ok(None)` on a clean end-of-stream.
pub async fn read_frame<R>(r: &mut R) -> Result<Option<Vec<u8>>>
where
    R: AsyncReadExt + Unpin,
{
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len_buf);
    if len > MAX_FRAME_BYTES {
        bail!("frame too large: {len} bytes");
    }
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf).await?;
    Ok(Some(buf))
}
