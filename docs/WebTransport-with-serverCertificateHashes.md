# Live video to a browser over WebTransport with `serverCertificateHashes`

*A working implementation, the gotchas we hit, and where it sits relative to iroh's
browser roadmap. Written for the n0 / iroh team.*

---

## TL;DR

iroh's browser support today is **relay-only over WebSocket**: a browser can be an
iroh node, but every byte flows through a relay because browsers cannot open a UDP
socket and therefore cannot hole-punch. iroh's own docs name two ways to get
*direct* browser connections — **WebTransport with `serverCertificateHashes`**, or
**WebRTC** — but note that no firm roadmap exists for either.

This project (**viroh**, live video over iroh) implements and ships the first of
those two: a sender speaks **WebTransport (HTTP/3)** straight to a browser, and the
browser trusts it via a **self-signed certificate pinned by SHA-256 hash** — no CA,
no Let's Encrypt, no public DNS. It is verified working in **Chrome 148**, streaming
live Motion-JPEG at 30 fps.

We built three deployment shapes, all reusing one wire protocol:

| Shape | Browser talks to | iroh in the path? | Use case |
|---|---|---|---|
| **A — direct** | the sender itself | none | LAN / directly-reachable sender, zero infrastructure |
| **B — bridge** | a relay that dials the sender over iroh | back leg only | NAT'd sender, internet viewer |
| **MJPEG gateway** | an HTTP endpoint that dials over iroh | back leg only | fallback for any browser (TCP, works through UDP-hostile firewalls) |

Everything below is about Shape A + the `serverCertificateHashes` mechanism, with
the two non-obvious bugs that cost us the most time — both of which we think are
worth sharing because they will bite anyone trying the same thing.

---

## 1. Why this exists

A browser cannot speak iroh's native transport (QUIC with a custom ALPN and
node-key TLS). Browsers expose only WebTransport, WebRTC, WebSocket, and fetch — no
raw QUIC. iroh's answer today is to relay browser traffic over WebSocket. That is
correct and secure (end-to-end encrypted; the relay can't read it), but it means a
browser **never** gets a direct path — even to a peer on the same LAN, the
connection hairpins out to a relay and back.

For live video that is a real cost: latency, and a hard dependency on relay egress
for traffic that never needed to leave the building. So we asked: can a browser
reach a sender **directly**, with no CA and no public hostname, the way iroh's docs
hint at with `serverCertificateHashes`? Yes — and this documents exactly how.

---

## 2. What `serverCertificateHashes` is

`serverCertificateHashes` is an option on the browser's `WebTransport`
constructor:

```js
const wt = new WebTransport("https://192.168.1.50:4433/", {
  serverCertificateHashes: [{
    algorithm: "sha-256",
    value: <ArrayBuffer of the 32-byte SHA-256 of the server's leaf cert DER>,
  }],
});
```

When present, the browser **skips the normal Web PKI / CA chain check** and instead
accepts the connection iff the server's leaf certificate hashes to the value you
pinned. This is the WebTransport analogue of an SSH known-host or a certificate
pin: trust is established out-of-band (you hand the browser the hash), not by a CA.

The browser enforces three constraints on such a certificate — all per the
WebTransport spec, and all confirmed by our testing:

1. **Key type must be ECDSA (P-256).** RSA is rejected.
2. **Validity window ≤ 14 days.** A cert valid for longer is rejected outright.
   This is deliberate: a pinned cert can't be revoked, so the spec caps its blast
   radius by forcing short rotation.
3. **Secure context.** The page issuing the `WebTransport` call must itself be
   served over HTTPS (or be `localhost`).

Crucially, `serverCertificateHashes` solves **trust**, not **reachability**. It lets
a browser trust a sender that has no CA cert; it does nothing about NAT. So Shape A
works when the browser can already *route* to the sender (same LAN, a public port,
a port-forward). NAT'd senders still need the bridge (Shape B), where iroh does the
traversal on the back leg.

---

## 3. How our sender mints and advertises the certificate

The relevant code is small and dependency-light (`rcgen` + `sha2`). On startup, if
no real cert is provided, the sender generates a fresh self-signed identity:

```rust
// ECDSA P-256, valid from 1h ago to +13 days (inside the browser's 14-day cap).
let mut params = CertificateParams::new(sans)?;             // SANs are informational under a hash pin
params.not_before = now - Duration::hours(1);
params.not_after  = now + Duration::days(13);
let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
let cert = params.self_signed(&key_pair)?;

// The browser pins THIS: base64( SHA-256( leaf-cert DER ) ).
let hash_b64 = base64(Sha256::digest(cert.der()));
```

The sender then prints, e.g.:

```
viroh WebTransport sender ready (Type A: direct, no relay).
  url      : https://192.168.1.50:4433
  cert     : self-signed (browser pins the hash)
  certhash : k3Xq...==            <- base64 SHA-256, handed to the browser
  player   : https://viroh.net/wt?url=https://192.168.1.50:4433&hash=k3Xq...==
  NOTE     : self-signed cert valid <=14 days — restart to rotate.
```

The `certhash` is the entire out-of-band trust transfer. Anything that can carry a
short string works: a URL query param (our player reads `?url=&hash=`), a QR code, a
config push, an mDNS TXT record. There is no CA and no registrar in the loop.

**Rotation is the operational catch worth flagging.** Because the cert must be
≤14 days, the pin *will* expire and every distributed hash goes stale on a fixed
clock. Any production use needs a rotation story: re-mint before expiry, re-publish
the new hash, and hand clients the current one at connect time (which our
URL/QR/mDNS approaches do naturally). A real CA cert (Shape A with `--cert/--key`,
or the bridge on :443) sidesteps this entirely — the browser validates normally and
no hash is needed. `serverCertificateHashes` is the "pure software, no CA" mode; the
14-day treadmill is the price.

---

## 4. Two gotchas that cost us real time (the useful part for n0)

We hit two failures that both presented as the same opaque Chrome error —
**"Opening handshake failed"** roughly 4 seconds after connect — but had completely
different root causes. Neither is discoverable from the browser side.

### 4.1 quinn's default idle timeout kills the handshake at ~4s

`web-transport-quinn`'s `ServerBuilder` leaves quinn's **short default idle
timeout** in place. A browser's WebTransport session setup (QUIC handshake →
SETTINGS → CONNECT → session ready) can take longer than that under any jitter, so
the connection is torn down mid-handshake and Chrome reports "Opening handshake
failed."

