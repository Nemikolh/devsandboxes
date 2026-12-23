use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;

use super::*;
use crate::devsbd::control::CROCKFORD;

struct Clock(Arc<AtomicU64>);

impl Clock {
    fn advance(&self, by: Duration) {
        self.0.fetch_add(by.as_millis() as u64, Ordering::SeqCst);
    }
}

fn data(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dsv-asks-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn registry(tag: &str) -> Registry {
    Registry::new(data(tag))
}

fn manual(tag: &str) -> (Registry, Clock) {
    let base = Instant::now();
    let offset = Arc::new(AtomicU64::new(0));
    let read = Arc::clone(&offset);
    let r = Registry::with_clock(data(tag), Box::new(move || base + Duration::from_millis(read.load(Ordering::SeqCst))));
    (r, Clock(offset))
}

fn ask(scope: &str, repo: Option<&str>, hold: Duration) -> Ask {
    Ask {
        key: AskKey {
            instance_id: "web-1-id".into(),
            credential: "github-work".into(),
            scope: scope.into(),
            repo: repo.map(String::from),
            presence: None,
        },
        instance: "web-1".into(),
        sandbox: "web".into(),
        kind: "github".into(),
        method: "POST".into(),
        route: "/repos/o/r/pulls".into(),
        hold,
        login: None,
    }
}

const LONG: Duration = Duration::from_secs(30);

#[test]
fn ids_are_r_and_twelve_crockford_characters() {
    let r = registry("ids");
    let id = r.ask(&ask("pr.write", None, LONG)).unwrap().id;
    let rest = id.strip_prefix("R-").unwrap();
    assert_eq!(rest.len(), 12, "{id}");
    assert!(rest.bytes().all(|b| CROCKFORD.contains(&b)), "{id}");
    assert!(is_request_id(&id));
    assert_ne!(fresh_id("R-").unwrap(), fresh_id("R-").unwrap());
    for not in ["github-work", "R-", "R-0123456789A", "R-0123456789ABC", "R-0123456789AI", "r-0123456789AB"] {
        assert!(!is_request_id(not), "{not}");
    }
}

#[test]
fn the_same_key_joins_and_another_repo_opens_its_own() {
    let (r, _) = manual("join");
    let a = r.ask(&ask("pr.write", Some("o/r"), LONG)).unwrap();
    let b = r.ask(&ask("pr.write", Some("o/r"), LONG)).unwrap();
    assert_eq!(a.id, b.id);
    let c = r.ask(&ask("pr.write", Some("o/s"), LONG)).unwrap();
    assert_ne!(a.id, c.id);
    let pending = r.pending();
    assert_eq!(pending.iter().map(|p| (p.id.as_str(), p.waiting)).collect::<Vec<_>>(), [(a.id(), 2), (c.id(), 1)]);
    let p = &pending[0];
    assert_eq!((p.instance.as_str(), p.method.as_str(), p.route.as_str()), ("web-1", "POST", "/repos/o/r/pulls"));
    assert_eq!(p.key.repo.as_deref(), Some("o/r"));
}

#[test]
fn past_the_cap_a_new_request_is_refused_at_once() {
    let (r, clock) = manual("cap");
    let first = r.ask(&ask("a", None, LONG)).unwrap();
    r.ask(&ask("b", None, LONG)).unwrap();
    r.ask(&ask("c", None, LONG)).unwrap();
    let e = r.ask(&ask("d", None, LONG)).unwrap_err();
    assert_eq!((e.status, e.verdict), (403, "pending"));
    assert_eq!(e.reason, format!("another request pending for this instance: {}", first.id));
    assert_eq!(e.request.as_deref(), Some(first.id()));
    assert_eq!(e.todo, Some(format!("devsbd access wait {0}, then retry; on the host: devsandbox access approve {0}", first.id)));
    assert_eq!(r.pending().len(), 3, "no new request");
    assert_eq!(r.ask(&ask("a", None, LONG)).unwrap().id, first.id);
    let mut other = ask("d", None, LONG);
    other.key.instance_id = "other-id".into();
    r.ask(&other).unwrap();
    clock.advance(LONG);
    r.ask(&ask("d", None, LONG)).unwrap();
}

#[test]
fn an_answer_wakes_every_waiter() {
    let r = Arc::new(registry("wake"));
    let changes = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&changes);
    r.on_change(Box::new(move || {
        counted.fetch_add(1, Ordering::SeqCst);
    }));
    let tickets = [r.ask(&ask("pr.write", None, LONG)).unwrap(), r.ask(&ask("pr.write", None, LONG)).unwrap()];
    let id = tickets[0].id.clone();
    let waiters: Vec<_> = tickets
        .into_iter()
        .map(|t| {
            let r = Arc::clone(&r);
            thread::spawn(move || r.wait(t))
        })
        .collect();
    thread::sleep(Duration::from_millis(50));
    let answered = r.answer(&id, Answer::Once).unwrap().unwrap();
    assert_eq!(answered.waiting, 2);
    for w in waiters {
        assert_eq!(w.join().unwrap(), Some(Answer::Once));
    }
    assert!(r.pending().is_empty());
    assert!(r.answer(&id, Answer::Once).unwrap().is_none(), "answered once");
    assert!(!answers::path(&r.data).exists(), "a once keeps nothing");
    assert!(!r.granted(&ask("pr.write", None, LONG).key), "answered in the hold: no grant left over");
    assert_eq!(changes.load(Ordering::SeqCst), 5);
}

#[test]
fn deny_and_this_instance_are_kept_in_access_json_and_wake_the_waiters() {
    let r = Arc::new(registry("kept"));
    for (answer, kind, repo) in [(Answer::Deny, Kind::Deny, None), (Answer::Instance, Kind::Instance, Some("o/r"))] {
        let t = r.ask(&ask("pr.write", repo, LONG)).unwrap();
        let id = t.id.clone();
        let waiter = {
            let r = Arc::clone(&r);
            thread::spawn(move || r.wait(t))
        };
        thread::sleep(Duration::from_millis(50));
        r.answer(&id, answer).unwrap().unwrap();
        assert_eq!(waiter.join().unwrap(), Some(answer));
        assert!(r.pending().is_empty());
        let kept = answers::load(&answers::path(&r.data)).unwrap();
        let found = answers::lookup(&kept, &ask("pr.write", repo, LONG).key).unwrap();
        assert_eq!((found.id.as_str(), found.answer, found.instance.as_str()), (id.as_str(), kind, "web-1"));
        assert!(crate::broker::lfs::parse_rfc3339(&found.at).is_some(), "{}", found.at);
    }
    assert!(!home::path(&r.data).exists(), "no rule");
}

