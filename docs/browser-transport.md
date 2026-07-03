# Browser transport architecture — WebTransport-direct + self-hosted relay

> Status: **active build.** Supersedes the earlier "parked / exploration" draft.
> Updated 2026-07-03. This doc is the design of record for how a browser watches a
> viroh sender, and the guiding principle is: **no Vivoh-operated service is ever
> in the video path.** Customers own the only box that can see or relay their
> frames. There is nothing external to fail, meter, subpoena, or MITM.

## The thesis

A sender should be able to be a random DHCP device — a security camera, an IoT
sensor, a laptop — and someone should be able to watch its live video **in a
browser** without the pixels ever transiting a service Vivoh runs. Two things make
that true:

1. **Direct when possible.** If the sender is reachable (public IP, or a port the
   customer controls), the browser speaks **WebTransport (HTTP/3 / QUIC)** *straight
   to the sender*. No relay, no gateway, end-to-end between browser and device.
2. **Customer-owned relay when not.** If the sender is behind NAT (the DHCP camera
   case), the customer runs **`viroh-relay`** — open-source Rust, on a box they
   control, with their own Let's Encrypt certs — and *that* relays. Still no Vivoh
   service in the path; the trust boundary is the customer's own infrastructure.

Contrast with a relay-as-a-service: there, every customer's frames cross Vivoh's
servers (failure point, cost center, and a party that *could* MITM). Shipping the
relay as software the customer runs removes Vivoh from the trust equation entirely.
That's the product distinction.

## The two sender types

### Type A — public-IP sender → direct WebTransport

```
Browser ──WebTransport / QUIC (direct, E2E)──▶ Sender (public IP)
         serverCertificateHashes pins the sender's cert; no CA, no MITM
```

- The sender runs a **WebTransport server** (`wtransport`) on a UDP port and serves
  the existing viroh wire protocol (`StreamMeta` + `[u32 len][jpeg]` frames — see
  `src/lib.rs`) over a WebTransport stream.
- Browser connects with `new WebTransport(url, { serverCertificateHashes: [...] })`,
  reads frames, decodes each JPEG with `ImageDecoder`, paints `<canvas>`.
- **No relay, no gateway.** The pixels go device→browser and nothing else sees them.
- This is `viroh-wt-sender` in the `viroh-wt` crate, and the `?wt=1` player page.

### Type B — private-IP sender → customer's viroh-relay

```
Sender (private/DHCP IoT) ──iroh QUIC (E2E)──▶ viroh-relay (customer box, public IP,
                                                LE cert) ──WebTransport──▶ Browser
```

- The DHCP device can't accept inbound connections, so it **dials out** to the
  customer's `viroh-relay` over iroh (relay-only iroh is fine — the device just
  needs outbound UDP/443).
- `viroh-relay` terminates browser **WebTransport** (real Let's Encrypt cert, so no
  cert-hash dance needed) and bridges the frames from the iroh side.
- The relay is **the customer's**, open-source, self-hosted. Vivoh operates nothing.

## Why "direct" only reaches so far — the NAT reality

Direct WebTransport (Type A) works when the sender is **addressable**: a public IP,
full-cone NAT, or a port the customer forwards. It does **not** punch NAT, because a
browser's `WebTransport` can only *dial a URL* — it has no ICE agent and can't do
the coordinated hole-punch iroh's native stack does. Measured NAT distribution:

| Sender's network            | Prevalence                          | Direct WT? | Path        |
|-----------------------------|-------------------------------------|-----------|-------------|
| Public IP / full-cone       | your fleet + a minority of homes    | ✅ yes    | Type A      |
| Port-restricted cone        | **most home routers**               | ❌ no*    | Type B      |
| Symmetric (CGNAT / mobile)  | ~11% of users, up to ~40% on CGNAT  | ❌ no     | Type B      |

\* Port-restricted cone is punchable *with coordination*, but not by a browser — see
"WebRTC, later" below. Pure *address*-restricted NAT (where a sender-side "pre-open"
could help) is rare; the common restricted type is port-restricted.

**Implication:** Type A cleanly covers publicly-reachable senders (notably your own
fleet on `server.viroh.net`). The large home-NAT population needs Type B (the
customer relay). That's exactly the two-type split above.

Sources for the numbers: DCUtR/IPFS large-scale NAT-traversal study (~70% punch),
CGNAT deployment analysis, WebRTC NAT-traversal surveys (~11% symmetric). See the
conversation log; also RFC 3489 for the taxonomy.

