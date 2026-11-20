# control4-zigbee

Run an **openHC** controller's EM357 radio as a **native Control4 Zigbee access
point**, with a toggle between **standard Zigbee** (ordinary Zigbee 3.0 / HA /
zigbee2mqtt) and **Control4 Zigbee** (join the Control4 mesh as an AP the Director
sees natively).

Built to be pulled into [`openhc-control4`](../openhc-control4) as a component
(a git submodule, like `control4-lua-mqtt`), reusing openHC's existing `zigbee`
feature rather than duplicating the NCP flashing.

The reverse-engineering and feasibility/legal verdict are in
[`PROTOCOL.md`](PROTOCOL.md); the wire schema is [`proto/c4zap.proto`](proto/c4zap.proto).

## How it works

A Control4 Zigbee **access point** is the `zap` daemon: it listens on **TCP
7910**, the Director's `zserver` dials in by IP, and it bridges a **protobuf RPC
⇄ EZSP** on a local EM357 running **EmberZNet 4.7.2 (EZSP v4)**. The network key
and mesh ownership stay in the Director. `c4zap` reimplements that AP side.

Because standard Zigbee needs a *different* NCP stack (6.7.8 / EZSP v8), the
mode **toggle is a firmware swap** — which openHC's `ohc-zigbee` tool already
performs (proven on an EA1). `c4zap` drives that tool; it does not reflash itself.

```
 Director (zserver, 10.0.0.139) --TCP 7910--> c4zapd (openHC box) --ASH/EZSPv4--> EM357 (4.7.2)
                                                   │
                                   HTTP /api/zigbee + MQTT <base>/…/zigbee  (dashboard / openhc-control4)
```

## Layout

| Path | What |
|---|---|
| `src/pb.rs` | minimal protobuf wire codec (no prost/protoc dep) |
| `src/wire.rs` | ZapCommand/ZapResponse + Any envelope, 7910 framing, typed hot-path messages |
| `src/ezsp.rs` | ASH framing + EZSP v4 frames + the `Ncp` trait (+ `MockNcp`) |
| `src/bridge.rs` | `cmd` → EZSP dispatch (getZapInfo, getNetworkParameters, form/join, security, permitJoining) |
| `src/mode.rs` | standard⇄control4 toggle (firmware swap via a `Flasher` trait) + persistence |
| `src/daemon/` | the runnable `c4zapd`: serial NCP, the 7910 ZapServer, HTTP+MQTT control surface |
| `src/bin/em357flash.rs` | recovery tool: provision an EM357 stuck on Control4 mfgtest firmware (see below) |

The protocol/EZSP/bridge/mode **core is dependency-free and unit-tested without
hardware** (`cargo test --no-default-features --lib`). The daemon's deps
(`serialport`, `rumqttc`, `tiny_http`) are behind the default `daemon` feature
and match openHC's iod stack.

## Build & test

```sh
cargo test                       # full suite (23 tests)
cargo test --no-default-features --lib   # core only, no heavy deps
cargo build --release            # the c4zapd binary
```

On an openHC box it builds through `packages/build.sh` like the other crates
once this repo is vendored into openhc-control4.

## Configure (board.env)

| var | default | meaning |
|---|---|---|
| `OHC_ZIGBEE_TTY` | — | the EM357 serial port (EA: `/dev/ttyUSB0`) |
| `OHC_ZIGBEE_C4_BAUD` | `115200` | C4 4.7.2 runs at 115200 RTS/CTS |
| `OHC_C4ZIGBEE_AP_BIND` | `0.0.0.0:7910` | where the Director connects |
| `OHC_C4ZIGBEE_HTTP` | `127.0.0.1:7920` | control HTTP |
| `OHC_MQTT_HOST/PORT/BASE` | `127.0.0.1:1883`, `openhc/<id>` | control MQTT. `<id>` is derived like iod: `<hostname>-<MAC>` (MAC of `OHC_ID_IFACE`, default eth0, upper-cased, no colons — e.g. `openea3-000FFF1F3565`), so c4zapd and iod share a topic root. Override with `OHC_MQTT_BASE`. |
| `OHC_C4ZIGBEE_STATE` | `/data/ohc/c4zigbee.mode` | persisted mode |
| `OHC_ZIGBEE_TOOL` | `ohc-zigbee` | the openHC NCP flash tool to drive |

Control surface:

```sh
curl 127.0.0.1:7920/api/zigbee                      # {mode, ncp_stack, enabled, coordinator, owner, identified, ap:{…}}
curl -XPOST 127.0.0.1:7920/api/zigbee/mode -d control4   # swap firmware + persist
mosquitto_pub -t 'openhc/<host>/cmd/zigbee/mode' -m standard
# zap bridge (openhc-control4 driver drives these; retained state is read back for GET_ZAP_INFO/GET_IS_IDENTIFIED):
mosquitto_pub -t 'openhc/<host>/cmd/zigbee' -m '{"op":"enable","coordinator":0,"owner":15}'
```