#[test]
fn always_is_a_rule_on_the_credential_and_wakes_the_waiters() {
    let r = Arc::new(registry("always"));
    let path = home::path(&r.data);
    home::update(&path, |h| Ok(h.insert("github-work".into(), home::Entry::new("github", None)))).unwrap();
    let t = r.ask(&ask("pr.write", Some("o/r"), LONG)).unwrap();
    let id = t.id.clone();
    let waiter = {
        let r = Arc::clone(&r);
        thread::spawn(move || r.wait(t))
    };
    thread::sleep(Duration::from_millis(50));
    r.answer(&id, Answer::Always).unwrap().unwrap();
    assert_eq!(waiter.join().unwrap(), Some(Answer::Always));
    let rules = home::load(&path).unwrap()["github-work"].rules.clone();
    let want = Rule { scope: "pr.write".into(), repo: Some("o/r".into()), sandbox: Some("web".into()), profile: None, id: Some(id) };
    assert_eq!(rules, [want]);
    assert!(!answers::path(&r.data).exists(), "nothing in access.json");

    home::update(&path, |h| {
        h.clear();
        Ok(())
    })
    .unwrap();
    let t = r.ask(&ask("pr.read", None, LONG)).unwrap();
    let err = format!("{:#}", r.answer(t.id(), Answer::Always).unwrap_err());
    assert!(err.contains("credential `github-work` is gone"), "{err}");
    assert_eq!(r.pending()[0].id, t.id);
}

#[test]
fn always_on_a_profile_secret_is_a_rule_on_its_credential() {
    let r = registry("always-profile");
    let path = home::path(&r.data);
    home::update(&path, |h| Ok(h.insert("github-work".into(), home::Entry::new("github", None)))).unwrap();
    let mut asked = ask("pr.write", Some("o/r"), LONG);
    asked.key.credential = "github-work@personal".into();
    let t = r.ask(&asked).unwrap();
    r.answer(t.id(), Answer::Always).unwrap().unwrap();
    let rules = home::load(&path).unwrap()["github-work"].rules.clone();
    assert_eq!(rules.len(), 1);
    assert_eq!((rules[0].profile.as_deref(), rules[0].sandbox.as_deref()), (Some("personal"), Some(asked.sandbox.as_str())), "only that profile's account");
}

#[test]
fn a_late_instance_answer_is_kept_and_leaves_no_one_shot_grant() {
    let (r, clock) = manual("late-kept");
    let key = ask("pr.write", None, LONG).key;
    let t = r.ask(&ask("pr.write", None, Duration::from_secs(1))).unwrap();
    let id = t.id.clone();
    clock.advance(Duration::from_secs(1));
    r.wait(t);
    r.answer(&id, Answer::Instance).unwrap().unwrap();
    assert!(!r.granted(&key));
    let kept = answers::load(&answers::path(&r.data)).unwrap();
    assert_eq!(answers::lookup(&kept, &key).map(|a| a.answer), Some(Kind::Instance));
}

#[test]
fn the_hold_ends_unanswered_and_the_request_stays_listed() {
    let r = registry("unanswered");
    let started = Instant::now();
    let t = r.ask(&ask("pr.write", None, Duration::from_millis(50))).unwrap();
    let id = t.id.clone();
    assert_eq!(r.wait(t), None);
    assert!(started.elapsed() >= Duration::from_millis(50));
    let pending = r.pending();
    assert_eq!((pending[0].id.as_str(), pending[0].waiting), (id.as_str(), 0));
    assert_eq!(r.ask(&ask("pr.write", None, LONG)).unwrap().id, id);
}

#[test]
fn a_late_once_grants_the_next_matching_call_once() {
    let (r, clock) = manual("late-once");
    let key = ask("pr.write", Some("o/r"), LONG).key;
    let t = r.ask(&ask("pr.write", Some("o/r"), Duration::from_secs(1))).unwrap();
    let id = t.id.clone();
    clock.advance(Duration::from_secs(1));
    assert_eq!(r.wait(t), None);
    assert!(!r.granted(&key), "not answered yet");
    r.answer(&id, Answer::Once).unwrap();
    assert!(r.pending().is_empty());
    let mut other_repo = key.clone();
    other_repo.repo = Some("o/s".into());
    assert!(!r.granted(&other_repo));
    assert!(r.granted(&key));
    assert!(!r.granted(&key), "one call only");

    let t = r.ask(&ask("pr.write", Some("o/r"), Duration::from_secs(1))).unwrap();
    let id = t.id.clone();
    clock.advance(Duration::from_secs(1));
    r.wait(t);
    r.answer(&id, Answer::Once).unwrap();
    clock.advance(LATE_GRANT);
    assert!(!r.granted(&key));

    let t = r.ask(&ask("pr.write", Some("o/r"), Duration::from_secs(1))).unwrap();
    let id = t.id.clone();
    clock.advance(Duration::from_secs(1));
    r.wait(t);
    r.answer(&id, Answer::Deny).unwrap();
    assert!(!r.granted(&key));
}

#[test]
fn an_unanswered_request_goes_once_its_late_window_passes() {
    let (r, clock) = manual("late-window");
    let t = r.ask(&ask("pr.write", None, Duration::from_secs(1))).unwrap();
    let id = t.id.clone();
    clock.advance(Duration::from_secs(1));
    r.wait(t);
    clock.advance(LATE_GRANT - Duration::from_millis(1));
    assert_eq!(r.pending().len(), 1);
    clock.advance(Duration::from_millis(1));
    assert!(r.pending().is_empty());
    assert!(r.answer(&id, Answer::Once).unwrap().is_none());
}

