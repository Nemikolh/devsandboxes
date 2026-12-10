//! Fleet: machines as one pool of capacity (docs/architecture/daemon/fleet.md):
//! the peer link between two machines and what runs over it. Each module's
//! header states its own part; [`LINK`] is the fleet link's [`link::Spec`].
//!
//! The link's sentinel is `devsandbox-fleet 2` (2: a peer link proves both
//! keys after the `Hello`s, `proof`). An `API` stream carries no sentinel of
//! its own: its first byte is the daemon's. Both ends also serve `TRANSFER`
//! streams ([`transfer`], `link::Serves::transfers`). Its `Hello` hash is
//! this build ([`update::HELLO`]); a peer link's says its end's role and
//! control plane too (`update::hello_of`).

pub mod agent;
pub mod agent_routes;
pub mod code;
pub mod cred;
pub mod cred_call;
pub mod cred_state;
pub mod cred_sync;
pub mod dialer;
pub mod endpoint;
pub mod follow;
pub mod grants;
pub mod graph;
pub mod identity;
pub mod lent;
pub mod link;
pub mod member;
pub mod membership;
pub mod membership_api;
pub mod mesh;
pub mod packages;
pub mod place;
pub mod placed;
pub mod placements;
pub mod proof;
pub mod proposals;
pub mod reports;
pub mod route;
pub mod routes;
pub mod session;
pub mod pty;
pub mod pty_client;
pub mod transfer;
pub mod transport;
pub mod tunnel;
pub mod update;
pub mod wiring;

use crate::devsbd::proto::channel;

pub const LINK: link::Spec = link::Spec {
    name: "fleet link",
    serves: "API",
    sentinel: "devsandbox-fleet",
    sentinel_version: 2,
    channel: channel::API,
    hello: update::HELLO,
};
