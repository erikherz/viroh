//! MJSF — Motion JPEG Packaging for MOQT Streaming Format.
//!
//! Wire codec for `draft-herz-moq-mjsf`: each MoQ Object is a 12-byte MJSF
//! header followed by one complete JPEG (JFIF) image. Every frame is intra, so
//! every Object is an independent decode point. This module has no MoQ
//! dependency — it just (de)frames Objects and models the two Group boundary
//! policies — so the same code serves the publisher bridge, tests, and any
//! future subscriber.
//!
//! Header layout (all multi-byte fields big-endian):
//!
//! ```text
//!  0               1               2               3
//!  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
//! +---------------+---------------+-------------------------------+
//! |  frame_type   |    jpeg_q     |             flags             |
//! +---------------+---------------+-------------------------------+
//! |                            pts_ms (hi)                        |
//! +-------------------------------+-------------------------------+
//! |                            pts_ms (lo)                        |
//! +-------------------------------+-------------------------------+
//! |                     payload = JFIF (variable)                 |
//! ```

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

/// Fixed MJSF Object header length, in bytes.
pub const HEADER_LEN: usize = 12;

/// `frame_type`: a complete, independently-decodable JPEG image. The only type
/// defined in this version (`0x01`-`0xFF` are reserved).
pub const FRAME_TYPE_INTRA: u8 = 0x00;

/// `flags` bit 0 — the Object is independently decodable. MUST be set.
pub const FLAG_IDR: u16 = 0x0001;
/// `flags` bit 1 — the frame was emitted in response to a motion / scene-change
/// event (variable-frame-rate sources). Informational.
pub const FLAG_MOTION: u16 = 0x0002;

/// Sentinel `jpeg_q` meaning "quality unknown / unspecified".
pub const JPEG_Q_UNKNOWN: u8 = 0xFF;

/// The 12-byte MJSF Object header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectHeader {
    /// Frame semantics; [`FRAME_TYPE_INTRA`] in this version.
    pub frame_type: u8,
    /// Nominal JPEG quality index (0-100), or [`JPEG_Q_UNKNOWN`].
    pub jpeg_q: u8,
    /// Bit flags ([`FLAG_IDR`], [`FLAG_MOTION`]).
    pub flags: u16,
    /// Capture wall-clock time, milliseconds since the Unix epoch. Authoritative
    /// presentation time — the source of truth for (variable) frame rate.
    pub pts_ms: u64,
}

impl ObjectHeader {
    /// A standard intra frame at `pts_ms` with the given JPEG quality.
    pub fn intra(pts_ms: u64, jpeg_q: u8) -> Self {
        ObjectHeader {
            frame_type: FRAME_TYPE_INTRA,
            jpeg_q,
            flags: FLAG_IDR,
            pts_ms,
        }
    }

    /// Marks this frame as motion-triggered (sets [`FLAG_MOTION`]).
    pub fn with_motion(mut self, motion: bool) -> Self {
        if motion {
            self.flags |= FLAG_MOTION;
        } else {
            self.flags &= !FLAG_MOTION;
        }
        self
    }

    /// True if [`FLAG_MOTION`] is set.
    pub fn is_motion(&self) -> bool {
        self.flags & FLAG_MOTION != 0
    }

    /// Serializes the 12-byte header.
    pub fn to_bytes(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0] = self.frame_type;
        b[1] = self.jpeg_q;
        b[2..4].copy_from_slice(&self.flags.to_be_bytes());
        b[4..12].copy_from_slice(&self.pts_ms.to_be_bytes());
        b
    }

    /// Parses a 12-byte header from the front of `bytes`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HEADER_LEN {
            bail!(
                "MJSF header truncated: got {} bytes, need {HEADER_LEN}",
                bytes.len()
            );
        }
        Ok(ObjectHeader {
            frame_type: bytes[0],
            jpeg_q: bytes[1],
            flags: u16::from_be_bytes([bytes[2], bytes[3]]),
            pts_ms: u64::from_be_bytes(bytes[4..12].try_into().unwrap()),
        })
    }
}

/// Builds one MJSF Object: header followed by the JPEG payload. The payload
/// length is implicit (the Object length delimits it), so it is not stored.
pub fn encode_object(header: &ObjectHeader, jpeg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + jpeg.len());
    out.extend_from_slice(&header.to_bytes());
    out.extend_from_slice(jpeg);
    out
}