Fix: build the quinn endpoint by hand with moq-native's timings — **30s max idle,
5s keep-alive, MTU probing off** — instead of the library defaults:

```rust
transport.max_idle_timeout(Some(Duration::from_secs(30).try_into()?));
transport.keep_alive_interval(Some(Duration::from_secs(5)));
transport.mtu_discovery_config(None);
```

We arrived at this by comparing against `moq-relay`, which works out of the box —
its endpoint carries exactly these settings. This feels like something
`web-transport-quinn`'s server defaults should adopt, or at least document, because
the failure is silent and points nowhere.

### 4.2 A server-initiated stream trips `WEBTRANSPORT_BUFFERED_STREAMS_LIMIT`

Our first design had the **server** open the stream and start writing video
immediately (`open_uni`, mirroring the native iroh sender). Chrome buffers
server-initiated streams that arrive before its session is fully established, hits
`WEBTRANSPORT_BUFFERED_STREAMS_LIMIT_EXCEEDED`, and — again — fails with "Opening
handshake failed" ~4s later.

Fix: make the data flow **browser-initiated**. The browser opens a bidirectional
stream once its session is ready; the server writes video onto its send half:

```rust
// server side
let (mut send, _recv) = session.accept_bi().await?;   // wait for the browser
write_meta(&mut send, &meta).await?;                  // then stream
```

```js
// browser side
const stream = await wt.createBidirectionalStream();  // we initiate
const reader = stream.readable.getReader();
```

This matches how `moq-relay` structures its data flow, which is why moq works and
our server-first version didn't. Same lesson as 4.1: the browser-facing error is
identical and useless; the fix is on the server, in stream directionality.

Both findings generalize to *anyone* bridging a server-push protocol to a browser
over WebTransport — you must flip to client-initiated streams and lengthen the idle
timeout. We'd happily see these written down in the iroh/web-transport docs.

---

## 5. The wire protocol (shared across all three shapes)

Deliberately trivial, so the same encoder feeds native iroh receivers and browsers
unchanged:

1. First message: JSON `StreamMeta` `{ name, started_at, kind, width, height, fps }`.
2. Every subsequent message: `[u32 big-endian length][JPEG bytes]`.

