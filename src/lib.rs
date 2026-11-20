//! c4zap — run an openHC EM357 as a native Control4 Zigbee access point, and
//! toggle the one radio between standard Zigbee and the Control4 AP role.
//!
//! The protocol + EZSP + bridge + mode core here is std-only and unit-tested
//! without hardware. The runnable daemon (serial NCP, the 7910 server, the
//! HTTP/MQTT control surface) is under the `daemon` feature in the binary.
//!
//! See PROTOCOL.md for the reverse-engineered wire format this implements.

pub mod bridge;
pub mod ezsp;
pub mod mode;
pub mod pb;
pub mod wire;
