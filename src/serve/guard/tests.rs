use std::cell::RefCell;
use std::rc::Rc;

use super::*;

#[derive(Default)]
struct FakeOs {
    next: Id,
    ids: BTreeMap<PathBuf, Id>,
    live: BTreeSet<Id>,
    added: Vec<(PathBuf, Interest)>,
    full: bool,
}

impl Os for FakeOs {
    fn per_file(&self) -> bool {
        false
    }

    fn cap(&self) -> usize {
        MAX_INOTIFY_WATCHES
    }

    fn add(&mut self, path: &Path, interest: &Interest) -> io::Result<Id> {
        if self.full {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        self.added.push((path.to_path_buf(), interest.clone()));
        if let Some(id) = self.ids.get(path).filter(|id| self.live.contains(id)) {
            return Ok(*id);
        }
        self.next += 1;
        self.ids.insert(path.to_path_buf(), self.next);
        self.live.insert(self.next);
        Ok(self.next)
    }

    fn remove(&mut self, id: Id) {
        self.live.remove(&id);
    }

    fn wait(&mut self, _: Option<Duration>) -> io::Result<Vec<Raw>> {
        Ok(Vec::new())
    }

    fn waker(&self) -> Wake {
        Arc::new(|| {})
    }
}

#[derive(Clone, Default)]
struct FakePasses {
    watches: Rc<RefCell<BTreeMap<String, Watch>>>,
    passes: Rc<RefCell<Vec<(String, bool)>>>,
    forgot: Rc<RefCell<Vec<String>>>,
    panics: Rc<RefCell<BTreeSet<String>>>,
}

impl Passes for FakePasses {
    fn keys(&mut self, running: &Running) -> Option<BTreeSet<String>> {
        Some(running.up.iter().map(|c| c.name.clone()).collect())
    }

    fn pass(&mut self, key: &str, deep: bool) -> Outcome {
        self.passes.borrow_mut().push((key.to_string(), deep));
        if self.panics.borrow().contains(key) {
            panic!("a bug in the pass");
        }
        Outcome::Armed(self.watches.borrow().get(key).cloned().unwrap_or_default())
    }

