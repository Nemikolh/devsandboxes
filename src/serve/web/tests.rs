use super::*;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;

const T: Timing = Timing {
    first: Duration::from_millis(50),
    cap: Duration::from_millis(200),
    reset: Duration::from_secs(10),
    grace: Duration::from_secs(1),
    tick: Duration::from_millis(10),
};

fn quiet(_: &str) {}

type Spawned = Arc<Mutex<Vec<(u16, WebReaches)>>>;

fn set(reaches: &[WebReach]) -> WebReaches {
    reaches.iter().copied().collect()
}

struct Harness {
    web: Web,
    seen: Arc<Mutex<Vec<WebStatus>>>,
    spawned: Spawned,
}

fn absent() -> Sidecar {
    Sidecar { built: false, logged_in: Arc::new(|| panic!("no sidecar: never asked")) }
}

fn built(logged_in: bool) -> Sidecar {
    Sidecar { built: true, logged_in: Arc::new(move || logged_in) }
}

fn sh(script: &str) -> Harness {
    on(script, absent())
}

fn on(script: &str, sidecar: Sidecar) -> Harness {
    let script = script.to_string();
    let spawned: Spawned = Arc::default();
    let log = Arc::clone(&spawned);
    let spawn: Spawn = Arc::new(move |port, reach, _| {
        log.lock().unwrap().push((port, reach.clone()));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]);
        Ok(cmd)
    });
    with(spawn, spawned, sidecar)
}

fn with(spawn: Spawn, spawned: Spawned, sidecar: Sidecar) -> Harness {
    with_free(spawn, spawned, sidecar, Arc::new(|_, port| port))
}

fn with_free(spawn: Spawn, spawned: Spawned, sidecar: Sidecar, free: Free) -> Harness {
    let seen: Arc<Mutex<Vec<WebStatus>>> = Arc::default();
    let into = Arc::clone(&seen);
    let reaches = Reaches { lan: Arc::new(|| Some(Ipv4Addr::new(192, 168, 0, 237))), sidecar, free };
    let web = Web::new(7690, Some(set(&[WebReach::Local, WebReach::Network])), spawn, reaches, T, Box::new(move |s| into.lock().unwrap().push(s)), quiet);
    Harness { web, seen, spawned }
}

const NODE: &str = "devsandbox-mac.tail1.ts.net";
const LOGIN: &str = "https://login.tailscale.com/a/1f2e3d";

fn ready() -> Node {
    Node::Reported(Status::Ready { dns_name: NODE.into(), address: Ipv4Addr::new(100, 101, 0, 7) })
}

