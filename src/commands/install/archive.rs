//! The pinned gVisor release: fetched, checked and unpacked in this
//! process, so the bytes unpacked are the bytes checked, and no `zstd`
//! program is needed.
//!
//! `runsc` can't start a sandbox without the programs of the archive's
//! `gvisor-bin/`, which it looks for next to itself: they are unpacked with
//! it, and the rest of the archive (containerd's shim) is left out. Each
//! file's own hash comes from those same bytes, for the root script to check
//! its copies against ([`super::docker`]).

use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256, Sha512};

pub const VERSION: &str = "20261221.0";

pub const SIDECARS: &str = "gvisor-bin";
pub const SENTRY: &str = "gvisor-bin/gvisor_sentry";

const BLOCK: usize = 512;

#[derive(Debug)]
pub struct Release {
    pub arch: &'static str,
    sha512: &'static str,
    bytes: u64,
}

const RELEASES: [Release; 2] = [
    Release {
        arch: "x86_64",
        sha512: "d0c91b4fc45192c864f18097fbe455f475c7841c361fa1509686769693525e5eb4f3d30e1ddebc2fa3bd49aca3b9ef954c2459c108c12a290df95ba237db116f",
        bytes: 65_925_590,
    },
    Release {
        arch: "aarch64",
        sha512: "1712f1847819f1d8c921110570d8b444f6e1e87f50637d16156eb925220f31929b14e5fd7664878c493e9a8d351e65b7d3708052d343d14ab1c05f5c5d987fea",
        bytes: 61_290_823,
    },
];

impl Release {
    pub fn of(arch: &str) -> Option<&'static Release> {
        RELEASES.iter().find(|r| r.arch == arch)
    }

    pub fn url(&self) -> String {
        format!("https://storage.googleapis.com/gvisor/releases/release/{VERSION}/{}/gvisor.tar.zstd", self.arch)
    }

    pub fn describe(&self) -> String {
        format!("download {} ({} MB) and check it against the sha512 built into devsandbox", self.url(), self.bytes / 1_000_000)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unpacked {
    pub name: String,
    pub sha256: String,
}

pub struct Staging(PathBuf);

impl Staging {
    pub fn new_in(parent: &Path) -> Result<Staging> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = parent.join(format!(".devsandbox-gvisor-{}-{stamp}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        Ok(Staging(dir))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn fetch(release: &Release, staging: &Staging) -> Result<Vec<Unpacked>> {
    let file = staging.path().join("gvisor.tar.zstd");
    eprintln!("downloading gVisor {VERSION}…");
    let mut curl = Command::new("curl");
    curl.arg(if std::io::stderr().is_terminal() { "-fL#" } else { "-fsSL" });
    curl.args(["--proto", "=https", "--retry", "3", "--connect-timeout", "10", "--speed-limit", "1", "--speed-time", "30", "-o"]);
    let status = curl.arg(&file).arg(release.url()).status().context("failed to run curl (is it installed?)")?;
    if !status.success() {
        bail!("cannot download {}: curl exited with status {}", release.url(), status.code().unwrap_or(1));
    }
    let archive = std::fs::read(&file).with_context(|| format!("cannot read {}", file.display()))?;
    let _ = std::fs::remove_file(&file);
    check(&archive, release.sha512)?;
    unpack(&archive, staging.path())
}

fn check(archive: &[u8], sha512: &str) -> Result<()> {
    let got = hex::encode(&Sha512::digest(archive)[..]);
    if got != sha512 {
        bail!("the download isn't gVisor {VERSION}: its sha512 is {got}, not {sha512}. Nothing was unpacked");
    }
    Ok(())
}

fn wanted(member: &str) -> Option<&str> {
    let name = member.strip_prefix("./").unwrap_or(member);
    let plain = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphanumeric())
            && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    };
    let sidecar = name.strip_prefix(SIDECARS).and_then(|rest| rest.strip_prefix('/'));
    (name == "runsc" || sidecar.is_some_and(plain)).then_some(name)
}

fn text(field: &[u8]) -> Result<&str> {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).context("a tar header isn't text")
}

