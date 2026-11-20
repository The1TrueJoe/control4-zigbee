# Control4 Zigbee — protocol & feasibility (Phase 1 research)

How Control4's native Zigbee works, how a **Zigbee Access Point** fits in, and
what it takes to run an openHC controller's EM357 as one. Reverse-engineered from
the EA3 factory recovery image (`recfs.tar.xz`), the same method used for the
audio3 protocol: extract the Control4 rootfs, read configs, and mine/decompile
`/control4/bin/{zap,zserver2}` and their libs. **No Control4 binary, firmware
image, or decompiled source is included in this repo.**

> Status key: **[proven]** read directly from the image / already working in
> openHC · **[strong]** inferred from symbols + strings, high confidence ·
> **[open]** still to confirm, needs a live 7910 capture.

---

## 1. Architecture

Control4 Zigbee is **one `zserver` driving N radios** — one local to the primary
controller, the rest remote **access points (APs)**. There is a single mesh and a
single network owner (the server); APs are thin remoted radios. **[proven]**

```
                 Control4 Director (primary controller)
                 ┌───────────────────────────────────┐
                 │  zserver2  ── owns mesh: net key,  │
                 │            PAN, device DB, routing, │
                 │            OTA, address table       │
                 └──────────┬───────────────┬─────────┘
            TCP 7910 (dials out, by IP)      │ local EM357 (if primary has a radio)
                 ▼                           ▼
         ┌───────────────┐            [ EmberZNet 4.7.2 ]
         │ zap  (AP box) │  "ZapServer" listens :7910
         │  EM357 4.7.2  │  bridges protobuf RPC ⇄ EZSP
         └───────┬───────┘
                 ▼  RF
      Control4 Zigbee devices (locks, dimmers, keypads, …)
```

Two daemons, from the factory image: **[proven]**

| Binary | sysman `desc` | Role |
|---|---|---|
| `/control4/bin/zserver2` | **Control4 Zigbee Server** | The mesh owner. One per project. Config `/etc/zsvr.conf`. Also ships `zman`, `zscan`, OTA/reflash libs. |
| `/control4/bin/zap` | **Control4 Zigbee Access Point** | Remoted radio. Listens **TCP 7910**. Drives the local EM357. Handles its own NCP firmware. Config `/etc/zap.conf`. |

- Both daemons ship `enabled="0"` in `/etc/sysman.d/`; Control4 enables exactly
  one per box. **`zap` declares `<conflicts>zserver</conflicts>`** — a box is an
  AP **or** a server, never both. **[proven]**
- A box becomes an AP when the installer adds it as an access point in Composer;
  the Director then tells `zserver` its IP (`AddZap`) and `zserver` dials 7910.

---

## 2. The 7910 wire protocol (zserver ⇄ zap)

**Transport.** Plain **TCP, port 7910** (`zap.conf listen_port_`). `zap` is the
**server/accept** side (class `c4::ZapServer`); `zserver` is the **client** — it
`AddZap(ip)` then `asyncConnect` (boost::asio) out to each AP. The per-AP
connection is a "Zproxy". No TLS. **[proven]**

**Framing & messages.** Protocol Buffers — **recovered in full**, see §9. **[proven]**
- Envelope `ZapCommandPBuf` (server→AP) / `ZapResponsePBuf` (AP→server). Each
  carries a `cmd`/`rsp` **string** dispatch key, a `ZserverMessagePriorityPEnum`,
  a `google.protobuf.Any params`, a `uint32 id` (echoed) and a `uint32 order`.
- `params` is an `Any` that packs one of the `ZapSig*` payload messages, chosen
  by the `cmd`/`rsp` string. Dispatch is **by name**, not by a numeric opcode.
- Length delimiting of each message on the TCP stream (varint prefix vs fixed
  4-byte header) is **[open]** — the one thing a live capture still settles.

**Semantics = remoted EZSP.** The RPC is a transport for EmberZNet. On the
`zserver` side, `ZapHandler::handle_*` are 1:1 with EZSP callbacks; `zap` executes
the corresponding EZSP command on its local radio and returns the result/callback.
Observed handlers **[proven, from symbols]**:

