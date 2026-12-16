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

type Spawned = Arc<Mutex<Vec<(u16, WebReach, Option<String>)>>>;

struct Harness {
    web: Web,
    seen: Arc<Mutex<Vec<WebStatus>>>,
    spawned: Spawned,
}

fn absent() -> Tailscale {
    Tailscale::new(Arc::new(|_| None), Duration::from_millis(500))
}

fn sh(script: &str) -> Harness {
    on(script, absent())
}

fn on(script: &str, tailscale: Tailscale) -> Harness {
    let script = script.to_string();
    let spawned: Spawned = Arc::default();
    let log = Arc::clone(&spawned);
    let spawn: Spawn = Arc::new(move |port, reach, tailnet| {
        log.lock().unwrap().push((port, reach, tailnet.map(String::from)));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]);
        Ok(cmd)
    });
    with(spawn, spawned, tailscale)
}

fn with(spawn: Spawn, spawned: Spawned, tailscale: Tailscale) -> Harness {
    with_free(spawn, spawned, tailscale, Arc::new(|_, port| port))
}

fn with_free(spawn: Spawn, spawned: Spawned, tailscale: Tailscale, free: Free) -> Harness {
    let seen: Arc<Mutex<Vec<WebStatus>>> = Arc::default();
    let into = Arc::clone(&seen);
    let reaches = Reaches { lan: Arc::new(|| Some(Ipv4Addr::new(192, 168, 0, 237))), tailscale, free };
    let web = Web::new(7690, Some(WebReach::Network), spawn, reaches, T, Box::new(move |s| into.lock().unwrap().push(s)), quiet);
    Harness { web, seen, spawned }
}

const READY: &str = r#"{"BackendState": "Running", "CertDomains": ["mac.tail1.ts.net"], "Self": {"DNSName": "mac.tail1.ts.net."}}"#;

fn tailnet(status: &str, serve: &str) -> (Tailscale, Arc<Mutex<Vec<String>>>) {
    crate::serve::tailscale::tests::stand_in(&format!("if [ \"$1\" = status ]; then echo '{status}'; else {serve}; fi"))
}

fn served(ran: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    ran.lock().unwrap().iter().filter(|r| r.starts_with("serve")).cloned().collect()
}