/// Splits an MJSF Object into its header and JPEG payload (borrowed).
pub fn parse_object(bytes: &[u8]) -> Result<(ObjectHeader, &[u8])> {
    let header = ObjectHeader::from_bytes(bytes)?;
    Ok((header, &bytes[HEADER_LEN..]))
}

/// The MoQ Group boundary policy for an MJPEG track (catalog `groupPolicy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupPolicy {
    /// One Object per Group; the Group Sequence increments per frame. Lowest
    /// join latency — a new subscriber gets only the newest frame.
    PerFrame,
    /// One Group per fixed wall-clock interval; a Group holds every frame whose
    /// `pts_ms` lands in it. Bounds Group count under bursty / VFR sources.
    Interval { ms: u64 },
}

impl GroupPolicy {
    /// The Group Sequence an object with `pts_ms` belongs to. For [`PerFrame`],
    /// callers use their own per-frame counter and should pass it as `frame_no`.
    ///
    /// [`PerFrame`]: GroupPolicy::PerFrame
    pub fn group_seq(&self, frame_no: u64, pts_ms: u64) -> u64 {
        match self {
            GroupPolicy::PerFrame => frame_no,
            GroupPolicy::Interval { ms } => pts_ms / (*ms).max(1),
        }
    }

    /// True when `pts_ms` opens a new Group relative to the previous object's
    /// `prev_pts_ms` (used by the publisher to decide Group boundaries).
    pub fn starts_new_group(&self, frame_no: u64, pts_ms: u64, prev_frame_no: u64, prev_pts_ms: u64) -> bool {
        self.group_seq(frame_no, pts_ms) != self.group_seq(prev_frame_no, prev_pts_ms)
    }
}

// ── MSF catalog (JSON) ──────────────────────────────────────────────────────
//
// The catalog is published as an ordinary MoQ track carrying this JSON. These
// types mirror the `packaging: "mjpeg"` fields defined in the draft.

/// One MJPEG track entry in the MSF catalog.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MjsfTrack {
    pub name: String,
    /// Always `"mjpeg"`.
    pub packaging: String,
    /// Always `"jpeg"` — signals image-path (ImageDecoder) decoding.
    pub codec: String,
    #[serde(rename = "isLive")]
    pub is_live: bool,
    pub width: usize,
    pub height: usize,
    /// Nominal (CFR) or maximum (VFR) frame-rate hint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub framerate: Option<u32>,
    /// True for variable-frame-rate sources; `framerate` is then a hint only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub variable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub colorspace: Option<String>,
    /// `"per-frame"` or `"interval"`.
    #[serde(rename = "groupPolicy")]
    pub group_policy: String,
    /// Group interval in ms; required when `groupPolicy == "interval"`.
    #[serde(rename = "groupIntervalMs", skip_serializing_if = "Option::is_none")]
    pub group_interval_ms: Option<u64>,
}

impl MjsfTrack {
    /// A track using the given [`GroupPolicy`], filling the `packaging`/`codec`
    /// constants and serializing the policy into its catalog fields.
    pub fn new(name: impl Into<String>, width: usize, height: usize, framerate: u32, policy: GroupPolicy) -> Self {
        let (group_policy, group_interval_ms) = match policy {
            GroupPolicy::PerFrame => ("per-frame".to_string(), None),
            GroupPolicy::Interval { ms } => ("interval".to_string(), Some(ms)),
        };
        MjsfTrack {
            name: name.into(),
            packaging: "mjpeg".to_string(),
            codec: "jpeg".to_string(),
            is_live: true,
            width,
            height,
            framerate: Some(framerate),
            variable: false,
            colorspace: Some("ycbcr-bt601".to_string()),
            group_policy,
            group_interval_ms,
        }
    }

    /// Marks the track variable-frame-rate.
    pub fn variable(mut self, variable: bool) -> Self {
        self.variable = variable;
        self
    }
}

/// A set of alternate renditions of one source; a subscriber picks one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwitchingSet {
    pub id: String,
    pub tracks: Vec<String>,
    pub default: String,
}

/// The MSF catalog document published on the catalog track.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MsfCatalog {
    pub version: u32,
    #[serde(rename = "streamingFormat")]
    pub streaming_format: u32,
    #[serde(rename = "streamingFormatVersion")]
    pub streaming_format_version: String,
    #[serde(rename = "switchingSets", default, skip_serializing_if = "Vec::is_empty")]
    pub switching_sets: Vec<SwitchingSet>,
    pub tracks: Vec<MjsfTrack>,
}