    fn forget(&mut self, key: &str) {
        self.forgot.borrow_mut().push(key.to_string());
    }
}

fn watch(dirs: &[&str], indexes: &[&str]) -> Watch {
    Watch {
        dirs: dirs.iter().map(PathBuf::from).collect(),
        named: BTreeMap::new(),
        files: indexes.iter().map(PathBuf::from).collect(),
        indexes: indexes.iter().map(PathBuf::from).collect(),
    }
}

fn armed(keys: &[(&str, Watch)]) -> (Watcher<FakeOs, FakePasses>, FakePasses, Instant) {
    let passes = FakePasses::default();
    for (key, w) in keys {
        passes.watches.borrow_mut().insert(key.to_string(), w.clone());
    }
    let mut w = Watcher::new(FakeOs::default(), passes.clone());
    let t0 = Instant::now();
    let running: Vec<&str> = keys.iter().map(|(k, _)| *k).collect();
    w.running(&Running::on_default(&running), t0);
    w.run_due(t0, &|| false);
    w.run_due(t0, &|| false);
    assert_eq!(w.next_due(), None, "settled once every watch is armed");
    passes.passes.borrow_mut().clear();
    (w, passes, t0)
}

fn id_of(w: &Watcher<FakeOs, FakePasses>, path: &str) -> Id {
    w.os.ids[Path::new(path)]
}

#[test]
fn arming_runs_a_pass_then_one_more_once_its_watches_are_armed() {
    let passes = FakePasses::default();
    passes.watches.borrow_mut().insert("web".into(), watch(&["/r", "/r/.git"], &["/r/.git/index"]));
    let mut w = Watcher::new(FakeOs::default(), passes.clone());
    let t0 = Instant::now();
    w.running(&Running::on_default(&["web"]), t0);
    assert_eq!(w.next_due(), Some(t0));
    w.run_due(t0, &|| false);
    assert_eq!(*passes.passes.borrow(), [("web".to_string(), false)]);
    assert_eq!(w.os.live.len(), 2, "the dirs, an index's dir among them");
    assert_eq!(w.next_due(), Some(t0), "new watches: a pass catches writes made before they armed");
    w.run_due(t0, &|| false);
    assert_eq!(passes.passes.borrow().len(), 2);
    assert_eq!(w.next_due(), None, "the same watches: nothing more");
}

#[test]
fn events_within_the_debounce_coalesce_into_one_pass() {
    let (mut w, passes, t0) = armed(&[("web", watch(&["/r", "/r/.git"], &[]))]);
    let git = id_of(&w, "/r/.git");
    for ms in [0, 50, 100] {
        w.events(vec![Raw::Changed(git, Some("config".into()))], t0 + Duration::from_millis(ms));
    }
    w.events(vec![Raw::Changed(id_of(&w, "/r"), Some("x".into()))], t0 + Duration::from_millis(150));
    w.run_due(t0 + DEBOUNCE - Duration::from_millis(1), &|| false);
    assert!(passes.passes.borrow().is_empty(), "not before the window ends");
    w.run_due(t0 + DEBOUNCE, &|| false);
    assert_eq!(*passes.passes.borrow(), [("web".to_string(), false)]);
    assert_eq!(w.next_due(), None);
}

#[test]
fn an_index_event_asks_for_the_enclosing_part_and_others_do_not() {
    let (mut w, passes, t0) = armed(&[("web", watch(&["/r/.git"], &["/r/.git/index"]))]);
    let git = id_of(&w, "/r/.git");
    w.events(vec![Raw::Changed(git, Some("config".into()))], t0);
    w.run_due(t0 + DEBOUNCE, &|| false);
    w.events(vec![Raw::Changed(git, Some("index".into()))], t0);
    w.run_due(t0 + DEBOUNCE, &|| false);
    assert_eq!(*passes.passes.borrow(), [("web".to_string(), false), ("web".to_string(), true)]);
    w.events(vec![Raw::Changed(git, Some("config".into()))], t0);
    w.run_due(t0 + DEBOUNCE, &|| false);
    assert_eq!(passes.passes.borrow()[2], ("web".to_string(), false), "the flag goes with its pass");
}

#[test]
fn an_overflow_runs_a_full_pass_of_every_instance() {
    let (mut w, passes, t0) = armed(&[("a", watch(&["/a"], &[])), ("b", watch(&["/b"], &[]))]);
    w.events(vec![Raw::Overflow], t0);
    w.run_due(t0 + DEBOUNCE, &|| false);
    assert_eq!(*passes.passes.borrow(), [("a".to_string(), true), ("b".to_string(), true)]);
}

#[test]
fn stopping_drops_its_watches_but_not_a_shared_one() {
    let (mut w, passes, t0) = armed(&[("a", watch(&["/r", "/a"], &[])), ("b", watch(&["/r", "/b"], &[]))]);
    let (shared, own) = (id_of(&w, "/r"), id_of(&w, "/a"));
    w.running(&Running::on_default(&["b"]), t0);
    assert_eq!(*passes.forgot.borrow(), ["a"]);
    assert!(!w.os.live.contains(&own));
    assert!(w.os.live.contains(&shared), "b still watches it");
    w.events(vec![Raw::Changed(shared, None)], t0);
    w.run_due(t0 + DEBOUNCE, &|| false);
    assert_eq!(*passes.passes.borrow(), [("b".to_string(), false)]);
    w.running(&Running::on_default(&[]), t0);
    assert!(w.os.live.is_empty());
    assert_eq!(w.next_due(), None);
}

#[test]
fn a_watched_dir_gone_is_watched_again_by_path_after_its_pass() {
    let (mut w, passes, t0) = armed(&[("web", watch(&["/r", "/r/.git"], &[]))]);
    let git = id_of(&w, "/r/.git");
    w.events(vec![Raw::Gone(git)], t0);
    assert!(!w.os.live.contains(&git));
    w.run_due(t0 + DEBOUNCE, &|| false);
    let again = id_of(&w, "/r/.git");
    assert_ne!(again, git);
    assert!(w.os.live.contains(&again));
    w.run_due(t0 + DEBOUNCE, &|| false);
    assert_eq!(passes.passes.borrow().len(), 2, "the pass, then one for the watch it armed again");
}

#[test]
fn past_the_cap_an_instance_is_told_once_and_left_to_the_commands() {
    let many: Vec<String> = (0..=MAX_INOTIFY_WATCHES).map(|i| format!("/r/m/{i}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let passes = FakePasses::default();
    passes.watches.borrow_mut().insert("big".into(), watch(&many, &[]));
    passes.watches.borrow_mut().insert("small".into(), watch(&["/s"], &[]));
    let mut w = Watcher::new(FakeOs::default(), passes.clone());
    let t0 = Instant::now();
    w.running(&Running::on_default(&["big", "small"]), t0);
    w.run_due(t0, &|| false);
    w.run_due(t0, &|| false);
    let warnings = w.take_warnings();
    assert!(warnings.len() == 1 && warnings[0].contains("`big`") && warnings[0].contains("past the cap"), "{warnings:?}");
    assert_eq!(w.os.live.len(), 1, "only small's");
    passes.passes.borrow_mut().clear();
    w.events(vec![Raw::Overflow], t0);
    w.run_due(t0 + DEBOUNCE, &|| false);
    assert_eq!(*passes.passes.borrow(), [("small".to_string(), true)]);
    assert!(w.take_warnings().is_empty(), "told once");
}

#[test]
fn watches_running_out_falls_back_to_the_commands() {
    let passes = FakePasses::default();
    passes.watches.borrow_mut().insert("web".into(), watch(&["/r"], &[]));
    let mut w = Watcher::new(FakeOs { full: true, ..FakeOs::default() }, passes.clone());
    let t0 = Instant::now();
    w.running(&Running::on_default(&["web"]), t0);
    w.run_due(t0, &|| false);
    let warnings = w.take_warnings();
    assert!(warnings.len() == 1 && warnings[0].contains("ran out"), "{warnings:?}");
    assert_eq!(w.next_due(), None);
}

#[test]
fn linux_watches_a_files_dir_and_macos_the_file_too() {
    let w = Watch {
        dirs: ["/r/.git".into()].into(),
        named: [("/r".into(), [".git".into()].into())].into(),
        files: ["/r/.git/config".into(), "/r/.gitconfig".into()].into(),
        indexes: BTreeSet::new(),
    };
    let names = |names: &[&str], writes| Interest::Names { names: names.iter().map(OsString::from).collect(), writes };
    let linux = BTreeMap::from([("/r".into(), names(&[".git", ".gitconfig"], true)), ("/r/.git".into(), Interest::All)]);
    assert_eq!(wanted(&w, false), linux, "a git dir whole, a root by the names read there");
    let mut macos = linux.clone();
    macos.insert("/r/.git/config".into(), Interest::All);
    macos.insert("/r/.gitconfig".into(), Interest::All);
    assert_eq!(wanted(&w, true), macos, "each file too, beside its dir");
}

#[test]
fn each_act_raises_a_desktop_notice_rate_limited_and_coalesced_by_path() {
    let shown: Rc<RefCell<Vec<(String, String)>>> = Rc::default();
    let notify = {
        let shown = Rc::clone(&shown);
        move |instance: &str, body: &str| shown.borrow_mut().push((instance.to_string(), body.to_string()))
    };
    let act = |id: Option<&str>, moved: bool, path: &str| Acted {
        id: id.map(String::from),
        path: path.into(),
        moved,
        findings: vec!["core.fsmonitor = /tmp/pwn".into(), "core.pager = x".into()],
    };
    let mut popups = RateLimit::default();
    let t0 = Instant::now();
    raise(&mut popups, &notify, "web", &[act(Some("G-1"), false, "/r/.git/config")], t0);
    raise(&mut popups, &notify, "web", &[act(Some("G-2"), false, "/r/.git/config")], t0 + Duration::from_secs(1));
    assert_eq!(shown.borrow().len(), 1, "a repeat at the same path within the window drops");
    let acted = [act(Some("G-3"), true, "/r/.git/a"), act(None, false, "/r/.git/b"), act(Some("G-5"), false, "/r/.git/c")];
    raise(&mut popups, &notify, "web", &acted, t0 + Duration::from_secs(1));
    let shown = shown.borrow();
    assert_eq!(shown.len(), 3, "the burst, then rate-limited: {shown:?}");
    assert_eq!(
        shown[0],
        (
            "web".into(),
            "A sandbox changed /r/.git/config, which your git reads; devsandbox set it aside (G-1): `devsandbox guard keep G-1` \
             if it was you. Found: core.fsmonitor = /tmp/pwn; core.pager = x"
                .into()
        )
    );
    assert!(
        shown[1].1.starts_with("A sandbox changed /r/.git/a, which your git reads; devsandbox moved it into the sandbox's git config (G-3)"),
        "{}",
        shown[1].1
    );
    assert!(shown[2].1.starts_with("A sandbox changed /r/.git/b, which your git reads. Found: "), "{}", shown[2].1);
    let long = Acted { findings: vec!["x".repeat(1000)], ..act(Some("G-6"), false, "/r") };
    assert_eq!(notice(&long).chars().count(), MAX_NOTICE + 1);
}

#[test]
fn a_notice_carries_no_escape_a_sandbox_wrote() {
    let act = Acted {
        id: Some("G-1".into()),
        path: "/r/.git/hooks/x\x1b]0;pwned\x07\ny".into(),
        moved: false,
        findings: vec!["hook `\x1b[2J\u{9b}6n`".into()],
    };
    let body = notice(&act);
    assert!(!body.chars().any(char::is_control), "{body:?}");
    assert!(body.starts_with("A sandbox changed /r/.git/hooks/x]0;pwned y,") && body.ends_with("hook `[2J6n`"), "{body}");
    assert!(!paused("web", Path::new("/x\x1b[2J")).chars().any(char::is_control));
}

fn names(names: &[&str]) -> BTreeSet<OsString> {
    names.iter().map(OsString::from).collect()
}

#[test]
fn a_root_watch_runs_a_pass_only_for_the_names_the_checks_read_there() {
    let root = Watch { named: [("/r".into(), names(&[".git"]))].into(), ..watch(&["/r/.git"], &[]) };
    let (mut w, passes, t0) = armed(&[("web", root)]);
    let added: BTreeMap<PathBuf, Interest> = w.os.added.iter().cloned().collect();
    assert_eq!(added[Path::new("/r")], Interest::Names { names: names(&[".git"]), writes: false }, "entries only, no writes");
    assert_eq!(added[Path::new("/r/.git")], Interest::All);
    let r = id_of(&w, "/r");
    for name in ["notes.txt", ".git.swp", "target"] {
        w.events(vec![Raw::Changed(r, Some(name.into()))], t0);
    }
    w.run_due(t0 + DEBOUNCE, &|| false);
    assert!(passes.passes.borrow().is_empty(), "an editor save at the root runs nothing");
    w.events(vec![Raw::Changed(r, Some(".git".into()))], t0);
    w.run_due(t0 + DEBOUNCE, &|| false);
    w.events(vec![Raw::Changed(r, None)], t0);
    w.run_due(t0 + DEBOUNCE, &|| false);
    assert_eq!(passes.passes.borrow().len(), 2, ".git, then an unnamed event (kqueue's)");
    w.events(vec![Raw::Changed(id_of(&w, "/r/.git"), Some("anything".into()))], t0);
    w.run_due(t0 + DEBOUNCE, &|| false);
    assert_eq!(passes.passes.borrow().len(), 3, "a git dir takes every name");
}

#[test]
fn a_panicking_pass_rests_its_instance_until_it_next_starts_and_the_others_go_on() {
    let passes = FakePasses::default();
    passes.watches.borrow_mut().insert("bad".into(), watch(&["/b"], &[]));
    passes.watches.borrow_mut().insert("good".into(), watch(&["/g"], &[]));
    passes.panics.borrow_mut().insert("bad".into());
    let mut w = Watcher::new(FakeOs::default(), passes.clone());
    let t0 = Instant::now();
    w.running(&Running::on_default(&["bad", "good"]), t0);
    w.run_due(t0, &|| false);
    w.run_due(t0, &|| false);
    let warnings = w.take_warnings();
    assert!(warnings.len() == 1 && warnings[0].contains("`bad`") && warnings[0].contains("panicked (a bug in the pass)"), "{warnings:?}");
    assert!(!w.os.ids.contains_key(Path::new("/b")));
    passes.passes.borrow_mut().clear();
    w.events(vec![Raw::Overflow], t0);
    w.run_due(t0 + DEBOUNCE, &|| false);
    assert_eq!(*passes.passes.borrow(), [("good".to_string(), true)]);

    passes.panics.borrow_mut().clear();
    w.running(&Running::on_default(&["good"]), t0);
    w.running(&Running::on_default(&["bad", "good"]), t0);
    w.run_due(t0 + DEBOUNCE, &|| false);
    assert!(passes.passes.borrow().contains(&("bad".to_string(), false)), "watched again once it starts again");
}

#[test]
fn no_pass_starts_once_stopping() {
    let passes = FakePasses::default();
    let mut w = Watcher::new(FakeOs::default(), passes.clone());
    let t0 = Instant::now();
    w.running(&Running::on_default(&["a", "b"]), t0);
    w.run_due(t0, &|| true);
    assert!(passes.passes.borrow().is_empty());
}

#[test]
fn a_pass_put_off_runs_deep_when_its_time_comes() {
    struct Later(Instant, Vec<bool>);
    impl Passes for Later {
        fn keys(&mut self, running: &Running) -> Option<BTreeSet<String>> {
            Some(running.up.iter().map(|c| c.name.clone()).collect())
        }
        fn pass(&mut self, _: &str, deep: bool) -> Outcome {
            self.1.push(deep);
            Outcome::Until(self.0)
        }
        fn forget(&mut self, _: &str) {}
    }
    let t0 = Instant::now();
    let mut w = Watcher::new(FakeOs::default(), Later(t0 + ACTS_WINDOW, Vec::new()));
    w.running(&Running::on_default(&["web"]), t0);
    w.run_due(t0, &|| false);
    assert_eq!(w.next_due(), Some(t0 + ACTS_WINDOW));
    w.run_due(t0 + ACTS_WINDOW, &|| false);
    assert_eq!(w.passes.1, [false, true]);
}

#[test]
fn a_sandbox_planting_again_and_again_is_acted_on_a_capped_number_of_times_per_window() {
    let act = |path: &str| Acted { id: Some("G-1".into()), path: path.into(), moved: false, findings: Vec::new() };
    let mut acts = Acts::default();
    let t0 = Instant::now();
    assert_eq!(acts.count("web", &[], t0), None);
    for i in 0..MAX_WATCH_ACTS - 2 {
        assert_eq!(acts.count("web", &[act("/r/.git/config")], t0 + Duration::from_secs(i as u64)), None);
    }
    assert_eq!(acts.paused("web", t0), None);
    let at = t0 + Duration::from_secs(60);
    let crossing = acts.count("web", &[act("/r/.git/hooks/x"), act("/r/.git/config")], at);
    assert_eq!(crossing, Some("/r/.git/config".into()), "told once, naming the path rewritten most");
    assert_eq!(acts.count("web", &[act("/r/.git/config")], at), None, "not told again");
    assert_eq!(acts.paused("web", at), Some(t0 + ACTS_WINDOW));
    assert_eq!(acts.paused("other", at), None, "per instance");
    assert_eq!(acts.paused("web", t0 + ACTS_WINDOW), None, "a new window acts again");
    for _ in 0..MAX_WATCH_ACTS {
        acts.count("web", &[act("/x")], at);
    }
    acts.forget("web");
    assert_eq!(acts.paused("web", at), None, "stopping ends the pause");
    assert_eq!(
        paused("web", Path::new("/x")),
        "git guard: `web` keeps rewriting `/x`; checking it again at the next devsandbox command"
    );
}

#[test]
fn a_standing_warning_is_logged_once_and_again_only_once_it_changed() {
    let mut last = BTreeSet::new();
    let tells = |ts: &[&str]| ts.iter().map(|t| t.to_string()).collect::<Vec<_>>();
    assert_eq!(fresh_tells(&mut last, &tells(&["w1", "act 1"])), tells(&["w1", "act 1"]));
    assert_eq!(fresh_tells(&mut last, &tells(&["w1", "act 2"])), tells(&["act 2"]));
    assert_eq!(fresh_tells(&mut last, &tells(&[])), tells(&[]));
    assert_eq!(fresh_tells(&mut last, &tells(&["w1"])), tells(&["w1"]), "back after a pass without it");
}

#[test]
fn the_watch_keys_running_instances_that_bind_a_checkout_and_forgets_them_whole() {
    let root = std::env::temp_dir().join(format!("devsandbox-guard-keys-{}", std::process::id()));
    let (repo, plain) = (root.join("repo"), root.join("plain"));
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(&plain).unwrap();
    let instance = |key: &str, base: &Path| {
        format!(
            "[instance.{key}]\nsandbox = \"s\"\ncontainer = \"devsandbox-{key}\"\nfolder = \"{0}\"\nbase_folder = \"{0}\"\n\
             workspace = \"/w\"\nbranch_created = false\ncreated_unix = 0\n",
            base.display()
        )
    };
    let text = [instance("up", &repo), instance("down", &repo), instance("nogit", &plain)].concat();
    let state: State = toml::from_str(&text).unwrap();
    let running = Running::on_default(&["devsandbox-up", "devsandbox-nogit"]);
    assert_eq!(binding_keys(&state, &running), BTreeSet::from(["up".to_string()]));

    fn quiet(_: &str) {}
    let mut live = Live::new(Box::new(|_, _| {}), Arc::default(), quiet);
    live.held.insert("up".into(), Held::default());
    live.told.insert("up".into(), BTreeSet::from(["w".to_string()]));
    let act = Acted { id: None, path: "/x".into(), moved: false, findings: Vec::new() };
    live.acts.count("up", &vec![act; MAX_WATCH_ACTS], Instant::now());
    live.forget("up");
    assert!(live.held.is_empty() && live.told.is_empty());
    assert_eq!(live.acts.paused("up", Instant::now()), None);
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(target_os = "linux")]
mod parse {
    use super::*;

    fn event(wd: i32, mask: u32, name: &[u8], pad: usize) -> Vec<u8> {
        let ev = libc::inotify_event { wd, mask, cookie: 0, len: (name.len() + pad) as u32 };
        let size = std::mem::size_of::<libc::inotify_event>();
        let head = unsafe { std::slice::from_raw_parts((&ev as *const libc::inotify_event).cast::<u8>(), size) };
        let mut out = head.to_vec();
        out.extend_from_slice(name);
        out.extend(std::iter::repeat_n(0u8, pad));
        out
    }

    #[test]
    fn several_events_padded_names_and_a_truncated_tail() {
        let mut buf = event(3, libc::IN_CLOSE_WRITE, b"config", 10);
        buf.extend(event(4, libc::IN_CREATE, b"", 0));
        buf.extend(event(5, libc::IN_MOVE_SELF, b"", 0));
        buf.extend(event(-1, libc::IN_Q_OVERFLOW, b"", 0));
        buf.extend(event(6, libc::IN_IGNORED, b"", 0));
        buf.extend(event(7, libc::IN_MOVED_TO, b"index", 11));
        let whole = buf.len();
        buf.extend(event(8, libc::IN_CREATE, b"cut", 13));
        buf.truncate(whole + std::mem::size_of::<libc::inotify_event>() + 2);
        assert_eq!(
            inotify::parse(&buf),
            [
                Raw::Changed(3, Some("config".into())),
                Raw::Changed(4, None),
                Raw::Gone(5),
                Raw::Overflow,
                Raw::Gone(6),
                Raw::Changed(7, Some("index".into())),
            ]
        );
        assert_eq!(inotify::parse(&buf[..5]), []);
    }
}

#[cfg(target_os = "linux")]
mod live {
    use super::*;
    use crate::commands::run::git::tests::{git_in, temp};
    use crate::git_guard::{record_for_tests, watch_pass_at, Bind};
    use std::sync::atomic::AtomicUsize;

    struct TempPasses {
        root: PathBuf,
        base: PathBuf,
        held: Held,
        passes: Arc<AtomicUsize>,
    }

    impl Passes for TempPasses {
        fn keys(&mut self, running: &Running) -> Option<BTreeSet<String>> {
            Some(running.up.iter().map(|c| c.name.clone()).collect())
        }

        fn pass(&mut self, key: &str, deep: bool) -> Outcome {
            self.passes.fetch_add(1, Ordering::SeqCst);
            let binds = [Bind { base: &self.base, worktree: None, off: false }];
            let data = self.root.join("data");
            let g = watch_pass_at(&data.join("git-guard.toml"), &data.join("git-guard"), key, &binds, &mut self.held, deep);
            Outcome::Armed(g.watch)
        }

        fn forget(&mut self, _: &str) {}
    }

    fn quiet(_: &str) {}

    fn until(what: &str, deadline: Duration, done: impl Fn() -> bool) {
        let end = Instant::now() + deadline;
        while !done() {
            assert!(Instant::now() < end, "{what} within {deadline:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_planted_fsmonitor_is_set_aside_moments_after_and_the_guard_then_rests() {
        let root = temp("guard-watch");
        let base = root.join("base");
        std::fs::create_dir_all(&base).unwrap();
        git_in(&base, &["init", "-q", "-b", "main"]);
        let base = base.canonicalize().unwrap();
        let data = root.join("data");
        assert_eq!(record_for_tests(&data.join("git-guard.toml"), &[Bind { base: &base, worktree: None, off: false }]), Vec::<String>::new());

        let passes = Arc::new(AtomicUsize::new(0));
        let temp_passes = TempPasses { root: root.clone(), base: base.clone(), held: Held::default(), passes: Arc::clone(&passes) };
        let worker = GuardWorker::spawn_with(inotify::Inotify::new().unwrap(), temp_passes, Arc::default(), quiet).unwrap();
        worker.feed().send(Running::on_default(&["web"]));
        until("the watch arms", Duration::from_secs(5), || passes.load(Ordering::SeqCst) >= 2);
        std::thread::sleep(DEBOUNCE * 2);
        let armed = passes.load(Ordering::SeqCst);

        for i in 0..5 {
            std::fs::write(base.join("notes.txt"), format!("edit {i}")).unwrap();
            std::thread::sleep(Duration::from_millis(30));
        }
        std::thread::sleep(DEBOUNCE * 3);
        assert_eq!(passes.load(Ordering::SeqCst), armed, "an editor save at the root runs no pass");

        git_in(&base, &["config", "core.fsmonitor", "/tmp/pwn"]);
        let config = base.join(".git/config");
        until("the planted key is set aside", Duration::from_secs(5), || {
            !std::fs::read_to_string(&config).unwrap_or_default().contains("fsmonitor")
        });
        let acted = passes.load(Ordering::SeqCst);
        assert!(acted > armed);
        std::thread::sleep(DEBOUNCE * 4);
        let rested = passes.load(Ordering::SeqCst);
        assert!(rested <= acted + 1, "the guard's own writes end in one clean pass: {acted} then {rested}");
        std::thread::sleep(DEBOUNCE * 3);
        assert_eq!(passes.load(Ordering::SeqCst), rested, "a clean pass writes nothing, so nothing follows it");
        drop(worker);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
