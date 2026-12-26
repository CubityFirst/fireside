//! How both ends of a Fireside connection send over QUIC, so voice isn't held up.
//!
//! Voice shares its connection with everything else and goes in datagrams. Two things made it
//! late with quinn's defaults:
//!
//! - **The congestion window.** Every loss shrinks it, and it only grows while there's more to
//!   send than it allows. Voice alone rarely is, so a little random loss left it too small for
//!   good. [`congestion`] keeps it from falling below what voice needs.
//! - **The datagram buffer.** It's bounded only by size (1 MiB), which is many seconds of voice.
//!   [`VoiceLink`] drops voice that has waited too long to be played.
//!
//! It also has the connection notice within a second or so that the network is back after dropping
//! out, rather than after as long again (see `nudge.rs`).
//!
//! `cargo run -p fireside-net --example voice_link` compares this with quinn's defaults over
//! simulated links.

pub mod congestion;
mod nudge;
mod voice;

use std::sync::Arc;
use std::time::Duration;

pub use voice::VoiceLink;

/// The QUIC transport settings both the app and the server use.
pub fn transport() -> quinn::TransportConfig {
    let mut transport = quinn::TransportConfig::default();
    transport
        .keep_alive_interval(Some(Duration::from_secs(10)))
        .max_idle_timeout(Some(quinn::VarInt::from_u32(30_000).into()))
        .congestion_controller_factory(Arc::new(congestion::VoiceFloorConfig));
    transport
}