fn unpack(archive: &[u8], into: &Path) -> Result<Vec<Unpacked>> {
    let mut tar = ruzstd::decoding::StreamingDecoder::new(archive)
        .map_err(|e| anyhow::anyhow!("the gVisor archive isn't zstd this can read: {e}"))?;
    std::fs::create_dir(into.join(SIDECARS)).with_context(|| format!("cannot write in {}", into.display()))?;
    let mut unpacked = Vec::new();
    let mut header = [0u8; BLOCK];
    loop {
        tar.read_exact(&mut header).context("the gVisor archive ends early")?;
        if header.iter().all(|b| *b == 0) {
            break;
        }
        let member = text(&header[..100])?;
        let size = text(&header[124..136])?.trim();
        let size = u64::from_str_radix(size, 8).with_context(|| format!("`{member}` has no size in the gVisor archive"))?;
        let regular = matches!(header[156], b'0' | 0);
        let mut body = (&mut tar).take(size);
        let read = match wanted(member).filter(|_| regular) {
            Some(name) => {
                let (read, sha256) = write_program(&mut body, &into.join(name))?;
                unpacked.push(Unpacked { name: name.to_string(), sha256 });
                read
            }
            None => std::io::copy(&mut body, &mut std::io::sink()).context("cannot read the gVisor archive")?,
        };
        let padding = size.next_multiple_of(BLOCK as u64) - size;
        let skipped = std::io::copy(&mut (&mut tar).take(padding), &mut std::io::sink()).context("cannot read the gVisor archive")?;
        if (read, skipped) != (size, padding) {
            bail!("the gVisor archive ends early, in `{member}`");
        }
    }
    for needed in ["runsc", SENTRY] {
        if !unpacked.iter().any(|f| f.name == needed) {
            bail!("the gVisor archive has no `{needed}`");
        }
    }
    Ok(unpacked)
}

