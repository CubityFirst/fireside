//! The optional browser side, turned on with `[web] enabled = true` in config.toml:
//!
//! - [`site`]: a plain-HTTP site serving the browser client (or a status page), meant to sit
//!   behind an HTTPS proxy such as a Cloudflare tunnel.
//! - [`transport`]: WebTransport sessions on the server's UDP port, next to native QUIC.
//! - [`certs`]: the short-lived certificates browsers check WebTransport against by hash.
//! - [`install`]: swapping in a new build of the browser client when the server updates itself.

pub mod certs;
pub mod install;
pub mod site;
pub mod transport;
