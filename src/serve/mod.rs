//! `devsandbox serve`: the per-user host daemon
//! (docs/architecture/daemon/role.md). Unix-only for now; `main.rs` gates the
//! whole module.
//!
//! The socket and its permissions, the start lock, lazy start from clients,
//! version handoff and the idle exit; the bridges, with the outbox drain,
//! popups and control ops, and the startup autostart pass. The API
//! (docs/reference/api.md): `api` methods over the same wire,
//! `subscribe` notifications.

pub mod api;
pub mod attaches;
pub mod capacity;
pub mod client;
pub mod daemon;
pub mod endpoint;
mod endpoint_open;
mod events;
pub mod fleet;
pub mod forward_store;
pub mod forwards;
mod guard;
pub mod helper;
mod host;
pub mod host_logins;
pub mod idle;
pub mod install;
pub mod locked_file;
pub mod machines;
pub mod opens;
pub mod proto;
pub mod relay;
mod runtimes;
pub mod snapshots;
mod updates;
pub mod verbs;
pub mod verbs_client;
pub mod web;
#[cfg(test)]
pub(crate) mod dts;