#[test]
fn a_request_leaving_its_late_window_calls_the_hook_once() {
    let (r, clock) = manual("prune-hook");
    let changes = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&changes);
    r.on_change(Box::new(move || {
        counted.fetch_add(1, Ordering::SeqCst);
    }));
    let t = r.ask(&ask("pr.write", None, Duration::from_secs(1))).unwrap();
    clock.advance(Duration::from_secs(1));
    r.wait(t);
    let before = changes.load(Ordering::SeqCst);
    r.prune();
    assert_eq!(changes.load(Ordering::SeqCst), before, "nothing dropped");
    clock.advance(LATE_GRANT);
    r.prune();
    assert_eq!(changes.load(Ordering::SeqCst), before + 1);
    assert!(r.pending().is_empty());
    assert_eq!(changes.load(Ordering::SeqCst), before + 1, "dropped once");
}

#[test]
fn answers_parse_from_their_markers() {
    for a in [Answer::Once, Answer::Instance, Answer::Always, Answer::Deny] {
        assert_eq!(Answer::parse(a.marker()), Some(a));
    }
    assert_eq!(Answer::parse("yes"), None);
    assert_eq!(Answer::parse("deny-once"), None, "the popup's own: no client sends it");
}

#[test]
fn a_popup_deny_refuses_every_waiter_keeps_nothing_and_leaves_no_grant() {
    let (r, clock) = manual("deny-once");
    let r = Arc::new(r);
    let tickets = [r.ask(&ask("pr.write", Some("o/r"), LONG)).unwrap(), r.ask(&ask("pr.write", Some("o/r"), LONG)).unwrap()];
    let id = tickets[0].id.clone();
    let waiters: Vec<_> = tickets
        .into_iter()
        .map(|t| {
            let r = Arc::clone(&r);
            thread::spawn(move || r.wait(t))
        })
        .collect();
    thread::sleep(Duration::from_millis(50));
    assert_eq!(r.answer(&id, Answer::DenyOnce).unwrap().unwrap().waiting, 2);
    for w in waiters {
        assert_eq!(w.join().unwrap(), Some(Answer::DenyOnce), "the joined call too");
    }
    assert!(!Answer::DenyOnce.allows());
    assert!(!answers::path(&r.data).exists(), "nothing kept");
    assert_eq!(served(Some(&r), "web-1-id", &wait_request(&id, None), LONG), "status ok\nbody deny\n", "access wait reads a deny");
    let retry = r.ask(&ask("pr.write", Some("o/r"), LONG)).unwrap();
    assert!(retry.opened() && retry.id != id, "a retry asks again");

    let late = ask("pr.write", Some("o/s"), Duration::from_secs(1));
    let t = r.ask(&late).unwrap();
    let id = t.id.clone();
    clock.advance(Duration::from_secs(1));
    assert_eq!(r.wait(t), None);
    r.answer(&id, Answer::DenyOnce).unwrap().unwrap();
    assert!(!r.granted(&late.key), "no late grant");
    assert!(!answers::path(&r.data).exists());
    assert!(open_asks::load(&open_asks::path(&r.data)).unwrap().requests.iter().all(|o| o.id != id), "answered: gone from asks.json");
}

static POPUP_LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn popup_log(line: &str) {
    POPUP_LOG.lock().unwrap().push(line.to_string());
}

#[test]
fn a_popup_button_answers_once_or_deny_once_and_logs_each_click() {
    let r = Arc::new(registry("popup-buttons"));
    r.log_to(popup_log);
    let t = r.ask(&login_ask("web-1-id", "claude", true, LONG)).unwrap();
    let id = t.id.clone();
    let waiter = wait_login_on(&r, t);
    r.answer_from_popup(&id, "default");
    assert_eq!(r.pending().len(), 1, "an unknown action is ignored");
    r.answer_from_popup(&id, "deny");
    assert_eq!(waiter.join().unwrap(), Some(LoginAnswer::Deny), "a login's deny");
    r.answer_from_popup(&id, "once");
    let t = r.ask(&ask("pr.write", None, LONG)).unwrap();
    let scope_id = t.id.clone();
    r.answer_from_popup(&scope_id, "once");
    assert_eq!(r.wait(t), Some(Answer::Once));
    assert_eq!(
        *POPUP_LOG.lock().unwrap(),
        [
            format!("broker: request {id} answered `deny-once` from its popup"),
            format!("broker: request {id}: `once` from its popup, but it is no longer pending"),
            format!("broker: request {scope_id} answered `once` from its popup"),
        ]
    );
}

#[test]
fn a_popup_offers_open_inbox_only_when_asked_and_never_more_than_three_actions() {
    for approve in [false, true] {
        let keys = |open: bool| popup_actions(approve, open).into_iter().map(|(key, _)| key).collect::<Vec<_>>();
        assert!(!keys(false).iter().any(|k| k == POPUP_OPEN), "approve {approve}");
        assert_eq!(keys(true), [keys(false), vec![POPUP_OPEN.to_string()]].concat(), "approve {approve}");
        assert!(keys(true).len() <= 3, "GNOME shows at most 3 buttons");
    }
}

#[test]
fn a_call_keeps_the_grants_it_took() {
    let (r, clock) = manual("keeps");
    let key = ask("pr.write", None, LONG).key;
    let t = r.ask(&ask("pr.write", None, Duration::from_secs(1))).unwrap();
    let id = t.id.clone();
    clock.advance(Duration::from_secs(1));
    r.wait(t);
    r.answer(&id, Answer::Once).unwrap();
    let grants = Grants::new(&r);
    assert!(grants.granted(&key));
    assert!(grants.granted(&key), "the same call, decided again");
    assert!(!Grants::new(&r).granted(&key), "taken from the registry");
    let held = ask("x", None, LONG).key;
    assert!(!grants.granted(&held));
    grants.allow(held.clone());
    assert!(grants.granted(&held));
}

fn unheld(r: &Registry, clock: &Clock) -> (String, AskKey) {
    let a = ask("pr.write", None, Duration::from_secs(1));
    let t = r.ask(&a).unwrap();
    let id = t.id.clone();
    clock.advance(Duration::from_secs(1));
    assert_eq!(r.wait(t), None);
    (id, a.key)
}

