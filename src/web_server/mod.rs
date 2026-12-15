//! The web dashboard's own small HTTP and WebSocket server, what
//! `devsandbox serve-web` answers browsers with
//! (docs/architecture/web/server.md).
//!
//! - [`http`]: the accept loop (a thread per connection, capped, timed
//!   out), a [`http::Request`] read with the broker's strict head parser
//!   (`broker::head`), one [`http::Response`] per connection, and
//!   Server-Sent Events ([`http::EventStream`]).
//! - [`ws`]: a connection switched to WebSocket (RFC 6455, server side), to
//!   read from one thread while another writes.
//!
//! No framework: the tree has none, the broker already parses heads as
//! strictly as a network-facing server needs, and blocking threads are
//! how the rest of the daemon serves.

#![cfg_attr(not(test), allow(dead_code, reason = "served by serve-web from the next sub-step"))]

pub mod http;
pub mod ws;
