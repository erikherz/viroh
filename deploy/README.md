# Deploying viroh on server.viroh.net

These are the units/configs used to run viroh on the production host
(`server.viroh.net`, Ubuntu, 1 vCPU / 2 GB — add swap before building).

## 0. Build

```sh
git clone https://github.com/erikherz/viroh.git ~/viroh
cd ~/viroh
# 1 vCPU / 2 GB: cap parallelism so the linker doesn't OOM
CARGO_BUILD_JOBS=1 cargo build --release \
  --bin viroh-sender --bin viroh-receiver --bin viroh-fleet
# WebTransport browser playback (sender + self-hosted relay), separate crate:
CARGO_BUILD_JOBS=1 cargo build --release -p viroh-wt
```

## 1. Fleet manager (web UI + API)

Serves HTTPS with the existing Let's Encrypt cert and requires a bearer token.

```sh
sudo cp deploy/viroh-fleet.service /etc/systemd/system/
# set a real token:
sudo sed -i "s/CHANGE_ME/$(openssl rand -hex 16)/" /etc/systemd/system/viroh-fleet.service
sudo systemctl daemon-reload
sudo systemctl enable --now viroh-fleet
sudo systemctl status viroh-fleet --no-pager
```

Open `https://server.viroh.net:8443`, paste the token into the field, and launch
agents. Find the token again with:
`grep VIROH_FLEET_TOKEN /etc/systemd/system/viroh-fleet.service`.

Open the firewall/security-group for **TCP 8443**.

## 2. Self-hosted relay (optional)

Lets your nodes hole-punch / relay through your own server instead of number 0's.
No DNS delegation required — clients just need the relay URL.

```sh
sudo cargo install iroh-relay --features server   # or build from source
sudo cp deploy/iroh-relay.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now iroh-relay
```

Config: `deploy/iroh-relay.config.toml` (binds `:443` HTTPS with the Let's Encrypt
cert, `:80` for plain HTTP services). Open **TCP/UDP 443** and **TCP 80** (443 is
already open).

Clients use it with the `--relay-url` flag (implemented on all three binaries):

```sh
viroh-sender   --relay-url https://server.viroh.net --name studio-A
viroh-receiver --relay-url https://server.viroh.net <node-id>
viroh-fleet    --relay-url https://server.viroh.net   # forwarded to every agent
```

## 2b. WebTransport browser playback (`viroh-wt`)

Lets browsers watch senders over WebTransport with **no third-party service in the
video path**. See [`../docs/browser-transport.md`](../docs/browser-transport.md).

**Self-hosted relay for NAT'd senders** (Type B) — runs on `directory.viroh.net`
(its Let's Encrypt cert is already on the box):

```sh
sudo cp deploy/viroh-relay.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now viroh-relay
sudo systemctl status viroh-relay --no-pager
```

Browsers watch a sender at `https://directory.viroh.net:4433/watch/<node-id>`.

**Public-IP direct sender** (Type A) — no relay at all:

```sh
target/release/viroh-sender --wt --wt-port 4433 --san server.viroh.net
# prints url + certhash; open the fleet-hosted player:
#   https://server.viroh.net:8443/wt?url=https://server.viroh.net:4433&hash=<certhash>
```

> ⚠️ **WebTransport is HTTP/3 = UDP.** Open inbound **UDP/4433** in the AWS security
> group. Until that UDP rule exists, the browser cannot reach the sender/relay from
> the public internet (loopback/local testing still works). This is the same class
> of SG change noted for the fleet's TCP 8443.

## 3. Self-hosted DNS directory (optional, needs registrar changes)

The pkarr/DNS discovery directory (`iroh-dns-server`) is what maps an EndpointId
to its addresses so peers can dial by id alone.

```sh
cargo install iroh-dns-server
iroh-dns-server --help     # configure HTTP(S) + DNS ports and the served zone
```

**Important:** a discovery directory is an *authoritative DNS server* for a zone,
so it only works once you delegate a subdomain to this host at your DNS registrar
(an `NS` record pointing the iroh zone at `server.viroh.net`, plus the matching
`A`/`glue`). Until that delegation exists, keep using the `N0` discovery defaults;
the relay in step 2 works without it.
