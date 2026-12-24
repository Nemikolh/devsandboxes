use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command as Process, Stdio};

use super::*;
use crate::dbus::fake;
use crate::devsbd::notify::Level;

const WAIT: Duration = Duration::from_secs(5);

type Actions = mpsc::Receiver<(String, String)>;

type Fell = mpsc::Receiver<Popup>;

fn notifier(dials: Vec<io::Result<UnixStream>>) -> (Notifier, Actions, Fell) {
    let mut dials: VecDeque<_> = dials.into();
    let dial = Box::new(move || dials.pop_front().unwrap_or_else(|| Err(io::ErrorKind::NotFound.into())));
    let (fell_tx, fell) = mpsc::channel();
    let (acted_tx, acted) = mpsc::channel();
    let fallback = Box::new(move |p: &Popup| fell_tx.send(p.clone()).unwrap());
    let on_action = Box::new(move |key: &str, action: &str| acted_tx.send((key.to_string(), action.to_string())).unwrap());
    (Notifier::with(dial, 1000, fallback, on_action), acted, fell)
}

fn popup(body: &str) -> Popup {
    Popup { actions: vec![("once".into(), "Approve once".into())], ..Popup::new("web-1 asks for github · pr.write", body) }
}

fn invoked(id: u32, action: &str) -> Vec<Value> {
    vec![Value::U32(id), Value::Str(action.into())]
}

#[test]
fn with_no_bus_a_popup_falls_back_to_the_desktop_path() {
    let (n, _, fell) = notifier(vec![]);
    n.show(Some("R-1"), popup("on o/r"));
    assert_eq!(fell.recv_timeout(WAIT).unwrap(), popup("on o/r"));
    n.retain(Vec::new);
    n.show(None, Popup::new("credentials", "web-1: why"));
    assert_eq!(fell.recv_timeout(WAIT).unwrap().title, "credentials");
}

#[test]
fn with_no_notification_server_a_popup_falls_back_and_nothing_is_kept() {
    let (client, bus) = fake::Bus::start("", &[]);
    let (n, _, fell) = notifier(vec![Ok(client)]);
    n.show(Some("R-1"), popup("on o/r"));
    assert_eq!(fell.recv_timeout(WAIT).unwrap(), popup("on o/r"));
    assert_eq!(bus.next("GetCapabilities").destination.as_deref(), Some(NOTIFICATIONS));
    bus.set_owner(":1.2");
    n.show(Some("R-2"), popup("on o/r2"));
    let shown = bus.next("Notify");
    assert_eq!(shown.body[3], Value::Str("web-1 asks for github · pr.write".into()));
    assert!(!bus.idle().contains(&"Notify".to_string()), "R-1 fell back, so it isn't shown again");
}

#[test]
fn a_popup_is_shown_answered_from_its_server_only_and_closed_on_the_bus() {
    let (client, bus) = fake::Bus::start(":1.2", &["actions", "body", "body-markup"]);
    let (n, acted, fell) = notifier(vec![Ok(client)]);
    n.show(Some("R-1"), Popup { level: Level::Error, ..popup("on a&b <x>") });
    assert_eq!(bus.auth(), "\0AUTH EXTERNAL 31303030\r\n");
    let rules: Vec<Value> = [bus.next("AddMatch"), bus.next("AddMatch")].into_iter().map(|m| m.body[0].clone()).collect();
    assert_eq!(rules, [Value::Str(OWNER_RULE.into()), Value::Str(SIGNAL_RULE.into())]);
    let shown = bus.next("Notify");
    assert_eq!(
        shown.body,
        [
            Value::Str("devsandbox".into()),
            Value::U32(0),
            Value::Str("".into()),
            Value::Str("web-1 asks for github · pr.write".into()),
            Value::Str("on a&amp;b &lt;x&gt;".into()),
            wire::strs(&["once", "Approve once"]),
            wire::dict(vec![("urgency", Value::Byte(2))]),
            Value::I32(-1),
        ]
    );
    assert_eq!((shown.destination.as_deref(), shown.path.as_deref()), (Some(NOTIFICATIONS), Some(PATH)));

    bus.signal(":1.66", NOTIFICATIONS, "ActionInvoked", invoked(1, "forged"));
    bus.junk();
    bus.signal(":1.2", NOTIFICATIONS, "ActionInvoked", invoked(7, "not ours"));
    bus.signal(":1.2", NOTIFICATIONS, "ActionInvoked", invoked(1, "once"));
    assert_eq!(acted.recv_timeout(WAIT).unwrap(), ("R-1".to_string(), "once".to_string()));
    assert!(acted.try_recv().is_err(), "the forged and the unknown ones are dropped");

    n.show(Some("R-1"), popup("again"));
    assert_eq!(bus.next("Notify").body[1], Value::U32(1), "the same key replaces its popup");
    n.retain(Vec::new);
    assert_eq!(bus.next("CloseNotification").body, [Value::U32(2)]);
    n.show(None, Popup::new("credentials", "a notice"));
    assert_eq!(bus.next("Notify").body[1], Value::U32(0));
    assert!(fell.try_recv().is_err(), "nothing fell back");
}

