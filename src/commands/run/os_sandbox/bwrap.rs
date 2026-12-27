//! The policy as bubblewrap's arguments, for Linux
//! (docs/architecture/instances/os-sandbox.md, *Linux*), and the seccomp
//! filter that goes with them. Pure.
//!
//! A mount hides what an earlier one put below it, so all of them go outer
//! paths first. `/tmp`, `/var/tmp` and `/run` are private: what the policy
//! hides there is already gone, and a folder that lives there is put back.
//!
//! The filter refuses the two ioctls that type into the terminal, which
//! would run what they type in the user's shell once the command ends. It
//! tells the calling conventions of a kernel apart: the same call has other
//! numbers for a 32-bit program.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::policy::{Access, Kind, Policy, depth};

pub(super) const ENTER: &str = "/run/devsandbox/enter";

pub(super) const NAMESPACES: [&str; 6] =
    ["--unshare-pid", "--unshare-ipc", "--unshare-uts", "--unshare-cgroup-try", "--cap-drop", "ALL"];

pub(super) const FROM_RUN: [&str; 9] = [
    "/run/systemd/resolve",
    "/run/NetworkManager",
    "/run/resolvconf",
    "/run/nscd",
    "/run/current-system",
    "/run/booted-system",
    "/run/opengl-driver",
    "/run/opengl-driver-32",
    "/run/wrappers",
];

pub(super) struct Linux<'a> {
    pub policy: &'a Policy,
    pub temp: &'a Path,
    pub private: &'a [PathBuf],
    pub devices: &'a [PathBuf],
    pub enter: &'a Path,
    pub uid: u32,
    pub folder: &'a Path,
    pub env: &'a BTreeMap<OsString, OsString>,
}

pub(super) fn runtime_dir(uid: u32) -> PathBuf {
    PathBuf::from(format!("/run/user/{uid}"))
}

fn words<const N: usize>(parts: [&OsStr; N]) -> Vec<OsString> {
    parts.map(OsStr::to_os_string).to_vec()
}

fn mount(how: &str, from: &Path, to: &Path) -> Vec<OsString> {
    words([how.as_ref(), from.as_os_str(), to.as_os_str()])
}

impl Linux<'_> {
    pub(super) fn args(&self) -> Vec<OsString> {
        let mut out = mount("--ro-bind", Path::new("/"), Path::new("/"));
        out.extend(NAMESPACES.map(OsString::from));
        out.extend(["--proc", "/proc", "--dev", "/dev"].map(OsString::from));
        for device in self.devices {
            out.extend(mount("--dev-bind-try", device, device));
        }
        let mut mounts = self.private_mounts();
        mounts.extend(self.policy_mounts());
        mounts.sort_by_key(|(at, _)| depth(at));
        out.extend(mounts.into_iter().flat_map(|(_, args)| args));
        for rule in self.policy.rules.iter().filter(|r| r.access == Access::Hidden && r.kind == Kind::Dir) {
            if !self.already_gone(&rule.path) {
                out.extend(words(["--remount-ro".as_ref(), rule.path.as_os_str()]));
            }
        }
        for (name, value) in self.env {
            if !name.is_empty() && !name.to_string_lossy().contains('=') {
                out.extend(words(["--setenv".as_ref(), name, value]));
            }
        }
        out.extend(words(["--chdir".as_ref(), self.folder.as_os_str()]));
        out
    }

    fn private(&self) -> impl Iterator<Item = &PathBuf> {
        self.private.iter().filter(|p| self.policy.access(p).is_none())
    }

    fn already_gone(&self, path: &Path) -> bool {
        let around = path.parent().and_then(|p| self.policy.access(p));
        around.is_none() && self.private().any(|p| path.starts_with(p))
    }

    fn private_mounts(&self) -> Vec<(PathBuf, Vec<OsString>)> {
        let mut out = Vec::new();
        for dir in self.private() {
            if dir != Path::new("/run") {
                out.push((dir.clone(), mount("--bind", self.temp, dir)));
                continue;
            }
            out.push((dir.clone(), words(["--tmpfs".as_ref(), dir.as_os_str()])));
            out.extend(FROM_RUN.map(|p| (p.into(), mount("--ro-bind-try", Path::new(p), Path::new(p)))));
        }
        let own = runtime_dir(self.uid);
        out.push((own.clone(), words(["--perms".as_ref(), "0700".as_ref(), "--dir".as_ref(), own.as_os_str()])));
        out.push((ENTER.into(), mount("--ro-bind", self.enter, Path::new(ENTER))));
        out
    }

    fn policy_mounts(&self) -> Vec<(PathBuf, Vec<OsString>)> {
        let null = Path::new("/dev/null");
        let mut out: Vec<(PathBuf, Vec<OsString>)> = Vec::new();
        for rule in &self.policy.rules {
            let at = &rule.path;
            let args = match (rule.access, rule.kind) {
                (_, Kind::Absent | Kind::Link) => continue,
                (Access::Hidden, _) if self.already_gone(at) => continue,
                (Access::Hidden, Kind::Dir) => words(["--tmpfs".as_ref(), at.as_os_str()]),
                (Access::Hidden, Kind::File) => mount("--ro-bind", null, at),
                (Access::ReadOnly, _) => mount("--ro-bind", at, at),
                (Access::Writable | Access::SharedTemp, _) => mount("--bind", at, at),
            };
            out.push((at.clone(), args));
        }
        let ruled = |p: &PathBuf| self.policy.rules.iter().any(|r| r.path == *p);
        out.extend(self.policy.pins.iter().filter(|p| !ruled(p)).map(|p| (p.clone(), mount("--bind", p, p))));
        let closed = self.policy.closed_sockets.iter().filter(|s| self.policy.access(s) != Some(Access::Hidden) && !self.already_gone(s));
        out.extend(closed.map(|s| (s.clone(), mount("--ro-bind", null, s))));
        out.extend(self.policy.open_sockets.iter().map(|s| (s.clone(), mount("--bind-try", s, s))));
        out
    }
}

