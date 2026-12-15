use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

const T: Timing = Timing {
    first: Duration::from_millis(50),
    cap: Duration::from_millis(200),
    reset: Duration::from_secs(10),
    grace: Duration::from_secs(1),
    tick: Duration::from_millis(10),
};

fn quiet(_: &str) {}

struct Harness {
    web: Web,
    seen: Arc<Mutex<Vec<WebStatus>>>,
    spawned: Arc<Mutex<Vec<(u16, WebReach)>>>,
}

fn sh(script: &str) -> Harness {
    let script = script.to_string();
    let spawned: Arc<Mutex<Vec<(u16, WebReach)>>> = Arc::default();
    let log = Arc::clone(&spawned);
    let spawn: Spawn = Arc::new(move |port, reach| {
        log.lock().unwrap().push((port, reach));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]);
        Ok(cmd)
    });
    with(spawn, spawned)
}

fn with(spawn: Spawn, spawned: Arc<Mutex<Vec<(u16, WebReach)>>>) -> Harness {
    let seen: Arc<Mutex<Vec<WebStatus>>> = Arc::default();
    let into = Arc::clone(&seen);
    let lan: Lan = Arc::new(|| Some(Ipv4Addr::new(192, 168, 0, 237)));
    let web = Web::new(7690, WebReach::Network, spawn, lan, T, Box::new(move |s| into.lock().unwrap().push(s)), quiet);
    Harness { web, seen, spawned }
}

fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dsv-web-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn gone(pid: u32) -> bool {
    (unsafe { libc::kill(pid as libc::pid_t, 0) }) != 0
}

#[test]
fn the_backoff_doubles_to_its_cap_and_resets_after_a_long_run() {
    let t = Timing::default();
    let mut b = Backoff::new(&t);
    let secs: Vec<u64> = (0..7).map(|_| b.after(Duration::from_secs(1), &t).as_secs()).collect();
    assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30]);
    assert_eq!(b.after(Duration::from_secs(59), &t), Duration::from_secs(30), "a short run keeps the cap");
    assert_eq!(b.after(Duration::from_secs(60), &t), Duration::from_secs(1), "a run of a minute resets it");
    assert_eq!(b.after(Duration::ZERO, &t), Duration::from_secs(2));
}

#[test]
fn tailscale_is_neither_offered_nor_started_until_the_daemon_runs_tailscale_serve() {
    let refused = format!("web reach tailscale: {}", crate::NOT_SUPPORTED_YET);
    assert_eq!(startable(WebReach::Tailscale), Err(refused.clone()));
    assert_eq!((startable(WebReach::Machine), startable(WebReach::Network)), (Ok(()), Ok(())));
    assert!(choices(7690, None).iter().all(|c| c.reach != "tailscale"));
    assert_eq!(serve_web()(7690, WebReach::Tailscale).err().map(|e| e.to_string()), Some(refused));
}

#[test]
fn it_runs_once_started_and_its_status_follows() {
    let h = sh("echo 'devsandbox web: http://127.0.0.1:7699/'; exec cat >/dev/null");
    let idle = h.web.status();
    assert_eq!((idle.enabled, idle.running, idle.pid, idle.restarts), (false, false, None, 0));
    assert_eq!(idle.urls, ["http://127.0.0.1:7690/", "http://192.168.0.237:7690/"], "where it would listen");
    assert_eq!(idle.reach, "network");
    assert_eq!(idle.choices, choices(7690, Some(Ipv4Addr::new(192, 168, 0, 237))));
    assert!(!h.web.wanted());

    h.web.start(7699, WebReach::Machine);
    assert!(h.web.wanted(), "held from the start");
    until("running", || h.web.status().running);
    let up = h.web.status();
    assert_eq!((up.enabled, up.port, up.reach.as_str(), up.error), (true, 7699, "machine", None));
    assert_eq!(up.urls, ["http://127.0.0.1:7699/"]);
    let pid = up.pid.unwrap();
    assert!(!gone(pid));
    assert_eq!(*h.spawned.lock().unwrap(), [(7699, WebReach::Machine)]);

    let stopped = h.web.stop();
    assert_eq!((stopped.enabled, stopped.running, stopped.pid), (false, false, None));
    assert!(gone(pid), "reaped");
    assert!(!h.web.wanted());
    let seen: Vec<(bool, bool, bool)> = h.seen.lock().unwrap().iter().map(|s| (s.enabled, s.pid.is_some(), s.running)).collect();
    assert_eq!(
        seen,
        [(true, false, false), (true, true, false), (true, true, true), (true, false, false), (false, false, false)],
        "wanted, spawned, listening, stopped, not wanted"
    );
}

