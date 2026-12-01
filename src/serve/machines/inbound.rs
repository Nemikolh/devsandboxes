//! Inbound neighbors (docs/architecture/daemon/machines.md, *Inbound
//! neighbors*): the machines whose link to this host is up, dialed from
//! their end, as their `fleet-link --peer <dialer>` here announces them
//! (`links.inbound`). Memory only, never in `machines.toml`: a neighbor
//! lasts while the connection that announced it does ([`Guard`]). The
//! newest announce of a name wins, as the link's sockets do: an older
//! connection's close doesn't take a newer one's neighbor away.
//!
//! The service holds a link to each while it's up, told by the
//! [`Neighbors::on_change`] hook, which never runs under the lock. A name
//! is either a registry entry or an inbound neighbor, never both:
//! `links.inbound` refuses an entry's name, `machines.add` a neighbor's.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::serve::api::ApiError;
use crate::serve::fleet::update::Behind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Neighbor {
    pub name: String,
    pub version: String,
    pub control_plane: bool,
    pub behind: Behind,
    seq: u64,
}

pub type OnChange = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub struct Neighbors {
    live: Mutex<BTreeMap<String, Neighbor>>,
    seq: AtomicU64,
    on_change: Mutex<Option<OnChange>>,
}

impl std::fmt::Debug for Neighbors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Neighbors").field("live", &self.live).finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct Guard {
    neighbors: Arc<Neighbors>,
    name: String,
    seq: u64,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let removed = {
            let mut live = self.neighbors.live.lock().unwrap();
            live.get(&self.name).is_some_and(|n| n.seq == self.seq) && live.remove(&self.name).is_some()
        };
        if removed {
            self.neighbors.changed();
        }
    }
}

impl Neighbors {
    pub fn announce(self: &Arc<Self>, name: &str, version: &str, control_plane: bool, behind: Behind) -> Guard {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let neighbor = Neighbor { name: name.into(), version: version.into(), control_plane, behind, seq };
        self.live.lock().unwrap().insert(name.into(), neighbor);
        self.changed();
        Guard { neighbors: Arc::clone(self), name: name.into(), seq }
    }

    pub fn on_change(&self, f: OnChange) {
        *self.on_change.lock().unwrap() = Some(f);
    }

    fn changed(&self) {
        let hook = self.on_change.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub fn contains(&self, name: &str) -> bool {
        self.live.lock().unwrap().contains_key(name)
    }

    pub fn behind(&self, name: &str) -> Behind {
        self.live.lock().unwrap().get(name).map(|n| n.behind.clone()).unwrap_or_default()
    }

    pub fn list(&self) -> Vec<Neighbor> {
        self.live.lock().unwrap().values().cloned().collect()
    }
}

pub fn taken(name: &str) -> ApiError {
    ApiError::denied(format!(
        "`{name}` is linked to this host from its end (an inbound neighbor): a machine here needs another name"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_neighbor_lasts_while_its_newest_announce_is_held() {
        let n = Arc::new(Neighbors::default());
        let old = n.announce("lap", "0.7.0 a dev linux/x86_64 member", false, Behind::default());
        assert!(n.contains("lap"));
        let behind = Behind { here: None, peer: Some("dev build: not taken".into()) };
        let new = n.announce("lap", "0.7.0 b dev linux/x86_64 control_plane", true, behind.clone());
        drop(old);
        let listed = n.list();
        assert!(n.contains("lap"), "the old announce's close doesn't take the newer one's neighbor");
        assert_eq!((listed.len(), listed[0].control_plane), (1, true));
        assert_eq!(listed[0].version, "0.7.0 b dev linux/x86_64 control_plane");
        assert_eq!((n.behind("lap"), n.behind("gone")), (behind, Behind::default()));
        let other = n.announce("srv", "v", false, Behind::default());
        assert_eq!(n.list().iter().map(|n| n.name.as_str()).collect::<Vec<_>>(), ["lap", "srv"]);
        drop(new);
        assert!(!n.contains("lap"));
        drop(other);
        assert!(n.list().is_empty());
        assert_eq!(taken("lap").code, "denied");
    }

    #[test]
    fn the_hook_runs_outside_the_lock_after_each_real_change() {
        let n = Arc::new(Neighbors::default());
        let seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
        let (weak, log) = (Arc::downgrade(&n), Arc::clone(&seen));
        n.on_change(Arc::new(move || {
            let now = weak.upgrade().map(|n| n.list().into_iter().map(|n| n.name).collect()).unwrap_or_default();
            log.lock().unwrap().push(now);
        }));
        let lap = n.announce("lap", "v", false, Behind::default());
        let old = n.announce("srv", "v", false, Behind::default());
        let new = n.announce("srv", "v", false, Behind::default());
        drop(old);
        drop((lap, new));
        let seen = seen.lock().unwrap().clone();
        let want: Vec<Vec<&str>> = vec![vec!["lap"], vec!["lap", "srv"], vec!["lap", "srv"], vec!["srv"], vec![]];
        assert_eq!(seen, want.into_iter().map(|v| v.into_iter().map(String::from).collect::<Vec<_>>()).collect::<Vec<_>>());
    }
}