#[test]
fn a_click_on_a_popup_reaches_on_action_only_when_it_offers_the_default_action() {
    let (client, bus) = fake::Bus::start(":1.2", &[]);
    let (n, acted, _) = notifier(vec![Ok(client)]);
    n.show(Some("R-1"), popup("plain"));
    let open = vec![("once".into(), "Approve once".into()), ("default".into(), "Open Inbox".into())];
    n.show(Some("R-2"), Popup { actions: open, ..popup("with open") });
    bus.next("Notify");
    assert_eq!(bus.next("Notify").body[5], wire::strs(&["once", "Approve once", "default", "Open Inbox"]));
    bus.signal(":1.2", NOTIFICATIONS, "ActionInvoked", invoked(1, "default"));
    bus.signal(":1.2", NOTIFICATIONS, "ActionInvoked", invoked(2, "default"));
    assert_eq!(acted.recv_timeout(WAIT).unwrap(), ("R-2".to_string(), "default".to_string()));
    assert!(acted.try_recv().is_err(), "R-1 offered no default");
}

#[test]
fn a_popup_closed_by_the_server_is_not_shown_again_after_a_reconnect() {
    let (first, bus) = fake::Bus::start(":1.2", &[]);
    let (second, again) = fake::Bus::start(":1.2", &[]);
    let (n, _, _) = notifier(vec![Ok(first), Ok(second)]);
    n.show(Some("R-1"), popup("one"));
    bus.next("Notify");
    bus.signal(":1.2", NOTIFICATIONS, "NotificationClosed", vec![Value::U32(1), Value::U32(2)]);
    n.show(Some("R-2"), popup("two"));
    bus.next("Notify");
    bus.hang_up();
    assert_eq!(again.next("CloseNotification").body, [Value::U32(2)], "R-2's dead popup on the same server");
    let reshown = again.next("Notify");
    assert_eq!((reshown.body[1].clone(), reshown.body[4].clone()), (Value::U32(0), Value::Str("two".into())));
    assert!(!again.idle().contains(&"Notify".to_string()), "R-1 was dismissed");
}

#[test]
fn a_lost_connection_reconnects_closes_the_dead_popups_and_shows_the_wanted_ones_again() {
    let (first, bus) = fake::Bus::start(":1.2", &[]);
    let (second, again) = fake::Bus::start(":1.2", &[]);
    let (n, acted, fell) = notifier(vec![Ok(first), Ok(second)]);
    n.show(Some("R-1"), popup("one"));
    n.show(Some("R-2"), popup("two"));
    bus.next("Notify");
    bus.next("Notify");
    n.retain(|| vec!["R-1".to_string()]);
    bus.next("CloseNotification");
    bus.hang_up();
    assert_eq!(again.next("Hello").destination.as_deref(), Some(BUS));
    assert_eq!(again.next("CloseNotification").body, [Value::U32(1)]);
    let reshown = again.next("Notify");
    assert_eq!((reshown.body[1].clone(), reshown.body[4].clone()), (Value::U32(0), Value::Str("one".into())));
    assert!(!again.idle().contains(&"Notify".to_string()), "R-2 was closed, so it stays closed");
    again.signal(":1.2", NOTIFICATIONS, "ActionInvoked", invoked(1, "once"));
    assert_eq!(acted.recv_timeout(WAIT).unwrap(), ("R-1".to_string(), "once".to_string()));
    assert!(fell.try_recv().is_err());
}