#[test]
fn starting_again_where_it_runs_keeps_it_and_elsewhere_restarts_it() {
    let h = sh("echo up; exec cat >/dev/null");
    h.web.start(7699, WebReach::Network);
    until("running", || h.web.status().running);
    let pid = h.web.status().pid;
    h.web.start(7699, WebReach::Network);
    assert_eq!((h.web.status().pid, h.spawned.lock().unwrap().len()), (pid, 1), "same place: kept");
    h.web.start(7700, WebReach::Network);
    until("running again", || h.web.status().running);
    assert_eq!(h.spawned.lock().unwrap().len(), 2);
    assert_ne!(h.web.status().pid, pid);
    assert!(gone(pid.unwrap()), "the old run is stopped first");
    assert_eq!(h.web.status().port, 7700);
    h.web.start(7700, WebReach::Machine);
    until("running on this machine", || h.web.status().running);
    assert_eq!(h.spawned.lock().unwrap()[2], (7700, WebReach::Machine), "another reach: restarted");
    assert_eq!(h.web.status().reach, "machine");
    h.web.stop();
}

#[test]
fn the_choices_are_this_machine_and_the_network_with_their_addresses() {
    let lan = Some(Ipv4Addr::new(192, 168, 0, 237));
    let shown: Vec<(String, bool, Option<String>, Option<String>)> =
        choices(7699, lan).into_iter().map(|c| (c.reach, c.available, c.why, c.address)).collect();
    assert_eq!(
        shown,
        [
            ("machine".into(), true, None, Some("http://127.0.0.1:7699/".into())),
            ("network".into(), true, None, Some("http://192.168.0.237:7699/".into()))
        ]
    );
    let network = &choices(7699, None)[1];
    assert_eq!((network.available, network.address.as_deref()), (true, None), "no LAN address: still a choice, without an address");
}

#[test]
fn starting_again_while_it_starts_or_backs_off_keeps_that_run() {
    let h = sh("sleep 0.3; echo up; exec cat >/dev/null");
    h.web.start(7699, WebReach::Network);
    until("spawned", || h.web.status().pid.is_some());
    let pid = h.web.status().pid;
    h.web.start(7699, WebReach::Network);
    assert_eq!((h.web.status().pid, h.spawned.lock().unwrap().len()), (pid, 1), "still starting: kept");
    until("running", || h.web.status().running);
    h.web.stop();

    let h = sh("echo busy >&2; exit 1");
    h.web.start(7699, WebReach::Network);
    until("backing off after two runs", || h.web.status().restarts >= 1 && h.web.status().pid.is_none());
    let before = h.web.status().restarts;
    h.web.start(7699, WebReach::Network);
    let kept = h.web.status();
    assert!(kept.restarts >= before && kept.error.is_some(), "backoff and count kept: {kept:?}");
    h.web.stop();
}

#[test]
fn shutting_down_stops_the_child_but_leaves_it_wanted() {
    let h = sh("echo up; exec cat >/dev/null");
    h.web.start(7690, WebReach::Network);
    until("running", || h.web.status().running);
    let pid = h.web.status().pid.unwrap();
    h.web.shutdown();
    assert!(gone(pid));
    let s = h.web.status();
    assert_eq!((s.enabled, s.running, s.pid), (true, false, None));
    assert!(h.seen.lock().unwrap().iter().all(|s| s.enabled), "never published as disabled");
    h.web.start(7691, WebReach::Network);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.spawned.lock().unwrap().len(), 1, "a start after the shutdown spawns nothing");
}

