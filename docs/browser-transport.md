# Browser transport — WebTransport playback + peer-to-peer NAT traversal

> Status: **working and verified end-to-end in Chrome 148 (2026-07-03).** This is the
> design of record for how a browser watches a viroh sender. Guiding principle:
> **no third-party service is ever in the video path.** Customers own the only box
> that can see or relay their frames. There is nothing external to fail, meter,
> subpoena, or MITM.

## The thesis

A sender can be a random DHCP device — a security camera, an IoT sensor, a laptop —
and someone can watch its live video **in a browser** without the pixels transiting a
service anyone else runs. Two paths make that true:

1. **Direct when possible.** If the sender is publicly reachable, the browser speaks
   **WebTransport (HTTP/3 / QUIC)** *straight to the sender*. No relay, no gateway.
2. **Customer-owned relay when not.** If the sender is behind NAT (the common case),
   the customer runs **`viroh-relay`** — open-source Rust, on a box they control, with
   their own Let's Encrypt cert. The sender reaches the relay over **iroh**, which does
   the peer-to-peer NAT traversal (see below). Still no third-party service in the path.

Contrast with relay-as-a-service: there every customer's frames cross the vendor's
servers (a failure point, a cost center, a party that *could* MITM). Shipping the relay
as software the customer runs removes any third party from the trust equation. That's
the product distinction.

## The peer-to-peer story: reaching a sender that doesn't know its own IP

