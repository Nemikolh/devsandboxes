//! `devsandbox serve-web`: the web dashboard's own small HTTP and WebSocket
//! server (docs/architecture/web/server.md), a client of the daemon.
//!
//! - [`http`]: the accept loop (a thread per connection, capped, timed
//!   out), a [`http::Request`] read with the broker's strict head parser
//!   (`broker::head`), one [`http::Response`] per connection, and
//!   Server-Sent Events ([`http::EventStream`]).
//! - [`ws`]: a connection switched to WebSocket (RFC 6455, server side), to
//!   read from one thread while another writes.
//! - [`serve`]: the subcommand; [`app`]: its routes, the door the Node
//!   server's (`web/server/`) ported, with [`security`], [`devices`] and
//!   [`network`]; [`assets`]: the page `build.rs` embeds; [`daemon`]: the
//!   daemon calls behind a trait.
//!
//! No framework: the tree has none, the broker already parses heads as
//! strictly as a network-facing server needs, and blocking threads are
//! how the rest of the daemon serves.

#![cfg_attr(not(test), allow(dead_code, reason = "event streams, WebSockets and stream tracking serve routes from the next sub-steps"))]

pub mod app;
pub mod assets;
pub mod daemon;
pub mod devices;
pub mod http;
pub mod network;
pub mod security;
pub mod serve;
pub mod ws;