Both messages use the same length-prefixed frame. On iroh it rides a QUIC uni
stream; over WebTransport it rides the browser-initiated bi stream's send half.
Identical bytes either way — the transport is the only thing that changes.

---

## 6. Verified

Chrome 148, all three paths, live 30 fps Motion-JPEG:

- **Shape A, self-signed + `serverCertificateHashes`** — browser pins the printed
  hash, connects directly to the sender, plays. No CA, no DNS.
- **Shape A, real CA cert** (`--cert/--key`) — browser validates normally, no hash.
- **Shape B, bridge** — browser → WebTransport → relay, relay resolves the sender
  through a **self-hosted iroh directory** and dials it over a **self-hosted iroh
  relay**, video bridged back. End-to-end with **zero dependency on n0
  infrastructure** (see §7).

The player uses a **drop-to-latest** render loop (decode decoupled from the network;
stale frames discarded) so a slow or relayed link degrades to "behind but smooth"
rather than "buffering."

---

## 7. Fully self-hosted, n0-free

To prove the whole thing runs without n0's defaults, discovery and relay are both
self-hosted, selected per-process by flag:

- **`--relay-url https://server.viroh.net`** — a self-hosted `iroh-relay` for
  hole-punch coordination and relayed fallback (the older, supported knob).
- **`--pkarr-relay https://directory.viroh.net/pkarr`** — a self-hosted
  `iroh-dns-server`. Under the hood the endpoint calls `clear_address_lookup()` then
  installs `PkarrPublisher` + `PkarrResolver` at that URL, so the node publishes and
  resolves **only** through our directory. Default (flag omitted) is still n0.

So a sender behind NAT publishes its address to *our* directory, a viewer resolves
it from *our* directory and connects via *our* relay, and the browser bridge does
the same — the n0 network is never touched. The `serverCertificateHashes` path
needs no DNS delegation at all, since trust is by hash rather than by hostname.

---

## 8. Where this sits vs. iroh's roadmap — open questions for n0

Our honest read: this is **not** "iroh in the browser." The Shape-A sender sidesteps
iroh entirely (a standalone WebTransport server reusing our JPEG codec); the bridge
keeps the sender a vanilla iroh node and translates at the edge. Neither makes the
*browser* an iroh peer — iroh already has the relay-only browser node for that.

What we think *is* a contribution: a **working, verified proof** of the
`serverCertificateHashes` direct-WebTransport path that your docs list as a
possibility but haven't committed to — for live media, with the two silent-failure
gotchas above already mapped.

Questions we'd love your take on:

1. Is **browser-direct** (WebTransport + `serverCertificateHashes`, and/or WebRTC) a
   direction iroh intends to own natively, or leave to the ecosystem?
2. If native: **WebTransport or WebRTC** first? WebTransport is a clean QUIC fit but
   can't hole-punch (fine on-LAN, needs a reachable edge otherwise); WebRTC is the
   only browser API that *can* hole-punch, at the cost of a second stack.
3. Would a WebTransport listener that a browser can dial directly ever live *inside*
   an iroh endpoint (so one node serves native peers and browsers from one socket),
   rather than as the parallel listener we run today?
4. Should the two gotchas in §4 be folded into `web-transport-quinn`'s server
   defaults / the iroh browser docs?

---

## Appendix — reproduce it

```bash
# Direct sender, self-signed, browser pins the hash (LAN / reachable host):
viroh-sender --wt --san 192.168.1.50 --wt-port 4433
# -> prints certhash + a player URL; open the player URL in Chrome.

# Direct sender with a real cert (no hash needed):
viroh-sender --wt --san sender.example.com --wt-port 4433 --cert fullchain.pem --key privkey.pem

# Bridge (NAT'd sender, internet viewer), fully self-hosted discovery + relay:
viroh-relay --port 4433 \
  --cert /etc/letsencrypt/live/host/fullchain.pem \
  --key  /etc/letsencrypt/live/host/privkey.pem \
  --relay-url   https://server.viroh.net \
  --pkarr-relay https://directory.viroh.net/pkarr
# browser watches:  https://host:4433/watch/<sender-node-id>
```

Stack: `web-transport-quinn` (MoQ ecosystem, current WebTransport-over-HTTP/3
draft), `quinn`, `rustls` (TLS 1.3, `aws-lc-rs`), `rcgen` for the self-signed
identity, `iroh` 1.x for the native side.
</content>
</invoke>
