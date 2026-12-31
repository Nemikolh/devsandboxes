//! This host's processes, as [`super`] needs them: who started whom, and
//! whether a pid is still the process it was. The kernel gives a pid again
//! once its process is gone, so a recorded one counts only with the stamp it
//! was recorded with: when it started, and in which boot of this host.
//!
//! macOS also numbers processes for good, so what one started is known even
//! after it is gone ([`Process::came_from`]), and tells which sandbox a
//! process is in ([`in_sandbox_of`]); on Linux a pid namespace's first
//! process does that job, or a variable in the env ([`carries`]).

use std::io;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Process {
    pub pid: u32,
    pub ppid: u32,
    pub sid: u32,
    pub stamp: String,
    pub parent: Option<u64>,
}

impl Process {
    pub(super) fn started(&self) -> u64 {
        self.stamp.split(|c: char| !c.is_ascii_digit()).next().and_then(|n| n.parse().ok()).unwrap_or(u64::MAX)
    }

    pub(super) fn came_from(&self, stamp: &str) -> bool {
        let number = |stamp: &str| -> Option<(u64, String)> {
            let (at, boot) = stamp.split_once('@')?;
            Some((at.split_once('/')?.1.parse().ok()?, boot.to_string()))
        };
        match (self.parent, number(stamp), number(&self.stamp)) {
            (Some(parent), Some((theirs, then)), Some((_, now))) => parent == theirs && then == now,
            _ => false,
        }
    }
}

pub(super) fn stamp(pid: u32) -> Option<String> {
    look(pid).map(|p| p.stamp)
}

pub(super) fn is_still(pid: u32, stamp: &str) -> bool {
    pid > 1 && self::stamp(pid).is_some_and(|now| now == stamp)
}

pub(super) fn signal(pid: u32, signal: libc::c_int) -> io::Result<()> {
    let target = libc::pid_t::try_from(pid).ok().filter(|p| *p > 1).ok_or(io::ErrorKind::InvalidInput)?;
    match unsafe { libc::kill(target, signal) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(target_os = "macos")]
fn info<T>(pid: u32, flavor: libc::c_int) -> Option<T> {
    let size = size_of::<T>() as libc::c_int;
    let mut out = std::mem::MaybeUninit::<T>::zeroed();
    let got = unsafe { libc::proc_pidinfo(pid as libc::c_int, flavor, 0, out.as_mut_ptr().cast(), size) };
    (got == size).then(|| unsafe { out.assume_init() })
}

#[cfg(target_os = "macos")]
pub(super) fn look(pid: u32) -> Option<Process> {
    #[repr(C)]
    struct Unique {
        uuid: [u8; 16],
        own: u64,
        parent: u64,
        reserved: [u64; 3],
    }
    const PROC_PIDUNIQIDENTIFIERINFO: libc::c_int = 17;
    let bsd: libc::proc_bsdinfo = info(pid, libc::PROC_PIDTBSDINFO)?;
    if bsd.pbi_status == libc::SZOMB {
        return None;
    }
    let unique: Option<Unique> = info(pid, PROC_PIDUNIQIDENTIFIERINFO);
    Some(Process {
        pid,
        ppid: bsd.pbi_ppid,
        sid: u32::try_from(unsafe { libc::getsid(pid as libc::pid_t) }).unwrap_or(0),
        stamp: format!(
            "{}.{:06}/{}@{}",
            bsd.pbi_start_tvsec,
            bsd.pbi_start_tvusec,
            unique.as_ref().map_or(0, |u| u.own),
            boot_session()
        ),
        parent: unique.map(|u| u.parent),
    })
}

#[cfg(target_os = "macos")]
fn boot_session() -> &'static str {
    static BOOT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BOOT.get_or_init(|| {
        let mut out = [0u8; 64];
        let mut len = out.len();
        let got = unsafe {
            libc::sysctlbyname(c"kern.bootsessionuuid".as_ptr(), out.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0)
        };
        let read = std::ffi::CStr::from_bytes_until_nul(&out).ok().filter(|_| got == 0);
        read.map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    })
}

