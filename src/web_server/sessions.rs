//! Each running instance's helper sessions, the Node server's
//! `web/server/sessions.ts` ported: `sessions.list` every [`POLL`] for the
//! rows a terminal can open in (`status::terminal_ready`, with a root), on
//! one daemon connection per poll, so the page shows what runs in the
//! container (sessions other browsers or the CLI started too), not only
//! its own tabs. An instance whose listing fails keeps its last sessions;
//! a poll that can't reach the daemon changes nothing. A change is
//! published to the [`Hub`] once. [`Sessions::refresh`] asks for a poll at
//! once (after a session ended); asked mid-poll, one more runs after it.
//! `session ls`'s attached column isn't kept: a client a runtime left
//! behind stays "attached" until the next attach displaces it.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};

use super::daemon::Daemon;
use super::events::Hub;
use super::status::terminal_ready;

pub const POLL: Duration = Duration::from_secs(3);
pub const TERMINAL_ENV: [&str; 2] = ["TERM=xterm-256color", "COLORTERM=truecolor"];
pub const LOGIN_SHELL: [&str; 3] = [
    "sh",
    "-lc",
    "command -v zsh >/dev/null 2>&1 && exec zsh -l; command -v bash >/dev/null 2>&1 && exec bash -l; exec sh -l",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionInfo {
    pub id: String,
    pub program: &'static str,
    pub command: String,
    pub started: String,
}

pub type View = BTreeMap<String, Vec<SessionInfo>>;
pub type Rows = Arc<dyn Fn() -> Vec<Value> + Send + Sync>;

pub struct Sessions {
    daemon: Arc<dyn Daemon>,
    rows: Rows,
    hub: Arc<Hub>,
    view: Mutex<View>,
    again: Mutex<bool>,
    wake: Condvar,
}

impl Sessions {
    pub fn new(daemon: Arc<dyn Daemon>, rows: Rows, hub: Arc<Hub>) -> Sessions {
        Sessions { daemon, rows, hub, view: Mutex::new(View::new()), again: Mutex::new(false), wake: Condvar::new() }
    }

    fn view_lock(&self) -> MutexGuard<'_, View> {
        self.view.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn view(&self) -> View {
        self.view_lock().clone()
    }

    pub fn start(self: &Arc<Self>) {
        let sessions = self.clone();
        thread::spawn(move || {
            loop {
                sessions.poll();
                let again = sessions.again.lock().unwrap_or_else(|e| e.into_inner());
                let mut again = sessions.wake.wait_timeout_while(again, POLL, |a| !*a).unwrap_or_else(|e| e.into_inner()).0;
                *again = false;
            }
        });
    }

    pub fn refresh(&self) {
        *self.again.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.wake.notify_all();
    }

    pub fn poll(&self) {
        let targets: Vec<(String, String)> = (self.rows)()
            .iter()
            .filter(|r| terminal_ready(r))
            .filter_map(|r| Some((r["root"].as_str()?.to_string(), r["name"].as_str()?.to_string())))
            .collect();
        let mut listed: BTreeMap<&str, Option<Vec<String>>> = BTreeMap::new();
        if !targets.is_empty() {
            let Ok(mut link) = self.daemon.link() else { return };
            for (root, name) in &targets {
                let lines = link.call("sessions.list", json!({ "root": root, "instance": name })).ok().and_then(|answer| {
                    answer["sessions"].as_array().map(|lines| lines.iter().filter_map(|l| l.as_str().map(str::to_string)).collect())
                });
                listed.insert(name, lines);
            }
        }
        let mut view = self.view_lock();
        let mut next = View::new();
        for (_, name) in &targets {
            let sessions = match listed.get(name.as_str()) {
                Some(Some(lines)) => running(lines),
                _ => view.get(name).cloned().unwrap_or_default(),
            };
            if !sessions.is_empty() {
                next.insert(name.clone(), sessions);
            }
        }
        if next == *view {
            return;
        }
        *view = next;
        drop(view);
        self.hub.changed();
    }
}

pub fn is_session_id(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 15 && b[..10].iter().all(u8::is_ascii_digit) && b[10] == b'-' && b[11..].iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn running_line(line: &str) -> Option<SessionInfo> {
    let (id, rest) = line.split_once(' ')?;
    let rest = rest.strip_prefix("running ")?;
    let (attached, rest) = rest.split_once(' ')?;
    if !is_session_id(id) || !matches!(attached, "attached" | "detached" | "-") {
        return None;
    }
    let (started, command) = rest.split_once(' ').unwrap_or((rest, ""));
    if started.is_empty() || started.contains(char::is_whitespace) || line.contains(['\n', '\r']) {
        return None;
    }
    Some(SessionInfo { id: id.into(), program: program_of(command), command: command.into(), started: started.into() })
}

pub fn running(lines: &[String]) -> Vec<SessionInfo> {
    lines.iter().filter_map(|l| running_line(l)).collect()
}

pub fn program_of(command: &str) -> &'static str {
    let ours = format!("env {} ", TERMINAL_ENV.join(" "));
    let shell: String = format!("{} {}", LOGIN_SHELL[..2].join(" "), LOGIN_SHELL[2]).chars().take(24).collect();
    match command.strip_prefix(&ours) {
        Some("zidane") => "zidane",
        Some(rest) if rest.starts_with(&shell) => "shell",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::api::PairingOpened;
    use crate::web_server::daemon::{DaemonError, Link, OnNote, VerbFailed, Waiter};
    use crate::web_server::status::row;

    const SHELL_ARGV: &str = "env TERM=xterm-256color COLORTERM=truecolor sh -lc command -v zsh >/dev/null 2>&1 && exec zsh -l; command -v bash >/dev/null 2>&1 && exec bash -l; exec sh -l";
    const ZIDANE_ARGV: &str = "env TERM=xterm-256color COLORTERM=truecolor zidane";

    fn lines(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|l| l.to_string()).collect()
    }

    #[test]
    fn running_keeps_running_sessions_oldest_first_with_what_started_them() {
        let listed = lines(&[
            &format!("1797321982-0921 running attached 2026-12-15T08:06:22Z {SHELL_ARGV}"),
            "1797321990-0001 exited 0 - 2026-12-15T08:06:30Z bash",
            "1797321991-0002 killed 9 - 2026-12-15T08:06:31Z bash",
            "1797321992-0003 lost - 2026-12-15T08:06:32Z bash",
            &format!("1797324255-2357 running detached 2026-12-15T08:44:15Z {ZIDANE_ARGV}"),
            "1797324256-2358 running detached 2026-12-15T08:44:16Z",
            "1797324257-ZZZZ running detached 2026-12-15T08:44:16Z bash",
            "1797324258-2359 running sideways 2026-12-15T08:44:16Z bash",
            "garbage",
        ]);
        let info = |id: &str, started: &str, command: &str, program| SessionInfo { id: id.into(), started: started.into(), command: command.into(), program };
        assert_eq!(
            running(&listed),
            [
                info("1797321982-0921", "2026-12-15T08:06:22Z", SHELL_ARGV, "shell"),
                info("1797324255-2357", "2026-12-15T08:44:15Z", ZIDANE_ARGV, "zidane"),
                info("1797324256-2358", "2026-12-15T08:44:16Z", "", "other"),
            ]
        );
    }

    #[test]
    fn program_of_names_only_what_the_page_starts_even_cut_short_by_session_ls() {
        assert_eq!(program_of(&format!("{}…", &SHELL_ARGV[..100])), "shell");
        assert_eq!(program_of(ZIDANE_ARGV), "zidane");
        assert_eq!(program_of("zidane"), "other");
        assert_eq!(program_of(&format!("{ZIDANE_ARGV} --resume")), "other");
        assert_eq!(program_of("bash -l"), "other");
    }

    #[test]
    fn a_session_id_is_ten_digits_a_dash_and_four_lowercase_hex() {
        assert!(is_session_id("1797262784-0a1f"));
        for bad in ["../x", "1797262784-0A1F", "179726278-0a1f", "1797262784-0a1", "1797262784_0a1f", ""] {
            assert!(!is_session_id(bad), "{bad}");
        }
    }

    #[derive(Default)]
    struct Listing {
        answers: Mutex<Vec<Value>>,
        asked: Mutex<Vec<Vec<String>>>,
        polling: Mutex<bool>,
        hold: Mutex<bool>,
        released: Condvar,
    }

    struct ListingLink(Arc<Listing>, Value);

    impl Link for ListingLink {
        fn call(&mut self, method: &str, params: Value) -> Result<Value, DaemonError> {
            assert_eq!(method, "sessions.list");
            self.0.asked.lock().unwrap().last_mut().unwrap().push(params["instance"].as_str().unwrap().to_string());
            match &self.1[params["instance"].as_str().unwrap()] {
                Value::Null => Err(DaemonError::Refused { code: "internal".into(), message: "no helper".into() }),
                lines => Ok(json!({ "sessions": lines })),
            }
        }
        fn next(&mut self, _: Duration) -> Result<Option<(String, Value)>, DaemonError> {
            unreachable!()
        }
    }

    impl Daemon for Arc<Listing> {
        fn open(&self, _: &str, _: &str) -> Result<PairingOpened, DaemonError> {
            unreachable!()
        }
        fn waiter(&self) -> Result<Box<dyn Waiter>, DaemonError> {
            unreachable!()
        }
        fn verify(&self, _: &str) -> Result<Option<String>, DaemonError> {
            unreachable!()
        }
        fn link(&self) -> Result<Box<dyn Link>, DaemonError> {
            *self.polling.lock().unwrap() = true;
            let mut hold = self.hold.lock().unwrap();
            while *hold {
                hold = self.released.wait(hold).unwrap();
            }
            drop(hold);
            *self.polling.lock().unwrap() = false;
            self.asked.lock().unwrap().push(Vec::new());
            let mut answers = self.answers.lock().unwrap();
            let answer = if answers.is_empty() { json!({}) } else { answers.remove(0) };
            Ok(Box::new(ListingLink(self.clone(), answer)))
        }
        fn run_verb(&self, _: &str, _: Value, _: &mut OnNote) -> Result<(), VerbFailed> {
            unreachable!()
        }
    }

    fn line(id: &str) -> String {
        format!("{id} running detached 2026-12-15T08:06:22Z {ZIDANE_ARGV}")
    }

    fn setup(rows: Arc<Mutex<Vec<Value>>>, answers: Vec<Value>) -> (Arc<Sessions>, Arc<Listing>, Arc<Hub>) {
        let listing = Arc::new(Listing { answers: Mutex::new(answers), ..Listing::default() });
        let hub = Arc::new(Hub::default());
        let rows: Rows = Arc::new(move || rows.lock().unwrap().clone());
        (Arc::new(Sessions::new(Arc::new(listing.clone()), rows, hub.clone())), listing, hub)
    }

    fn changes(hub: &Hub, sub: u64) -> bool {
        hub.queued_change(sub)
    }

    #[test]
    fn only_running_instances_with_a_root_are_listed_and_a_change_is_told_once() {
        let rows = vec![row("a", json!({})), row("b", json!({"status": {"state": "exited", "text": "Exited"}})), row("c", json!({"root": null}))];
        let same = json!({ "a": [line("1797321982-0921")] });
        let (sessions, listing, hub) = setup(Arc::new(Mutex::new(rows)), vec![same.clone(), same]);
        let sub = hub.subscribe();
        sessions.poll();
        assert!(changes(&hub, sub.id));
        sessions.poll();
        assert!(!changes(&hub, sub.id));
        assert_eq!(*listing.asked.lock().unwrap(), [vec!["a".to_string()], vec!["a".to_string()]]);
        assert_eq!(sessions.view().keys().collect::<Vec<_>>(), ["a"]);
    }

    #[test]
    fn a_failed_listing_keeps_the_last_sessions_and_a_stopped_instance_drops_them() {
        let rows = Arc::new(Mutex::new(vec![row("a", json!({})), row("b", json!({}))]));
        let answers = vec![json!({ "a": [line("1797321982-0921")], "b": [line("1797321982-0922")] }), json!({ "a": null, "b": [] })];
        let (sessions, _, _) = setup(rows.clone(), answers);
        sessions.poll();
        sessions.poll();
        assert_eq!(sessions.view().keys().collect::<Vec<_>>(), ["a"]);
        rows.lock().unwrap()[0] = row("a", json!({"status": {"state": "exited", "text": "Exited"}}));
        sessions.poll();
        assert!(sessions.view().is_empty());
    }

    #[test]
    fn a_refresh_asked_mid_poll_runs_once_the_poll_ends() {
        let (sessions, listing, _) = setup(Arc::new(Mutex::new(vec![row("a", json!({}))])), vec![]);
        *listing.hold.lock().unwrap() = true;
        sessions.start();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !*listing.polling.lock().unwrap() {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        sessions.refresh();
        sessions.refresh();
        *listing.hold.lock().unwrap() = false;
        listing.released.notify_all();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while listing.asked.lock().unwrap().len() < 2 {
            assert!(std::time::Instant::now() < deadline, "the asked-for poll never ran");
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(200));
        assert_eq!(listing.asked.lock().unwrap().len(), 2, "two refreshes asked mid-poll run once");
    }
}