This is the core capability, and it is **proven**. A sender never has to know its
public IP, forward a port, or hold a certificate. On a typical cloud/NAT'd host the
kernel only ever sees a private address anyway (an AWS box behind an Elastic IP sees
`172.31.x`, never its public `13.59.x`; a laptop behind a home router sees `10.0.0.x`,
never the router's WAN IP). iroh makes the node reachable regardless, addressed only by
its **node id** (an EndpointId — a public key, not an IP).

How a browser's request reaches such a sender through `viroh-relay`:

```
Browser ──WebTransport/QUIC──▶ viroh-relay (public cert)
                                     │  iroh, by node id:
                                     │    1. RELAYED through the iroh relay server, then
                                     │    2. holepunched to a DIRECT peer-to-peer path
                                     ▼
                             Sender (private IP, no cert, no port-forward)
```

1. **Discovery.** The sender publishes `node id → {home relay, observed addresses}` to
   iroh discovery (n0 DNS by default). The relay resolves the node id to reach it.
2. **Relayed first.** The first packets route *through* the shared iroh relay server —
   works even if holepunching never succeeds. The sender's public `ip:port` is
   *observed* by that relay (STUN-style) and fed back; it is never configured.
3. **Holepunched to direct.** Within a few seconds iroh usually upgrades to a **direct**
   peer-to-peer path and the relay server drops out of the data path. If the NAT is
   symmetric (CGNAT / some mobile), it stays relayed — still works, just not direct.

`viroh-relay` **logs which path it got** so you can see this live (`describe_path`,
`Connection::paths()`):

```
+ browser -> sender c962c0d2…
  iroh path: RELAYED via iroh relay https://server.viroh.net/
  iroh path (settled): RELAYED … + DIRECT (holepunched) -> 71.234.112.181:35797
```

That `71.234.112.181` is the sender's home-router public NAT mapping — an address the
sender's own OS never sees. **Verified**: an AWS relay dialed a laptop behind a home
NAT, by node id, and holepunched a direct path across the public internet; video
played in the browser. Two hosts in the *same* AWS VPC instead holepunch a private
`172.31.x` direct path — so to exercise real public-IP traversal, test across
genuinely separate networks.

Both sender ↔ relay legs stay end-to-end encrypted via iroh identity regardless of
which path (relayed or direct) carries them.

## The two sender types

### Type A — publicly-reachable sender → direct WebTransport

```
Browser ──WebTransport / QUIC (direct, E2E)──▶ Sender (public IP)
```

- `viroh-sender --wt` runs a **WebTransport server** (`web-transport-quinn`) on a UDP
  port and serves the viroh wire protocol (`StreamMeta` + `[u32 len][jpeg]` frames)
  over a WebTransport stream.
- Cert options: a **real CA cert** (`--cert/--key`, browser validates normally) *or* a
  **self-signed cert** the browser pins by SHA-256 (`serverCertificateHashes`).
- No relay, no gateway — pixels go device→browser and nothing else sees them.
- Note this only reaches *addressable* senders (public IP / full-cone). A browser's
  `WebTransport` can only *dial a URL*; it has no ICE agent, so it can't holepunch. The
  NAT-traversal magic above lives on the **iroh** leg of Type B, not here.
- **Fleet rendezvous.** `viroh-sender --wt --register-url <fleet>` posts its url + cert
  hash to the fleet's `/api/register`; the dashboard renders a **watch (wt-direct)**
  button that opens the player straight at the device. The fleet is only a
  bulletin board — it hands the browser the address + hash and then stays out of the
  video path. The heartbeat (20 s) re-registers, so the ≤14-day self-signed cert's hash
  is always current. Best for a LAN: browser and device share the network, so the
  "addressable sender" requirement is met and the pixels never leave the premises.

### Type B — NAT'd sender → customer's viroh-relay

```
Sender (NAT'd) ──iroh QUIC (E2E, relayed→direct)──▶ viroh-relay (public cert) ──WebTransport──▶ Browser
```

- The sender **dials out** over iroh (only needs outbound UDP). See the P2P story above
  for how the relay reaches it by node id.
- `viroh-relay` terminates browser **WebTransport** (real LE cert) and bridges frames
  from the iroh side. Run it with `--relay-url <same iroh relay the senders use>` so
  discovery and connectivity line up.
- The relay is **the customer's**, open-source, self-hosted. No third party operates anything.

## The critical wire detail: the browser opens the stream

WebTransport data flow here is **client-initiated**: after `await wt.ready`, the
**browser** opens a *bidirectional* stream and the server writes video to its send half
(`session.accept_bi()` on the Rust side).

This matters. The obvious design — server opens a unidirectional stream and pushes
video the instant it accepts the session — **fails in Chrome**: server-initiated
streams that arrive before the WebTransport handshake fully completes are buffered,
trip `WEBTRANSPORT_BUFFERED_STREAMS_LIMIT_EXCEEDED`, and the session dies ~4s later with
a misleading *"Opening handshake failed."* Letting the browser open the stream
guarantees the session is established before any frame flows. (This is also how
moq-relay behaves.) Don't regress this.

## Live rendering: drop-to-latest

The browser player decouples decode/draw from the network read. The read loop keeps
only the **freshest** frame; the render loop draws it and discards anything that piled
up while decoding:

```
read loop:   latest = payload      // overwrite; a stale live frame is worthless
render loop: draw(latest); latest = null
```

This keeps latency bounded and playback smooth when a link can't sustain full fps — you
see the current frame, never a growing backlog. Drop-to-latest fixes *staleness*; it
can't create bandwidth. If the path is genuinely slow (e.g. relayed CGNAT), the frame
*rate* is still capped by the link — lower the sender's fps/quality to fit, or wait for
the direct-path upgrade.

Frames are standalone JPEGs (Motion-JPEG, intra-only), decoded with **`ImageDecoder`**
→ `<canvas>` (`VideoDecoder` has no mjpeg codec). Switching the sender to H.264/AV1
intra frames later would let us use `VideoDecoder` for hardware decode; the transport
is unchanged.

## Fleet integration: the "watch (wt)" button

The fleet dashboard (`viroh-fleet`, `src/fleet_ui.html`) shows a **`watch (wt)`** button
next to each agent, alongside the existing MJPEG `watch` button — but only when a relay
is configured. Wiring:

- Fleet flags **`--wt-relay-url`** (e.g. `https://public.viroh.net:4433`) and
  **`--wt-relay-hash`** (only for a self-signed relay cert).
- These are exposed on a public **`/config`** endpoint. The dashboard JS builds
  `/wt?url=<relay>/watch/<node-id>[&hash=…]` from it; the button is hidden if no relay
  is set.
- Same brokered model as the MJPEG bridge — the relay dials the agent over iroh — but
  over WebTransport instead of multipart.

## Certificates

### Type A self-signed — `serverCertificateHashes`

Browsers let a `WebTransport` client skip CA validation by pinning the cert's SHA-256.
Browser-enforced constraints: **ECDSA P-256** key, **≤14-day** validity (so the sender
generates and rotates a fresh cert and re-publishes its hash), **HTTP/3 only**. The
hash is `SHA-256(DER(cert))`, passed as `serverCertificateHashes: [{ algorithm:
"sha-256", value: <32 bytes> }]`. **Trust tie-in:** publish the hash *signed by the
sender's iroh node key* so the browser pins "the device whose key I trust," recovering
the *dial-keys-not-IPs* property over a raw WT dial.

### Type A real cert / Type B relay — Let's Encrypt

An ordinary DNS name + LE cert; browser validates normally, no hash, no 14-day
rotation. This is how `viroh-relay` and a public-hostname `viroh-sender --wt` run. The
iroh leg (device→relay) is separately E2E via iroh identity.

## NAT reality — why the two types

| Sender's network            | Prevalence                          | Direct WT (A)? | Path via iroh (B)     |
|-----------------------------|-------------------------------------|----------------|-----------------------|
| Public IP / full-cone       | fleet hosts + a minority of homes   | ✅ yes         | direct                |
| Port-restricted cone        | **most home routers**               | ❌ no*         | holepunched direct    |
| Symmetric (CGNAT / mobile)  | ~11% of users, up to ~40% on CGNAT  | ❌ no          | stays relayed (works) |

\* Port-restricted cone is punchable *with coordination* (iroh does it on the sender↔relay
leg), but **not by a browser** — see "WebRTC, later." Type A reaches only addressable
senders; the home-NAT population is served by Type B, where iroh's holepunch does the work.

Sources for the numbers: DCUtR/IPFS NAT-traversal study (~70% punch), CGNAT deployment
analysis, WebRTC NAT surveys (~11% symmetric); RFC 3489 for the taxonomy.

## WebRTC, later (the port-restricted-without-a-relay gap)

The one thing neither type gives you is *direct* browser↔device through a
port-restricted home NAT **with no relay box at all**. Only **WebRTC data channels** do
that from a browser (its ICE agent punches). It's a heavier stack (sender must speak
ICE/DTLS/SCTP, e.g. `str0m`), data rides SCTP not QUIC, and symmetric NAT still needs
TURN. We are **not** building it now; iroh's roadmap names WebRTC data channels as its
browser-P2P direction, so we may inherit it upstream. Until then, Type B (customer
relay) is the answer and keeps the "no external service" property.