#[test]
fn wait_answer_reads_an_answer_given_before_it_and_leaves_the_late_grant() {
    let (r, clock) = manual("wait-before");
    let (id, key) = unheld(&r, &clock);
    r.answer(&id, Answer::Once).unwrap();
    assert_eq!(r.wait_answer(&id, "web-1-id", r.now()), Outcome::Answered(Answer::Once));
    assert!(r.granted(&key), "the retry still gets its one-shot grant");
    clock.advance(LATE_GRANT - Duration::from_millis(1));
    assert_eq!(r.wait_answer(&id, "web-1-id", r.now()), Outcome::Answered(Answer::Once));
    clock.advance(Duration::from_millis(1));
    assert_eq!(r.wait_answer(&id, "web-1-id", r.now()), Outcome::Unknown);
}

#[test]
fn wait_answer_wakes_on_an_answer_given_while_it_waits() {
    let r = Arc::new(registry("wait-during"));
    let t = r.ask(&ask("pr.write", None, Duration::from_millis(10))).unwrap();
    let id = t.id.clone();
    assert_eq!(r.wait(t), None);
    let waiter = {
        let (r, id) = (Arc::clone(&r), id.clone());
        thread::spawn(move || r.wait_answer(&id, "web-1-id", r.now() + LONG))
    };
    thread::sleep(Duration::from_millis(50));
    let started = Instant::now();
    r.answer(&id, Answer::Deny).unwrap();
    assert_eq!(waiter.join().unwrap(), Outcome::Answered(Answer::Deny));
    assert!(started.elapsed() < LONG);
    assert_eq!(r.pending().len(), 0, "never counted as a waiter");
}

#[test]
fn wait_answer_times_out_pending_and_hides_other_instances_requests() {
    let (r, clock) = manual("wait-pending");
    let (id, _) = unheld(&r, &clock);
    assert_eq!(r.wait_answer(&id, "web-1-id", r.now()), Outcome::Pending);
    assert_eq!(r.pending()[0].waiting, 0);
    assert_eq!(r.wait_answer(&id, "other-id", r.now() + LONG), Outcome::Unknown, "at once, not at the deadline");
    assert_eq!(r.wait_answer("R-0000000000AB", "web-1-id", r.now() + LONG), Outcome::Unknown);
    r.answer(&id, Answer::Instance).unwrap();
    assert_eq!(r.wait_answer(&id, "other-id", r.now()), Outcome::Unknown, "nor their answers");
    assert_eq!(r.wait_answer(&id, "web-1-id", r.now()), Outcome::Answered(Answer::Instance));
    let (id, _) = unheld(&r, &clock);
    clock.advance(LATE_GRANT);
    assert_eq!(r.wait_answer(&id, "web-1-id", r.now()), Outcome::Unknown);
}

fn wait_request(id: &str, timeout: Option<u64>) -> control::Request {
    control::Request { id: Some(id.into()), timeout, ..control::Request::new(Op::AccessWait) }
}

fn served(asks: Option<&Registry>, instance_id: &str, req: &control::Request, ping: Duration) -> String {
    let mut out = Vec::new();
    serve_wait(asks, instance_id, req, &mut out, ping);
    String::from_utf8(out).unwrap()
}

#[test]
fn serve_wait_pings_then_answers_one_response() {
    let r = registry("serve-wait");
    let t = r.ask(&ask("pr.write", None, Duration::from_millis(10))).unwrap();
    let id = t.id.clone();
    r.wait(t);
    let ping = format!("{}\n", control::FOLLOW_PING_LINE);
    let started = Instant::now();
    let out = served(Some(&r), "web-1-id", &wait_request(&id, Some(1)), Duration::from_millis(300));
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(out, format!("{}status ok\nbody pending\n", ping.repeat(3)));
    r.answer(&id, Answer::Once).unwrap();
    assert_eq!(served(Some(&r), "web-1-id", &wait_request(&id, None), LONG), "status ok\nbody once\n");
    assert_eq!(served(Some(&r), "other-id", &wait_request(&id, None), LONG), "status ok\nbody unknown\n");
    assert_eq!(served(None, "web-1-id", &wait_request(&id, None), LONG), "status ok\nbody unknown\n");
}

#[test]
fn serve_wait_takes_only_a_request_id_and_a_timeout() {
    let r = registry("serve-wait-usage");
    let usage = |req: &control::Request| served(Some(&r), "web-1-id", req, LONG);
    assert_eq!(usage(&control::Request::new(Op::AccessWait)), "status usage\nbody `access-wait` needs `id`\n");
    assert_eq!(usage(&wait_request("1790000000-a1b2", None)), "status usage\nbody bad request id `1790000000-a1b2`\n");
    let keyed = control::Request { key: Some("pr-1".into()), ..wait_request("R-0123456789AB", None) };
    assert_eq!(usage(&keyed), "status usage\nbody `access-wait` takes only `id` and `timeout`\n");
}