#[cfg(target_os = "macos")]
fn pids() -> Vec<u32> {
    let mut pids: Vec<libc::pid_t> = vec![0; 4096];
    loop {
        let bytes = (pids.len() * size_of::<libc::pid_t>()) as libc::c_int;
        let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        let got = usize::try_from(got).unwrap_or(0);
        if got < pids.len() {
            pids.truncate(got);
            return pids.into_iter().filter_map(|p| u32::try_from(p).ok()).collect();
        }
        pids.resize(pids.len() * 2, 0);
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn look(pid: u32) -> Option<Process> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    parse_stat(pid, &String::from_utf8_lossy(&stat), &crate::commands::autostart::boot_id().unwrap_or_default())
}

#[cfg(not(target_os = "macos"))]
fn pids() -> Vec<u32> {
    let entries = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    entries.filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
}

#[cfg_attr(target_os = "macos", allow(dead_code, reason = "macOS has no /proc; its tests run there too"))]
fn parse_stat(pid: u32, stat: &str, boot: &str) -> Option<Process> {
    let after_name = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = after_name.split_whitespace().collect();
    if matches!(*fields.first()?, "Z" | "X") {
        return None;
    }
    let number = |at: usize| fields.get(at)?.parse().ok();
    Some(Process {
        pid,
        ppid: number(1)?,
        sid: number(3)?,
        stamp: format!("{}@{boot}", fields.get(19)?),
        ..Process::default()
    })
}

pub(super) fn table() -> Vec<Process> {
    pids().into_iter().filter(|pid| *pid > 1).filter_map(look).collect()
}

pub(crate) const RUN_NAME: &str = "devsandbox.run.";

#[cfg(target_os = "macos")]
pub(super) fn in_sandbox_of(pid: u32, run: &str) -> bool {
    unsafe extern "C" {
        fn sandbox_check(pid: libc::pid_t, operation: *const libc::c_char, kind: libc::c_int, ...) -> libc::c_int;
    }
    const GLOBAL_NAME: libc::c_int = 2;
    const NO_REPORT: libc::c_int = 0x4000_0000;
    let refused = |name: &str| {
        let Ok(name) = std::ffi::CString::new(format!("{RUN_NAME}{name}")) else { return true };
        unsafe { sandbox_check(pid as libc::pid_t, c"mach-lookup".as_ptr(), GLOBAL_NAME | NO_REPORT, name.as_ptr()) != 0 }
    };
    let sandboxed = unsafe { sandbox_check(pid as libc::pid_t, std::ptr::null(), 0) } == 1;
    sandboxed && !refused(run) && refused("none")
}

#[cfg(not(target_os = "macos"))]
pub(super) fn in_sandbox_of(_: u32, _: &str) -> bool {
    false
}

pub(super) fn carries(pid: u32, name: &str, value: &str) -> bool {
    let wanted = format!("{name}={value}");
    let env = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
    env.split(|b| *b == 0).any(|var| var == wanted.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn a_stat_line_is_read_past_whatever_the_program_is_called() {
        let line = "42 (a) b) S 7 40 39 34816 40 4194304 1 2 3 4 5 6 7 8 20 0 1 0 987654 1 2";
        let want = Process { pid: 42, ppid: 7, sid: 39, stamp: "987654@boot".into(), ..Process::default() };
        assert_eq!(parse_stat(42, line, "boot"), Some(want));
        assert_eq!(parse_stat(42, &line.replace(" S ", " Z "), "boot"), None, "a zombie runs nothing");
        assert_eq!(parse_stat(42, "42 (sh) S 7", "boot"), None);
    }

    #[test]
    fn a_pid_counts_only_with_its_own_stamp_and_only_while_it_runs() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let seen = look(pid);
        let listed = table().into_iter().find(|p| p.pid == pid);
        let started = seen.as_ref().map(|p| p.stamp.clone()).unwrap_or_default();
        let (still, other) = (is_still(pid, &started), is_still(pid, "1.0"));
        child.kill().unwrap();
        let zombie = is_still(pid, &started);
        child.wait().unwrap();
        assert_eq!(seen.as_ref().map(|p| p.ppid), Some(std::process::id()));
        assert_eq!(listed.map(|p| p.stamp), Some(started.clone()));
        assert!(still && !other);
        assert!(!is_still(pid, &started), "gone (and as a zombie: {zombie})");
    }

    #[test]
    fn what_a_process_started_is_known_after_it_is_gone_but_not_past_a_reboot() {
        let child = |parent| Process { stamp: "9.0/12@now".into(), parent: Some(parent), ..Process::default() };
        assert!(child(7).came_from("8.0/7@now"));
        for (parent, stamp) in [(8, "8.0/7@now"), (7, "8.0/7@before"), (7, "8@now"), (0, "8.0/7@now")] {
            assert!(!child(parent).came_from(stamp), "{parent} {stamp}");
        }
        let mut shell = Command::new("sh").args(["-c", "sleep 30 & echo $!"]).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let stamp = stamp(shell.id()).unwrap_or_default();
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(shell.stdout.take().unwrap()), &mut line).unwrap();
        shell.wait().unwrap();
        let sleep = look(line.trim().parse().unwrap()).unwrap();
        signal(sleep.pid, libc::SIGKILL).unwrap();
        assert!(!stamp.is_empty());
        assert_eq!(sleep.came_from(&stamp), cfg!(target_os = "macos"));
    }

    #[test]
    fn nothing_is_ever_sent_to_everyone_or_to_the_first_process() {
        for pid in [0, 1, u32::MAX] {
            assert!(signal(pid, 0).is_err(), "{pid}");
        }
    }
}