#[test]
fn a_connection_lost_while_closing_a_popup_reconnects_and_shows_the_wanted_ones_again() {
    let (first, bus) = fake::Bus::start(":1.2", &[]);
    let (second, again) = fake::Bus::start(":1.2", &[]);
    let (n, _, fell) = notifier(vec![Ok(first), Ok(second)]);
    n.show(Some("R-1"), popup("one"));
    n.show(Some("R-2"), popup("two"));
    bus.next("Notify");
    bus.next("Notify");
    bus.hold(true);
    n.retain(|| vec!["R-1".to_string()]);
    assert_eq!(bus.next("CloseNotification").body, [Value::U32(2)]);
    bus.hang_up();
    let closed = [again.next("CloseNotification").body, again.next("CloseNotification").body];
    assert_eq!(closed, [[Value::U32(2)], [Value::U32(1)]], "R-2's close was never answered, so it's sent again");
    let reshown = again.next("Notify");
    assert_eq!((reshown.body[1].clone(), reshown.body[4].clone()), (Value::U32(0), Value::Str("one".into())));
    assert!(!again.idle().contains(&"Notify".to_string()), "R-2 was closed, so it stays closed");
    assert!(fell.try_recv().is_err());
    bus.hold(false);
}

#[test]
fn a_new_server_owner_gets_the_wanted_popups_and_the_old_ones_signals_are_dropped() {
    let (client, bus) = fake::Bus::start(":1.2", &[]);
    let (n, acted, _) = notifier(vec![Ok(client)]);
    n.show(Some("R-1"), popup("a <b>"));
    bus.next("Notify");
    bus.set_owner(":1.9");
    bus.signal(BUS, BUS, "NameOwnerChanged", vec![Value::Str(NOTIFICATIONS.into()), Value::Str(":1.2".into()), Value::Str(":1.9".into())]);
    assert_eq!(bus.next("GetNameOwner").body, [Value::Str(NOTIFICATIONS.into())]);
    let reshown = bus.next("Notify");
    assert_eq!((reshown.body[1].clone(), reshown.body[4].clone()), (Value::U32(0), Value::Str("a <b>".into())), "no markup advertised");
    bus.signal(":1.2", NOTIFICATIONS, "ActionInvoked", invoked(2, "from the old one"));
    bus.signal(":1.9", NOTIFICATIONS, "ActionInvoked", invoked(2, "once"));
    assert_eq!(acted.recv_timeout(WAIT).unwrap(), ("R-1".to_string(), "once".to_string()));
    assert!(acted.try_recv().is_err());
    bus.signal(":1.66", BUS, "NameOwnerChanged", vec![Value::Str(NOTIFICATIONS.into()), Value::Str(":1.9".into()), Value::Str(":1.66".into())]);
    bus.signal(":1.9", BUS, "NameOwnerChanged", vec![Value::Str(NOTIFICATIONS.into()), Value::Str(":1.9".into()), Value::Str(":1.77".into())]);
    assert!(!bus.idle().contains(&"Notify".to_string()), "an owner change only counts from the bus");
}

#[test]
fn an_old_owners_signal_read_before_the_owner_change_is_handled_is_dropped() {
    let (client, bus) = fake::Bus::start(":1.2", &[]);
    let (n, acted, _) = notifier(vec![Ok(client)]);
    n.show(Some("R-1"), popup("one"));
    bus.next("Notify");
    bus.hold(true);
    n.show(Some("R-2"), popup("two"));
    bus.next("Notify");
    bus.set_owner(":1.9");
    let changed = vec![Value::Str(NOTIFICATIONS.into()), Value::Str(":1.2".into()), Value::Str(":1.9".into())];
    bus.signal(BUS, BUS, "NameOwnerChanged", changed);
    bus.signal(":1.2", NOTIFICATIONS, "ActionInvoked", invoked(3, "stale"));
    bus.hold(false);
    assert_eq!(bus.next("Notify").body[4], Value::Str("one".into()), "shown again as id 3, the id the stale signal names");
    assert_eq!(bus.next("Notify").body[4], Value::Str("two".into()));
    bus.signal(":1.9", NOTIFICATIONS, "ActionInvoked", invoked(3, "once"));
    assert_eq!(acted.recv_timeout(WAIT).unwrap(), ("R-1".to_string(), "once".to_string()));
    assert!(acted.try_recv().is_err(), "the old owner's signal is dropped");
}

#[test]
fn a_server_that_dies_is_adopted_again_on_the_next_show() {
    let (client, bus) = fake::Bus::start(":1.2", &[]);
    let (n, acted, fell) = notifier(vec![Ok(client)]);
    n.show(Some("R-1"), popup("one"));
    bus.next("Notify");
    bus.set_owner("");
    bus.signal(BUS, BUS, "NameOwnerChanged", vec![Value::Str(NOTIFICATIONS.into()), Value::Str(":1.2".into()), Value::Str("".into())]);
    assert!(bus.idle().is_empty(), "nothing to show it on");
    bus.set_owner(":1.9");
    n.show(Some("R-2"), popup("two"));
    assert_eq!(bus.next("GetNameOwner").body, [Value::Str(NOTIFICATIONS.into())]);
    let first = bus.next("Notify");
    let second = bus.next("Notify");
    assert_eq!((first.body[1].clone(), first.body[4].clone()), (Value::U32(0), Value::Str("one".into())), "the wanted one, again");
    assert_eq!(second.body[4], Value::Str("two".into()));
    bus.signal(":1.9", NOTIFICATIONS, "ActionInvoked", invoked(2, "once"));
    assert_eq!(acted.recv_timeout(WAIT).unwrap(), ("R-1".to_string(), "once".to_string()));
    assert!(fell.try_recv().is_err());
}

