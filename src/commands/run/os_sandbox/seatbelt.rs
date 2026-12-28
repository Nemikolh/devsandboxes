//! The policy as a Seatbelt profile, for macOS's `sandbox-exec`
//! (docs/architecture/instances/os-sandbox.md, *macOS*). Pure.
//!
//! The last rule matching an operation decides, so the policy's order, outer
//! paths first, is the profile's. Seatbelt sees where a path leads, symlinks
//! followed, and the names as they are on disk; only a file that doesn't
//! exist yet is seen as whoever creates it spells it, so on a disk that
//! ignores case its rule has to as well ([`any_case`]).
//!
//! A run's profile is the only one that may look its own name up: that is
//! how what belongs to it is found from outside (`on_host`).

use std::path::Path;

use super::policy::{Access, Kind, Policy, Rule};
use crate::on_host::RUN_NAME;

const TIOCSTI: &str = "(ioctl-command (_IO \"t\" 114))";

const SERVICES: &str = r#"(version 1)
(allow default)
(deny signal)
(allow signal (target same-sandbox))
(deny process-info*)
(allow process-info* (target same-sandbox))
(deny sysctl-read (sysctl-name-prefix "kern.procargs"))
(deny appleevent-send)
(deny lsopen)
(deny job-creation)
(deny user-preference-write)
(deny mach-priv-task-port)
(deny mach-lookup (global-name "com.apple.SecurityServer") (global-name "com.apple.securityd.xpc") (global-name "com.apple.pasteboard.1"))
"#;

pub(super) const OTHERS_IN_TEMP: [&str; 5] = ["com.apple.launchd.", "ssh-", "tmux-", "vscode-", "podman"];

pub(super) fn profile(policy: &Policy, run: &str) -> String {
    let mut out = String::from(SERVICES);
    let mut line = |text: String| {
        out.push_str(&text);
        out.push('\n');
    };
    line(format!("(deny file-ioctl {TIOCSTI})"));
    line(format!("(deny mach-lookup (global-name-prefix {}))", quoted(RUN_NAME)));
    line(format!("(allow mach-lookup (global-name {}))", quoted(&format!("{RUN_NAME}{run}"))));
    line("(deny file-write*)".into());
    line("(allow file-write* (subpath \"/dev\"))".into());
    line(socket("deny", &subpath(&policy.home)));
    line(socket("deny", &format!("(regex {})", quoted(r"^/private/var/run/com\.apple\.launchd\."))));
    for rule in &policy.rules {
        rule_lines(rule).into_iter().for_each(&mut line);
    }
    for way in policy.ways_through() {
        line(format!("(allow file-read-metadata {})", literal(&way)));
    }
    for pin in &policy.pins {
        line(format!("(deny file-write-unlink {})", literal(pin)));
    }
    for path in &policy.closed_sockets {
        line(format!("(deny file-write* {})", literal(path)));
        line(socket("deny", &literal(path)));
    }
    for path in &policy.open_sockets {
        line(format!("(allow file-read* {})", literal(path)));
        line(socket("allow", &literal(path)));
    }
    out
}

fn rule_lines(rule: &Rule) -> Vec<String> {
    let at = subpath(&rule.path);
    match rule.access {
        Access::Writable => vec![format!("(allow file-read* file-write* {at})"), socket("allow", &at)],
        Access::SharedTemp => {
            let names = OTHERS_IN_TEMP.map(|n| escaped(n)).join("|");
            let others = format!("(regex {})", quoted(&format!("^{}/({names})", escaped(&text(&rule.path)))));
            vec![
                format!("(allow file-read* file-write* {at})"),
                socket("allow", &at),
                format!("(deny file-read* file-write* {others})"),
                socket("deny", &others),
            ]
        }
        Access::ReadOnly if rule.kind == Kind::Absent => vec![format!("(deny file-write* {})", any_case(&rule.path))],
        Access::ReadOnly => vec![format!("(allow file-read* {at})"), format!("(deny file-write* {at})")],
        Access::Hidden => vec![format!("(deny file-read* file-write* {at})"), socket("deny", &at)],
    }
}