fn checks(ran: &Arc<Mutex<Vec<String>>>) -> usize {
    ran.lock().unwrap().iter().filter(|r| r.starts_with("status")).count()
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
fn serve_web_gets_the_tailnet_name_with_tailscale() {
    let args = |reach, tailnet| {
        let cmd = serve_web()(7690, reach, tailnet).unwrap();
        cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ")
    };
    assert_eq!(args(WebReach::Tailscale, Some("mac.tail1.ts.net")), "--in-process serve-web --port 7690 --reach tailscale --exit-with-stdin --tailnet-name mac.tail1.ts.net");
    assert_eq!(args(WebReach::Network, None), "--in-process serve-web --port 7690 --reach network --exit-with-stdin");
}

#[test]
fn tailscale_is_the_default_when_ready_and_the_network_otherwise() {
    assert_eq!(default_reach(&Readiness::Ready { name: "mac.tail1.ts.net".into() }), WebReach::Tailscale);
    for unready in [Readiness::Absent, Readiness::NotConnected, Readiness::CertsOff, Readiness::Unready("x".into())] {
        assert_eq!(default_reach(&unready), WebReach::Network, "{unready:?}");
    }
}

#[test]
fn tailscale_is_offered_once_installed_and_available_once_ready() {
    let reaches = |r: &Readiness| choices(7690, None, r).into_iter().map(|c| c.reach).collect::<Vec<_>>();
    assert_eq!(reaches(&Readiness::Absent), ["machine", "network"], "no CLI: not offered");
    let off = choices(7690, None, &Readiness::CertsOff).pop().unwrap();
    assert_eq!((off.reach.as_str(), off.available, off.why.as_deref(), off.address), ("tailscale", false, Some(crate::serve::tailscale::CERTS_OFF), None));
    let ready = choices(7690, None, &Readiness::Ready { name: "mac.tail1.ts.net".into() }).pop().unwrap();
    assert_eq!((ready.available, ready.why, ready.address.as_deref()), (true, None, Some("https://mac.tail1.ts.net:7690/")));
}

#[test]
fn an_unset_reach_shows_the_default_of_the_moment() {
    let (ts, _) = tailnet(READY, "exit 0");
    let reaches = Reaches { lan: Arc::new(|| None), tailscale: ts, free: free() };
    let web = Web::new(7690, None, serve_web(), reaches, T, Box::new(|_| {}), quiet);
    assert_eq!(web.status().reach, "network", "never checked: the network");
    assert_eq!(web.refresh().name(), Some("mac.tail1.ts.net"));
    let s = web.status();
    assert_eq!((s.reach.as_str(), s.urls.as_slice()), ("tailscale", ["http://127.0.0.1:7690/".to_string(), "https://mac.tail1.ts.net:7690/".to_string()].as_slice()));
}

#[test]
fn with_tailscale_it_serves_once_running_and_removes_the_rule_on_stop_and_on_a_switch_away() {
    let (ts, ran) = tailnet(READY, "exit 0");
    let h = on("echo up; exec cat >/dev/null", ts);
    h.web.start(7690, WebReach::Tailscale);
    until("running", || h.web.status().running);
    assert_eq!(served(&ran), ["serve --bg --https=7690 http://127.0.0.1:7690"], "set once the child runs");
    assert_eq!(h.spawned.lock().unwrap()[0], (7690, WebReach::Tailscale, Some("mac.tail1.ts.net".into())));
    let up = h.web.status();
    assert_eq!((up.error, up.urls.as_slice()), (None, ["http://127.0.0.1:7690/".to_string(), "https://mac.tail1.ts.net:7690/".to_string()].as_slice()));
    assert_eq!(checks(&ran), 1, "one check per run; statuses and publishes use it");
    h.web.start(7690, WebReach::Tailscale);
    assert_eq!(served(&ran).len(), 1, "same place: kept");
    h.web.stop();
    assert_eq!(served(&ran)[1], "serve --https=7690 off");

    h.web.start(7690, WebReach::Tailscale);
    until("running again", || h.web.status().running);
    h.web.start(7690, WebReach::Network);
    until("running on the network", || h.web.status().running);
    assert_eq!(served(&ran)[2..], ["serve --bg --https=7690 http://127.0.0.1:7690", "serve --https=7690 off"], "switched away: removed");
    assert_eq!(h.spawned.lock().unwrap()[2], (7690, WebReach::Network, None));
    h.web.stop();
    h.web.start(7691, WebReach::Machine);
    until("running here", || h.web.status().running);
    h.web.stop();
    assert_eq!(served(&ran).len(), 4, "nothing for another reach");
}

#[test]
fn shutting_down_leaves_the_tailscale_rule_for_the_next_daemon() {
    let (ts, ran) = tailnet(READY, "exit 0");
    let h = on("echo up; exec cat >/dev/null", ts);
    h.web.start(7690, WebReach::Tailscale);
    until("running", || h.web.status().running);
    h.web.shutdown();
    h.web.stop();
    drop(h);
    assert_eq!(served(&ran), ["serve --bg --https=7690 http://127.0.0.1:7690"]);
}

#[test]
fn a_failing_serve_leaves_the_child_running_and_says_why() {
    let (ts, ran) = tailnet(READY, "echo 'serve: access denied' >&2; exit 1");
    let h = on("echo up; exec cat >/dev/null", ts);
    h.web.start(7690, WebReach::Tailscale);
    until("running", || h.web.status().running);
    let s = h.web.status();
    assert_eq!((s.running, s.error.as_deref()), (true, Some("tailscale serve: serve: access denied")));
    assert_eq!(s.urls, ["http://127.0.0.1:7690/"], "no rule: no tailnet address");
    assert_eq!(s.choices[2].address.as_deref(), Some("https://mac.tail1.ts.net:7690/"), "the choice keeps it");
    h.web.stop();
    assert_eq!(served(&ran), ["serve --bg --https=7690 http://127.0.0.1:7690"], "no rule set: none removed");
}

#[test]
fn moving_a_tailscale_run_to_another_port_removes_the_old_rule_before_setting_the_new() {
    let (ts, ran) = tailnet(READY, "exit 0");
    let h = on("echo up; exec cat >/dev/null", ts);
    h.web.start(7690, WebReach::Tailscale);
    until("running", || h.web.status().running);
    h.web.start(7691, WebReach::Tailscale);
    until("served on 7691", || served(&ran).len() == 3);
    assert_eq!(
        served(&ran),
        ["serve --bg --https=7690 http://127.0.0.1:7690", "serve --https=7690 off", "serve --bg --https=7691 http://127.0.0.1:7691"]
    );
    h.web.stop();
    assert_eq!(served(&ran)[3], "serve --https=7691 off");
}

#[test]
fn a_tailscale_run_not_ready_fails_with_why_and_is_tried_again() {
    let stopped = r#"{"BackendState": "Stopped"}"#;
    let (ts, ran) = tailnet(stopped, "exit 0");
    let h = on("echo up; exec cat >/dev/null", ts);
    h.web.start(7690, WebReach::Tailscale);
    until("tried again", || h.web.status().restarts >= 1);
    let s = h.web.status();
    assert_eq!((s.enabled, s.running, s.error.as_deref()), (true, false, Some("Tailscale isn't connected")));
    assert!(h.spawned.lock().unwrap().is_empty(), "never spawned unready");
    assert!(served(&ran).is_empty(), "never served unready");
    h.web.stop();
}

#[test]
fn it_runs_once_started_and_its_status_follows() {
    let h = sh("echo 'devsandbox web: http://127.0.0.1:7699/'; exec cat >/dev/null");
    let idle = h.web.status();
    assert_eq!((idle.enabled, idle.running, idle.pid, idle.restarts), (false, false, None, 0));
    assert_eq!(idle.urls, ["http://127.0.0.1:7690/", "http://192.168.0.237:7690/"], "where it would listen");
    assert_eq!(idle.reach, "network");
    assert_eq!(idle.choices, choices(7690, Some(Ipv4Addr::new(192, 168, 0, 237)), &Readiness::Absent));
    assert!(!h.web.wanted());

    h.web.start(7699, WebReach::Machine);
    assert!(h.web.wanted(), "held from the start");
    until("running", || h.web.status().running);
    let up = h.web.status();
    assert_eq!((up.enabled, up.port, up.reach.as_str(), up.error), (true, 7699, "machine", None));
    assert_eq!(up.urls, ["http://127.0.0.1:7699/"]);
    let pid = up.pid.unwrap();
    assert!(!gone(pid));
    assert_eq!(*h.spawned.lock().unwrap(), [(7699, WebReach::Machine, None)]);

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
    assert_eq!(h.spawned.lock().unwrap()[2], (7700, WebReach::Machine, None), "another reach: restarted");
    assert_eq!(h.web.status().reach, "machine");
    h.web.stop();
}

#[test]
fn the_choices_are_this_machine_and_the_network_with_their_addresses() {
    let lan = Some(Ipv4Addr::new(192, 168, 0, 237));
    let shown: Vec<(String, bool, Option<String>, Option<String>)> =
        choices(7699, lan, &Readiness::Absent).into_iter().map(|c| (c.reach, c.available, c.why, c.address)).collect();
    assert_eq!(
        shown,
        [
            ("machine".into(), true, None, Some("http://127.0.0.1:7699/".into())),
            ("network".into(), true, None, Some("http://192.168.0.237:7699/".into()))
        ]
    );
    let network = &choices(7699, None, &Readiness::Absent)[1];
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
fn a_run_after_a_failure_moves_to_a_free_port_and_its_status_and_serve_rule_follow() {
    let dir = scratch("free");
    let once = dir.join("ran");
    let script = format!("if [ -e {0} ]; then echo up; exec cat >/dev/null; fi; touch {0}; echo 'Address already in use' >&2; exit 1", once.display());
    let spawned: Spawned = Arc::default();
    let log = Arc::clone(&spawned);
    let spawn: Spawn = Arc::new(move |port, reach, tailnet| {
        log.lock().unwrap().push((port, reach, tailnet.map(String::from)));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]);
        Ok(cmd)
    });
    let (ts, ran) = tailnet(READY, "exit 0");
    let h = with_free(spawn, Arc::clone(&spawned), ts, Arc::new(|_, port| port + 1));
    h.web.start(7690, WebReach::Tailscale);
    until("running", || h.web.status().running);
    let ports: Vec<u16> = spawned.lock().unwrap().iter().map(|s| s.0).collect();
    assert_eq!(ports, [7690, 7691], "the saved port first");
    let s = h.web.status();
    assert_eq!((s.port, s.urls.as_slice()), (7691, ["http://127.0.0.1:7691/".to_string(), "https://mac.tail1.ts.net:7691/".to_string()].as_slice()));
    assert_eq!(served(&ran), ["serve --bg --https=7691 http://127.0.0.1:7691"]);
    assert!(h.web.runs(7690, WebReach::Tailscale), "still wanted on the saved port");
    let stopped = h.web.stop();
    assert_eq!(stopped.port, 7690);
    assert_eq!(served(&ran)[1], "serve --https=7691 off");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_spawn_that_fails_is_tried_again() {
    let spawned: Spawned = Arc::default();
    let tries = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&tries);
    let spawn: Spawn = Arc::new(move |_, _, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        Ok(Command::new("/nonexistent/devsandbox"))
    });
    let h = with(spawn, spawned, absent());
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