#[test]
fn a_dead_server_is_started_again_with_a_backoff_and_says_why() {
    let h = sh("echo 'devsandbox: cannot listen on 0.0.0.0 port 7690: Address already in use' >&2; exit 1");
    h.web.start(7690, WebReach::Network);
    let started = Instant::now();
    until("three runs", || h.spawned.lock().unwrap().len() >= 3);
    assert!(started.elapsed() >= T.first + T.first * 2, "50 ms then 100 ms between runs: {:?}", started.elapsed());
    let s = h.web.status();
    assert!(s.enabled && !s.running && h.web.wanted(), "still wanted between runs: {s:?}");
    assert!(s.restarts >= 2, "{s:?}");
    assert_eq!(s.error.as_deref(), Some("devsandbox: cannot listen on 0.0.0.0 port 7690: Address already in use (exit 1)"));
    let seen = h.seen.lock().unwrap().clone();
    assert!(seen.iter().any(|s| s.error.is_some() && s.pid.is_none()), "a death is published: {seen:?}");
    let stopped = h.web.stop();
    assert!(!stopped.enabled && !h.web.wanted());
    let runs = h.spawned.lock().unwrap().len();
    std::thread::sleep(T.cap * 2);
    assert_eq!(h.spawned.lock().unwrap().len(), runs, "no run after a stop");

    let h = sh("echo up; exec cat >/dev/null");
    h.web.start(7690, WebReach::Network);
    until("running", || h.web.status().running);
    unsafe { libc::kill(h.web.status().pid.unwrap() as libc::pid_t, libc::SIGKILL) };
    until("started again", || h.spawned.lock().unwrap().len() == 2 && h.web.status().running);
    let s = h.web.status();
    assert_eq!((s.restarts, s.error.as_deref()), (1, Some("the web server ended (signal 9)")));
    h.web.stop();
}

#[test]
fn a_spawn_that_fails_is_tried_again() {
    let spawned: Arc<Mutex<Vec<(u16, WebReach)>>> = Arc::default();
    let tries = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&tries);
    let spawn: Spawn = Arc::new(move |_, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        Ok(Command::new("/nonexistent/devsandbox"))
    });
    let h = with(spawn, spawned);
    h.web.start(7690, WebReach::Network);
    until("two tries", || tries.load(Ordering::SeqCst) >= 2);
    let error = h.web.status().error.unwrap();
    assert!(error.starts_with("cannot start the web server: "), "{error}");
    h.web.stop();
}

#[test]
fn stopping_sends_term_then_kill_after_the_grace() {
    let dir = scratch("term");
    let mark = dir.join("got");
    let script = format!("trap 'echo term >> {}' TERM; echo up; while :; do sleep 0.02; done", mark.display());
    let h = sh(&script);
    h.web.start(7690, WebReach::Network);
    until("running", || h.web.status().running);
    let pid = h.web.status().pid.unwrap();
    let asked = Instant::now();
    h.web.stop();
    assert!(asked.elapsed() >= T.grace, "waited the grace: {:?}", asked.elapsed());
    assert!(gone(pid), "killed and reaped");
    assert_eq!(std::fs::read_to_string(&mark).unwrap(), "term\n", "TERM first");

    let h = sh("echo up; exec cat >/dev/null");
    h.web.start(7690, WebReach::Network);
    until("running", || h.web.status().running);
    let asked = Instant::now();
    h.web.stop();
    assert!(asked.elapsed() < T.grace, "TERM is enough for most: {:?}", asked.elapsed());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn its_stdin_ends_with_the_supervisor() {
    let dir = scratch("stdin");
    let mark = dir.join("eof");
    let script = format!("trap '' TERM; echo up; cat >/dev/null; echo eof > {}", mark.display());
    let h = sh(&script);
    h.web.start(7690, WebReach::Network);
    until("running", || h.web.status().running);
    std::thread::sleep(Duration::from_millis(50));
    assert!(!mark.exists(), "stdin stays open while it runs");
    let asked = Instant::now();
    h.web.stop();
    assert!(asked.elapsed() < T.grace, "it ended at its stdin's end, before any KILL: {:?}", asked.elapsed());
    assert_eq!(std::fs::read_to_string(&mark).unwrap(), "eof\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dropping_it_stops_the_server() {
    let h = sh("echo up; exec cat >/dev/null");
    h.web.start(7690, WebReach::Network);
    until("running", || h.web.status().running);
    let pid = h.web.status().pid.unwrap();
    drop(h);
    assert!(gone(pid));
}