const X86_64: u32 = 0xC000_003E;
const I386: u32 = 0x4000_0003;
const AARCH64: u32 = 0xC000_00B7;
const ARM: u32 = 0x4000_0028;
const X32_BIT: u32 = 0x4000_0000;
const TIOCSTI: u32 = 0x5412;
const TIOCLINUX: u32 = 0x541C;

const LOAD: u16 = 0x20;
const AND: u16 = 0x54;
const IF_EQUAL: u16 = 0x15;
const RETURN: u16 = 0x06;
const NUMBER: u32 = 0;
const ARCH: u32 = 4;
const SECOND_ARG: u32 = 24;
const ALLOWED: u32 = 0x7FFF_0000;
const NOT_PERMITTED: u32 = 0x0005_0001;

const ARGUMENT: usize = 13;
const ALLOW: usize = 16;
const REFUSE: usize = 17;

const FILTER: [(u16, u32, usize, usize); 18] = [
    (LOAD, ARCH, 0, 0),
    (IF_EQUAL, X86_64, 2, 6),
    (LOAD, NUMBER, 0, 0),
    (AND, !X32_BIT, 0, 0),
    (IF_EQUAL, 16, ARGUMENT, 5),
    (IF_EQUAL, 514, ARGUMENT, ALLOW),
    (IF_EQUAL, AARCH64, 7, 9),
    (LOAD, NUMBER, 0, 0),
    (IF_EQUAL, 29, ARGUMENT, ALLOW),
    (IF_EQUAL, I386, 11, 10),
    (IF_EQUAL, ARM, 11, REFUSE),
    (LOAD, NUMBER, 0, 0),
    (IF_EQUAL, 54, ARGUMENT, ALLOW),
    (LOAD, SECOND_ARG, 0, 0),
    (IF_EQUAL, TIOCSTI, REFUSE, 15),
    (IF_EQUAL, TIOCLINUX, REFUSE, ALLOW),
    (RETURN, ALLOWED, 0, 0),
    (RETURN, NOT_PERMITTED, 0, 0),
];