#[test]
fn serve_wait_ends_when_a_ping_cannot_be_written() {
    struct Gone;
    impl Write for Gone {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let r = registry("serve-wait-gone");
    let t = r.ask(&ask("pr.write", None, Duration::from_millis(10))).unwrap();
    let id = t.id.clone();
    r.wait(t);
    let started = Instant::now();
    serve_wait(Some(&r), "web-1-id", &wait_request(&id, Some(30)), &mut Gone, Duration::from_millis(20));
    assert!(started.elapsed() < LONG);
}

#[test]
fn every_answer_marker_has_an_exit_code() {
    for a in [Answer::Once, Answer::Instance, Answer::Always, Answer::Deny] {
        let code = control::access_exit_code(a.marker());
        assert_eq!(code, Some(if a.allows() { control::EXIT_OK } else { control::EXIT_ACCESS_DENY }), "{a:?}");
    }
}

fn presence_ask(target: &str) -> Ask {
    let mut a = ask("git.push", Some("o/r"), LONG);
    a.key.presence = Some(PresenceAt { route: format!("DELETE /repos/o/r/git/refs/tags/{target}"), target: target.into() });
    a
}

#[test]
fn presence_requests_dedupe_by_target_and_are_capped_at_one() {
    let (r, clock) = manual("presence-cap");
    let v1 = r.ask(&presence_ask("v1")).unwrap();
    assert_eq!(r.ask(&presence_ask("v1")).unwrap().id, v1.id, "a retry joins");
    let e = r.ask(&presence_ask("v2")).unwrap_err();
    assert_eq!((e.status, e.verdict, e.request.as_deref()), (403, "pending", Some(v1.id())));
    for s in ["a", "b", "c"] {
        r.ask(&ask(s, None, LONG)).unwrap();
    }
    assert!(r.ask(&ask("d", None, LONG)).is_err());
    assert_eq!(r.pending().len(), 4);
    clock.advance(LONG);
    r.ask(&presence_ask("v2")).unwrap();
}

#[test]
fn a_presence_request_takes_no_always_and_keeps_its_target() {
    let r = registry("presence-answer");
    home::update(&home::path(&r.data), |h| Ok(h.insert("github-work".into(), home::Entry::new("github", None)))).unwrap();
    let t = r.ask(&presence_ask("v1")).unwrap();
    let e = r.answer(t.id(), Answer::Always).unwrap_err();
    let not = e.downcast_ref::<BadAnswer>().expect("a BadAnswer");
    assert!(not.0.contains("never always"), "{not}");
    assert_eq!(r.pending().len(), 1, "still unanswered");
    assert!(home::load(&home::path(&r.data)).unwrap()["github-work"].rules.is_empty(), "no rule written");
    r.answer(t.id(), Answer::Instance).unwrap().unwrap();
    let kept = answers::load(&answers::path(&r.data)).unwrap();
    let found = answers::lookup(&kept, &presence_ask("v1").key).unwrap();
    assert_eq!(found.presence.as_ref().map(|p| p.target.as_str()), Some("v1"));
    assert!(answers::lookup(&kept, &presence_ask("v2").key).is_none(), "another target");
    assert!(answers::lookup(&kept, &ask("git.push", Some("o/r"), LONG).key).is_none(), "nor the scope");
    let _ = std::fs::remove_dir_all(&r.data);
}

fn login_ask(instance_id: &str, credential: &str, new: bool, hold: Duration) -> Ask {
    let mut a = ask("login", None, hold);
    a.key.instance_id = instance_id.into();
    a.key.credential = credential.into();
    a.kind = "anthropic".into();
    a.route = "/v1/oauth/token".into();
    a.login = Some(LoginAsk { account: Some("alice@example.com (Acme)".into()), new, profile: None, note: Some("consumer plan".into()), replaces: (!new).then(|| "a pasted token".into()) });
    a
}

fn wait_login_on(r: &Arc<Registry>, t: Ticket) -> thread::JoinHandle<Option<LoginAnswer>> {
    let r = Arc::clone(r);
    thread::spawn(move || r.wait_login(t))
}

#[test]
fn a_login_request_takes_once_or_deny_only_and_keeps_nothing() {
    let r = Arc::new(registry("login-answers"));
    home::update(&home::path(&r.data), |h| Ok(h.insert("claude".into(), home::Entry::new("anthropic", None)))).unwrap();
    let changes = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&changes);
    r.on_change(Box::new(move || {
        counted.fetch_add(1, Ordering::SeqCst);
    }));
    let t = r.ask(&login_ask("web-1-id", "claude", false, LONG)).unwrap();
    assert!(t.opened());
    assert_eq!(changes.load(Ordering::SeqCst), 1, "an open is a change");
    let id = t.id.clone();
    let listed = r.pending();
    assert_eq!(listed[0].login.as_ref().map(|l| (l.account.as_deref().unwrap_or_default(), l.new)), Some(("alice@example.com (Acme)", false)));
    for a in [Answer::Instance, Answer::Always] {
        let e = r.decide(&id, a, None).unwrap_err();
        let bad = e.downcast_ref::<BadAnswer>().expect("a BadAnswer");
        assert!(bad.0.contains("confirm it once or deny it"), "{bad}");
    }
    assert_eq!(r.pending().len(), 1, "still unanswered");
    let waiter = wait_login_on(&r, t);
    thread::sleep(Duration::from_millis(50));
    r.decide(&id, Answer::Once, None).unwrap().unwrap();
    assert_eq!(waiter.join().unwrap(), Some(LoginAnswer::Once { name: None }));
    assert_eq!(r.wait_answer(&id, "web-1-id", r.now()), Outcome::Answered(Answer::Once), "access wait reads it");

    let t = r.ask(&login_ask("web-1-id", "claude", false, LONG)).unwrap();
    let id = t.id.clone();
    let waiter = wait_login_on(&r, t);
    thread::sleep(Duration::from_millis(50));
    r.decide(&id, Answer::Deny, None).unwrap().unwrap();
    assert_eq!(waiter.join().unwrap(), Some(LoginAnswer::Deny));
    assert!(r.pending().is_empty());
    assert!(!answers::path(&r.data).exists(), "a login's deny is never kept");
    assert!(home::load(&home::path(&r.data)).unwrap()["claude"].rules.is_empty(), "no rule");
    assert!(!r.granted(&login_ask("web-1-id", "claude", false, LONG).key), "no grant");
    assert!(!open_asks::path(&r.data).exists(), "never in asks.json");
}