fn socket(verdict: &str, filter: &str) -> String {
    format!("({verdict} network-outbound (remote unix-socket {filter}))")
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn subpath(path: &Path) -> String {
    format!("(subpath {})", quoted(&text(path)))
}

fn literal(path: &Path) -> String {
    format!("(literal {})", quoted(&text(path)))
}

fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn escaped(s: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '/' || c == '_' || !c.is_ascii();
    s.chars().flat_map(|c| (!plain(c)).then_some('\\').into_iter().chain([c])).collect()
}

fn any_case(path: &Path) -> String {
    let dir = path.parent().map(text).unwrap_or_default();
    let name: String = path.file_name().unwrap_or_default().to_string_lossy().chars().map(either_case).collect();
    format!("(regex {})", quoted(&format!("^{}/{name}(/|$)", escaped(dir.trim_end_matches('/')))))
}

fn either_case(c: char) -> String {
    match c.is_ascii_alphabetic() {
        true => format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase()),
        false => escaped(&c.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::policy::tests::sample;
    use super::*;

    #[test]
    fn a_profile_goes_from_the_outside_in() {
        let profile = profile(&sample(), "1790000000-a1b2");
        let at = |line: &str| profile.lines().position(|l| l == line).unwrap_or_else(|| panic!("no {line} in\n{profile}"));
        let order = [
            "(deny mach-lookup (global-name-prefix \"devsandbox.run.\"))",
            "(allow mach-lookup (global-name \"devsandbox.run.1790000000-a1b2\"))",
            "(deny file-write*)",
            "(deny network-outbound (remote unix-socket (subpath \"/home/u\")))",
            "(deny file-read* file-write* (subpath \"/home/u/.data\"))",
            "(allow file-read* file-write* (subpath \"/home/u/app\"))",
            "(allow network-outbound (remote unix-socket (subpath \"/home/u/app\")))",
            "(deny file-write* (regex \"^/home/u/app/\\\\.git/[cC][oO][mM][mM][oO][nN][dD][iI][rR](/|$)\"))",
            "(deny file-write* (subpath \"/home/u/app/.git/config\"))",
            "(allow file-read* (subpath \"/home/u/.data/on-host/web/ca\"))",
            "(deny file-write* (subpath \"/home/u/.data/on-host/web/ca\"))",
            "(allow file-read* file-write* (subpath \"/home/u/.data/on-host/web/tmp\"))",
            "(allow file-read-metadata (literal \"/home/u/.data/on-host\"))",
            "(deny file-write-unlink (literal \"/home/u/app/.git\"))",
            "(deny network-outbound (remote unix-socket (literal \"/srv/agent.sock\")))",
        ];
        let found: Vec<usize> = order.iter().map(|l| at(l)).collect();
        assert!(found.is_sorted(), "{found:?} in\n{profile}");
    }

    #[test]
    fn a_path_never_ends_its_own_string() {
        for (path, want) in [
            ("/a b/c", "(subpath \"/a b/c\")"),
            ("/q\"q", "(subpath \"/q\\\"q\")"),
            ("/b\\s", "(subpath \"/b\\\\s\")"),
            ("/x\\\")(allow file-write*)", "(subpath \"/x\\\\\\\")(allow file-write*)\")"),
        ] {
            assert_eq!(subpath(Path::new(path)), want);
        }
        assert_eq!(any_case(Path::new("/a.b (c)/x-1")), "(regex \"^/a\\\\.b\\\\ \\\\(c\\\\)/[xX]\\\\-1(/|$)\")");
    }

    #[test]
    fn a_shared_temp_dir_keeps_other_programs_sockets_shut() {
        let lines = rule_lines(&Rule::new("/private/tmp", Access::SharedTemp, Kind::Dir)).join("\n");
        let others = "(regex \"^/private/tmp/(com\\\\.apple\\\\.launchd\\\\.|ssh\\\\-|tmux\\\\-|vscode\\\\-|podman)\")";
        assert!(lines.contains(&format!("(deny file-read* file-write* {others})")), "{lines}");
        assert!(lines.ends_with(&format!("(deny network-outbound (remote unix-socket {others}))")), "{lines}");
    }
}