pub(super) fn typing_filter() -> Vec<u8> {
    let mut out = Vec::with_capacity(FILTER.len() * 8);
    for (at, (code, value, yes, no)) in FILTER.into_iter().enumerate() {
        let jump = |to: usize| if code == IF_EQUAL { (to - at - 1) as u8 } else { 0 };
        out.extend(code.to_ne_bytes());
        out.extend([jump(yes), jump(no)]);
        out.extend(value.to_ne_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::policy::tests::sample;
    use super::super::policy::Rule;
    use super::*;

    fn lines(policy: &Policy, folder: &str, env: &[(&str, &str)]) -> Vec<String> {
        let env = env.iter().map(|(k, v)| (k.into(), v.into())).collect();
        let linux = Linux {
            policy,
            temp: Path::new("/data/web/tmp"),
            private: &["/tmp".into(), "/var/tmp".into(), "/run".into()],
            devices: &["/dev/kvm".into()],
            enter: Path::new("/usr/bin/devsandbox"),
            uid: 1000,
            folder: Path::new(folder),
            env: &env,
        };
        let mut out: Vec<String> = Vec::new();
        for arg in linux.args() {
            let arg = arg.into_string().unwrap();
            match out.last_mut() {
                Some(last) if !arg.starts_with("--") => *last += &format!(" {arg}"),
                _ => out.push(arg),
            }
        }
        out
    }

    #[test]
    fn mounts_go_from_the_outside_in_and_hidden_dirs_end_up_read_only() {
        let got = lines(&sample(), "/home/u/app", &[("A", "b c")]);
        let at = |line: &str| got.iter().position(|l| l == line).unwrap_or_else(|| panic!("no {line} in {got:#?}"));
        let order = [
            "--ro-bind / /",
            "--proc /proc",
            "--dev /dev",
            "--dev-bind-try /dev/kvm /dev/kvm",
            "--bind /data/web/tmp /tmp",
            "--tmpfs /run",
            "--ro-bind /usr/bin/devsandbox /run/devsandbox/enter",
            "--ro-bind /home/u/app/.git/config /home/u/app/.git/config",
            "--ro-bind /home/u/.data/on-host/web/ca /home/u/.data/on-host/web/ca",
            "--remount-ro /home/u/.data",
            "--setenv A b c",
            "--chdir /home/u/app",
        ];
        let found: Vec<usize> = order.iter().map(|l| at(l)).collect();
        assert!(found.is_sorted(), "{found:?} in {got:#?}");
        assert!(at("--bind /home/u/app /home/u/app") < at("--bind /home/u/app/.git /home/u/app/.git"));
        assert!(at("--bind /home/u/app/.git /home/u/app/.git") < at("--ro-bind /home/u/app/.git/hooks /home/u/app/.git/hooks"));
        assert!(at("--tmpfs /home/u/.data") < at("--bind /home/u/.data/on-host/web/tmp /home/u/.data/on-host/web/tmp"));
        assert!(at("--ro-bind /dev/null /home/u/.netrc") > 0 && at("--ro-bind /dev/null /srv/agent.sock") > 0);
        assert!(!got.iter().any(|l| l.contains("commondir")), "a file that isn't there can't be mounted: {got:#?}");
        for never in ["--die-with-parent", "--new-session"] {
            assert!(!got.iter().any(|l| l == never), "{never}");
        }
    }

    #[test]
    fn a_folder_under_a_private_dir_is_put_back_and_what_is_hidden_there_needs_nothing() {
        let rules = vec![
            Rule::new("/tmp/u/app", Access::Writable, Kind::Dir),
            Rule::new("/tmp/u/.ssh", Access::Hidden, Kind::Dir),
            Rule::new("/tmp/u/app/.git/config", Access::ReadOnly, Kind::File),
            Rule::new("/run/user/1000/devsandbox", Access::Hidden, Kind::Dir),
        ];
        let policy = Policy::new(Path::new("/tmp/u"), rules, vec!["/run/user/1000/bus".into()], Vec::new()).unwrap();
        let got = lines(&policy, "/tmp/u/app", &[]);
        let at = |line: &str| got.iter().position(|l| l == line).unwrap_or_else(|| panic!("no {line} in {got:#?}"));
        assert!(at("--bind /data/web/tmp /tmp") < at("--bind /tmp/u/app /tmp/u/app"));
        assert!(at("--bind /tmp/u/app /tmp/u/app") < at("--ro-bind /tmp/u/app/.git/config /tmp/u/app/.git/config"));
        assert!(!got.iter().any(|l| l.contains(".ssh") || l.contains("1000/devsandbox") || l.contains("1000/bus")), "{got:#?}");
    }

    #[test]
    fn a_private_dir_asked_for_as_writable_is_the_hosts() {
        let policy = Policy::new(Path::new("/h"), vec![Rule::new("/tmp", Access::Writable, Kind::Dir)], Vec::new(), Vec::new()).unwrap();
        let got = lines(&policy, "/srv/app", &[]);
        assert!(got.contains(&"--bind /tmp /tmp".to_string()) && !got.contains(&"--bind /data/web/tmp /tmp".to_string()), "{got:#?}");
    }

    fn verdict(arch: u32, number: u32, second: u64) -> u32 {
        let mut data = Vec::new();
        for word in [number, arch, 0, 0, 0, 0, second as u32, (second >> 32) as u32] {
            data.extend(word.to_ne_bytes());
        }
        let program = typing_filter();
        let word = |bytes: &[u8]| u32::from_ne_bytes(bytes.try_into().unwrap());
        let (mut at, mut held) = (0, 0);
        loop {
            let op = &program[at * 8..at * 8 + 8];
            let value = word(&op[4..]);
            at += 1;
            match u16::from_ne_bytes([op[0], op[1]]) {
                LOAD => held = word(&data[value as usize..value as usize + 4]),
                AND => held &= value,
                IF_EQUAL => at += usize::from(if held == value { op[2] } else { op[3] }),
                RETURN => return value,
                other => panic!("unknown instruction {other:#x}"),
            }
        }
    }

    #[test]
    fn nothing_types_into_the_terminal_whatever_the_calling_convention() {
        let ioctl = [(X86_64, 16), (X86_64, 514), (X86_64, X32_BIT | 514), (X86_64, X32_BIT | 16), (I386, 54), (AARCH64, 29), (ARM, 54)];
        for (arch, number) in ioctl {
            for typing in [u64::from(TIOCSTI), u64::from(TIOCLINUX), 0xdead_0000_0000 | u64::from(TIOCSTI)] {
                assert_eq!(verdict(arch, number, typing), NOT_PERMITTED, "{arch:#x} {number} {typing:#x}");
            }
            assert_eq!(verdict(arch, number, 0x5413), ALLOWED, "the window's size");
        }
        for (arch, number) in [(X86_64, 1), (X86_64, 54), (I386, 16), (AARCH64, 16), (ARM, 29)] {
            assert_eq!(verdict(arch, number, u64::from(TIOCSTI)), ALLOWED, "another call: {arch:#x} {number}");
        }
        assert_eq!(verdict(0xC000_0016, 54, 0), NOT_PERMITTED, "an unknown convention");
    }
}
