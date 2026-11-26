//! The package cache across the fleet (docs/architecture/daemon/package-cache.md,
//! *Fleet*): a worker fills a placed instance's misses from the member that
//! placed it, before going upstream.
//!
//! - **On the placing member** ([`serves`]): `TRANSFER` pulls of
//!   [`BLOB_KIND`], named by a URL key (`broker::packages::store::url_key`),
//!   served out of this host's package store (`store::find`).
//! - **On the worker** ([`peers`]): the broker's `packages::Peers`, which
//!   names the member whose fleet root holds an instance's config
//!   ([`placer`]) and pulls from it over its link or a route ([`Link`]).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::transfer::{self, Receivers};
use crate::broker::packages::store;
use crate::broker::packages::{Peer, Peers};
use crate::state::Instance;

/// The pull kind of a package store's blob.
pub const BLOB_KIND: &str = "package-blob";

/// How long one read or write of a blob's pull may block: the member sends
/// a file it has, so this long is a stuck link. The cache gives up on the
/// pull far sooner (`packages::PEER_WAIT`); this only ends its thread.
pub const PULL_WAIT: Duration = Duration::from_secs(30);

/// A name [`serves`] takes: a URL key, 64 lowercase hex.
fn is_key(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `receivers` serving [`BLOB_KIND`] pulls out of the package store at
/// `store_dir`: only a URL key whose entry is a cache host's tarball, its
/// blob whole (`store::find`), kept once sent.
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

/// The member that placed `inst` here: the one whose fleet root under the
/// data dir `data` (`<data>/fleet/<member>`, `lent::peer_fleet_root`) holds
/// its config root (else its folder). `None` for an instance of this host's
/// own.
pub fn placer(data: &Path, inst: &Instance) -> Option<String> {
    let dir = inst.config_dir.as_deref().unwrap_or(&inst.folder);
    let root = crate::worker_policy::fleet_root_of(data, dir).ok()??;
    let fleet = crate::worker_policy::fleet_root_of(data, &data.join("fleet")).ok()??;
    if root.parent() != Some(fleet.as_path()) {
        return None;
    }
    let name = root.file_name()?.to_str()?;
    crate::serve::machines::check_name(name).ok()?;
    Some(name.to_string())
}

/// The broker's [`Peers`]: an instance [`placer`] names a member for is
/// filled from it, through the socket dir `socket_dir`.
pub fn peers(data: PathBuf, socket_dir: PathBuf) -> Peers {
    Arc::new(move |inst| {
        let member = placer(&data, inst)?;
        Some(Arc::new(Link { dir: socket_dir.clone(), member }) as Arc<dyn Peer>)
    })
}

/// [`Peer`] over a member's link: each pull one `TRANSFER` stream through
/// its `fleet-<member>.sock`, else its route socket (`route::connect`).
pub struct Link {
    /// The socket dir.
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

    /// `body` kept in the store at `dir` under `url`.
    pub(crate) fn keep(dir: &Path, url: &str, body: &[u8]) {
        let store = Store::open(dir, 1 << 20).unwrap();
        let (tmp, mut f) = store.temp().unwrap();
        f.write_all(body).unwrap();
        let (size, sha256) = transfer::digest(body).unwrap();
        store.commit(&tmp, &Entry { url: url.into(), sha256, size, content_type: None }).unwrap();
    }

    /// One pull of `name` against [`serves`] over a socket pair.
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
        // Kept once sent.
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
        // Not a cache host's tarball, though kept.
        keep(&store_dir, "https://example.com/a.tgz", b"other");
        assert!(refused(&url_key("https://example.com/a.tgz"), 1 << 20).contains("no package"));
        // A blob cut short under its entry.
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
        // No config root recorded: the folder.
        assert_eq!(placer(&data, &inst(None, &root)).as_deref(), Some("lap"));
        // This host's own.
        let own = d.join("own");
        std::fs::create_dir_all(&own).unwrap();
        assert_eq!(placer(&data, &inst(Some(&own), &root)), None);
        // The fleet dir itself names no member.
        assert_eq!(placer(&data, &inst(Some(&data.join("fleet")), &own)), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}