#[test]
fn a_new_credential_login_takes_a_valid_name_and_nothing_else_does() {
    let r = Arc::new(registry("login-name"));
    let t = r.ask(&login_ask("web-1-id", "anthropic", true, LONG)).unwrap();
    let id = t.id.clone();
    let bad = |a, name| format!("{}", r.decide(&id, a, Some(name)).unwrap_err().downcast_ref::<BadAnswer>().expect("a BadAnswer"));
    assert!(bad(Answer::Once, "Claude Work").contains("credential name `Claude Work`"));
    assert!(bad(Answer::Deny, "claude-work").contains("a name goes with confirming it once"));
    let home_path = home::path(&r.data);
    home::update(&home_path, |h| Ok(h.insert("claude".into(), home::Entry::new("anthropic", None)))).unwrap();
    assert!(bad(Answer::Once, "claude").contains("credential `claude` exists: pick a new name"));
    let other = r.ask(&login_ask("web-2-id", "claude-2", true, LONG)).unwrap();
    let said = bad(Answer::Once, "claude-2");
    assert!(said.contains(&format!("login request {} is for credential `claude-2`", other.id)), "{said}");
    let text = std::fs::read_to_string(&home_path).unwrap();
    std::fs::write(&home_path, "not = [toml").unwrap();
    assert!(bad(Answer::Once, "claude-work").contains("cannot check the name `claude-work`"));
    std::fs::write(&home_path, text).unwrap();
    let waiter = wait_login_on(&r, t);
    thread::sleep(Duration::from_millis(50));
    r.decide(&id, Answer::Once, Some("claude-work")).unwrap().unwrap();
    assert_eq!(waiter.join().unwrap(), Some(LoginAnswer::Once { name: Some("claude-work".into()) }));

    let t = r.ask(&login_ask("web-1-id", "claude-3", false, LONG)).unwrap();
    let e = r.decide(t.id(), Answer::Once, Some("other")).unwrap_err();
    assert!(e.to_string().contains("replaces the token of credential `claude-3`: it takes no name"), "{e}");
    let t = r.ask(&ask("pr.write", None, LONG)).unwrap();
    let e = r.decide(t.id(), Answer::Once, Some("other")).unwrap_err();
    assert!(e.to_string().contains("isn't a login request"), "{e}");
    assert_eq!(r.pending().len(), 3, "all still unanswered");
}

#[test]
fn one_login_per_credential_never_joined_and_outside_the_caps() {
    let (r, _) = manual("login-one");
    let first = r.ask(&login_ask("web-1-id", "claude", false, LONG)).unwrap();
    let e = r.ask(&login_ask("web-1-id", "claude", false, LONG)).unwrap_err();
    assert_eq!((e.status, e.verdict, e.request.as_deref()), (403, "pending", Some(first.id())));
    assert_eq!(e.reason, format!("another login pending for credential `claude`: {}", first.id));
    let e = r.ask(&login_ask("web-2-id", "claude", false, LONG)).unwrap_err();
    assert_eq!((e.status, e.verdict, e.request.as_deref(), e.todo.as_deref()), (403, "pending", None, None), "no id of another instance");
    assert_eq!(e.reason, "another sandbox's login for credential `claude` is pending: retry once it's answered");
    assert!(!e.reason.contains(first.id()));
    r.ask(&login_ask("web-1-id", "claude-2", true, LONG)).unwrap();
    let mut same_key = ask("login", None, LONG);
    same_key.key.credential = "claude".into();
    let scope = r.ask(&same_key).unwrap();
    assert!(scope.opened() && scope.id != first.id, "a scope request never joins a login");
    assert_eq!(r.ask(&same_key).unwrap().id, scope.id, "but joins its own");
    for s in ["a", "b"] {
        r.ask(&ask(s, None, LONG)).unwrap();
    }
    assert!(r.ask(&ask("c", None, LONG)).is_err(), "the scope cap counts scope requests only");
    assert_eq!(r.pending().len(), 5);
}

fn added_ask(instance_id: &str, credential: &str, profile: &str) -> Ask {
    let mut a = login_ask(instance_id, &format!("{credential}@{profile}"), false, LONG);
    let l = a.login.as_mut().unwrap();
    (l.profile, l.replaces) = (Some(profile.into()), None);
    a
}

#[test]
fn one_login_per_secret_so_two_profiles_log_in_at_once() {
    let (r, _) = manual("login-per-secret");
    let shared = r.ask(&login_ask("web-1-id", "anthropic", false, LONG)).unwrap();
    let personal = r.ask(&added_ask("web-2-id", "anthropic", "personal")).unwrap();
    let oss = r.ask(&added_ask("web-3-id", "anthropic", "oss")).unwrap();
    assert!(personal.opened() && oss.opened() && personal.id != oss.id && personal.id != shared.id);
    let e = r.ask(&added_ask("web-4-id", "anthropic", "personal")).unwrap_err();
    assert_eq!(e.reason, "another sandbox's login for credential `anthropic@personal` is pending: retry once it's answered");
    assert_eq!(r.pending().len(), 3);

    let e = r.decide(personal.id(), Answer::Once, Some("claude-personal")).unwrap_err();
    assert_eq!(
        e.to_string(),
        format!("request {} adds profile `personal`'s secret to credential `anthropic`: it takes no name", personal.id)
    );
    assert!(r.decide(personal.id(), Answer::Once, None).unwrap().is_some());
}

#[test]
fn a_login_answered_before_its_waiter_wakes_still_holds_its_credential() {
    let (r, _) = manual("login-woken");
    let t = r.ask(&login_ask("web-1-id", "claude", true, LONG)).unwrap();
    r.decide(t.id(), Answer::Once, Some("claude-work")).unwrap().unwrap();
    for credential in ["claude", "claude-work"] {
        let e = r.ask(&login_ask("web-1-id", credential, false, LONG)).unwrap_err();
        assert_eq!(e.request.as_deref(), Some(t.id()), "{credential}: the waiter hasn't woken");
    }
    assert_eq!(r.wait_login(t), Some(LoginAnswer::Once { name: Some("claude-work".into()) }));
    r.ask(&login_ask("web-1-id", "claude", false, LONG)).unwrap();
}

#[test]
fn a_login_never_joins_a_scope_request_with_its_key() {
    let (r, _) = manual("login-no-join");
    let scope = r.ask(&ask("login", None, LONG)).unwrap();
    let login = r.ask(&login_ask("web-1-id", "github-work", false, LONG)).unwrap();
    assert_eq!(login_ask("web-1-id", "github-work", false, LONG).key, ask("login", None, LONG).key);
    assert!(login.opened() && login.id != scope.id);
    assert_eq!(r.pending().len(), 2);
}