impl MsfCatalog {
    /// A catalog at the current MSF version wrapping the given tracks.
    pub fn new(tracks: Vec<MjsfTrack>, switching_sets: Vec<SwitchingSet>) -> Self {
        MsfCatalog {
            version: 1,
            streaming_format: 1,
            streaming_format_version: "0.1".to_string(),
            switching_sets,
            tracks,
        }
    }

    /// Serializes to the catalog JSON bytes carried on the catalog track.
    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("MsfCatalog serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trips() {
        let h = ObjectHeader::intra(1_700_000_000_123, 90).with_motion(true);
        let bytes = h.to_bytes();
        assert_eq!(bytes.len(), HEADER_LEN);
        let back = ObjectHeader::from_bytes(&bytes).unwrap();
        assert_eq!(h, back);
        assert_eq!(back.frame_type, FRAME_TYPE_INTRA);
        assert_eq!(back.jpeg_q, 90);
        assert!(back.is_motion());
        assert!(back.flags & FLAG_IDR != 0);
        assert_eq!(back.pts_ms, 1_700_000_000_123);
    }

    #[test]
    fn header_is_big_endian() {
        let h = ObjectHeader::intra(0x0102_0304_0506_0708, 0);
        let b = h.to_bytes();
        // pts_ms occupies bytes 4..12, most-significant first.
        assert_eq!(&b[4..12], &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]);
    }

    #[test]
    fn object_encode_parse() {
        let jpeg = b"\xff\xd8\xff\xe0 not really a jpeg \xff\xd9";
        let h = ObjectHeader::intra(42, 80);
        let obj = encode_object(&h, jpeg);
        assert_eq!(obj.len(), HEADER_LEN + jpeg.len());
        let (ph, payload) = parse_object(&obj).unwrap();
        assert_eq!(ph, h);
        assert_eq!(payload, jpeg);
    }

    #[test]
    fn parse_rejects_truncated() {
        assert!(ObjectHeader::from_bytes(&[0u8; 4]).is_err());
    }

    #[test]
    fn per_frame_groups_increment_each_frame() {
        let p = GroupPolicy::PerFrame;
        assert!(p.starts_new_group(1, 1000, 0, 999));
        // frame_no is authoritative for per-frame regardless of pts.
        assert_eq!(p.group_seq(7, 12345), 7);
    }

    #[test]
    fn interval_groups_bucket_by_wall_clock() {
        let p = GroupPolicy::Interval { ms: 1000 };
        // Same second → same group; crossing the boundary → new group.
        assert_eq!(p.group_seq(0, 1_700_000_000_050), p.group_seq(1, 1_700_000_000_900));
        assert!(p.starts_new_group(2, 1_700_000_001_010, 1, 1_700_000_000_900));
        // A quiet interval simply produces a higher group number with no objects.
        assert_eq!(p.group_seq(9, 5_000) - p.group_seq(8, 1_000), 4);
    }

    #[test]
    fn catalog_json_shape() {
        let tracks = vec![
            MjsfTrack::new("video-hi", 640, 480, 30, GroupPolicy::PerFrame),
            MjsfTrack::new("cam", 1280, 720, 15, GroupPolicy::Interval { ms: 1000 }).variable(true),
        ];
        let sets = vec![SwitchingSet {
            id: "cam0".into(),
            tracks: vec!["video-hi".into()],
            default: "video-hi".into(),
        }];
        let cat = MsfCatalog::new(tracks, sets);
        let json: serde_json::Value = serde_json::from_slice(&cat.to_json()).unwrap();
        assert_eq!(json["streamingFormat"], 1);
        assert_eq!(json["tracks"][0]["packaging"], "mjpeg");
        assert_eq!(json["tracks"][0]["codec"], "jpeg");
        assert_eq!(json["tracks"][0]["groupPolicy"], "per-frame");
        // per-frame track omits groupIntervalMs; CFR track omits `variable`.
        assert!(json["tracks"][0].get("groupIntervalMs").is_none());
        assert!(json["tracks"][0].get("variable").is_none());
        // interval + VFR track carries both.
        assert_eq!(json["tracks"][1]["groupPolicy"], "interval");
        assert_eq!(json["tracks"][1]["groupIntervalMs"], 1000);
        assert_eq!(json["tracks"][1]["variable"], true);
        assert_eq!(json["switchingSets"][0]["default"], "video-hi");
    }
}
