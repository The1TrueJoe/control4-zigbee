# control4-zigbee

Run an **openHC** controller's EM357 radio as a **native Control4 Zigbee access
point**, with a toggle between **standard Zigbee** (ordinary Zigbee 3.0 / HA /
zigbee2mqtt) and **Control4 Zigbee** (join the Control4 mesh as an AP the Director
sees natively).

Designed to be pulled into [`openhc-control4`](../openhc-control4) as a component
(a git submodule, like `control4-lua-mqtt`), reusing openHC's existing `zigbee`
feature rather than duplicating it.

## Status

**Phase 1 (research) complete.** See [`PROTOCOL.md`](PROTOCOL.md) for the full
reverse-engineering of Control4's Zigbee server/AP system.

### Proven
- Control4 Zigbee = **one `zserver` driving N radios**; a **Zigbee AP** is the
  `/control4/bin/zap` daemon: it **listens on TCP 7910**, the Director's `zserver`
  dials it by IP, and it bridges a **protobuf RPC ⇄ EZSP** on a local EM357. The
  AP owns no mesh state and no secrets — the network key stays in the Director.
- The AP radio runs **EmberZNet 4.7.2 (EZSP v4, 115200 RTS/CTS)**; standard
  Zigbee needs **6.7.8 (EZSP v8, 57600 XON/XOFF)**. So the mode toggle is a
  **firmware swap**, and **openHC already performs that swap, proven on an EA1**
  (`packages/zigbee`: `zigbee --flash` / `--restore-stock`).

### Open (needs owner go-ahead + a free test box)
- Exact 7910 frame delimiting, the `ZserverParams` field numbers, the
  command-id↔EZSP map, and the SSCP connect handshake — all settle with one
  captured live `zserver⇄zap` session.
- **Legal sign-off before building the 7910 daemon** (interop RE of the owner's
  own hardware; details in `PROTOCOL.md §7`).

## Planned shape (Phase 2, scoped to the above)

One small daemon + a control surface, matching how openHC's `iod`/dashboard work:

- **Mode toggle** — `standard` vs `control4`. Drives the firmware swap (reusing
  openHC's flasher) and hands the radio to the right owner. Persisted. Low risk,
  proven feasible.
- **C4 AP daemon** — a `ZapServer` on 7910 that speaks the protobuf envelope and
  bridges to the 4.7.2 EM357. Built only after sign-off.
- **Control surface** — HTTP/MQTT, so the openHC dashboard / `openhc-control4` can
  read and set the mode. Interface defined before implementation.

## Hard rules

- One physical radio → **one mode at a time**.
- **Never** commit any Control4 or Silicon Labs binary or `.ebl` firmware. The
  4.7.2 image is taken at runtime from the box's own recovery partition, never
  shipped (openHC's existing pattern).
- Don't disrupt rig box EA3 `10.0.0.105` (mid-reflash elsewhere).
