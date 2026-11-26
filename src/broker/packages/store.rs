//! The package store on disk: `blobs/<sha256>` holds each tarball once,
//! `index/<sha256 of the URL>` maps a URL to its blob ([`Entry`]), `tmp/`
//! holds files being written. Both a blob and an entry appear only by
//! rename from `tmp/`, so a reader sees a whole file or none, and a crash
//! leaves at worst a stray temp file (cleared at [`Store::open`]) or a blob
//! no entry names (removed by the next eviction).
//!
//! Last use is an entry's mtime, set at write and touched on every hit. A
//! blob's last use is its newest entry's; eviction removes the least
//! recently used blobs, entries first, until the store is under
//! [`LOW_WATER`] of its cap.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Eviction stops at this share of the cap, so the writes right after one
/// don't each rescan the store.
pub const LOW_WATER: f64 = 0.9;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Entry {
    pub url: String,
    pub sha256: String,
    pub size: u64,
    /// The upstream's, answered again on a hit.
    pub content_type: Option<String>,
}

/// A kept tarball, opened: the file stays readable if it's evicted
/// meanwhile.
pub struct Hit {
    pub entry: Entry,
    pub file: File,
}

pub struct Store {
    dir: PathBuf,
    max: u64,
    /// Held across a commit's renames and an eviction, so an eviction never
    /// takes a blob whose entry is about to be written.
    write: Mutex<Bytes>,
    temps: AtomicU64,
}

/// The blobs' total size, as this process last counted it.
struct Bytes(u64);

/// The hex sha256 of `url`: its entry's name.
pub fn url_key(url: &str) -> String {
    hex::encode(&Sha256::digest(url.as_bytes())[..])
}

/// The blob the store at `dir` keeps under URL key `key`, for a fleet
/// peer's pull: only an entry whose URL hashes to `key` and is a cache
/// host's tarball ([`super::tarball::is_tarball`]), its blob whole; its last
/// use touched. Files only, no [`Store::open`] (which clears `tmp/`): it
/// runs beside the daemon's own [`Store`].
pub fn find(dir: &Path, key: &str) -> Option<PathBuf> {
    let path = dir.join("index").join(key);
    let entry: Entry = toml::from_str(&fs::read_to_string(&path).ok()?).ok()?;
    let (host, rest) = entry.url.strip_prefix("https://")?.split_once('/')?;
    if url_key(&entry.url) != key || !super::tarball::is_tarball(host, &format!("/{rest}")) {
        return None;
    }
    let blob = dir.join("blobs").join(&entry.sha256);
    if blob.symlink_metadata().ok().filter(|m| m.is_file())?.len() != entry.size {
        return None;
    }
    if let Ok(f) = File::options().write(true).open(&path) {
        let _ = f.set_modified(SystemTime::now());
    }
    Some(blob)
}

impl Store {
    /// The store at `dir`, capped at `max` bytes; its dirs created, its
    /// stray temp files removed.
    pub fn open(dir: &Path, max: u64) -> io::Result<Store> {
        for sub in ["blobs", "index", "tmp"] {
            fs::create_dir_all(dir.join(sub))?;
        }
        for e in fs::read_dir(dir.join("tmp"))? {
            let _ = fs::remove_file(e?.path());
        }
        let mut total = 0;
        for e in fs::read_dir(dir.join("blobs"))? {
            total += e?.metadata()?.len();
        }
        Ok(Store { dir: dir.to_path_buf(), max, write: Mutex::new(Bytes(total)), temps: AtomicU64::new(0) })
    }

    pub fn max(&self) -> u64 {
        self.max
    }

    fn entry_path(&self, url: &str) -> PathBuf {
        self.dir.join("index").join(url_key(url))
    }

    fn blob_path(&self, sha256: &str) -> PathBuf {
        self.dir.join("blobs").join(sha256)
    }

    /// `url`'s blob, opened, with its last use touched. A missing,
    /// unreadable or mis-sized entry or blob is a miss.
    pub fn lookup(&self, url: &str) -> Option<Hit> {
        let path = self.entry_path(url);
        let entry: Entry = toml::from_str(&fs::read_to_string(&path).ok()?).ok()?;
        if entry.url != url {
            return None;
        }
        let file = File::open(self.blob_path(&entry.sha256)).ok()?;
        if file.metadata().ok()?.len() != entry.size {
            return None;
        }
        if let Ok(f) = File::options().write(true).open(&path) {
            let _ = f.set_modified(SystemTime::now());
        }
        Some(Hit { entry, file })
    }