fn write_program(from: &mut impl Read, to: &Path) -> Result<(u64, String)> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(to)
        .with_context(|| format!("cannot create {}", to.display()))?;
    let (mut hash, mut total, mut buf) = (Sha256::new(), 0, vec![0u8; 1 << 16]);
    loop {
        let n = from.read(&mut buf).context("cannot read the gVisor archive")?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        file.write_all(&buf[..n]).with_context(|| format!("cannot write {}", to.display()))?;
        total += n as u64;
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    file.sync_all().with_context(|| format!("cannot write {}", to.display()))?;
    Ok((total, hex::encode(&hash.finalize()[..])))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("devsandbox-gvisor-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn member(tar: &mut Vec<u8>, name: &str, kind: u8, data: &[u8]) {
        let mut header = [0u8; BLOCK];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
        header[156] = kind;
        tar.extend_from_slice(&header);
        tar.extend_from_slice(data);
        tar.resize(tar.len().next_multiple_of(BLOCK), 0);
    }

    fn release_like(prefix: &str) -> Vec<u8> {
        let mut tar = Vec::new();
        member(&mut tar, &format!("{prefix}gvisor-bin/"), b'5', b"");
        member(&mut tar, "PaxHeader", b'x', b"20 mtime=946684800\n\n");
        member(&mut tar, &format!("{prefix}containerd-shim-runsc-v1"), b'0', &[7; 700]);
        member(&mut tar, &format!("{prefix}runsc"), b'0', &[1; 1000]);
        member(&mut tar, &format!("{prefix}gvisor-bin/gvisor_sentry"), b'0', &[2; BLOCK]);
        member(&mut tar, &format!("{prefix}gvisor-bin/runsc-netgofer"), 0, b"net");
        tar
    }

    fn ended(mut tar: Vec<u8>) -> Vec<u8> {
        tar.resize(tar.len() + 2 * BLOCK, 0);
        tar
    }

    fn zstd_with_the_releases_window(bytes: &[u8]) -> Vec<u8> {
        let mut out = zstd::Encoder::new(Vec::new(), 1).unwrap();
        out.window_log(27).unwrap();
        out.include_checksum(true).unwrap();
        out.write_all(bytes).unwrap();
        out.finish().unwrap()
    }

    #[test]
    fn runsc_and_its_programs_are_unpacked_executable_and_nothing_else() {
        for prefix in ["", "./"] {
            let dir = scratch("unpack");
            let archive = zstd_with_the_releases_window(&ended(release_like(prefix)));
            assert_eq!(archive[5], 0x88, "a 128 MiB window, over the limit ruzstd puts on a decoder it reuses");
            let files = unpack(&archive, &dir).unwrap();
            let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
            assert_eq!(names, ["runsc", "gvisor-bin/gvisor_sentry", "gvisor-bin/runsc-netgofer"]);
            for file in &files {
                let bytes = std::fs::read(dir.join(&file.name)).unwrap();
                assert_eq!(file.sha256, hex::encode(&Sha256::digest(&bytes)[..]));
                assert_eq!(std::fs::metadata(dir.join(&file.name)).unwrap().permissions().mode() & 0o777, 0o755);
            }
            assert_eq!(std::fs::read(dir.join("runsc")).unwrap(), [1; 1000]);
            assert_eq!(std::fs::read(dir.join("gvisor-bin/runsc-netgofer")).unwrap(), b"net");
            assert!(!dir.join("containerd-shim-runsc-v1").exists());
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn an_archive_cut_short_or_without_a_needed_program_is_refused() {
        let error = |tar: Vec<u8>| {
            let dir = scratch("short");
            let e = format!("{:#}", unpack(&zstd_with_the_releases_window(&tar), &dir).unwrap_err());
            std::fs::remove_dir_all(&dir).unwrap();
            e
        };
        assert!(error(release_like("")).contains("ends early"));
        let whole = release_like("");
        assert!(error(whole[..BLOCK * 7].to_vec()).contains("ends early"));
        let mut lone = Vec::new();
        member(&mut lone, "runsc", b'0', b"x");
        assert!(error(ended(lone)).contains("`gvisor-bin/gvisor_sentry`"));
        assert!(unpack(b"not zstd", Path::new("/nonexistent")).is_err());
    }

    #[test]
    fn only_plain_names_leave_the_archive() {
        for name in ["runsc", "./runsc", "gvisor-bin/gvisor_sentry", "./gvisor-bin/gvisor-sentry-prewarmer"] {
            assert_eq!(wanted(name), Some(name.trim_start_matches("./")));
        }
        for name in [
            "", ".", "/runsc", "../runsc", "x/runsc", "runsc/", "gvisor-bin", "gvisor-bin/", "gvisor-bin/..", "gvisor-bin/a/b",
            "gvisor-bin/../x", "gvisor-bin/a b", "gvisor-bin/$(x)", "gvisor-binx", "containerd-shim-runsc-v1",
        ] {
            assert_eq!(wanted(name), None, "{name}");
        }
    }

    #[test]
    fn a_download_with_another_hash_is_refused() {
        let sha512 = hex::encode(&Sha512::digest(b"release")[..]);
        assert!(check(b"release", &sha512).is_ok());
        let e = check(b"releasf", &sha512).unwrap_err().to_string();
        assert!(e.contains(&sha512) && e.contains("Nothing was unpacked"), "{e}");
        for release in &RELEASES {
            assert!(release.sha512.len() == 128 && release.url().contains(&format!("/{VERSION}/{}/", release.arch)));
        }
    }

    #[test]
    fn the_staging_dir_is_this_users_alone_and_goes_away() {
        let parent = scratch("staging");
        let staging = Staging::new_in(&parent).unwrap();
        let dir = staging.path().to_path_buf();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        std::fs::write(dir.join("f"), "x").unwrap();
        drop(staging);
        assert!(!dir.exists());
        std::fs::remove_dir_all(&parent).unwrap();
    }
}