#[test]
fn a_login_request_lives_in_memory_and_is_gone_when_its_hold_ends() {
    let (r, clock) = manual("login-memory");
    let t = r.ask(&login_ask("web-1-id", "claude", false, Duration::from_secs(1))).unwrap();
    let id = t.id.clone();
    assert!(!open_asks::path(&r.data).exists(), "never written");
    assert!(reloaded(&r).pending().is_empty());
    clock.advance(Duration::from_secs(1));
    assert_eq!(r.wait_login(t), None);
    assert!(r.pending().is_empty(), "no late window");
    assert!(r.decide(&id, Answer::Once, None).unwrap().is_none());
    assert_eq!(r.wait_answer(&id, "web-1-id", r.now()), Outcome::Unknown);
    r.ask(&login_ask("web-2-id", "claude", false, LONG)).unwrap();
    r.ask(&ask("pr.write", None, LONG)).unwrap();
    let saved = open_asks::load(&open_asks::path(&r.data)).unwrap();
    assert_eq!(saved.requests.len(), 1, "only the scope request: {saved:?}");
}

#[test]
fn a_drain_releases_a_login_and_opens_none_after() {
    let r = Arc::new(registry("login-drain"));
    let t = r.ask(&login_ask("web-1-id", "claude", false, LONG)).unwrap();
    let waiter = wait_login_on(&r, t);
    thread::sleep(Duration::from_millis(50));
    r.drain();
    assert_eq!(waiter.join().unwrap(), None);
    assert!(r.pending().is_empty(), "nothing left for a successor");
    let e = r.ask(&login_ask("web-1-id", "claude", false, LONG)).unwrap_err();
    assert_eq!((e.verdict, e.request.as_deref(), e.retry_after_secs), ("pending", None, Some(DRAIN_RETRY_AFTER_SECS)));
}

#[test]
fn a_second_answer_to_the_same_request_finds_it_answered_and_writes_nothing() {
    let r = registry("twice");
    let t = r.ask(&ask("pr.write", Some("o/r"), LONG)).unwrap();
    r.answer(&t.id, Answer::Instance).unwrap().unwrap();
    let kept = answers::path(&r.data);
    std::fs::remove_file(&kept).unwrap();
    assert!(r.answer(&t.id, Answer::Instance).unwrap().is_none());
    assert!(!kept.exists());
}

fn reloaded(from: &Registry) -> Registry {
    let r = Registry::new(from.data.clone());
    r.load();
    r
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64
}

#[test]
fn a_request_opened_by_one_registry_is_listed_answered_and_waited_on_through_the_next() {
    let first = registry("reload");
    let t = first.ask(&ask("pr.write", Some("o/r"), Duration::from_millis(10))).unwrap();
    let id = t.id.clone();
    assert_eq!(first.wait(t), None);
    let saved = open_asks::load(&open_asks::path(&first.data)).unwrap();
    assert_eq!(saved.requests.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), [id.as_str()]);
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(open_asks::path(&first.data)).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o600);

    let next = Arc::new(reloaded(&first));
    let listed = next.pending();
    assert_eq!(listed.len(), 1);
    let p = &listed[0];
    assert_eq!((p.id.as_str(), p.instance.as_str(), p.sandbox.as_str(), p.waiting), (id.as_str(), "web-1", "web", 0));
    assert_eq!((p.method.as_str(), p.route.as_str(), p.kind.as_str()), ("POST", "/repos/o/r/pulls", "github"));
    assert_eq!(p.key, ask("pr.write", Some("o/r"), LONG).key);
    assert_eq!(p.opened_unix, first.pending()[0].opened_unix);
    let retry = next.ask(&ask("pr.write", Some("o/r"), LONG)).unwrap();
    assert_eq!((retry.id(), retry.opened()), (id.as_str(), false), "a retry joins the loaded request");
    let waiter = {
        let (r, id) = (Arc::clone(&next), id.clone());
        thread::spawn(move || r.wait_answer(&id, "web-1-id", r.now() + LONG))
    };
    let held = {
        let r = Arc::clone(&next);
        thread::spawn(move || r.wait(retry))
    };
    thread::sleep(Duration::from_millis(50));
    next.answer(&id, Answer::Deny).unwrap().unwrap();
    assert_eq!(waiter.join().unwrap(), Outcome::Answered(Answer::Deny));
    assert_eq!(held.join().unwrap(), Some(Answer::Deny));
    assert!(open_asks::load(&open_asks::path(&first.data)).unwrap().requests.is_empty(), "answered: gone from the file");
    assert!(reloaded(&first).pending().is_empty());
}

#[test]
fn a_late_once_grant_survives_the_reload_and_is_taken_once() {
    let first = registry("reload-grant");
    let key = ask("pr.write", None, LONG).key;
    let t = first.ask(&ask("pr.write", None, Duration::from_millis(10))).unwrap();
    let id = t.id.clone();
    first.wait(t);
    first.answer(&id, Answer::Once).unwrap().unwrap();
    let saved = open_asks::load(&open_asks::path(&first.data)).unwrap();
    assert!(saved.requests.is_empty());
    assert_eq!(saved.grants.iter().map(|g| (g.id.as_str(), &g.key)).collect::<Vec<_>>(), [(id.as_str(), &key)]);
    let next = reloaded(&first);
    assert!(next.pending().is_empty());
    assert!(next.granted(&key));
    assert!(!next.granted(&key), "one call only");
    assert!(!reloaded(&first).granted(&key), "taken from the file too");
}

#[test]
fn expired_entries_are_dropped_on_load_and_pruned_on_write() {
    let r = registry("reload-expired");
    let path = open_asks::path(&r.data);
    let now = unix_ms();
    let late = LATE_GRANT.as_millis() as u64;
    let saved = |id: &str, scope: &str, held_until_ms: u64| OpenRequest {
        id: id.into(),
        instance: "web-1".into(),
        sandbox: "web".into(),
        key: ask(scope, None, LONG).key,
        kind: "github".into(),
        method: "POST".into(),
        route: "/x".into(),
        opened: now / 1000,
        held_until_ms,
    };
    open_asks::update(&path, |o| {
        o.put_request(saved("R-AAAAAAAAAAAA", "old", now - late - 1));
        o.put_request(saved("R-BBBBBBBBBBBB", "live", now - 1000));
        o.put_grant(LateGrant { id: "R-CCCCCCCCCCCC".into(), key: ask("gone", None, LONG).key, until_ms: now - 1 });
    })
    .unwrap();
    r.load();
    assert_eq!(r.pending().iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["R-BBBBBBBBBBBB"]);
    assert!(!r.granted(&ask("gone", None, LONG).key));
    let t = r.ask(&ask("new", None, LONG)).unwrap();
    let left = open_asks::load(&path).unwrap();
    assert_eq!(left.requests.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["R-BBBBBBBBBBBB", t.id()]);
    assert!(left.grants.is_empty());
}

