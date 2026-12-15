use super::*;
use crate::web_server::fake::{Fake, eventually};
use crate::web_server::status::row;

fn candidate(root: &str, error: Value) -> Value {
    json!({ "root": root, "sandboxes": [{ "name": "web" }], "error": error })
}

fn snapshot(dir: &str, instances: Vec<Value>) -> Value {
    json!({ "dir": dir, "instances": instances, "error": null })
}

fn names_and_roots(view: &View) -> Vec<(String, String)> {
    view.instances.iter().map(|i| (i["name"].as_str().unwrap().into(), i["root"].as_str().unwrap().into())).collect()
}

#[test]
fn merge_keeps_one_row_per_instance_and_fills_a_missing_root_with_the_watched_one() {
    let snapshots = vec![
        ("/a".to_string(), snapshot("/a", vec![row("z", json!({"root": null})), row("m", json!({}))])),
        ("/b".to_string(), snapshot("/b", vec![row("m", json!({"root": "/other"}))])),
    ];
    let view = merge(&[candidate("/a", Value::Null), candidate("/b", Value::Null)], &snapshots, &HashMap::new());
    assert_eq!(names_and_roots(&view), [("m".into(), "/cfg".into()), ("z".into(), "/a".into())]);
}

#[test]
fn merge_sorts_by_name_ignoring_case_first() {
    let snapshots = vec![("/a".to_string(), snapshot("/a", vec![row("b", json!({})), row("C", json!({})), row("a", json!({}))]))];
    let view = merge(&[], &snapshots, &HashMap::new());
    assert_eq!(view.instances.iter().map(|i| i["name"].as_str().unwrap()).collect::<Vec<_>>(), ["a", "b", "C"]);
}

#[test]
fn merge_reports_a_root_error_else_a_watch_error_and_the_snapshot_error_apart() {
    let mut down = snapshot("/c", vec![]);
    down["error"] = "docker is down".into();
    let view = merge(
        &[candidate("/a", "no config".into()), candidate("/b", Value::Null), candidate("/c", Value::Null)],
        &[("/c".to_string(), down)],
        &[("/b".to_string(), "not-found".to_string())].into(),
    );
    let errors: Vec<(Value, Value)> = view.roots.iter().map(|r| (r["error"].clone(), r["snapshotError"].clone())).collect();
    assert_eq!(errors, [(json!("no config"), Value::Null), (json!("not-found"), Value::Null), (Value::Null, json!("docker is down"))]);
    assert_eq!(view.roots[0]["sandboxes"], json!(["web"]));
}

fn watcher(fake: &Arc<Fake>) -> (Arc<Watcher>, Devices) {
    let verifier = fake.clone();
    let devices = Devices::new(Arc::new(move |t: &str| verifier.verify(t).map_err(|e| e.to_string())));
    let watcher = Arc::new(Watcher::new(Arc::new(fake.clone()), devices.clone(), Arc::new(Hub::default())));
    watcher.start();
    (watcher, devices)
}

fn connected(watcher: &Watcher) -> bool {
    watcher.daemon()["connected"] == true
}

#[test]
fn it_subscribes_then_watches_every_readable_root() {
    let fake = Fake::new();
    fake.answer("roots.list", |_| Ok(json!([candidate("/a", Value::Null), candidate("/b", "gone".into())])));
    let (watcher, devices) = watcher(&fake);
    eventually("connected", || connected(&watcher));
    assert_eq!(
        fake.link_calls(),
        [
            ("subscribe".to_string(), json!({"topics": ["instances", "roots", "web"]})),
            ("roots.list".to_string(), json!({})),
            ("instances.watch".to_string(), json!({"dir": "/a"})),
        ]
    );
    assert_eq!(devices.device(None, "-").unwrap().generation, 1, "a (re)connect is a devices change");
    fake.emit("instances.snapshot", snapshot("/a", vec![row("web-1", json!({}))]));
    eventually("the snapshot", || watcher.view().instances.len() == 1);
    assert_eq!(watcher.view().instances[0]["name"], "web-1");
    watcher.stop();
}

#[test]
fn it_unwatches_a_root_that_left_the_listing() {
    let fake = Fake::new();
    let roots = Arc::new(Mutex::new(json!([candidate("/a", Value::Null), candidate("/b", Value::Null)])));
    let listed = roots.clone();
    fake.answer("roots.list", move |_| Ok(listed.lock().unwrap().clone()));
    let (watcher, _) = watcher(&fake);
    eventually("connected", || connected(&watcher));
    fake.emit("instances.snapshot", snapshot("/b", vec![row("b-1", json!({"root": null}))]));
    eventually("the snapshot", || watcher.view().instances.len() == 1);
    *roots.lock().unwrap() = json!([candidate("/a", Value::Null)]);
    fake.emit("roots.changed", json!({}));
    eventually("the unwatch", || fake.link_calls().last() == Some(&("instances.unwatch".to_string(), json!({"dir": "/b"}))));
    assert!(watcher.view().instances.is_empty(), "the gone root's rows go with it");
    fake.emit("instances.snapshot", snapshot("/b", vec![row("b-1", json!({"root": null}))]));
    fake.emit("instances.snapshot", snapshot("/a", vec![row("a-1", json!({}))]));
    eventually("the watched root's snapshot", || watcher.view().instances.len() == 1);
    assert_eq!(watcher.view().instances[0]["name"], "a-1", "a late snapshot of an unwatched root adds nothing");
    watcher.stop();
}

#[test]
fn it_reconnects_and_watches_again_after_the_daemon_hangs_up() {
    let fake = Fake::new();
    fake.answer("roots.list", |_| Ok(json!([candidate("/a", Value::Null)])));
    let (watcher, devices) = watcher(&fake);
    eventually("connected", || connected(&watcher));
    fake.emit("instances.snapshot", snapshot("/a", vec![row("web-1", json!({}))]));
    eventually("the snapshot", || watcher.view().instances.len() == 1);
    fake.hang_up();
    eventually("lost", || !connected(&watcher));
    assert_eq!(watcher.daemon(), json!({"connected": false, "error": CLOSED}));
    assert!(watcher.view().instances.is_empty());
    eventually("reconnected", || connected(&watcher));
    assert_eq!(fake.link_calls().iter().filter(|(m, _)| m == "instances.watch").count(), 2);
    assert_eq!(devices.device(None, "-").unwrap().generation, 2);
    watcher.stop();
}

#[test]
fn it_retries_when_the_daemon_cant_be_reached() {
    let fake = Fake::new();
    fake.down.store(true, Ordering::SeqCst);
    fake.answer("roots.list", |_| Ok(json!([])));
    let (watcher, _) = watcher(&fake);
    eventually("the error", || watcher.daemon()["error"] == "cannot connect to devsandbox serve");
    fake.down.store(false, Ordering::SeqCst);
    eventually("connected", || connected(&watcher));
    watcher.stop();
}

#[test]
fn a_webdevices_change_on_the_watchers_connection_is_a_devices_change() {
    let fake = Fake::new();
    fake.answer("roots.list", |_| Ok(json!([])));
    let (watcher, devices) = watcher(&fake);
    eventually("connected", || connected(&watcher));
    fake.emit("webDevices.changed", json!({}));
    eventually("the change", || devices.device(None, "-").unwrap().generation == 2);
    watcher.stop();
}