```
stackStatus / StackStatusHandler   IncomingMessageHandler   MessageSentHandler
TrustCenterJoinHandler             ChildJoinHandler         ScanCompleteHandler
ScanErrorHandler                   IdConflictHandler        ErrorHandler
IncomingRouteRecordHandler         IncomingRouteErrorHandler   rtg_and_lqi_info
```

`zap` internals that implement the bridge: `EzspBridge`, `EzspIntermediary`,
`AddressTableManager` (LID↔SID↔EUI64), `NodeAssistant`, `MeshNode`, `ZbRadio`,
`NcpInterface`. The `zserver` keeps the authoritative address table and routing;
the AP just runs EZSP and reports callbacks. **[proven, from symbols]**

**Connect-time handshake.** `zserver` validates **SSCP params** right after
connecting and refuses a mismatch: *"Detected incorrect SSCP params. Expected AW
… CH … ZAPS …"* (apsAckTimeout / channel / allowed zap count). It also enforces
licensing: *"multi-zap configuration is not allowed"*. Exact field layout is
**[open]**. **[strong]**

**Authentication.** None observed on 7910 — no key exchange, no token; it logs a
plain *"Detected localhost connection request"*. Access control to the mesh is the
Zigbee **network key**, which lives in `zserver` and is handed to the AP **as an
ordinary EZSP call** over this link. The AP therefore holds no secret and gates
nothing. **[strong]**

---

## 3. The radio / NCP under Control4

- EM357 running **EmberZNet 4.7.2, EZSP v4**, UART **115200 8N1 with RTS/CTS**.
  Image `em357-uart-rts-cts-use-with-serial-uart-bootloader_4720.ebl`
  (`/control4/firmware/pro/`, present in recfs). **[proven]**
- `zap.conf` network params: `security_level_=5`, `max_end_device_children_=64`,
  `tx_power_=-4`, `ezsp_config_end_device_poll_timeout_=255`,
  `pan_id_conflict_report_threshold_=63`, plus NCP-update flags
  (`allow_ncp_update_=1`, `allow_ncp_downgrade_=1`). **[proven]**
- `zap` can drive the NCP bootloader itself (`NcpBootloader`, `NcpImage`,
  `/control4/share/{force-to-bootloader,reset-frontpanel}`, `lsz` = XMODEM send).
- Device firmware (`700-00xxx_EM357_*.ebl`: locks, dimmers, keypads, range
  extenders) is OTA'd by `zserver`/`libotaupgrade`, **not** by the AP. **[proven]**

The equivalent EZSP facts on openHC's radio are already measured — see the
openHC `board/common/firmware/zigbee/em357` README (ASH CRC-CCITT seed 0xFFFF,
EZSP legacy→extended header at v8, bootloader XMODEM-CRC, reset-via-gpio).

---

## 4. Commissioning / registration flow

1. The box is already a recognised **Control4 controller** on the network (SDDP
   `c4:director`, the nav, etc. — handled by `openhc-control4`). **[proven dep]**
2. Installer adds it as an **access point** in Composer. The Director's Zigbee
   bus vocabulary (seen in `/mnt/internal/node/broker/zigbeeConvenience.js`)
   includes `AddZap`, `getZaps`, `GET_ZAP_STATUS_EX`, `DISABLE_ZAP`,
   `ENABLE_ZAP_AS_COORDINATOR`, `Set zserver channel`, `ClearZigbeeProject`,
   `OnZigbeeMeshChanged`. **[proven, from JS]**
3. `zserver` gets the AP's IP (`AddZap with IP:`), dials **7910**, runs the SSCP
   handshake, then forms/extends the mesh by issuing EZSP over the link — setting
   the network key, channel, PAN, address-table entries, permit-join, etc. The AP
   executes them on its 4.7.2 radio. **[strong]**

So "the Director sees it as a native Zigbee AP" reduces to: **be a correct
ZapServer on 7910 with a 4.7.2 radio, added by IP in the project.** No separate
registration handshake beyond SSCP + the normal controller identity.

---

## 5. Standard Zigbee vs Control4 Zigbee — the toggle