fn tailscale_choice(node: &Node) -> Option<(bool, Option<String>, Option<String>)> {
    choices(7690, None, node, &set(&[WebReach::Tailscale])).into_iter().find(|c| c.reach == "tailscale").map(|c| (c.available, c.why, c.address))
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
fn serve_web_gets_the_port_and_reach_only() {
    let args = |reaches: &[WebReach]| {
        let cmd = serve_web()(7690, &set(reaches), Some(&key("tskey-auth-k1-s3cr3t"))).unwrap();
        cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ")
    };
    assert_eq!(args(&[WebReach::Tailscale]), "--in-process serve-web --port 7690 --reach tailscale --exit-with-stdin");
    assert_eq!(args(&[WebReach::Network]), "--in-process serve-web --port 7690 --reach network --exit-with-stdin");
    assert_eq!(
        args(&[WebReach::Tailscale, WebReach::Local, WebReach::Network]),
        "--in-process serve-web --port 7690 --reach local --reach network --reach tailscale --exit-with-stdin"
    );
}

fn key(k: &str) -> AuthKey {
    AuthKey(k.into())
}

#[test]
fn the_auth_key_is_in_serve_webs_environment_with_tailscale_only() {
    let env = |reach, auth_key: Option<AuthKey>| {
        let cmd = serve_web()(7690, &set(&[WebReach::Local, reach]), auth_key.as_ref()).unwrap();
        cmd.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect::<Vec<_>>()
    };
    let given = Some(key("tskey-auth-k1-s3cr3t"));
    assert_eq!(env(WebReach::Tailscale, given.clone()), [("TS_AUTHKEY".to_string(), Some("tskey-auth-k1-s3cr3t".to_string()))]);
    for reach in [WebReach::Local, WebReach::Network] {
        assert_eq!(env(reach, given.clone()), [], "{reach}");
    }
    assert_eq!(env(WebReach::Tailscale, None), [], "none set: an inherited one stays");
    assert_eq!(env(WebReach::Tailscale, Some(key(""))), [], "an empty one is none");
}

#[test]
fn the_same_key_keeps_a_tailscale_run_and_a_key_never_restarts_another_reach() {
    let keys: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let seen = Arc::clone(&keys);
    let spawned: Spawned = Arc::default();
    let log = Arc::clone(&spawned);
    let spawn: Spawn = Arc::new(move |port, reach, auth_key| {
        log.lock().unwrap().push((port, reach.clone()));
        seen.lock().unwrap().push(auth_key.map(|k| k.0.clone()));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo up; exec cat >/dev/null"]);
        Ok(cmd)
    });
    let h = with(spawn, Arc::clone(&spawned), built(true));
    h.web.start(7690, set(&[WebReach::Tailscale]), Some(key("tskey-first")));
    until("running", || h.web.status().running);
    let pid = h.web.status().pid;
    h.web.start(7690, set(&[WebReach::Tailscale]), Some(key("tskey-first")));
    assert_eq!((h.web.status().pid, spawned.lock().unwrap().len()), (pid, 1), "same key: kept");
    h.web.start(7690, set(&[WebReach::Network]), Some(key("tskey-first")));
    until("on the network", || h.web.status().running && spawned.lock().unwrap().len() == 2);
    let pid = h.web.status().pid;
    for other in [Some(key("tskey-second")), None] {
        h.web.start(7690, set(&[WebReach::Network]), other);
        assert_eq!((h.web.status().pid, spawned.lock().unwrap().len()), (pid, 2), "network: a key changes nothing");
    }
    assert_eq!(*keys.lock().unwrap(), [Some("tskey-first".to_string()), None], "never handed to another reach");
    h.web.stop();
}

#[test]
fn every_run_of_a_start_gets_its_auth_key_and_another_key_restarts_it() {
    let keys: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let seen = Arc::clone(&keys);
    let spawned: Spawned = Arc::default();
    let log = Arc::clone(&spawned);
    let spawn: Spawn = Arc::new(move |port, reach, auth_key| {
        log.lock().unwrap().push((port, reach.clone()));
        seen.lock().unwrap().push(auth_key.map(|k| k.0.clone()));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo up; exit 1"]);
        Ok(cmd)
    });
    let h = with(spawn, Arc::clone(&spawned), built(true));
    h.web.start(7690, set(&[WebReach::Tailscale]), Some(key("tskey-first")));
    until("a second run", || keys.lock().unwrap().len() >= 2);
    assert_eq!(keys.lock().unwrap()[..2], [Some("tskey-first".to_string()), Some("tskey-first".to_string())]);
    let runs = keys.lock().unwrap().len();
    h.web.start(7690, set(&[WebReach::Tailscale]), Some(key("tskey-first")));
    h.web.start(7690, set(&[WebReach::Tailscale]), Some(key("tskey-second")));
    until("a run with the new key", || keys.lock().unwrap().iter().skip(runs).any(|k| k.as_deref() == Some("tskey-second")));
    h.web.stop();
    let status = serde_json::to_string(&h.web.status()).unwrap();
    assert!(!status.contains("tskey-"), "{status}");
}

#[test]
fn tailscale_is_the_default_once_the_built_sidecars_node_has_logged_in() {
    assert_eq!(default_reaches(true, || true), set(&[WebReach::Tailscale]));
    assert_eq!(default_reaches(true, || false), set(&[WebReach::Local]));
    assert_eq!(default_reaches(false, || panic!("no sidecar: never asked")), set(&[WebReach::Local]));
}

#[test]
fn tailscale_is_offered_with_the_sidecar_and_its_choice_follows_the_node() {
    assert_eq!(tailscale_choice(&Node::Absent), None, "no sidecar: not offered");
    assert_eq!(tailscale_choice(&Node::Idle), Some((true, None, None)));
    let login = Node::Reported(Status::NeedsLogin { url: LOGIN.into() });
    assert_eq!(tailscale_choice(&login), Some((true, Some(format!("log in at {LOGIN}")), None)), "running it is how the login completes");
    assert_eq!(tailscale_choice(&Node::Reported(Status::Connecting)), Some((true, Some(CONNECTING.into()), None)));
    assert_eq!(tailscale_choice(&Node::Reported(Status::CertsOff)), Some((false, Some(CERTS_OFF.into()), None)));
    assert_eq!(tailscale_choice(&ready()), Some((true, None, Some(format!("https://{NODE}/")))));
    let shouting = Node::Reported(Status::Ready { dns_name: "DevSandbox-Mac.Tail1.ts.net".into(), address: Ipv4Addr::new(100, 101, 0, 7) });
    assert_eq!(shouting.ready_name().as_deref(), Some(NODE));
}

#[test]
fn an_unset_reach_shows_the_default_of_the_moment() {
    let logged_in = Arc::new(AtomicBool::new(false));
    let asked = Arc::clone(&logged_in);
    let sidecar = Sidecar { built: true, logged_in: Arc::new(move || asked.load(Ordering::SeqCst)) };
    let reaches = Reaches { lan: Arc::new(|| None), sidecar, free: free() };
    let web = Web::new(7690, None, serve_web(), reaches, T, Box::new(|_| {}), quiet);
    assert_eq!(web.status().reaches, ["local"], "never logged in: this machine");
    logged_in.store(true, Ordering::SeqCst);
    let s = web.status();
    assert_eq!((s.reaches.as_slice(), s.urls.as_slice()), (["tailscale".to_string()].as_slice(), [].as_slice()), "no address until the node is ready");
}

#[test]
fn with_tailscale_each_status_line_after_the_banner_is_the_node_and_the_end_of_the_run_idles_it() {
    let script = format!("echo up; echo connecting; echo 'needs-login {LOGIN}'; echo 'some log'; echo 'ready {NODE} 100.101.0.7'; exec cat >/dev/null");
    let h = on(&script, built(false));
    h.web.start(7690, set(&[WebReach::Local, WebReach::Tailscale]), None);
    until("ready", || h.web.node() == ready());
    let up = h.web.status();
    assert_eq!((up.running, up.error, up.urls.as_slice()), (true, None, ["http://127.0.0.1:7690/".to_string(), format!("https://{NODE}/")].as_slice()));
    assert_eq!(up.choices.iter().map(|c| c.on).collect::<Vec<_>>(), [true, false, true]);
    let nodes: Vec<Option<String>> = h.seen.lock().unwrap().iter().map(|s| s.choices[2].why.clone()).collect();
    let login = format!("log in at {LOGIN}");
    assert!(nodes.windows(2).any(|w| w == [Some(CONNECTING.to_string()), Some(login.clone())]), "each published: {nodes:?}");
    assert_eq!(h.spawned.lock().unwrap()[0], (7690, set(&[WebReach::Local, WebReach::Tailscale])));
    h.web.stop();
    assert_eq!(h.web.node(), Node::Idle);
    let s = h.web.status();
    assert_eq!((s.choices[2].address.as_deref(), s.urls.as_slice()), (None, ["http://127.0.0.1:7690/".to_string()].as_slice()));
}

#[test]
fn a_status_line_as_the_banner_or_on_another_reach_is_only_logged() {
    let h = on(&format!("echo 'ready {NODE} 100.101.0.7'; echo 'ready {NODE} 100.101.0.7'; exec cat >/dev/null"), built(true));
    h.web.start(7690, set(&[WebReach::Network]), None);
    until("running", || h.web.status().running);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(h.web.node(), Node::Idle, "the network's server has no node");
    h.web.stop();
    let h = on(&format!("echo 'ready {NODE} 100.101.0.7'; exec cat >/dev/null"), built(true));
    h.web.start(7690, set(&[WebReach::Tailscale]), None);
    until("running", || h.web.status().running);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(h.web.node(), Node::Idle, "the first line is the banner");
    h.web.stop();
}

#[test]
fn a_tailscale_run_that_dies_idles_the_node_until_the_next_reports() {
    let h = on(&format!("echo up; echo 'ready {NODE} 100.101.0.7'; sleep 0.1; exit 1"), built(true));
    h.web.start(7690, set(&[WebReach::Tailscale]), None);
    until("ready", || h.web.node() == ready());
    until("died", || h.web.status().error.is_some());
    assert_eq!(h.web.node(), Node::Idle);
    h.web.stop();
}

#[test]
fn without_the_sidecar_the_node_stays_absent_whatever_the_child_prints() {
    let h = on(&format!("echo up; echo 'ready {NODE} 100.101.0.7'; exec cat >/dev/null"), absent());
    h.web.start(7690, set(&[WebReach::Tailscale]), None);
    until("running", || h.web.status().running);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(h.web.node(), Node::Absent);
    assert_eq!(h.web.status().choices.len(), 2);
    h.web.stop();
}

#[test]
fn it_runs_once_started_and_its_status_follows() {
    let h = sh("echo 'devsandbox web: http://127.0.0.1:7699/'; exec cat >/dev/null");
    let idle = h.web.status();
    assert_eq!((idle.enabled, idle.running, idle.pid, idle.restarts), (false, false, None, 0));
    assert_eq!(idle.urls, ["http://127.0.0.1:7690/", "http://192.168.0.237:7690/"], "where it would listen");
    assert_eq!(idle.reaches, ["local", "network"]);
    assert_eq!(idle.choices, choices(7690, Some(Ipv4Addr::new(192, 168, 0, 237)), &Node::Absent, &set(&[WebReach::Local, WebReach::Network])));
    assert!(!h.web.wanted());

    h.web.start(7699, set(&[WebReach::Local]), None);
    assert!(h.web.wanted(), "held from the start");
    until("running", || h.web.status().running);
    let up = h.web.status();
    assert_eq!((up.enabled, up.port, up.reaches.as_slice(), up.error), (true, 7699, ["local".to_string()].as_slice(), None));
    assert_eq!(up.urls, ["http://127.0.0.1:7699/"]);
    let pid = up.pid.unwrap();
    assert!(!gone(pid));
    assert_eq!(*h.spawned.lock().unwrap(), [(7699, set(&[WebReach::Local]))]);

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
    h.web.start(7699, set(&[WebReach::Network]), None);
    until("running", || h.web.status().running);
    let pid = h.web.status().pid;
    h.web.start(7699, set(&[WebReach::Network]), None);
    assert_eq!((h.web.status().pid, h.spawned.lock().unwrap().len()), (pid, 1), "same place: kept");
    h.web.start(7700, set(&[WebReach::Network]), None);
    until("running again", || h.web.status().running);
    assert_eq!(h.spawned.lock().unwrap().len(), 2);
    assert_ne!(h.web.status().pid, pid);
    assert!(gone(pid.unwrap()), "the old run is stopped first");
    assert_eq!(h.web.status().port, 7700);
    h.web.start(7700, set(&[WebReach::Network, WebReach::Local]), None);
    until("running with one more reach", || h.web.status().running && h.spawned.lock().unwrap().len() == 3);
    assert_eq!(h.spawned.lock().unwrap()[2], (7700, set(&[WebReach::Local, WebReach::Network])), "another set: restarted");
    assert_eq!(h.web.status().reaches, ["local", "network"]);
    let pid = h.web.status().pid;
    h.web.start(7700, set(&[WebReach::Local, WebReach::Network]), None);
    assert_eq!((h.web.status().pid, h.spawned.lock().unwrap().len()), (pid, 3), "the same set in another order: kept");
    h.web.stop();
}

#[test]
fn the_choices_are_this_machine_and_the_network_with_their_addresses_and_whether_on() {
    let lan = Some(Ipv4Addr::new(192, 168, 0, 237));
    let listed = choices(7699, lan, &Node::Absent, &set(&[WebReach::Network]));
    assert_eq!(listed.iter().map(|c| (c.reach.as_str(), c.on)).collect::<Vec<_>>(), [("local", false), ("network", true)]);
    let shown: Vec<(String, bool, Option<String>, Option<String>)> = listed.into_iter().map(|c| (c.reach, c.available, c.why, c.address)).collect();
    assert_eq!(
        shown,
        [
            ("local".into(), true, None, Some("http://127.0.0.1:7699/".into())),
            ("network".into(), true, None, Some("http://192.168.0.237:7699/".into()))
        ]
    );
    let network = &choices(7699, None, &Node::Absent, &set(&[WebReach::Local]))[1];
    assert_eq!((network.available, network.address.as_deref()), (true, None), "no LAN address: still a choice, without an address");
}

#[test]
fn starting_again_while_it_starts_or_backs_off_keeps_that_run() {
    let h = sh("sleep 0.3; echo up; exec cat >/dev/null");
    h.web.start(7699, set(&[WebReach::Network]), None);
    until("spawned", || h.web.status().pid.is_some());
    let pid = h.web.status().pid;
    h.web.start(7699, set(&[WebReach::Network]), None);
    assert_eq!((h.web.status().pid, h.spawned.lock().unwrap().len()), (pid, 1), "still starting: kept");
    until("running", || h.web.status().running);
    h.web.stop();

    let h = sh("echo busy >&2; exit 1");
    h.web.start(7699, set(&[WebReach::Network]), None);
    until("backing off after two runs", || h.web.status().restarts >= 1 && h.web.status().pid.is_none());
    let before = h.web.status().restarts;
    h.web.start(7699, set(&[WebReach::Network]), None);
    let kept = h.web.status();
    assert!(kept.restarts >= before && kept.error.is_some(), "backoff and count kept: {kept:?}");
    h.web.stop();
}

#[test]
fn shutting_down_stops_the_child_but_leaves_it_wanted() {
    let h = sh("echo up; exec cat >/dev/null");
    h.web.start(7690, set(&[WebReach::Network]), None);
    until("running", || h.web.status().running);
    let pid = h.web.status().pid.unwrap();
    h.web.shutdown();
    assert!(gone(pid));
    let s = h.web.status();
    assert_eq!((s.enabled, s.running, s.pid), (true, false, None));
    assert!(h.seen.lock().unwrap().iter().all(|s| s.enabled), "never published as disabled");
    h.web.start(7691, set(&[WebReach::Network]), None);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.spawned.lock().unwrap().len(), 1, "a start after the shutdown spawns nothing");
}

