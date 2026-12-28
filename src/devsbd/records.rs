//! How a run or a session is written down, `<root>/<id>/` with `argv` and an
//! append-only `meta`, and read back: shared by the helper, for a container's
//! runs and sessions, and by devsandbox itself, for an instance with no
//! container (docs/architecture/helper/in-container.md, *Runs*).
//!
//! What differs between the two is a [`Place`]. Nothing read here is trusted:
//! reads are capped, only from regular files, and a listing is bounded. A
//! record whose supervisor is gone without an `ended` is `lost`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::control::valid_run_id;
use super::escape::{escape, unescape};

/// Where records are kept and how a process is told from another that got its
/// pid: a container's `/proc`, or this host's process table.
pub trait Place {
    /// Creates the directory the records go in.
    fn make_root(&self, root: &Path) -> io::Result<()>;

    /// Whether `pid` is still the supervisor `meta` names.
    fn supervises(&self, pid: u32, id: &str, meta: &Meta) -> bool;

    /// Lines to write with a pid that has just been started, to know it by.
    fn stamp(&self, _pid: u32) -> String {
        String::new()
    }

    fn bind(&self, socket: &Path) -> io::Result<UnixListener> {
        UnixListener::bind(socket)
    }

    fn connect(&self, socket: &Path) -> io::Result<UnixStream> {
        UnixStream::connect(socket)
    }
}

pub const MAX_LS_RUNS: usize = 50;

pub const MAX_LS_ARGV_CHARS: usize = 200;

pub const MAX_ARGV_BYTES: u64 = 64 * 1024;
pub const MAX_META_BYTES: u64 = 4 * 1024;

pub const POLL: Duration = Duration::from_millis(100);

pub const STARTING_GRACE: u64 = 10;

pub const KILL_WAIT: Duration = Duration::from_secs(5);

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

