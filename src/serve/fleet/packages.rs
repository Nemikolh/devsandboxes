//! The package cache across the fleet (docs/architecture/daemon/package-cache.md,
//! *Fleet*): a worker fills a placed instance's misses from the member that
//! placed it, before going upstream.
//!
//! The placing member [`serves`] `TRANSFER` pulls of [`BLOB_KIND`], named by
//! a URL key, out of its package store; the worker's [`peers`] name the
//! member whose fleet root holds an instance's config ([`placer`]) and pull
//! over its link or a route ([`Link`]). [`PULL_WAIT`] only ends a stuck
//! pull's thread: the cache gives up far sooner (`packages::PEER_WAIT`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::transfer::{self, Receivers};
use crate::broker::packages::store;
use crate::broker::packages::{Peer, Peers};
use crate::state::Instance;

pub const BLOB_KIND: &str = "package-blob";

pub const PULL_WAIT: Duration = Duration::from_secs(30);

fn is_key(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn serves(store_dir: &Path, receivers: Receivers) -> Receivers {
    let dir = store_dir.to_path_buf();
    receivers.serves(
        BLOB_KIND,
        move |name| {
            if !is_key(name) {
                bail!("`{name}` isn't a package's key");
            }
            store::find(&dir, name).with_context(|| format!("no package {name} to pull here"))
        },
        |_| {},
    )
}

pub fn placer(data: &Path, inst: &Instance) -> Option<String> {
    placer_of(data, inst.config_dir.as_deref().unwrap_or(&inst.folder))
}

pub fn placer_of(data: &Path, dir: &Path) -> Option<String> {
    let root = crate::worker_policy::fleet_root_of(data, dir).ok()??;
    let fleet = crate::worker_policy::fleet_root_of(data, &data.join("fleet")).ok()??;
    if root.parent() != Some(fleet.as_path()) {
        return None;
    }
    let name = root.file_name()?.to_str()?;
    crate::serve::machines::check_name(name).ok()?;
    Some(name.to_string())
}

pub fn peers(data: PathBuf, socket_dir: PathBuf) -> Peers {
    Arc::new(move |inst| {
        let member = placer(&data, inst)?;
        Some(Arc::new(Link { dir: socket_dir.clone(), member }) as Arc<dyn Peer>)
    })
}

pub struct Link {
    pub dir: PathBuf,
    pub member: String,
}

impl Peer for Link {
    fn pull(&self, key: &str, limit: u64, dest: &Path) -> Result<u64> {
        let stream = super::route::connect(&self.dir, &self.member, crate::devsbd::proto::channel::TRANSFER)
            .with_context(|| format!("cannot reach the member `{}`", self.member))?;
        stream.set_write_timeout(Some(PULL_WAIT)).context("cannot set a write timeout")?;
        stream.set_read_timeout(Some(PULL_WAIT)).context("cannot set a read timeout")?;
        transfer::pull(stream, BLOB_KIND, key, limit, dest)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    use super::*;
    use crate::broker::packages::store::{Entry, Store, url_key};

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dsv-fleet-packages-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    pub(crate) fn keep(dir: &Path, url: &str, body: &[u8]) {
        let store = Store::open(dir, 1 << 20).unwrap();
        let (tmp, mut f) = store.temp().unwrap();
        f.write_all(body).unwrap();
        let (size, sha256) = transfer::digest(body).unwrap();
        store.commit(&tmp, &Entry { url: url.into(), sha256, size, content_type: None }).unwrap();
    }

    fn pull(store_dir: &Path, name: &str, limit: u64, dest: &Path) -> Result<u64> {
        let r = Arc::new(serves(store_dir, Receivers::new(|_| {})));
        let (a, b) = UnixStream::pair().unwrap();
        let served = std::thread::spawn(move || r.receive(b));
        let got = transfer::pull(a, BLOB_KIND, name, limit, dest);
        let _ = served.join().unwrap();
        got
    }

    #[test]
    fn a_kept_blob_is_pulled_by_its_url_key_and_nothing_else() {
        let d = scratch("serve");
        let store_dir = d.join("packages");
        let url = "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz";
        keep(&store_dir, url, b"the tarball");
        let dest = d.join("got");
        assert_eq!(pull(&store_dir, &url_key(url), 1 << 20, &dest).unwrap(), 11);
        assert_eq!(std::fs::read(&dest).unwrap(), b"the tarball");
        assert!(store::find(&store_dir, &url_key(url)).is_some());

        let refused = |name: &str, limit: u64| {
            let dest = d.join("refused");
            let err = format!("{:#}", pull(&store_dir, name, limit, &dest).unwrap_err());
            assert!(!dest.exists(), "{name}");
            err
        };
        assert!(refused(&url_key("https://registry.npmjs.org/x/-/x-1.0.0.tgz"), 1 << 20).contains("no package"));
        assert!(refused("not-a-key", 1 << 20).contains("isn't a package's key"));
        assert!(refused(&url_key(url), 5).contains("over this receiver's limit"));
        keep(&store_dir, "https://example.com/a.tgz", b"other");
        assert!(refused(&url_key("https://example.com/a.tgz"), 1 << 20).contains("no package"));
        let blob = store::find(&store_dir, &url_key(url)).unwrap();
        std::fs::write(&blob, b"cut").unwrap();
        assert!(refused(&url_key(url), 1 << 20).contains("no package"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_placer_is_the_member_whose_fleet_root_holds_the_config() {
        let d = scratch("placer");
        let data = d.join("devsandbox");
        let root = data.join("fleet").join("lap").join("roots").join("web");
        std::fs::create_dir_all(&root).unwrap();
        let inst = |config: Option<&Path>, folder: &Path| {
            let mut inst: Instance =
                toml::from_str("sandbox = \"web\"\ncontainer = \"devsandbox-web-1\"\nfolder = \"/w\"\nworkspace = \"/w\"\ncreated_unix = 1\n").unwrap();
            inst.config_dir = config.map(Path::to_path_buf);
            inst.folder = folder.to_path_buf();
            inst
        };
        assert_eq!(placer(&data, &inst(Some(&root), Path::new("/w"))).as_deref(), Some("lap"));
        assert_eq!(placer(&data, &inst(None, &root)).as_deref(), Some("lap"));
        let own = d.join("own");
        std::fs::create_dir_all(&own).unwrap();
        assert_eq!(placer(&data, &inst(Some(&own), &root)), None);
        assert_eq!(placer(&data, &inst(Some(&data.join("fleet")), &own)), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}
