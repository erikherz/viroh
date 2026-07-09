//! `mjsf-bridge` — Phase 0 spike for fanning out Viroh MJPEG via a MoQ CDN.
//!
//! Publishes Viroh's synthetic Motion-JPEG frames into a moq-lite relay as an
//! **MJSF** broadcast (`draft-herz-moq-mjsf`): a `catalog.json` track carrying
//! the MSF catalog, plus a `video` track whose every Object is one
//! `[12-byte MJSF header][JFIF]` frame. The subscriber pulls it back through the
//! relay, parses the MJSF header, decodes the JPEG, and reports observed frame
//! rate, motion flags, and dropped groups — proving the whole wire path end to
//! end with no browser required.
//!
//! Dev loop (three terminals), from the moq checkout for the relay:
//!   1. cargo run --bin moq-relay -- demo/relay/localhost.toml     # http://localhost:4443
//!   2. mjsf-bridge publish --fps 15 --vfr --drop-prob 0.1
//!   3. mjsf-bridge subscribe
//!
//! `--group-policy interval --interval-ms 1000` exercises time-bucketed groups;
//! `--vfr` alternates idle/burst cadence with the MJSF MOTION flag; `--drop-prob`
//! randomly drops whole Groups to simulate congestion shedding (MJSF survives it
//! because every Object is intra).

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use bytes::Bytes;
use clap::Parser;
use moq_lite::{Broadcast, Group, GroupProducer, Origin, Track, TrackConsumer, TrackProducer};
use url::Url;

use viroh::mjsf::{self, GroupPolicy, MjsfTrack, MsfCatalog, ObjectHeader};
use viroh::video::{decode_jpeg, encode_jpeg, TimecodeSource};

const CATALOG_TRACK: &str = "catalog.json";
const VIDEO_TRACK: &str = "video";

#[derive(Parser, Clone)]
#[command(about = "Viroh MJPEG -> MJSF -> moq-lite relay bridge (Phase 0 spike)")]
struct Config {
    /// Relay URL (auth root). Use http:// for the self-signed dev relay.
    #[arg(long, default_value = "http://localhost:4443/anon")]
    url: Url,
    /// Broadcast name (relative to the URL's auth root).
    #[arg(long, default_value = "viroh")]
    broadcast: String,
    #[command(flatten)]
    client: moq_native::ClientConfig,
    #[command(flatten)]
    log: moq_native::Log,
    #[command(subcommand)]
    role: Role,
}

#[derive(Parser, Clone)]
enum Role {
    /// Generate MJPEG frames and publish them as an MJSF broadcast.
    Publish(PublishArgs),
    /// Subscribe to an MJSF broadcast and validate/report the stream.
    Subscribe,
}

#[derive(Parser, Clone)]
struct PublishArgs {
    /// Frames per second (the active/burst rate under --vfr).
    #[arg(long, default_value_t = 15)]
    fps: u32,
    #[arg(long, default_value_t = 640)]
    width: usize,
    #[arg(long, default_value_t = 480)]
    height: usize,
    #[arg(long, default_value_t = 85)]
    quality: u8,
    /// Group boundary policy.
    #[arg(long, value_enum, default_value_t = Policy::PerFrame)]
    group_policy: Policy,
    /// Interval length for --group-policy interval.
    #[arg(long, default_value_t = 1000)]
    interval_ms: u64,
    /// Variable frame rate: idle at a floor rate, burst to --fps with the MOTION
    /// flag set (a synthetic surveillance cadence).
    #[arg(long)]
    vfr: bool,
    /// Probability [0.0-1.0] of dropping a whole Group, to simulate congestion.
    #[arg(long, default_value_t = 0.0)]
    drop_prob: f64,
}