static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

#[test]
fn a_corrupt_file_starts_empty_with_a_log_line_and_is_replaced() {
    let r = registry("reload-corrupt");
    let path = open_asks::path(&r.data);
    std::fs::create_dir_all(&r.data).unwrap();
    std::fs::write(&path, "{ not json").unwrap();
    r.log_to(|line| LOGGED.lock().unwrap().push(line.to_string()));
    r.load();
    let logged = LOGGED.lock().unwrap().clone();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(logged[0].contains("invalid") && logged[0].ends_with("starting with no open permission requests"), "{}", logged[0]);
    assert!(r.pending().is_empty());
    let t = r.ask(&ask("pr.write", None, LONG)).unwrap();
    assert_eq!(open_asks::load(&path).unwrap().requests[0].id, t.id);
}

#[test]
fn a_drain_releases_every_hold_and_wait_and_holds_nothing_after() {
    let r = Arc::new(registry("drain"));
    let t = r.ask(&ask("pr.write", None, LONG)).unwrap();
    let id = t.id.clone();
    let held = {
        let r = Arc::clone(&r);
        thread::spawn(move || r.wait(t))
    };
    let waited = {
        let (r, id) = (Arc::clone(&r), id.clone());
        thread::spawn(move || served(Some(&r), "web-1-id", &wait_request(&id, Some(30)), Duration::from_secs(10)))
    };
    thread::sleep(Duration::from_millis(50));
    let started = Instant::now();
    assert!(!r.draining());
    r.drain();
    assert_eq!(held.join().unwrap(), None);
    assert_eq!(waited.join().unwrap(), "status ok\nbody pending\n");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert!(r.draining());
    assert_eq!(r.pending()[0].id, id, "still open, for the successor");

    let file = std::fs::read_to_string(open_asks::path(&r.data)).unwrap();
    let started = Instant::now();
    let retry = r.ask(&ask("pr.write", None, LONG)).unwrap();
    assert_eq!((retry.id(), retry.opened()), (id.as_str(), false), "a retry is released against its request");
    assert_eq!(r.wait(retry), None);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(r.wait_answer(&id, "web-1-id", r.now() + LONG), Outcome::Pending);
    let e = r.ask(&ask("other", None, LONG)).unwrap_err();
    assert_eq!((e.status, e.verdict, e.request.as_deref()), (403, "pending", None));
    assert_eq!(e.retry_after_secs, Some(DRAIN_RETRY_AFTER_SECS));
    assert_eq!(r.pending().len(), 1, "nothing opened");
    assert_eq!(std::fs::read_to_string(open_asks::path(&r.data)).unwrap(), file, "nothing written");
    let refusal = released(&id, "why".into());
    assert_eq!((refusal.status, refusal.verdict, refusal.request.as_deref()), (403, "pending", Some(id.as_str())));
    assert_eq!(refusal.retry_after_secs, Some(DRAIN_RETRY_AFTER_SECS));
}

#[test]
fn two_live_registries_on_one_file_take_a_grant_once_and_a_draining_one_resurrects_nothing() {
    let old = registry("two-live");
    let key = ask("pr.write", None, LONG).key;
    let t = old.ask(&ask("pr.write", None, Duration::from_millis(10))).unwrap();
    let granted = t.id.clone();
    old.wait(t);
    old.answer(&granted, Answer::Once).unwrap().unwrap();
    let t = old.ask(&ask("other", None, Duration::from_millis(10))).unwrap();
    let open = t.id.clone();
    old.wait(t);
    let new = reloaded(&old);
    assert!(new.granted(&key));
    assert!(!old.granted(&key), "the file had it no more");
    assert!(!new.granted(&key) && !reloaded(&old).granted(&key), "taken once in all");

    old.drain();
    new.answer(&open, Answer::Once).unwrap().unwrap();
    let retry = old.ask(&ask("other", None, LONG)).unwrap();
    assert_eq!((retry.id(), retry.opened()), (open.as_str(), false));
    assert_eq!(old.wait(retry), None);
    assert!(old.ask(&ask("third", None, LONG)).unwrap_err().request.is_none(), "no request raised");
    let saved = open_asks::load(&open_asks::path(&old.data)).unwrap();
    assert!(saved.requests.is_empty(), "answered on the successor, not resurrected: {saved:?}");
    assert_eq!(saved.grants.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(), [open.as_str()]);
    assert_eq!(old.pending().iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), [open.as_str()], "only the stale cache");
    assert!(new.granted(&ask("other", None, LONG).key), "the successor's grant is intact");
}

#[test]
fn a_listing_tells_answered_from_expired_until_the_late_grant_ends_and_nothing_while_draining() {
    let (r, clock) = manual("listing");
    let answered = r.ask(&ask("a", None, LONG)).unwrap().id;
    let waits = r.ask(&ask("b", None, LONG)).unwrap();
    let held = r.ask(&ask("c", None, Duration::from_millis(10))).unwrap();
    let expired = held.id.clone();
    clock.advance(Duration::from_millis(10));
    assert_eq!(r.wait(held), None, "its call gave up: only a late answer is left");
    r.answer(&answered, Answer::Instance).unwrap().unwrap();
    r.answer(waits.id(), Answer::Deny).unwrap().unwrap();
    let listing = r.listing().unwrap();
    assert_eq!(listing.pending.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), [expired.as_str()]);
    let mut decided = listing.decided;
    decided.sort_by(|a, b| a.0.cmp(&b.0));
    let mut want = vec![(answered.clone(), Answer::Instance), (waits.id().to_string(), Answer::Deny)];
    want.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(decided, want, "answered with a call still waiting, or with none");
    clock.advance(LATE_GRANT + LONG);
    assert_eq!(r.listing().unwrap(), Listing { pending: vec![], decided: vec![] }, "aged out");
    r.drain();
    assert_eq!(r.listing(), None, "a draining registry lists nothing for a mirror");
}