#[test]
fn a_popup_whose_key_is_no_longer_pending_is_closed_and_the_others_stay() {
    let (client, bus) = fake::Bus::start(":1.2", &[]);
    let (n, _, _) = notifier(vec![Ok(client)]);
    let asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&asked);
    n.retain(move || {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        Vec::new()
    });
    n.show(Some("R-1"), popup("one"));
    n.show(Some("R-2"), popup("two"));
    n.show(None, Popup::new("credentials", "a notice"));
    for _ in 0..3 {
        bus.next("Notify");
    }
    assert!(!asked.load(std::sync::atomic::Ordering::SeqCst), "nothing shown yet: the pending list isn't read");
    n.retain(|| vec!["R-2".to_string(), "R-9".to_string()]);
    assert_eq!(bus.next("CloseNotification").body, [Value::U32(1)]);
    assert!(bus.idle().is_empty(), "R-2 is still pending, and the notice has no key");
    n.retain(|| vec!["R-2".to_string()]);
    assert!(bus.idle().is_empty(), "R-1 is closed once");
}

#[test]
fn an_action_the_popup_did_not_offer_is_dropped() {
    let (client, bus) = fake::Bus::start(":1.2", &[]);
    let (n, acted, _) = notifier(vec![Ok(client)]);
    let deny_only = Popup { actions: vec![("deny".into(), "Deny".into())], ..Popup::new("web-1 logs in mcp-linear", "mcp:linear login (new)") };
    n.show(Some("R-1"), deny_only);
    n.show(Some("R-2"), Popup::new("web-1 asks for github · pr.write", "no buttons"));
    bus.next("Notify");
    bus.next("Notify");
    bus.signal(":1.2", NOTIFICATIONS, "ActionInvoked", invoked(1, "once"));
    bus.signal(":1.2", NOTIFICATIONS, "ActionInvoked", invoked(2, "deny"));
    bus.signal(":1.2", NOTIFICATIONS, "ActionInvoked", invoked(1, "deny"));
    assert_eq!(acted.recv_timeout(WAIT).unwrap(), ("R-1".to_string(), "deny".to_string()));
    assert!(acted.try_recv().is_err(), "an Approve the login popup never showed, and a button on one with none, are dropped");
}

#[test]
fn a_retain_queued_before_a_show_reads_the_pending_list_when_it_runs() {
    let (client, bus) = fake::Bus::start(":1.2", &[]);
    let (n, _, _) = notifier(vec![Ok(client)]);
    let pending = Arc::new(std::sync::Mutex::new(vec!["R-1".to_string()]));
    n.show(Some("R-1"), popup("one"));
    bus.next("Notify");
    bus.hold(true);
    n.show(Some("R-1"), popup("one again"));
    bus.next("Notify");
    let read = Arc::clone(&pending);
    n.retain(move || read.lock().unwrap().clone());
    *pending.lock().unwrap() = vec!["R-2".to_string()];
    n.show(Some("R-2"), popup("two"));
    bus.hold(false);
    assert_eq!(bus.next("CloseNotification").body, [Value::U32(2)], "R-1 answered after the retain was queued: closed all the same");
    assert_eq!(bus.next("Notify").body[4], Value::Str("two".into()));
    assert!(bus.idle().is_empty(), "the popup shown after the retain stays");
}

#[test]
fn stopping_closes_every_keyed_popup_before_the_thread_ends() {
    let (client, bus) = fake::Bus::start(":1.2", &[]);
    let (n, _, _) = notifier(vec![Ok(client)]);
    n.show(Some("R-1"), popup("one"));
    n.show(Some("R-2"), popup("two"));
    n.show(None, Popup::new("credentials", "a notice"));
    for _ in 0..3 {
        bus.next("Notify");
    }
    n.stop();
    let closed: Vec<Vec<Value>> = bus.sent().into_iter().filter(|m| m.member.as_deref() == Some("CloseNotification")).map(|m| m.body).collect();
    assert_eq!(closed, [vec![Value::U32(1)], vec![Value::U32(2)]], "closed by the time stop returns");
    n.show(Some("R-3"), popup("three"));
    assert!(bus.idle().is_empty(), "the thread is gone");

    let (client, bus) = fake::Bus::start(":1.2", &[]);
    let (n, _, _) = notifier(vec![Ok(client)]);
    n.show(Some("R-1"), popup("one"));
    bus.next("Notify");
    drop(n);
    assert_eq!(bus.next("CloseNotification").body, [Value::U32(1)], "the last handle dropped");
}