## Crate layout

- **`viroh-wt` crate** (workspace member; holds the binaries that carry the
  `web-transport-quinn` stack, so the core `viroh` lib + `viroh-fleet` stay lean):
  - `viroh-sender` — native iroh by default; `--wt` adds a Type A WebTransport server
    (`--cert/--key` for a real cert, else a rotating self-signed ECDSA cert whose hash it
    prints). One encoder feeds both doors. Reuses `viroh::{write_meta, write_frame, video}`.
  - `viroh-receiver` — dials iroh by node id, **or** `--wt <url>` connects like a browser
    (opens a bidi stream, `--hash` to pin a self-signed cert) and renders to the terminal.
    Reuses `viroh::{read_meta, read_frame, render, video}`.
  - `viroh-relay` — Type B: terminates browser WebTransport (LE cert), dials the sender
    over iroh (`--relay-url`/`--pkarr-relay` to match the senders' relay + directory),
    logs the direct/relayed path, pumps frames. Reuses `viroh::{read_meta, read_frame}`.
  - `examples/probe.rs` — headless regression client: the same WebTransport client logic
    as `viroh-receiver --wt`, but non-TUI so it runs in CI. Reads meta + frames, checks JPEG SOI.
- **`src/wt_player.html`** — browser player: WebTransport + browser-opened bidi stream +
  drop-to-latest `ImageDecoder`/canvas + auto-reconnect. Served at **`/wt`** by both the
  fleet (`server.viroh.net:8443`) and the marketing site (`viroh.net/wt`). Reads
  `?url=` and optional `?hash=`.
- The existing iroh sender/receiver/fleet and the HTTP-multipart player are untouched as
  the universal fallback ([[viroh-browser-gateway]] is that MJPEG bridge).

## Deployment notes

- **UDP port must be open.** HTTP/3 is UDP; the AWS security group must allow the
  WebTransport UDP port (default **4433**) inbound. Opened on both `server.viroh.net`
  and `public.viroh.net`.
- **Secure context.** WebTransport needs https or localhost; serve the player over TLS.
- **Reference deployment (as tested):**
  - `viroh-fleet` on `server.viroh.net:8443` (HTTPS, LE cert), launched with
    `--wt-relay-url https://public.viroh.net:4433`.
  - `viroh-relay` on `public.viroh.net:4433` (LE cert for `public.viroh.net`),
    `--relay-url https://server.viroh.net`.
  - A self-hosted iroh relay runs on `server.viroh.net`; senders and the WT relay all
    point at it so discovery/holepunch line up.
- **Ports collide:** `viroh-relay` and a Type A `viroh-sender --wt` both default to UDP
  4433 — run them on separate ports (or hosts) to have both at once.

## Verified (2026-07-03, Chrome 148)

- Type A direct: browser → `viroh-sender --wt` (real LE cert), live MJPEG, no relay.
- Type B relay: browser → `viroh-relay` → iroh → sender, driven by the fleet button.
- **NAT traversal**: AWS relay dialed a laptop behind a home NAT by node id; observed
  RELAYED→DIRECT holepunch to the home router's public mapping; video played.
- The `[u32 len][jpeg]` framing reassembles correctly across WebTransport chunk
  boundaries; the probe validates JPEG SOI on every frame.
- Browser-opened bidi stream is required (server-initiated push fails in Chrome).

## Still open

- `serverCertificateHashes` self-signed path is coded but only the real-cert paths are
  browser-confirmed; verify the cert rules and mid-session hash rotation on current Chrome.
- Optional force-relayed flag (drop `TransportAddr::Ip`) to simulate symmetric NAT on demand.
- Signing the Type A cert hash with the iroh node key (the trust tie-in above).