## Certificates

### Type A — `serverCertificateHashes` (self-signed, pinned)

Browsers let a `WebTransport` client skip CA validation by pinning the server cert's
SHA-256. Constraints the browser enforces (verify against the current Chrome/W3C
spec before shipping):

- **ECDSA (P-256)** key.
- **Short validity** — on the order of **14 days** max. So the sender **generates
  and rotates** a fresh cert on a schedule and re-publishes its hash.
- **HTTP/3 only.**

The hash is `SHA-256(DER(cert))`. The sender prints/serves `{ url, certHashB64 }`;
the browser passes it as `serverCertificateHashes: [{ algorithm: "sha-256", value:
<32 bytes> }]`. **Trust tie-in:** publish the cert hash *signed by the sender's iroh
node key* so the browser is really pinning "the device whose key I trust," not just
"some cert" — this recovers the *dial-keys-not-IPs* property over a raw WT dial.

### Type B — real Let's Encrypt on the relay

The customer's `viroh-relay` has a DNS name and a normal LE cert (the box already has
`directory.viroh.net` + `server.viroh.net` certs as a template). No hash pinning, no
14-day rotation — ordinary HTTPS/H3. The iroh leg (device→relay) is separately E2E
via iroh identity.

## WebRTC, later (the port-restricted gap)

The one thing neither Type A nor Type B-over-a-single-relay gives you is *direct*
browser↔device through a **port-restricted** home NAT without a relay in the path.
Only **WebRTC data channels** can do that from a browser (the browser's ICE agent
punches). It's a heavier stack (the sender must speak ICE/DTLS/SCTP — e.g. `str0m`),
data rides SCTP not QUIC, and **symmetric NAT still falls back to a TURN relay**. So:

- We are **not** building WebRTC now.
- iroh's own roadmap names WebRTC data channels as its browser-P2P direction, so we
  may inherit browser punch-through from upstream rather than hand-rolling it.
- Until then, port-restricted/symmetric senders use Type B (customer relay), which is
  a fine answer and keeps the "no external service" property.

## Decode: `ImageDecoder`, not `VideoDecoder`

Our frames are standalone JPEGs (Motion-JPEG, intra-only). `VideoDecoder` has no
mjpeg codec, so the browser player uses **`ImageDecoder`** per frame → `createImageBitmap`
→ `<canvas>`. If we later switch the sender to H.264/AV1 intra frames we can move to
`VideoDecoder` for hardware decode; the transport (Type A / Type B) is unchanged.

## What's being built (this crate layout)

- **`viroh-wt` crate** (new workspace member; keeps `wtransport`'s dep tree out of the
  working iroh binaries):
  - `viroh-wt-sender` — Type A: WebTransport server + rotating ECDSA cert, serves the
    viroh wire protocol. Reuses `viroh::{write_meta, write_frame, video}`.
  - `viroh-relay` — Type B: terminates browser WebTransport (LE cert), dials the
    private sender over iroh, pumps frames. Reuses `viroh::{read_meta, read_frame}`.
- **`src/wt_player.html`** — browser player: `WebTransport` + `ImageDecoder` + canvas,
  auto-reconnect. Works for both Type A (pass `serverCertificateHashes`) and Type B
  (plain LE cert).
- The existing iroh sender/receiver/fleet and the HTTP-multipart player are **left
  untouched** as the universal fallback.

## Deployment notes

- `viroh-relay` needs an inbound **UDP** port open (HTTP/3 is UDP). On AWS the
  **security group must allow that UDP port** — the SG currently blocks 8443/443
  inbound, so WebTransport won't reach from the public internet until a UDP rule is
  added. Local/loopback testing works without it.
- `directory.viroh.net` (same box as `server.viroh.net`, LE cert present) is the
  natural home to run a reference `viroh-relay`.
- WebTransport requires a **secure context** in the browser (https or localhost); the
  player page must be served over TLS or from localhost.

## To verify before trusting this in production

- Exact `serverCertificateHashes` cert rules (validity cap, key type) on current Chrome.
- `wtransport` API surface for feeding a custom cert + reading its SHA-256, and for
  server-initiated unidirectional streams.
- That a browser `WebTransport` reader reassembles our `[u32 len][jpeg]` framing across
  stream chunk boundaries (the player must buffer, not assume one chunk == one frame).
- Cert-rotation cadence and how the browser is handed a fresh hash mid-session.
