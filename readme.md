# viroh

Peer-to-peer **synthetic video over [iroh](https://www.iroh.computer)**, rendered
as colored ASCII art in your terminal — plus a web app to run a **fleet** of
video agents and **watch any of them as real video in a browser**.

| binary | role |
| --- | --- |
| `viroh-sender` | advertises a **catalog** of renditions (hi/mid/lo) and encodes Motion-JPEG **on demand** — only tracks a client is watching — over **iroh and/or direct WebTransport** (one pool, two doors) |
| `viroh-receiver` | dials a sender over **iroh** (`<node-id>`) or **WebTransport** (`--wt <url>`), subscribes to a track (`--stream hi\|mid\|lo`), decodes, renders colored half-block ASCII — **switch quality live with number keys** |
| `viroh-relay` | bridges a NAT'd iroh sender to browsers over WebTransport |
| `viroh-fleet` | web UI + JSON API to start/stop/monitor many sender agents on one host, plus a browser gateway (`/sources/<id>`) to watch any agent's real video |

`viroh-fleet` and the shared library are the core `viroh` crate; `viroh-sender`,
`viroh-receiver`, and `viroh-relay` live in the `viroh-wt` crate (they carry the
[WebTransport](#watch-in-a-browser-over-webtransport-viroh-wt) stack). A plain
`cargo build --release` builds all four. Everything is pure Rust — no C codec
libraries, no ffmpeg.

---

## Quick start

```sh
cargo build --release
```

**One sender, one receiver:**

```sh
# terminal 1
./target/release/viroh-sender --name "studio-A"
#   ... prints:  node id: bb95f98…84f73

# terminal 2 (same machine or anywhere on the internet)
./target/release/viroh-receiver bb95f98…84f73
```

Quit the receiver with **`q`**, **Esc**, or **Ctrl-C**; it restores your terminal
on exit. Many receivers can watch one sender at once. Switch quality live with number
keys — **`1`**/**`2`**/**`3`** → hi/mid/lo — or start on one with `--stream lo`.

**A fleet, via the web app:**

```sh
./target/release/viroh-fleet --bind 127.0.0.1:8080
# open http://127.0.0.1:8080  → launch / stop / monitor agents
```

---

## Recipes — one block per scenario

Binaries are in `target/release/` (drop the path if they're on your `PATH`). The
`*.viroh.net` hosts are the reference deployment — substitute your own. `<ID>` is a
sender's node id (64 hex chars, printed on startup).

**1 · Terminal ↔ terminal, peer-to-peer (n0 defaults).** The simplest path.

```sh
viroh-sender --name studio            # prints:  node id: <ID>
viroh-receiver <ID>                   # on any machine, anywhere
```

**2 · Terminal ↔ terminal, your own relay + directory (n0-free).** Both ends must use
the **same** relay and directory.

```sh
viroh-sender --name studio \
  --relay-url https://server.viroh.net --pkarr-relay https://directory.viroh.net/pkarr
viroh-receiver <ID> \
  --relay-url https://server.viroh.net --pkarr-relay https://directory.viroh.net/pkarr
```

> A receiver *without* `--pkarr-relay` asks n0, which has no record for a
> self-hosted sender → `Failed to resolve TXT record`. That error means "wrong
> directory," not "broken."

**3 · Browser → sender, direct WebTransport (same machine or LAN).** No relay, no
directory — just the browser and the sender. Chrome only; the player page needs a
secure context (`viroh.net/wt` over HTTPS works).

```sh
# same Mac (browser + sender on one box):
viroh-sender --wt --san localhost --wt-port 4433        # copy the printed certhash
#   open:  https://viroh.net/wt?url=https://localhost:4433&hash=<certhash>

# another device on the LAN — use the sender's LAN IP for BOTH --san and the url:
viroh-sender --wt --san 192.168.1.50 --wt-port 4433
#   open:  https://viroh.net/wt?url=https://192.168.1.50:4433&hash=<certhash>
```

> The self-signed cert is valid ~13 days; restart to rotate and re-copy the hash.
> `--wt` alone is WebTransport-only (no iroh, no relay, zero egress). This door is the
> one case that needs the UDP port reachable — browsers can't hole-punch.

**4 · Browser → NAT'd sender, via the WebTransport bridge.** The sender stays a normal
(self-hosted) iroh sender behind NAT; a public `viroh-relay` bridges it to browsers.

```sh
# the sender — behind NAT, no public port, no cert:
viroh-sender --name cam \
  --relay-url https://server.viroh.net --pkarr-relay https://directory.viroh.net/pkarr

# the bridge — on a public box (real cert), homed on the SAME relay + directory:
viroh-relay --port 4433 --san public.viroh.net \
  --cert /etc/letsencrypt/live/public.viroh.net/fullchain.pem \
  --key  /etc/letsencrypt/live/public.viroh.net/privkey.pem \
  --relay-url https://server.viroh.net --pkarr-relay https://directory.viroh.net/pkarr

# watch (real cert on the bridge → no hash needed):
#   https://viroh.net/wt?url=https://public.viroh.net:4433/watch/<ID>
```

**5 · Browser → sender, MJPEG gateway (via fleet).** Any sender the fleet can resolve
is watchable as plain Motion-JPEG in an `<img>`:

```
https://<your-fleet>:8443/sources/<ID>
```

The fleet dashboard's **watch ▶** / **watch (wt)** buttons build these URLs for you.

**6 · Terminal watches a WebTransport stream.** The receiver can be the WebTransport
client too (handy for a headless check):

```sh
viroh-receiver --wt https://localhost:4433 --hash <certhash>        # a --wt sender
viroh-receiver --wt https://public.viroh.net:4433/watch/<ID>        # the bridge (real cert)
```

**7 · Fleet — launch a managed agent, or self-register a standalone sender.**

```sh
# TOKEN from the fleet's systemd unit; managed agent via the API:
curl -sk -X POST https://<fleet>:8443/api/agents -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"name":"cli","fps":30,"quality":90,"width":640,"height":480}'

# OR run a sender anywhere and self-register it (appears as an unmanaged source):
viroh-sender --name field \
  --relay-url https://server.viroh.net --pkarr-relay https://directory.viroh.net/pkarr \
  --register-url https://<fleet>:8443 --register-token $TOKEN
```

**8 · One-click LAN-direct camera — the fleet as a rendezvous board.** A `--wt`
sender registers its WebTransport url **and** cert hash with the fleet; the dashboard
shows a **watch (wt-direct)** button. Click it and your browser connects **straight to
the device** — the fleet handed you the address + hash and then got out of the way, so
the video is browser ↔ sender, P2P, with nothing else in the path.

```sh
# on the machine with the camera (LAN IP 10.0.0.133):
viroh-sender --wt --san 10.0.0.133 --wt-port 4433 --name mac-cam \
  --register-url https://<fleet>:8443 --register-token $TOKEN
```

Open the dashboard from a browser **on the same network** → `mac-cam` shows a
**watch (wt-direct) ▶** button → click → live video, no cloud in the pixel path. The
sender re-registers every 20 s, so the ~13-day cert hash stays current automatically
(restart the sender and the fresh hash flows on the next heartbeat). Add `--iroh
--relay-url … --pkarr-relay …` too if you also want the off-LAN gateway/bridge buttons.

---

## How it works

```
 client (receiver · browser · fleet)               sender
 ───────────────────────────────────               ──────
 open bidi ── Hello ──────────────────────────────► SourceCatalog { hi, mid, lo }
        ◄──────────────────── catalog ──────────────
 open bidi ── Subscribe{ track:"lo" } ────────────► demand-driven encoder pool
                                                    (1 encoder per watched track,
        ◄─ StreamMeta{stream:"lo"} · …JPEG frames …  ref-counted, stops at 0 watchers)
              │
 zune-jpeg ── decode ─ RGB ─► ASCII renderer / <canvas> / <img>
```

The client opens **every** stream (a bidi stream per request), so nothing is ever
server-pushed — the identical protocol (ALPN `viroh/mjpeg/2`) runs over an iroh QUIC
bidi stream **or** a WebTransport bidi stream.

- **Codec:** [`jpeg-encoder`](https://crates.io/crates/jpeg-encoder) (encode) +
  [`zune-jpeg`](https://crates.io/crates/zune-jpeg) (decode), both pure Rust. Each
  frame is an independent JPEG — i.e. Motion-JPEG.
- **Synthetic source:** drawn in-process (`src/video.rs`) — a running
  `HH:MM:SS.mmm` timecode, a moving sweep bar, and a label. No input file or
  camera needed. The timecode is rendered with an embedded anti-aliased font
  ([`fontdue`](https://crates.io/crates/fontdue) + JetBrains Mono ExtraBold);
  its strokes are dilated and edge-sharpened on a black panel so the digits stay
  legible after the heavy downsample to terminal cells.
- **Wire protocol — demand-driven, ALPN `viroh/mjpeg/2`.** The client opens one bidi
  stream per request; the first length-prefixed JSON message says what it's for:
  1. **`Hello`** → the source replies with a `SourceCatalog` (`{ source, streams: [{ id,
     kind, codec, width, height, fps, default, label }] }`) and starts no encoder.
  2. **`Subscribe { track }`** → the source writes one `StreamMeta` (`{ name, started_at,
     kind, width, height, fps, stream }`), then video frames — each `[u32 big-endian
     length][JPEG bytes]` — until the client closes the stream (which unsubscribes).

  The source runs a **ref-counted encoder pool**: a rendition is encoded only while ≥1
  client is subscribed to it. An empty/unknown `track` resolves to the catalog default.
- **Renderer:** by default uses Unicode upper-half-block characters (`▀`) — each
  cell carries two vertically-stacked pixels (foreground = top, background =
  bottom), doubling vertical resolution. `--ascii` switches to a brightness-ramp
  character set instead. Either way it's sized to your terminal and colored with
  ANSI escapes (24-bit or 256-color).

### Multi-track — renditions on demand

Every sender advertises three renditions in its catalog: **`hi`** (full res),
**`mid`** (⅔), and **`lo`** (½). As a visible stand-in for real per-rendition encoding
they're colour-coded — **hi = green, mid = amber, lo = red** — over the same
timecode/motion, so a switch is unmistakable. A client picks one and can **switch live**
without reconnecting (it just opens a new `Subscribe` stream and drops the old one):

- **terminal:** `viroh-receiver <id> --stream lo`, then number keys **`1`/`2`/`3`**;
- **browser:** a **quality** dropdown on the player pages (`/sources/<id>` and `/wt`);
- **fleet gateway:** `GET /sources/<id>/stream?stream=lo`, catalog at `GET /sources/<id>/catalog`.

Nothing is encoded for a track no one is watching, so an idle sender advertising three
renditions costs nothing until a viewer subscribes. Swap `TimecodeSource` for a real
capture + scaler and the renditions become genuine resolution/bitrate tiers.

### Preview the source without networking

```sh
cargo run --release --example preview -- 100 32 3   # cols rows frames
```

---

## How it connects to the iroh network

A receiver dials a sender knowing **only its node id** — no IP address, no port,
even across NATs.

**Identity = a public key.** Every endpoint generates an Ed25519 keypair on
startup. The public key *is* the address you dial — iroh calls it the
`EndpointId` (a.k.a. NodeId), the 64-hex-character string the sender prints. The
connection's TLS is authenticated with these keys directly (no certificate
authority), so connecting to an id guarantees you reached exactly that peer.

To establish a connection iroh needs three things: the **EndpointId**, some way
to **find** it (addressing), and an **ALPN** (here `viroh/mjpeg/2`) so both sides
agree on the protocol.

**Finding a peer — discovery.** We use the `presets::N0` defaults, which turn on:

- **Pkarr publishing.** The sender packages its current reachability — its home
  **relay URL** and any directly-reachable IP\:port candidates — into a signed
  [pkarr](https://pkarr.org) record keyed by its EndpointId, and publishes it to a
  DNS-based directory (number 0's `dns.iroh.link` by default).
- **DNS resolution.** The receiver looks up the sender's EndpointId in that same
  directory to learn how to reach it. This is why the receiver only needs the id.

**Establishing the path — relay then hole-punch.** Each endpoint keeps a
connection to its nearest **relay** server. A new connection is first made
*through* the relay (which forwards encrypted packets by EndpointId and can't read
them), so it works behind NATs. In parallel, the two peers try to
**hole-punch** a direct UDP path; if that succeeds the QUIC connection silently
migrates off the relay and runs peer-to-peer. If it can't, traffic keeps flowing
over the relay as a fallback. Either way it's the same encrypted QUIC stream to
your code.

So the relay and the directory are the two pieces of shared infrastructure, and by
default they're both number 0's — but **you can now self-host either or both** and
point any binary (sender, receiver, fleet) at your own:

- **Relay** — `--relay-url https://server.viroh.net` (a live one runs there). This is
  the data path / hole-punch coordinator.
- **Directory** — `--pkarr-relay https://directory.viroh.net/pkarr` (a live one runs
  there). This clears n0's discovery and installs a pkarr publisher + resolver
  pointed at your directory, so the node publishes and resolves its address **only**
  through it.

With both flags set, discovery and the data path are entirely yours and n0 is never
touched — verified end-to-end (a sender publishing solely to `directory.viroh.net`,
resolved and dialed by a receiver with n0 discovery cleared). See
[Self-hosting](#self-hosting-run-your-own-relay-and-directory) below.

---

## Fleet manager (`viroh-fleet`)

A small [axum](https://crates.io/crates/axum) web app that manages `viroh-sender`
processes on the host it runs on.

- **UI** at `/` — launch an agent (name, fps, quality, resolution), watch status,
  tail logs, stop/start/delete. Each running agent's row offers a **watch ▶** link
  (opens the browser player), **copy link** (the shareable `/sources/<id>` URL), a
  **per-sender color** selector, and **copy cmd** (a ready-to-paste
  `viroh-receiver <id>` with that color baked in).
- **JSON API** under `/api`:

  | method + path | action |
  | --- | --- |
  | `GET /api/agents` | list agents **and** registered external senders; each carries a `managed` flag |
  | `POST /api/agents` | launch an agent (JSON body: `name`, `fps`, `quality`, `width`, `height`) |
  | `POST /api/agents/{id}/stop` | stop (kill) the agent |
  | `POST /api/agents/{id}/start` | relaunch a stopped agent |
  | `DELETE /api/agents/{id}` | stop and forget the agent |
  | `GET /api/agents/{id}/logs` | full captured log buffer |
  | `POST /api/register` | an *external* sender announces itself: `name`, optional `node_id` (iroh), optional `wt` (`{url, hash}` for WebTransport-direct), `transports`, `tags` |

Each managed agent is a child `viroh-sender`; the fleet captures its stdout/stderr,
sniffs the node id, and kills it cleanly on stop/delete (and on fleet exit).

**Registered (external) senders.** A sender running anywhere can `POST /api/register`
to appear in the dashboard as an *unmanaged* source — watchable but not start/stop-able,
since the fleet has no process handle. It's keyed by `node_id` when the sender runs the
iroh door, else by its `wt` url (a WebTransport-only sender). Each `GET /api/agents`
entry has a `managed` flag (`true` for spawned agents, `false` for registered ones);
external entries show `status: "registered"`, carry `wt_url`/`wt_hash` when advertised,
and expire ~45 s after their last heartbeat. The dashboard renders the right watch
buttons per sender — the MJPEG gateway / WebTransport bridge for an iroh `node_id`, and
a **watch (wt-direct)** button for a `wt` entry that opens the player straight at the
device. This makes the fleet an enumerable **catalog** — "what's live" — and a
**rendezvous board**: it hands a browser the address + hash, then stays out of the
video path. `viroh-sender --register-url <fleet>` is a ready client.

### Launching a sender — three ways

| how | managed by fleet? | shows in dashboard? | needs token? | best for |
| --- | --- | --- | --- | --- |
| **Web dashboard** | yes | yes | yes (paste in UI) | point-and-click |
| **Fleet API** (`curl`) | yes | yes | yes | CLI ergonomics + admin visibility |
| **Standalone binary** | no | no | no | quick local tests, throwaway senders |

**1. Web dashboard.** Open the fleet UI, fill in name / fps / quality / resolution,
click **+ launch agent**. The agent appears in the table with its node id, a
**watch ▶** link, and stop/start/delete.
*Downside:* you need the browser UI open.

**2. Fleet API from the shell.** The fleet *spawns and tracks* the sender, so it
behaves exactly like a UI-launched one (appears in the dashboard, stop/start
works) — you just trigger it from the command line:

```sh
# on the fleet host
TOKEN=$(sudo systemctl show viroh-fleet -p Environment | grep -o 'VIROH_FLEET_TOKEN=[^ ]*' | cut -d= -f2)
curl -sk -X POST https://localhost:8443/api/agents \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"name":"cli-test","fps":30,"quality":90,"width":640,"height":480}'
```

The node id comes back `null` for a second or two while iroh resolves its
address, then populates in the dashboard.
*Downside:* needs the token, and only manages senders on the fleet's own host.

**3. Standalone binary.** Run `viroh-sender` directly — no fleet, no token,
anywhere:

```sh
viroh-sender --name "cli-test" --relay-url https://server.viroh.net
#   ... prints its node id; stays in the foreground waiting for receivers
```

The fleet has no handle on this process, so it has no managed stop/start — read the
node id from its own stdout and stop it with Ctrl-C. It's still fully watchable: the
browser gateway and `viroh-receiver` both just dial the node id. By default it
**won't appear in the dashboard**, but it can **opt in**: `viroh-sender` (or any
client that `POST`s `/api/register`) with `--register-url https://<fleet>:8443
--register-token <token>` lists itself as a *registered* source the fleet can watch
(see **Registered (external) senders** above). To keep it alive after logout, detach it:

```sh
nohup viroh-sender --name "cli-test" --relay-url https://server.viroh.net > ~/cli-sender.log 2>&1 &
grep 'node id:' ~/cli-sender.log
```

### Watch in a browser (`/sources/<node-id>`)

The fleet runs its own iroh client endpoint and **bridges a sender's stream to
the browser** — no terminal, no transcoding. Since the wire format already is
Motion-JPEG, the gateway just re-emits the frames as
`multipart/x-mixed-replace`, which an `<img>` renders natively as live video.

| method + path | action |
| --- | --- |
| `GET /sources/{node-id}` | player page — quality dropdown, auto-reconnects if the sender drops |
| `GET /sources/{node-id}/catalog` | the sender's rendition catalog as JSON (no encoder starts) |
| `GET /sources/{node-id}/stream[?stream=hi\|mid\|lo]` | the live MJPEG bridge the page's `<img>` consumes; `?stream=` picks a rendition (default if omitted) |

These two routes are **public** (no token) by design: anyone with the URL can
watch, matching iroh's "a node id is discoverable" model. The `/api/*` control
plane stays token-gated. Each viewer is an independent iroh connection, so many
browsers (and terminal receivers) can watch one sender at once.

**Options**

```
--bind <addr>          listen address           (default 0.0.0.0:8080)
--sender-bin <path>    path to viroh-sender     (default: next to viroh-fleet)
--tls-cert <pem>       enable HTTPS (with --tls-key)
--tls-key  <pem>
--token <secret>       require Authorization: Bearer <secret> on /api/*
                       (also reads $VIROH_FLEET_TOKEN; the UI has a token field)
--relay-url <url>      custom iroh relay forwarded to every launched agent
--pkarr-relay <url>    custom discovery directory forwarded to every launched agent
                       (also used by the fleet's own gateway to resolve senders)
--wt-relay-url <url>   a viroh-relay base URL (e.g. https://public.viroh.net:4433);
                       shows a "watch (wt)" button on each agent row
--wt-relay-hash <b64>  serverCertificateHashes for the wt relay's cert (self-signed only)
```

**Production example (HTTPS + token), e.g. on server.viroh.net:**

```sh
sudo ./target/release/viroh-fleet \
  --bind 0.0.0.0:8443 \
  --tls-cert /etc/letsencrypt/live/server.viroh.net/fullchain.pem \
  --tls-key  /etc/letsencrypt/live/server.viroh.net/privkey.pem \
  --token "$(openssl rand -hex 16)"
```

> The control API can spawn processes, so always set `--token` (and TLS) when it's
> reachable from the internet. The `/` page itself is unauthenticated so you can
> load it and paste the token into the field.

---

## Watch in a browser over WebTransport (`viroh-wt`)

The `viroh-wt` crate adds browser playback with **no third-party service in the
video path** — the pixels go device→browser (or device→*your* relay→browser) and
nothing else sees them. Verified in Chrome 148. Two networking cases (design + the
peer-to-peer NAT-traversal story in
[`docs/browser-transport.md`](docs/browser-transport.md)):

**Direct — reachable sender, straight to the browser** (`viroh-sender --wt`). The
sender runs its own WebTransport server; no relay, no gateway. Best on a **LAN**,
where the browser reaches the sender directly — no NAT, so no relay, no directory,
no hole-punch, and the video never leaves the network.

```sh
# Self-signed, pinned by the browser (no CA, no DNS) — ideal on a LAN:
viroh-sender --wt --san 192.168.1.50 --wt-port 4433
#   ... prints certhash + a player URL to open in Chrome on the same network.

# Real cert (browser validates normally, no hash):
viroh-sender --wt --san server.viroh.net --wt-port 4433 \
  --cert /etc/letsencrypt/live/server.viroh.net/fullchain.pem \
  --key  /etc/letsencrypt/live/server.viroh.net/privkey.pem
#   ... open:  https://server.viroh.net:8443/wt?url=https://server.viroh.net:4433
```

`--wt` *adds* the browser door; on its own `viroh-sender` serves iroh only. Add
`--iroh` alongside `--wt` to serve both at once, and `--register-url` /
`--register-token` to list the sender in a fleet. A terminal can watch the same
WebTransport stream: `viroh-receiver --wt https://<host>:4433 [--hash <certhash>]`.

**Bridge — NAT'd sender (DHCP camera / IoT), via your own relay** (`viroh-relay`). The sender just
dials out over iroh; the relay reaches it **by node id**, holepunching a direct
peer-to-peer path when it can (and falling back to relayed for symmetric NAT). The
sender never needs its public IP, a forwarded port, or a cert — see the P2P section
in the design doc. The relay logs which path it got (`RELAYED` vs `DIRECT`).

```sh
# on your public relay box, homed on the SAME relay + directory your senders use:
viroh-relay --port 4433 --san public.viroh.net \
  --cert /etc/letsencrypt/live/public.viroh.net/fullchain.pem \
  --key  /etc/letsencrypt/live/public.viroh.net/privkey.pem \
  --relay-url   https://server.viroh.net \
  --pkarr-relay https://directory.viroh.net/pkarr

# browsers watch any NAT'd sender at:
#   https://public.viroh.net:4433/watch/<sender-node-id>
```

Pass `--pkarr-relay` whenever your senders publish to a self-hosted directory
(rather than n0) — otherwise the bridge resolves through n0 and can't find them.

**From the fleet UI:** run `viroh-fleet` with `--wt-relay-url https://<relay>:4433`
and each agent gets a **`watch (wt)`** button next to its MJPEG `watch` button.

> **Ports:** WebTransport is HTTP/3 → **UDP**. The chosen UDP port must be open to
> the browser (on AWS, add a UDP rule to the security group). WebTransport also
> requires a secure context (HTTPS or localhost) for the player page.
>
> **Live rendering:** the player is drop-to-latest — it always shows the freshest
> frame and discards stale ones, so a slow/relayed link degrades gracefully rather
> than lagging further behind.
>
> **Cert rotation (self-signed `--wt`):** browsers cap `serverCertificateHashes`
> certs at ~14 days (there's no revocation for a pinned cert, so short validity is
> the safety valve). `viroh-sender --wt` mints a fresh ECDSA cert **only at startup**
> (~13-day validity) — so a sender left running longer than that eventually serves an
> **expired** cert and browsers reject it. Restart to rotate and re-publish the hash;
> automatic in-process rotation is a TODO.

## Self-hosting: run your own relay and directory

The relay and the discovery directory are the two shared pieces, and **both can be
self-hosted today** — with both flags set, discovery and the data path are entirely
yours and n0 is never touched. Each needs a public host with a DNS name and TLS cert.

**Relay** ([`iroh-relay`](https://crates.io/crates/iroh-relay) built with the `server`
feature) — the data path and hole-punch coordinator. A live one runs on
`server.viroh.net`; point any binary at it with `--relay-url https://server.viroh.net`
(sender, receiver, fleet, and `viroh-relay` all accept it):

```sh
cargo install iroh-relay --features server
iroh-relay --help        # point it at your Let's Encrypt cert/key
```

**Directory** ([`iroh-dns-server`](https://crates.io/crates/iroh-dns-server)) — the
pkarr/DNS server that maps EndpointIds → addresses. A live one runs on
`directory.viroh.net`; select it with `--pkarr-relay https://directory.viroh.net/pkarr`.
That flag clears n0's discovery and installs a pkarr publisher + resolver at your URL,
so nodes publish and resolve **only** through your directory:

```sh
cargo install iroh-dns-server
iroh-dns-server --config deploy/iroh-dns-server.config.toml   # DNS on :53, pkarr+DoH on :443
```

See [`deploy/iroh-dns-server.config.toml`](deploy/iroh-dns-server.config.toml) for the
standard dedicated-host layout (and the systemd unit for the relay in `deploy/`). One
gotcha: Ubuntu's `systemd-resolved` already holds `127.0.0.53:53`, so bind the DNS
server to the host's own interface IP rather than `0.0.0.0:53`.

**The reference deployment** spreads the roles across three boxes, all n0-free:

| host | runs | role |
| --- | --- | --- |
| `directory.viroh.net` | `iroh-dns-server` | discovery (pkarr/DNS on :53, publish+DoH on :443) |
| `server.viroh.net` | `iroh-relay` + `viroh-fleet` | relay (:80/:443) and the fleet control plane (:8443) |
| `public.viroh.net` | `viroh-relay` | browser WebTransport bridge (UDP :4433) |

---

## Tests

```sh
cargo test                       # codec, timecode, framing, metadata round-trips
cargo test -- --include-ignored  # also a live in-process iroh transfer
```

The `iroh_loopback_streams_frames` test brings up two endpoints on `127.0.0.1`,
performs the metadata handshake, streams three frames, and verifies they decode.

---

## Platform notes

Pure Rust + [`crossterm`](https://crates.io/crates/crossterm), so the same code
targets **Linux, macOS, and Windows**. Developed on macOS; Linux is the primary
deployment target.

**Color:** the receiver picks a color mode with `--color auto|truecolor|256|mono`
(default `auto`, which uses 24-bit when `$COLORTERM` advertises it, else 256-color).
24-bit terminals (iTerm2, Ghostty, kitty, WezTerm, Windows Terminal) look best;
**macOS Terminal has no 24-bit support and misrenders truecolor escapes**, so use
`--color 256` (or leave it on `auto`) there. The fleet dashboard has a per-sender
color selector that bakes the right `--color` flag into that agent's "copy cmd".
(The browser player at `/sources/<id>` is true RGB video and unaffected by this.)

## Next step: real capture

The synthetic source is isolated behind one type. To stream a real camera, replace
`TimecodeSource` with a capture source that yields the same `video::Frame` (RGB) —
e.g. V4L2 on Linux via the [`v4l`](https://crates.io/crates/v4l) crate — and the
codec, transport, renderer, and fleet manager stay exactly as-is.
```