    /// A new file in `tmp/`, for a blob being written.
    pub fn temp(&self) -> io::Result<(PathBuf, File)> {
        let n = self.temps.fetch_add(1, Ordering::Relaxed);
        let path = self.dir.join("tmp").join(format!("{}.{n}", std::process::id()));
        let file = File::options().write(true).create_new(true).open(&path)?;
        Ok((path, file))
    }

    /// The whole, synced blob at `temp` stored as `entry`'s, then the store
    /// evicted down when over its cap.
    pub fn commit(&self, temp: &Path, entry: &Entry) -> io::Result<()> {
        let mut total = self.write.lock().unwrap_or_else(|e| e.into_inner());
        let blob = self.blob_path(&entry.sha256);
        if blob.exists() {
            let _ = fs::remove_file(temp);
        } else {
            fs::rename(temp, &blob)?;
            total.0 += entry.size;
        }
        let (tmp, mut f) = self.temp()?;
        let written = toml::to_string(entry).map_err(io::Error::other).and_then(|s| f.write_all(s.as_bytes()));
        if let Err(e) = written.and_then(|()| fs::rename(&tmp, self.entry_path(&entry.url))) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if total.0 > self.max {
            total.0 = self.evict()?;
        }
        Ok(())
    }

    /// Removes blobs no entry names, then the least recently used, until
    /// under [`LOW_WATER`] of the cap; the total left. Unreadable entries
    /// go too: nothing can hit them.
    fn evict(&self) -> io::Result<u64> {
        let mut blobs: HashMap<String, (u64, Option<SystemTime>, Vec<PathBuf>)> = HashMap::new();
        for e in fs::read_dir(self.dir.join("blobs"))? {
            let e = e?;
            blobs.insert(e.file_name().to_string_lossy().into_owned(), (e.metadata()?.len(), None, Vec::new()));
        }
        for e in fs::read_dir(self.dir.join("index"))? {
            let path = e?.path();
            let entry = fs::read_to_string(&path).ok().and_then(|s| toml::from_str::<Entry>(&s).ok());
            let used = fs::metadata(&path).and_then(|m| m.modified()).ok();
            match entry.and_then(|entry| blobs.get_mut(&entry.sha256)) {
                Some((_, last, entries)) => {
                    *last = (*last).max(used);
                    entries.push(path);
                }
                None => {
                    let _ = fs::remove_file(&path);
                }
            }
        }
        let mut order: Vec<(String, u64, Option<SystemTime>, Vec<PathBuf>)> =
            blobs.into_iter().map(|(sha, (size, last, entries))| (sha, size, last, entries)).collect();
        // Orphans (no entry, so no last use) sort first.
        order.sort_by_key(|(_, _, last, _)| *last);
        let mut total: u64 = order.iter().map(|(_, size, _, _)| size).sum();
        let low = (self.max as f64 * LOW_WATER) as u64;
        for (sha, size, last, entries) in order {
            if total <= low && last.is_some() {
                break;
            }
            for path in entries {
                let _ = fs::remove_file(path);
            }
            if fs::remove_file(self.blob_path(&sha)).is_ok() {
                total -= size;
            }
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dsv-packages-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn put(store: &Store, url: &str, body: &[u8]) -> Entry {
        let (tmp, mut f) = store.temp().unwrap();
        f.write_all(body).unwrap();
        let entry = Entry {
            url: url.into(),
            sha256: hex::encode(&Sha256::digest(body)[..]),
            size: body.len() as u64,
            content_type: None,
        };
        store.commit(&tmp, &entry).unwrap();
        entry
    }

    fn age(store: &Store, url: &str, secs_ago: u64) {
        let f = File::options().write(true).open(store.entry_path(url)).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(secs_ago)).unwrap();
    }

    #[test]
    fn a_commit_is_found_and_a_stray_temp_is_cleared() {
        let d = dir("lookup");
        let store = Store::open(&d, 1 << 20).unwrap();
        assert!(store.lookup("https://h/a").is_none());
        let entry = put(&store, "https://h/a", b"tarball");
        let hit = store.lookup("https://h/a").unwrap();
        assert_eq!(hit.entry, entry);
        assert_eq!(fs::read(d.join("blobs").join(&entry.sha256)).unwrap(), b"tarball");
        // A crash mid-write: the temp is gone at the next open, nothing found.
        let (tmp, _) = store.temp().unwrap();
        drop(store);
        let store = Store::open(&d, 1 << 20).unwrap();
        assert!(!tmp.exists());
        assert!(store.lookup("https://h/a").is_some());
        // A blob cut short is a miss, never served.
        fs::write(d.join("blobs").join(&entry.sha256), b"tar").unwrap();
        assert!(store.lookup("https://h/a").is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn find_serves_only_a_cache_hosts_whole_tarball_by_its_key() {
        let d = dir("find");
        let store = Store::open(&d, 1 << 20).unwrap();
        let url = "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz";
        let entry = put(&store, url, b"tarball");
        assert_eq!(find(&d, &url_key(url)), Some(d.join("blobs").join(&entry.sha256)));
        assert_eq!(find(&d, &url_key("https://registry.npmjs.org/other")), None, "no entry");
        // Not a cache host's tarball, though kept.
        put(&store, "https://h/a", b"a");
        assert_eq!(find(&d, &url_key("https://h/a")), None);
        // An entry under another URL's key.
        let stray = url_key("https://registry.npmjs.org/x/-/x-1.0.0.tgz");
        fs::copy(d.join("index").join(url_key(url)), d.join("index").join(&stray)).unwrap();
        assert_eq!(find(&d, &stray), None);
        // A blob cut short.
        fs::write(d.join("blobs").join(&entry.sha256), b"tar").unwrap();
        assert_eq!(find(&d, &url_key(url)), None);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_hit_touches_its_last_use() {
        let d = dir("touch");
        let store = Store::open(&d, 1 << 20).unwrap();
        put(&store, "https://h/a", b"a");
        age(&store, "https://h/a", 3600);
        store.lookup("https://h/a").unwrap();
        let used = fs::metadata(store.entry_path("https://h/a")).unwrap().modified().unwrap();
        assert!(used > SystemTime::now() - Duration::from_secs(60));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn eviction_removes_the_least_recently_used_down_to_the_low_water() {
        let d = dir("evict");
        let store = Store::open(&d, 100).unwrap();
        put(&store, "https://h/old", &[1; 40]);
        age(&store, "https://h/old", 300);
        put(&store, "https://h/mid", &[2; 40]);
        age(&store, "https://h/mid", 200);
        // The same bytes under a second URL: one blob, used as late as its
        // newest entry.
        put(&store, "https://h/mid-again", &[2; 40]);
        age(&store, "https://h/mid-again", 10);
        assert!(store.lookup("https://h/old").is_some(), "80 bytes: under the cap");
        age(&store, "https://h/old", 300);
        put(&store, "https://h/new", &[3; 40]);
        assert!(store.lookup("https://h/old").is_none(), "120 bytes: the oldest goes");
        assert!(store.lookup("https://h/mid").is_some());
        assert!(store.lookup("https://h/mid-again").is_some());
        assert!(store.lookup("https://h/new").is_some());
        let blobs: u64 = fs::read_dir(d.join("blobs")).unwrap().map(|e| e.unwrap().metadata().unwrap().len()).sum();
        assert_eq!(blobs, 80);
        assert!(blobs <= store.max());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn eviction_takes_orphans_first_and_counts_what_open_found() {
        let d = dir("orphan");
        let store = Store::open(&d, 100).unwrap();
        put(&store, "https://h/a", &[1; 50]);
        drop(store);
        // A crash between the blob's rename and its entry's.
        fs::write(d.join("blobs").join("0".repeat(64)), [9; 30]).unwrap();
        let store = Store::open(&d, 100).unwrap();
        put(&store, "https://h/b", &[2; 30]);
        assert!(!d.join("blobs").join("0".repeat(64)).exists());
        assert!(store.lookup("https://h/a").is_some());
        assert!(store.lookup("https://h/b").is_some());
        let _ = fs::remove_dir_all(&d);
    }
}
