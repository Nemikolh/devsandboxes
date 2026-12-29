//! What the page shows, put together: the [`Watcher`]'s roots and
//! instances and its daemon connection, the [`Jobs`], the [`Sessions`],
//! and the [`Hub`] they all publish their changes to. [`Dashboard::state`]
//! is the page's `State` (`web/shared/wire.ts`): `{daemon: {connected,
//! error}, roots, instances, jobs, sessions, hostTerminals}`, as one device
//! may see it: what runs on this host only with its host terminals on.

use std::sync::Arc;

use serde_json::{Map, Value, json};

use super::daemon::Daemon;
use super::devices::{Devices, Known};
use super::events::Hub;
use super::jobs::Jobs;
use super::sessions::Sessions;
use super::watcher::Watcher;
use crate::host_terminals::Caller;

pub struct Dashboard {
    pub hub: Arc<Hub>,
    pub watcher: Arc<Watcher>,
    pub jobs: Arc<Jobs>,
    pub sessions: Arc<Sessions>,
}

impl Dashboard {
    pub fn new(daemon: Arc<dyn Daemon>, devices: Devices, env: Map<String, Value>) -> Dashboard {
        let hub = Arc::new(Hub::default());
        let watcher = Arc::new(Watcher::new(daemon.clone(), devices, hub.clone()));
        let jobs = Arc::new(Jobs::new(daemon.clone(), env, hub.clone()));
        let rows = watcher.clone();
        let sessions = Arc::new(Sessions::new(daemon, Arc::new(move || rows.view().instances), hub.clone()));
        Dashboard { hub, watcher, jobs, sessions }
    }

    pub fn start(&self) {
        self.watcher.start();
        self.sessions.start();
    }

    pub fn instance(&self, name: &str) -> Option<Value> {
        self.watcher.view().instances.into_iter().find(|row| row["name"] == name)
    }

    pub fn state(&self, device: &Known) -> Value {
        let view = self.watcher.view();
        let shown = self.sessions.view();
        let mut sessions = shown.in_containers;
        if device.host_terminals {
            sessions.extend(shown.on_host);
        }
        json!({
            "daemon": self.watcher.daemon(),
            "roots": view.roots,
            "instances": view.instances,
            "jobs": self.jobs.list(),
            "sessions": sessions,
            "hostTerminals": { "allowed": device.host_terminals, "command": Caller::Device(&device.id).command() },
        })
    }
}