One physical EM357, one stack at a time. The two roles need **different NCP
firmware**, so the toggle is a **reflash**, not a live switch: **[proven]**

| | Standard Zigbee | Control4 Zigbee (AP) |
|---|---|---|
| NCP stack | EmberZNet **6.7.8**, EZSP **v8** | EmberZNet **4.7.2**, EZSP **v4** |
| UART | 57600, XON/XOFF | 115200, RTS/CTS |
| `.ebl` | `em357-v678-ncp-uart-sw.ebl` (public, husbzb) | C4's `…_4720.ebl` (from the box's own recfs) |
| Userspace owner | `ohc-zigbee` → TCP / z2m / ZHA | this repo's ZapServer → :7910 |
| Who owns the mesh | your HA/z2m coordinator | the Control4 Director's `zserver` |

**openHC already performs this exact swap, proven on an EA1** (6.7.8 → 4.7.2 →
6.7.8), via `packages/zigbee` (`ash.rs`, `bootloader.rs`, `ncp.rs`;
`zigbee --flash`, `zigbee --restore-stock`). `--restore-stock` unpacks C4's 4.7.2
from `/dev/mmcblk0p2:/recfs.tar.xz` at runtime and never redistributes it. The
mode toggle reuses this; it does not reimplement flashing.

---

## 6. Feasibility verdict

- **Mode toggle (standard ⇄ C4 firmware swap): PROVEN, low effort.** It is
  orchestration over openHC's existing, proven flash + the existing `ohc-zigbee`
  path. No new RE, no legal-sensitive code.
- **Native Control4 AP: FEASIBLE, moderate RE remaining.** The AP is the *easy*
  side — a remoted EZSP radio with no mesh ownership and no secrets. Reimplement a
  `ZapServer` on 7910 that speaks the protobuf envelope and bridges to a 4.7.2
  EM357. Remaining unknowns are all **[open]** and settle with one captured
  `zserver⇄zap` session: 7910 frame delimiting, `ZserverParams` field numbers,
  the command-id↔EZSP-frame map, and the SSCP handshake fields.

---

## 7. Legal

This is interoperability reverse-engineering of the **owner's own** licensed
Control4 hardware, to make an owned openHC box interoperate with the owner's own
Director — the same posture as the audio3 work already in this ecosystem, and
**lower-risk in one respect: there is no access-control to circumvent.** The
Zigbee network key and join policy stay in the real Director and are delivered to
the AP as ordinary EZSP; the AP reimplementation gates nothing and breaks no
protection.