`<base>/state/zigbee` is retained and carries `{enabled, coordinator, owner,
identified, …}`; `identified` is true iff the EM357 NCP is up. The driver bridge
contract (ops `enable`/`disable`/`zserver`/`channel`) is in `src/daemon/control.rs`.

## Provisioning an EM357 stuck on mfgtest firmware (`em357flash`)

Some EA units ship with the EM357 on Control4's **manufacturing-test firmware**
("Control4 MFG UUT Radio", part 920-00017) — it is **not** a Zigbee NCP, so
nothing (openHC's bring-up, `restore-stock`, `--flash`, or c4zapd) can get an EZSP
response, and it survives reboots and power-cycles (the reset line is a fixed
kernel GPIO hog). The mfgtest shell (115200 baud) has a `bootloader` command that
drops the part into its serial bootloader; openHC's tool can't use that path
because it reaches the bootloader only via an EZSP `launchStandaloneBootloader`
(which needs a live app). `em357flash` drives the mfgtest → bootloader → XMODEM
path to load a real NCP:

```sh
# on the box, with the radio idle (S91ohczigbee stopped):
em357flash /dev/ttyUSB0 /usr/share/ohc/zigbee/em357-ncp.ebl   # -> EmberZNet 6.7.8
```

Once any real NCP is on the radio, openHC's `zigbee --flash` / `--restore-stock`
work normally (to source `OHC_ZIGBEE_STOCK_ARCHIVE`, use `set -a; . /opt/ohc/board.env; set +a`).
`em357flash` ships no firmware image — point it at openHC's 6.7.8 `.ebl` or
Control4's own, extracted at runtime.

## On-rig test procedure

Rig: Director/`zserver` at **10.0.0.139**; EM357 on the openHC EA3 at
**10.0.0.105** (`/dev/ttyUSB0`). **Do not touch 10.0.0.105 while it is
mid-reflash** — coordinate before using it (or use another box with a free EM357).

1. Deploy `c4zapd` to the box; set `OHC_ZIGBEE_TTY=/dev/ttyUSB0` in board.env.
2. `/etc/init.d/S91ohczigbee stop` (free the port from ohc-zigbee/z2m).
3. `curl -XPOST 127.0.0.1:7920/api/zigbee/mode -d control4` — this restores
   Control4's stock 4.7.2 image (via `ohc-zigbee --restore-stock`) and persists
   the mode. Confirm `GET /api/zigbee` shows `"ncp_stack":"4.7.2…"`.
4. Start `c4zapd`; it opens the NCP and listens on :7910.
5. In Composer, add the openHC box as a **Zigbee access point** (by its IP) and
   let the Director connect. Watch for `zserver connected from 10.0.0.139` and
   `director_connected:true`.
6. Join a real Control4 Zigbee device and confirm it meshes through the box.

**Capture while testing** (`tcpdump -i any -w zap.pcap port 7910`) to confirm the
remaining open items (below) against live bytes.

## Status

**Proven / done**
- Full AP↔zserver protocol recovered: TCP 7910, protobuf envelope + dispatch
  table + signals, security model. See `PROTOCOL.md` §9.
- Dependency-free protocol/EZSP/bridge/mode core, 23 tests green.
- Mode toggle = firmware swap, driven through openHC's proven flasher; persisted.
- Runnable `c4zapd`: 7910 ZapServer bridge + HTTP/MQTT control surface.
- **On-rig (EA3 10.0.0.105, 2026-11-20):** the radio was on Control4 mfgtest
  firmware; `em357flash` provisioned it (→ 6.7.8), then `restore-stock` put
  Control4's **4.7.2 (EZSP v4, 115200)** on it. `c4zapd` then **opened the live NCP
  (ASH RST→RSTACK on real hardware) and listens on :7910**; `/api/zigbee` reports it.
  Proven end-to-end up to the Director connecting.

**Open — needs the Director (add the box as a Zigbee AP in Composer)**
- The live `zserver`→`zap` session on 7910, which then settles: the length-framing
  (assumed 4-byte BE prefix; isolated in `wire::read_frame`), the 8 `RE-inferred`
  leaf field layouts (`EuidPBuf`/`U255BuffPBuf`), the SSCP connect handshake, and
  the EZSP↔protobuf marshalling for device traffic (`sendMessage`/`incomingMessage`).
- `ncp_serial` ASH session hardening (retransmit/recovery) under real traffic.

## Hard rules

- One physical radio → **one mode at a time**.
- **Never** commit any Control4 or Silicon Labs binary or `.ebl` firmware. The
  4.7.2 image is taken at runtime from the box's own recovery partition (openHC's
  existing pattern), never shipped.