pub fn read_capped(path: &Path, cap: u64) -> io::Result<String> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{} is not a regular file", path.display())));
    }
    let mut buf = Vec::new();
    File::open(path)?.take(cap + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > cap {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{} is over {cap} bytes", path.display())));
    }
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn append(dir: &Path, text: &str) -> io::Result<()> {
    OpenOptions::new().create(true).append(true).open(dir.join("meta"))?.write_all(text.as_bytes())
}

pub fn init(dir: &Path, argv: &[String], now: u64) -> io::Result<()> {
    let mut text = String::new();
    for arg in argv {
        text.push_str("arg ");
        escape(arg, &mut text);
        text.push('\n');
    }
    fs::write(dir.join("argv"), text)?;
    append(dir, &format!("started {now}\n"))
}

pub fn read_argv(dir: &Path) -> io::Result<Vec<String>> {
    let text = read_capped(&dir.join("argv"), MAX_ARGV_BYTES)?;
    text.lines()
        .map(|l| {
            let v = l.strip_prefix("arg ").or((l == "arg").then_some("")).ok_or("bad argv line")?;
            unescape(v)
        })
        .collect::<Result<_, _>>()
        .map_err(io::Error::other)
}

pub fn exit_line(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit {code}"),
        (None, Some(sig)) => format!("signal {sig}"),
        (None, None) => "exit 1".to_string(),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Meta {
    pub started: Option<u64>,
    pub supervisor: Option<u32>,
    pub pid: Option<u32>,
    pub pgid: Option<u32>,
    pub ended: Option<u64>,
    pub exit: Option<State>,
    pub proto: Option<u8>,
    /// `init <pid>`: the first process of the namespace it runs in, whose end
    /// ends everything there.
    pub init: Option<u32>,
    /// `sid <sid>`: the terminal session it was started in.
    pub sid: Option<u32>,
    /// `born <pid> <stamp>`: what tells each pid from a later one.
    pub born: Vec<(u32, String)>,
}

pub fn parse_meta(text: &str) -> Meta {
    let mut meta = Meta::default();
    let complete = &text[..text.rfind('\n').map_or(0, |i| i + 1)];
    for line in complete.lines() {
        let Some((key, value)) = line.split_once(' ') else { continue };
        match key {
            "started" => meta.started = value.parse().ok(),
            "supervisor" => meta.supervisor = value.parse().ok(),
            "pid" => meta.pid = value.parse().ok(),
            "pgid" => meta.pgid = value.parse().ok(),
            "ended" => meta.ended = value.parse().ok(),
            "exit" => meta.exit = value.parse().ok().map(State::Exited),
            "signal" => meta.exit = value.parse().ok().map(State::Killed),
            "proto" => meta.proto = value.parse().ok(),
            "init" => meta.init = value.parse().ok(),
            "sid" => meta.sid = value.parse().ok(),
            "born" => meta.born.extend(value.split_once(' ').and_then(|(pid, stamp)| Some((pid.parse().ok()?, stamp.to_string())))),
            _ => {}
        }
    }
    meta
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Running,
    Exited(i32),
    Killed(i32),
    Lost,
}

impl State {
    pub fn label(self) -> String {
        match self {
            State::Running => "running".into(),
            State::Exited(code) => format!("exited {code}"),
            State::Killed(sig) => format!("killed {sig}"),
            State::Lost => "lost".into(),
        }
    }
}

pub fn state_of(meta: &Meta, now: u64, alive: impl Fn(u32) -> bool) -> State {
    if meta.ended.is_some() {
        return meta.exit.unwrap_or(State::Lost);
    }
    match meta.supervisor {
        Some(pid) if alive(pid) => State::Running,
        Some(_) => State::Lost,
        None if now.saturating_sub(meta.started.unwrap_or(0)) < STARTING_GRACE => State::Running,
        None => State::Lost,
    }
}

pub fn load_state(place: &dyn Place, dir: &Path, id: &str) -> io::Result<(Meta, State)> {
    let read = || read_capped(&dir.join("meta"), MAX_META_BYTES).map(|t| parse_meta(&t));
    let meta = read()?;
    let state = state_of(&meta, now(), |pid| place.supervises(pid, id, &meta));
    if state != State::Lost {
        return Ok((meta, state));
    }
    if now().saturating_sub(meta.started.unwrap_or(0)) < STARTING_GRACE {
        std::thread::sleep(Duration::from_millis(50));
    }
    let meta = read()?;
    let state = state_of(&meta, now(), |pid| place.supervises(pid, id, &meta));
    Ok((meta, state))
}

pub fn run_ids(root: &Path) -> io::Result<Vec<String>> {
    let mut ids: Vec<String> = match fs::read_dir(root) {
        Ok(entries) => entries
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| valid_run_id(n) && is_real_dir(&root.join(n)))
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    ids.sort();
    Ok(ids)
}

pub fn render_argv(argv: &[String]) -> String {
    let mut text = String::new();
    for arg in argv {
        text.push(' ');
        escape(arg, &mut text);
    }
    match text.char_indices().nth(MAX_LS_ARGV_CHARS + 1) {
        Some((cut, _)) => {
            text.truncate(cut);
            text.push('…');
            text
        }
        None => text,
    }
}

pub fn prune_ended_before(place: &dyn Place, root: &Path, cutoff: u64) -> io::Result<usize> {
    prune_where(place, root, 0, |meta| meta.ended.is_none_or(|ended| ended < cutoff))
}

pub fn prune_where(place: &dyn Place, root: &Path, keep: usize, pick: impl Fn(&Meta) -> bool) -> io::Result<usize> {
    let ended: Vec<String> = run_ids(root)?
        .into_iter()
        .filter(|id| matches!(load_state(place, &root.join(id), id), Ok((m, s)) if s != State::Running && pick(&m)))
        .collect();
    let (mut removed, mut failed) = (0, None);
    for id in &ended[..ended.len().saturating_sub(keep)] {
        match fs::remove_dir_all(root.join(id)) {
            Ok(()) => removed += 1,
            Err(e) => {
                failed.get_or_insert((id, e));
            }
        }
    }
    match failed {
        None => Ok(removed),
        Some((id, e)) => Err(io::Error::new(e.kind(), format!("removed {removed}; cannot remove run `{id}`: {e}"))),
    }
}

pub fn format_utc(secs: u64) -> String {
    let (days, rem) = (secs / 86400, secs % 86400);
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}