#[derive(clap::ValueEnum, Clone, Copy, PartialEq, Eq)]
enum Policy {
    PerFrame,
    Interval,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// VFR schedule: a 6s cycle of 2s burst (active, motion) then 4s idle.
fn vfr_state(vfr: bool, elapsed: Duration) -> (bool, bool) {
    if !vfr {
        return (true, false);
    }
    let active = elapsed.as_secs() % 6 < 2;
    (active, active)
}

#[tokio::main]
async fn main() -> Result<()> {
    let config = Config::parse();
    config.log.init();
    let client = config.client.clone().init()?;

    match config.role.clone() {
        Role::Publish(args) => publish(config, client, args).await,
        Role::Subscribe => subscribe(config, client).await,
    }
}

async fn publish(config: Config, client: moq_native::Client, args: PublishArgs) -> Result<()> {
    let origin = Origin::produce();
    let mut broadcast = Broadcast::produce();

    let catalog = broadcast.create_track(Track {
        name: CATALOG_TRACK.into(),
        priority: 0,
    })?;
    let video = broadcast.create_track(Track {
        name: VIDEO_TRACK.into(),
        priority: 0,
    })?;

    origin.publish_broadcast(&config.broadcast, broadcast.consume());
    let reconnect = client.with_publish(origin.consume()).reconnect(config.url.clone());

    println!(
        "publishing '{}' -> {}  ({}x{} @ {}fps, {:?}{}{})",
        config.broadcast,
        config.url,
        args.width,
        args.height,
        args.fps,
        args.group_policy_label(),
        if args.vfr { ", vfr" } else { "" },
        if args.drop_prob > 0.0 {
            format!(", drop {:.0}%", args.drop_prob * 100.0)
        } else {
            String::new()
        },
    );

    tokio::select! {
        res = reconnect.closed() => res.context("session closed"),
        res = produce(video, catalog, args) => res,
    }
}

async fn produce(mut video: TrackProducer, mut catalog: TrackProducer, args: PublishArgs) -> Result<()> {
    let policy = match args.group_policy {
        Policy::PerFrame => GroupPolicy::PerFrame,
        Policy::Interval => GroupPolicy::Interval { ms: args.interval_ms },
    };

    // The MSF catalog, (re)published periodically on its own track so late
    // joiners always find a recent catalog group.
    let cat = MsfCatalog::new(
        vec![MjsfTrack::new(VIDEO_TRACK, args.width, args.height, args.fps, policy).variable(args.vfr)],
        vec![],
    );
    let mut cat_seq: u64 = 0;
    let mut publish_catalog = |catalog: &mut TrackProducer, seq: u64| -> Result<()> {
        let mut g = catalog.create_group(Group::from(seq))?;
        g.write_frame(Bytes::from(cat.to_json()))?;
        g.finish()?;
        Ok(())
    };
    publish_catalog(&mut catalog, cat_seq)?;
    let mut last_cat = Instant::now();

    let mut src = TimecodeSource::new(args.width, args.height, args.fps);
    let start = Instant::now();
    let mut frame_no: u64 = 0;

    // Interval-mode state: the currently-open Group (None => this interval was
    // dropped or not yet started).
    let mut cur_seq: Option<u64> = None;
    let mut cur: Option<GroupProducer> = None;

    let mut next_tick = Instant::now();
    let mut published: u64 = 0;

    loop {
        let (active, motion) = vfr_state(args.vfr, start.elapsed());
        let eff_fps = if active { args.fps } else { 2 };
        let frame_dur = Duration::from_secs_f64(1.0 / eff_fps.max(1) as f64);

        let pts = now_ms();
        let frame = src.render(start.elapsed().as_millis());
        let jpeg = encode_jpeg(&frame, args.quality).context("jpeg encode")?;
        let hdr = ObjectHeader::intra(pts, args.quality).with_motion(motion);
        let obj = Bytes::from(mjsf::encode_object(&hdr, &jpeg));
        let g_seq = policy.group_seq(frame_no, pts);

        match policy {
            GroupPolicy::PerFrame => {
                if rand::random::<f64>() < args.drop_prob {
                    println!("  x dropped group {g_seq} (frame {frame_no}) [congestion sim]");
                } else {
                    let mut g = video.create_group(Group::from(g_seq))?;
                    g.write_frame(obj)?;
                    g.finish()?;
                    published += 1;
                }
            }
            GroupPolicy::Interval { .. } => {
                if cur_seq != Some(g_seq) {
                    // Close the previous interval's Group.
                    if let Some(mut g) = cur.take() {
                        let _ = g.finish();
                    }
                    cur_seq = Some(g_seq);
                    if rand::random::<f64>() < args.drop_prob {
                        println!("  x dropped interval group {g_seq} [congestion sim]");
                        cur = None;
                    } else {
                        cur = Some(video.create_group(Group::from(g_seq))?);
                    }
                }
                if let Some(g) = cur.as_mut() {
                    g.write_frame(obj)?;
                    published += 1;
                }
            }
        }

        frame_no += 1;
        if frame_no % 30 == 0 {
            println!(
                "  frame {frame_no}  published {published}  {}{}",
                if active { "active" } else { "idle" },
                if motion { " motion" } else { "" }
            );
        }

        // Re-publish the catalog every ~2s so newly-joining subscribers find it.
        if last_cat.elapsed() >= Duration::from_secs(2) {
            cat_seq += 1;
            publish_catalog(&mut catalog, cat_seq)?;
            last_cat = Instant::now();
        }

        next_tick += frame_dur;
        let now = Instant::now();
        if next_tick > now {
            tokio::time::sleep(next_tick - now).await;
        } else {
            next_tick = now;
        }
    }
}

async fn subscribe(config: Config, client: moq_native::Client) -> Result<()> {
    let origin = Origin::produce();
    let reconnect = client.with_consume(origin.clone()).reconnect(config.url.clone());

    println!("subscribing '{}' <- {}", config.broadcast, config.url);
    let path: moq_lite::Path<'_> = config.broadcast.clone().into();
    let mut origin = origin
        .consume_only(&[path])
        .context("not allowed to consume broadcast")?;

    loop {
        tokio::select! {
            Some(announce) = origin.announced() => match announce {
                (path, Some(broadcast)) => {
                    println!("+ broadcast online: {path}");
                    let cat = broadcast.subscribe_track(&Track { name: CATALOG_TRACK.into(), priority: 0 })?;
                    let vid = broadcast.subscribe_track(&Track { name: VIDEO_TRACK.into(), priority: 0 })?;
                    tokio::spawn(async move {
                        if let Err(e) = read_catalog(cat).await {
                            eprintln!("catalog reader ended: {e:#}");
                        }
                    });
                    tokio::spawn(async move {
                        if let Err(e) = read_video(vid).await {
                            eprintln!("video reader ended: {e:#}");
                        }
                    });
                }
                (path, None) => println!("- broadcast offline: {path}"),
            },
            res = reconnect.closed() => return res.context("session closed"),
        }
    }
}

async fn read_catalog(mut track: TrackConsumer) -> Result<()> {
    while let Some(mut group) = track.next_group_ordered().await? {
        if let Some(bytes) = group.read_frame().await? {
            match serde_json::from_slice::<MsfCatalog>(&bytes) {
                Ok(cat) => {
                    let tracks: Vec<String> = cat
                        .tracks
                        .iter()
                        .map(|t| format!("{}({},{}x{},{})", t.name, t.codec, t.width, t.height, t.group_policy))
                        .collect();
                    println!("  catalog: sf={} tracks=[{}]", cat.streaming_format, tracks.join(", "));
                }
                Err(e) => eprintln!("  catalog parse error: {e}"),
            }
        }
    }
    Ok(())
}

async fn read_video(mut track: TrackConsumer) -> Result<()> {
    let mut last_seq: Option<u64> = None;
    let mut last_pts: Option<u64> = None;
    let mut frames: u64 = 0;
    let mut dropped_groups: u64 = 0;

    while let Some(mut group) = track.next_group_ordered().await? {
        let seq = group.info.sequence;
        if let Some(prev) = last_seq {
            if seq > prev + 1 {
                let gap = seq - prev - 1;
                dropped_groups += gap;
                println!("  ! gap: {gap} group(s) dropped before {seq} (total {dropped_groups})");
            }
        }
        last_seq = Some(seq);

        while let Some(obj) = group.read_frame().await? {
            let (hdr, jpeg) = mjsf::parse_object(&obj).context("parse MJSF object")?;
            // Validate the payload really is a decodable JPEG.
            let img = decode_jpeg(jpeg).context("decode jpeg payload")?;
            frames += 1;

            let dt = last_pts.map(|p| hdr.pts_ms.saturating_sub(p)).unwrap_or(0);
            last_pts = Some(hdr.pts_ms);
            if frames % 15 == 0 || hdr.is_motion() {
                let inst_fps = if dt > 0 { 1000.0 / dt as f64 } else { 0.0 };
                println!(
                    "  frame {frames}  grp {seq}  {}x{}  q{}  ~{:.1}fps{}",
                    img.width,
                    img.height,
                    hdr.jpeg_q,
                    inst_fps,
                    if hdr.is_motion() { "  [motion]" } else { "" }
                );
            }
        }
    }
    println!("video track ended: {frames} frames, {dropped_groups} dropped groups");
    Ok(())
}

impl PublishArgs {
    fn group_policy_label(&self) -> String {
        match self.group_policy {
            Policy::PerFrame => "per-frame".into(),
            Policy::Interval => format!("interval/{}ms", self.interval_ms),
        }
    }
}