#[test]
fn the_body_is_escaped_only_for_a_markup_server_and_urgency_follows_the_level() {
    assert_eq!(escape("a & <b> \"c\" 'd'"), "a &amp; &lt;b&gt; \"c\" 'd'");
    let plain = notify_call(3, &Popup { level: Level::Info, ..popup("a & b") }, false);
    assert_eq!((plain.body[1].clone(), plain.body[4].clone()), (Value::U32(3), Value::Str("a & b".into())));
    assert_eq!(plain.body[6], wire::dict(vec![("urgency", Value::Byte(1))]));
    assert_eq!(notify_call(0, &popup("m"), true).body[6], wire::dict(vec![("urgency", Value::Byte(1))]), "warn is normal");
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "needs dbus-daemon; run with --ignored"]
fn a_popup_round_trips_through_a_real_session_bus() {
    let dir = std::env::temp_dir().join(format!("devsandbox-dbus-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let listen = format!("--address=unix:path={}", dir.join("bus").display());
    let mut child = Process::new("dbus-daemon")
        .args(["--session", "--nofork", "--nopidfile", "--print-address", &listen])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("dbus-daemon");
    let stdout = child.stdout.take().unwrap();
    let _daemon = Daemon(child);
    let mut printed = String::new();
    BufReader::new(stdout).read_line(&mut printed).unwrap();
    let printed = printed.trim().to_string();
    let addr = dbus::address(|k| (k == "DBUS_SESSION_BUS_ADDRESS").then(|| printed.clone())).unwrap();
    let uid = unsafe { libc::getuid() };

    let (calls_tx, calls) = mpsc::channel();
    let on_event = move |e| {
        if let Event::Call(m) = e {
            let _ = calls_tx.send(m);
        }
    };
    let mut server = Conn::open(addr.connect().unwrap(), uid, WAIT, on_event).unwrap();
    let named = server.call(bus_call("RequestName", vec![Value::Str(NOTIFICATIONS.into()), Value::U32(4)]), WAIT).unwrap();
    assert_eq!(named, [Value::U32(1)], "the primary owner");

    let dial_addr = addr.clone();
    let (fell_tx, fell) = mpsc::channel();
    let (acted_tx, acted) = mpsc::channel();
    let n = Notifier::with(
        Box::new(move || dial_addr.connect()),
        uid,
        Box::new(move |p: &Popup| fell_tx.send(p.clone()).unwrap()),
        Box::new(move |key: &str, action: &str| acted_tx.send((key.to_string(), action.to_string())).unwrap()),
    );
    n.show(Some("R-1"), popup("on a&b"));
    loop {
        let m = calls.recv_timeout(WAIT).expect("a call from the notifier");
        match m.member.as_deref() {
            Some("GetCapabilities") => {
                server.send(Message::reply(&m, vec![wire::strs(&["actions", "body", "body-markup"])])).unwrap();
            }
            Some("Notify") => {
                assert_eq!(m.body[4], Value::Str("on a&amp;b".into()));
                assert_eq!(m.body[5], wire::strs(&["once", "Approve once"]));
                server.send(Message::reply(&m, vec![Value::U32(42)])).unwrap();
                let signal = Message { destination: m.sender.clone(), ..Message::signal(PATH, NOTIFICATIONS, "ActionInvoked", invoked(42, "once")) };
                server.send(signal).unwrap();
                break;
            }
            other => panic!("unexpected call {other:?}"),
        }
    }
    assert_eq!(acted.recv_timeout(WAIT).unwrap(), ("R-1".to_string(), "once".to_string()));
    n.retain(Vec::new);
    let closed = calls.recv_timeout(WAIT).unwrap();
    assert_eq!((closed.member.as_deref(), closed.body.clone()), (Some("CloseNotification"), vec![Value::U32(42)]));
    server.send(Message::reply(&closed, vec![])).unwrap();
    assert!(fell.try_recv().is_err(), "nothing fell back");
    let _ = std::fs::remove_dir_all(&dir);
}