#[test]
fn a_dead_server_is_started_again_with_a_backoff_and_says_why() {
    let h = sh("echo 'devsandbox: cannot listen on 0.0.0.0 port 7690: Address already in use' >&2; exit 1");
    h.web.start(7690, set(&[WebReach::Network]), None);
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
    h.web.start(7690, set(&[WebReach::Network]), None);
    until("running", || h.web.status().running);
    unsafe { libc::kill(h.web.status().pid.unwrap() as libc::pid_t, libc::SIGKILL) };
    until("started again", || h.spawned.lock().unwrap().len() == 2 && h.web.status().running);
    let s = h.web.status();
    assert_eq!((s.restarts, s.error.as_deref()), (1, Some("the web server ended (signal 9)")));
    h.web.stop();
}

#[test]
fn a_run_after_a_failure_moves_to_a_free_port_and_its_status_follows() {
    let dir = scratch("free");
    let once = dir.join("ran");
    let script = format!("if [ -e {0} ]; then echo up; exec cat >/dev/null; fi; touch {0}; echo 'Address already in use' >&2; exit 1", once.display());
    let spawned: Spawned = Arc::default();
    let log = Arc::clone(&spawned);
    let spawn: Spawn = Arc::new(move |port, reach, _| {
        log.lock().unwrap().push((port, reach.clone()));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]);
        Ok(cmd)
    });
    let h = with_free(spawn, Arc::clone(&spawned), built(true), Arc::new(|_, port| port + 1));
    h.web.start(7690, set(&[WebReach::Local, WebReach::Tailscale]), None);
    until("running", || h.web.status().running);
    let ports: Vec<u16> = spawned.lock().unwrap().iter().map(|s| s.0).collect();
    assert_eq!(ports, [7690, 7691], "the saved port first");
    let s = h.web.status();
    assert_eq!((s.port, s.urls.as_slice()), (7691, ["http://127.0.0.1:7691/".to_string()].as_slice()));
    let stopped = h.web.stop();
    assert_eq!(stopped.port, 7690);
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
    h.web.start(7690, set(&[WebReach::Network]), None);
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
    h.web.start(7690, set(&[WebReach::Network]), None);
    until("running", || h.web.status().running);
    let pid = h.web.status().pid.unwrap();
    let asked = Instant::now();
    h.web.stop();
    assert!(asked.elapsed() >= T.grace, "waited the grace: {:?}", asked.elapsed());
    assert!(gone(pid), "killed and reaped");
    assert_eq!(std::fs::read_to_string(&mark).unwrap(), "term\n", "TERM first");

    let h = sh("echo up; exec cat >/dev/null");
    h.web.start(7690, set(&[WebReach::Network]), None);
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
    h.web.start(7690, set(&[WebReach::Network]), None);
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
    h.web.start(7690, set(&[WebReach::Network]), None);
    until("running", || h.web.status().running);
    let pid = h.web.status().pid.unwrap();
    drop(h);
    assert!(gone(pid));
}
