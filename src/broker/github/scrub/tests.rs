use std::cell::RefCell;

use serde_json::{Value, json};

use super::*;

fn ids() -> BTreeSet<u64> {
    [42].into()
}

fn url(r: &str) -> String {
    format!("https://api.github.com/repos/{r}")
}

fn repo(id: u64, full_name: &str, private: bool) -> Value {
    json!({ "id": id, "full_name": full_name, "private": private })
}

/// `o/r` is the pinned 42, `cli/cli` public, `x/y` private; anything else
/// unresolved.
fn lookup(asked: &RefCell<Vec<Vec<String>>>) -> impl Fn(&[String]) -> BTreeMap<String, Visible> + '_ {
    move |repos: &[String]| {
        asked.borrow_mut().push(repos.to_vec());
        let known = [("o/r", 42, false), ("cli/cli", 5, true), ("x/y", 6, false)];
        repos
            .iter()
            .filter_map(|r| known.iter().find(|(n, _, _)| n == r).map(|(_, id, public)| (r.clone(), Visible { id: *id, public: *public })))
            .collect()
    }
}

fn scrubbed(body: Value) -> (Value, usize, Vec<Vec<String>>) {
    let asked = RefCell::new(Vec::new());
    let s = scrub(&serde_json::to_vec(&body).unwrap(), &ids(), &lookup(&asked)).unwrap();
    (serde_json::from_slice(&s.body).unwrap(), s.nulled, asked.into_inner())
}

fn cross_reference(issue: Value) -> Value {
    json!({ "event": "cross-referenced", "source": { "type": "issue", "issue": issue } })
}

#[test]
fn a_timeline_keeps_the_event_and_nulls_an_outside_private_issue() {
    let body = json!([
        cross_reference(json!({ "title": "secret", "repository_url": url("x/y") })),
        cross_reference(json!({ "title": "secret", "repository_url": url("z/w"), "repository": repo(6, "x/y", true) })),
        cross_reference(json!({ "title": "ours", "repository_url": url("o/r"), "repository": repo(42, "o/r", true) })),
        cross_reference(json!({ "title": "public", "repository_url": url("cli/cli") })),
        { "event": "labeled", "label": { "name": "bug" } },
    ]);
    let (v, nulled, asked) = scrubbed(body.clone());
    assert_eq!(nulled, 2);
    assert_eq!(v[0], cross_reference(Value::Null));
    assert_eq!(v[1], cross_reference(Value::Null), "an embedded private repository nulls its owner");
    assert_eq!(&v.as_array().unwrap()[2..], &body.as_array().unwrap()[2..]);
    assert_eq!(asked, vec![vec!["cli/cli".to_string(), "o/r".into(), "x/y".into(), "z/w".into()]], "one lookup per answer");
}

#[test]
fn a_private_fork_is_nulled_where_it_is_embedded() {
    let pull = |r: Value| json!({ "number": 1, "head": { "label": "alice:main", "ref": "main", "repo": r }, "base": { "repo": repo(42, "o/r", true) } });
    let (v, nulled, asked) = scrubbed(json!([pull(repo(6, "alice/r", true)), pull(repo(5, "bob/r", false))]));
    assert_eq!(nulled, 1);
    assert_eq!(v[0]["head"], json!({ "label": "alice:main", "ref": "main", "repo": null }));
    assert_eq!(v[1], pull(repo(5, "bob/r", false)));
    assert!(asked.is_empty(), "nothing named by URL, nothing looked up");

    let run = json!({ "workflow_runs": [{ "id": 9, "head_repository": repo(6, "alice/r", true), "repository": repo(42, "o/r", true) }] });
    let (v, nulled, _) = scrubbed(run);
    assert_eq!((nulled, &v["workflow_runs"][0]["head_repository"], v["workflow_runs"][0]["id"].as_u64()), (1, &Value::Null, Some(9)));

    let fork = json!([{ "type": "ForkEvent", "repo": { "id": 42, "name": "o/r" }, "payload": { "forkee": repo(6, "alice/r", true) } }]);
    let (v, nulled, _) = scrubbed(fork);
    assert_eq!((nulled, &v[0]["payload"], &v[0]["repo"]), (1, &json!({ "forkee": null }), &json!({ "id": 42, "name": "o/r" })));
}

#[test]
fn a_repository_is_kept_by_its_pin_and_its_parents_decided_on_their_own() {
    let mut root = repo(42, "o/r", true);
    root["parent"] = repo(6, "up/private", true);
    root["source"] = repo(7, "up/root", true);
    root["template_repository"] = repo(5, "cli/cli", false);
    let (v, nulled, _) = scrubbed(root);
    assert_eq!(nulled, 2);
    assert_eq!((&v["id"], &v["parent"], &v["source"]), (&json!(42), &Value::Null, &Value::Null));
    assert_eq!(v["template_repository"], repo(5, "cli/cli", false));

    let (v, nulled, _) = scrubbed(repo(6, "x/y", true));
    assert_eq!((v, nulled), (Value::Null, 1), "the root itself");

    let mut internal = repo(8, "corp/tool", false);
    internal["visibility"] = json!("internal");
    let (v, _, _) = scrubbed(json!([internal, { "id": 5, "full_name": "cli/cli", "private": false, "visibility": "PUBLIC" }]));
    assert_eq!(v[0], Value::Null, "not private, not public either");
    assert_eq!(v[1]["id"], json!(5));
}

#[test]
fn a_repository_url_that_doesnt_resolve_or_read_nulls_its_owner() {
    let body = json!([
        { "n": 1, "repository_url": url("gone/away") },
        { "n": 2, "repository_url": "https://evil.test/repos/o/r" },
        { "n": 3, "repository_url": url("o/r/x") },
        { "n": 4, "repository_url": null },
        { "n": 5, "repository_url": url("O/R") },
    ]);
    let (v, nulled, asked) = scrubbed(body);
    assert_eq!(nulled, 4);
    assert_eq!(v, json!([null, null, null, null, { "n": 5, "repository_url": url("O/R") }]));
    assert_eq!(asked, vec![vec!["gone/away".to_string(), "o/r".into()]]);
}

#[test]
fn nothing_to_scrub_is_the_original_bytes() {
    let body = br#"{ "b": 1,  "a": [ {"id": 42, "full_name": "o/r", "private": true} ], "owner": {"id": 3, "login": "o"} }"#;
    let s = scrub(body, &ids(), &|_| panic!("no URL, no lookup")).unwrap();
    assert_eq!((s.body.as_slice(), s.nulled), (&body[..], 0));
    assert!(scrub(b"<html>", &ids(), &|_| BTreeMap::new()).is_err());
}
