//! `devsandbox serve-web`: the web dashboard's own small HTTP and WebSocket
//! server (docs/architecture/web/server.md), a client of the daemon.
//!
//! - [`http`]: the accept loop (a thread per connection, capped, timed
//!   out), a [`http::Request`] read with the broker's strict head parser
//!   (`broker::head`), one [`http::Response`] per connection, and
//!   Server-Sent Events ([`http::EventStream`]).
//! - [`ws`]: a connection switched to WebSocket (RFC 6455, server side), to
//!   read from one thread while another writes.
//! - [`serve`]: the subcommand; [`app`]: its routes and the door, with
//!   [`security`], [`devices`] and [`network`]; [`assets`]: the page
//!   `build.rs` embeds; [`daemon`]: the daemon calls behind a trait;
//!   [`tailnet`]: the Tailscale sidecar's preamble and status lines.
//! - [`state`]: what the page shows, from [`watcher`] (roots and
//!   instances), [`jobs`] (verbs started from the page) and [`sessions`]
//!   (helper sessions), read with [`status`]; [`events`]: its stream.
//! - [`terminal`]: `devsandbox exec` on a PTY behind a page's WebSocket.
//!
//! No framework: the tree has none, the broker parses heads as strictly as
//! a network-facing server needs, and the daemon serves on blocking threads.

pub mod app;
pub mod assets;
pub mod daemon;
pub mod devices;
pub mod events;
#[cfg(test)]
mod fake;
pub mod http;
pub mod jobs;
pub mod network;
pub mod security;
pub mod serve;
pub mod sessions;
pub mod state;
pub mod status;
#[allow(dead_code, reason = "not called until serve-web runs the Tailscale sidecar")]
pub mod tailnet;
pub mod terminal;
pub mod watcher;
pub mod ws;