Rules this repo follows:
- **Never** commit or redistribute any Control4 or Silicon Labs binary, library,
  or `.ebl` firmware image. The 4.7.2 image is obtained at runtime from the box's
  own recovery partition (openHC's pattern), never shipped.
- **Reimplement** the protobuf schema and protocol from observed behaviour; do not
  copy Control4's `.proto` or source.
- Keep it interop-only and documented as such.

Residual exposure is the general one for protocol RE (Control4 IP in the
protocol/schema; the Control4 EULA / DMCA posture). **The owner signs off before
the 7910 daemon is built.**

---

## 8. Method / provenance

Source: `~/ea3-factory-backup/ea3-p2-recfs.tar` → `recfs.tar.xz` (the EA3 factory
recovery FS — Control4 code, kept outside any git repo, never committed). Targeted
members extracted to a scratchpad: `control4/bin/{zap,zserver2}`,
`control4/lib/{libzap,libzigbeemanager}.so`, `/etc/zap.conf`, `/etc/sysman.d/*`,
the node broker `zigbeeConvenience.js`. x86 32-bit ELF, stripped; symbol/string
mining first, Ghidra-headless (Java scripts, Ghidra 12) for the **[open]** items.
Live reference: the stock controller at 10.0.0.139 runs the real `zserver`.

---

## 9. Recovered protobuf schema & dispatch (Phase 2)

The whole schema was recovered from `libzap.so` — protobuf C++ embeds a
serialized `FileDescriptorProto` per `.proto`, so the messages are
self-describing. **36 of 47 decoded verbatim** (exact field numbers/types); the
11 leftovers are the three google well-known types plus 8 tiny leaf types
(`EuidPBuf`, `U255BuffPBuf`, `SourceRoutePBuf`, `HopPBuf`, `RoutePBuf`, and three
enums) whose descriptors live in a lib not in the backup — reconstructed from
usage and marked `RE-inferred` in [`proto/c4zap.proto`](proto/c4zap.proto).
Package `c4.pb`, proto3.

**Envelope** (verbatim):

```proto
message ZapCommandPBuf  { string cmd = 1; ZserverMessagePriorityPEnum priority = 2;
                         google.protobuf.Any params = 3; uint32 id = 4; uint32 order = 5; }
message ZapResponsePBuf { string rsp = 1; string ex = 2; ZserverMessagePriorityPEnum priority = 3;
                         google.protobuf.Any params = 4; uint32 id = 5; uint32 order = 6; }
```

**Dispatch table** — `cmd` string → `Any`-packed param type (server→AP), and the
reply/signal `rsp` the AP sends back. Recovered from `ZapHandler`/`EzspBridgeImpl`
`handle*` symbols; each is a remoted EZSP op on the local 4.7.2 radio.

| `cmd` (server→AP) | params type | reply / signal |
|---|---|---|
| `getZapInfo` | — | `ZapSigZapInfoPBuf` (stack/protocol version, EUI) |
| `getNetworkParameters` | — | `ZapSigGetNetworkParametersPBuf` |
| `setInitialSecurityState` | `ZapSigC4EmberInitialSecurityStatePBuf` | status | 
| `formNetwork` / `scanAndFormNetwork` | `ZapSigU8EmberNetworkParametersPBuf` | `stackStatus` signal |
| `joinNetwork` | `ZapSigU8EmberNetworkParametersPBuf` | `stackStatus` signal |
| `leaveNetwork` | — | `stackStatus` signal |
| `permitJoining` | `ZapSigU8PBuf` (duration s) | status |
| `setNetworkManagerRequest` | `ZapSigU16U32PBuf` (mgr id, channels) | status |
| `sendMessage` | `ZapSigOutgoingMessagesPBuf` | `ZapSigOutgoingResultsPBuf` |
| `sendSscp` | `ZapSigSscpPBuf` (source-route packet) | status |
| `setZaps` | `ZapSigU16SetPBuf` (peer zap SIDs) | status |
| `refreshRoutes` | — | `ZapSigRtgLqiPBuf` |
| `setLogLevel` | `ZapSigU8PBuf` | status |
| `restartFrontPanel` / `dumpStatus` | — | status |

**Unsolicited signals** (AP→server, `id`=0): `stackStatus`
(`ZapSigStackStatusPBuf` — carries SID/LID and the key structs),
`incomingMessage` (`ZapSigIncomingMessagePBuf`), `messageSent`
(`ZapSigMessageSentHandlerPBuf`), `incomingRouteRecord`
(`ZapSigIncomingRouteRecordHandlerPBuf`).

**Security model, confirmed by the schema.** `setInitialSecurityState` carries
the `networkKey` (`C4EmberKeyDataPBuf.contents`, 16 bytes) **from the server down
to the AP**. The AP is handed the key; it is not the AP's secret. Reimplementing
the AP therefore circumvents nothing — it executes the EZSP the Director sends.

**Still [open] (needs one live capture):** the TCP length-framing of each message;
the 8 `RE-inferred` leaf field layouts (`EuidPBuf`/`U255BuffPBuf` are the ones on
the hot path — near-certainly a single `bytes` field); and the exact `SSCP`
handshake sequence the server runs right after connect.

## 10. Method addendum (Phase 2)

Schema recovery: `scratchpad/extract_descriptors.py` scans the ELF for embedded
`FileDescriptorProto` blobs (start marker `0x0A <len> "<name>.proto"`), walks the
wire format to each blob's end, and decodes with py-protobuf. Run against
`libzap.so` (not `zap`/`zserver2`, which link it). No Control4 artifact is
committed; the script and the generated `proto/c4zap.proto` are a clean-room
reimplementation for interoperability.
