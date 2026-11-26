use std::cell::RefCell;
use std::io;
use std::path::Path;
use std::sync::Mutex;

use serde_json::{Value, json};

use super::*;
use crate::broker::github::{Answer, Cache, FAILED_TTL, Live, Lookup, MISSING_TTL, TTL};

fn ids() -> BTreeSet<u64> {
    [42].into()
}

fn names() -> BTreeSet<String> {
    ["o/r".to_string()].into()
}

fn none(_: &[String]) -> BTreeMap<String, Visible> {
    panic!("only `/search/issues` and received events look anything up")
}

fn cut(list: List, body: Value, visibility: &dyn Fn(&[String]) -> BTreeMap<String, Visible>) -> (Value, usize) {
    let f = filter(list, &serde_json::to_vec(&body).unwrap(), &ids(), &names(), visibility).unwrap();
    (serde_json::from_slice(&f.body).unwrap(), f.removed)
}

fn repo(id: u64, full_name: &str, private: bool) -> Value {
    json!({ "id": id, "full_name": full_name, "private": private })
}

#[test]
fn search_repositories_keep_the_fences_and_public_ones() {
    let body = json!({ "total_count": 9, "incomplete_results": false, "items": [
        repo(42, "renamed/now", true),
        { "full_name": "O/R", "private": true },
        // Another repository under the entry's name: not the pinned one.
        repo(1, "o/r", true),
        repo(5, "cli/cli", false),
        repo(6, "x/private", true),
        { "id": 7, "full_name": "x/internal", "private": false, "visibility": "internal" },
        { "id": 8, "full_name": "x/public", "private": false, "visibility": "public" },
        { "id": 42 },
        { "id": 9, "full_name": "../x", "private": false },
        "not an object",
    ] });
    let (v, removed) = cut(List::SearchRepositories, body, &none);
    let kept: Vec<&str> = v["items"].as_array().unwrap().iter().map(|i| i["full_name"].as_str().unwrap()).collect();
    assert_eq!(kept, ["renamed/now", "O/R", "cli/cli", "x/public"], "in by id, by name, public; the rest removed");
    assert_eq!(removed, 6);
    assert_eq!(v["total_count"], 9, "metadata stays as sent");
}

#[test]
fn code_commits_and_notifications_by_their_repository() {
    let items = || json!([
        { "n": 1, "repository": repo(42, "a/b", true) },
        { "n": 2, "repository": { "full_name": "o/r", "private": true } },
        { "n": 7, "repository": repo(3, "o/r", true) },
        { "n": 3, "repository": repo(5, "cli/cli", false) },
        { "n": 4, "repository": repo(6, "x/y", true) },
        { "n": 5, "repository": { "id": 7, "private": false } },
        { "n": 6 },
    ]);
    let ns = |v: &Value| v.as_array().unwrap().iter().map(|i| i["n"].as_u64().unwrap()).collect::<Vec<_>>();
    for list in [List::SearchItems, List::Notifications] {
        let body = match list {
            List::Notifications => items(),
            _ => json!({ "total_count": 6, "items": items() }),
        };
        let (v, removed) = cut(list, body, &none);
        let v = if list == List::Notifications { v } else { v["items"].clone() };
        assert_eq!((ns(&v), removed), (vec![1, 2, 3], 4), "{list:?}");
    }
}

#[test]
fn received_events_by_lookup_never_their_public_flag() {
    let body = json!([
        { "n": 1, "public": false, "repo": { "id": 42, "name": "renamed/now" } },
        { "n": 2, "public": false, "repo": { "name": "O/r" } },
        { "n": 3, "public": false, "repo": { "id": 5, "name": "cli/cli" } },
        { "n": 4, "repo": { "name": "cli/cli" } },
        // Public when it happened, private since.
        { "n": 5, "public": true, "repo": { "id": 6, "name": "x/y" } },
        // `o/r` now held by another repository than the event's.
        { "n": 6, "public": false, "repo": { "id": 3, "name": "o/r" } },
        { "n": 7, "public": true, "repo": { "id": 9, "name": "cli/cli" } },
        { "n": 8, "public": true, "repo": { "id": 7, "name": "gone/away" } },
        { "n": 9, "public": true },
        { "n": 10, "public": true, "repo": { "id": 8, "name": "no-slash" } },
    ]);
    let asked = RefCell::new(Vec::new());
    let visibility = |repos: &[String]| {
        asked.borrow_mut().push(repos.to_vec());
        BTreeMap::from([
            ("o/r".to_string(), Visible { id: 42, public: false }),
            ("renamed/now".to_string(), Visible { id: 42, public: false }),
            ("cli/cli".to_string(), Visible { id: 5, public: true }),
            ("x/y".to_string(), Visible { id: 6, public: false }),
        ])
    };
    let (v, removed) = cut(List::ReceivedEvents, body, &visibility);
    let ns: Vec<u64> = v.as_array().unwrap().iter().map(|i| i["n"].as_u64().unwrap()).collect();
    assert_eq!((ns, removed), (vec![1, 2, 3, 4], 6));
    assert_eq!(*asked.borrow(), [vec!["cli/cli", "gone/away", "o/r", "renamed/now", "x/y"]], "once, distinct, entries too");
}

#[test]
fn search_issues_look_up_every_repo_once() {
    let url = |r: &str| format!("{REPO_URL}{r}");
    let body = json!({ "total_count": 7, "items": [
        { "n": 1, "repository_url": url("O/R") },
        { "n": 2, "repository_url": url("renamed/now") },
        { "n": 3, "repository_url": url("cli/cli") },
        { "n": 4, "repository_url": url("x/y") },
        { "n": 5, "repository_url": url("x/y") },
        { "n": 6, "repository_url": url("gone/away") },
        { "n": 7, "repository_url": "https://evil.example/repos/cli/cli" },
        { "n": 8, "repository_url": url("a/b/c") },
        { "n": 9 },
    ] });
    let asked = RefCell::new(Vec::new());
    let visibility = |repos: &[String]| {
        asked.borrow_mut().push(repos.to_vec());
        BTreeMap::from([
            ("o/r".to_string(), Visible { id: 42, public: false }),
            ("renamed/now".to_string(), Visible { id: 42, public: false }),
            ("cli/cli".to_string(), Visible { id: 5, public: true }),
            ("x/y".to_string(), Visible { id: 6, public: false }),
        ])
    };
    let (v, removed) = cut(List::SearchIssues, body, &visibility);
    let ns: Vec<u64> = v["items"].as_array().unwrap().iter().map(|i| i["n"].as_u64().unwrap()).collect();
    assert_eq!((ns, removed), (vec![1, 2, 3], 6), "unresolved and malformed removed");
    assert_eq!(*asked.borrow(), [vec!["cli/cli", "gone/away", "o/r", "renamed/now", "x/y"]], "once, distinct, entries too");

    // Another repository holding the entry's old name isn't the pinned one.
    let taken = |_: &[String]| BTreeMap::from([("o/r".to_string(), Visible { id: 1, public: false })]);
    let (_, removed) = cut(List::SearchIssues, json!({ "items": [{ "repository_url": url("o/r") }] }), &taken);
    assert_eq!(removed, 1);
    // An entry left unresolved (no pin to match) is removed too.
    let unresolved = |_: &[String]| BTreeMap::new();
    let (_, removed) = cut(List::SearchIssues, json!({ "items": [{ "repository_url": url("o/r") }] }), &unresolved);
    assert_eq!(removed, 1);

    asked.borrow_mut().clear();
    let (_, removed) = cut(List::SearchIssues, json!({ "items": [] }), &visibility);
    assert_eq!((removed, asked.borrow().len()), (0, 0), "no items, nothing asked");
}

#[test]
fn a_body_not_shaped_as_its_list_is_an_error() {
    let err = |list: List, body: &[u8]| filter(list, body, &ids(), &names(), &none).unwrap_err();
    assert!(err(List::SearchRepositories, b"<html>").starts_with("not JSON"));
    assert_eq!(err(List::SearchRepositories, b"[]"), "not a JSON object");
    assert_eq!(err(List::SearchIssues, br#"{"items":{}}"#), "no `items` array");
    assert_eq!(err(List::SearchItems, br#"{"message":"x"}"#), "no `items` array");
    assert_eq!(err(List::Notifications, br#"{"items":[]}"#), "not a JSON array");
    assert_eq!(err(List::ReceivedEvents, b"null"), "not a JSON array");
    let f = filter(List::Notifications, b"[]", &ids(), &names(), &none).unwrap();
    assert_eq!((f.body, f.removed), (b"[]".to_vec(), 0));
}

#[test]
fn routes_map_to_their_lists() {
    let route = |s: &str| Route::parse(s).unwrap();
    assert_eq!(list_of(&route("GET /search/issues")), Some(List::SearchIssues));
    assert_eq!(list_of(&route("GET /users/{user}/received_events")), Some(List::ReceivedEvents));
    assert_eq!(list_of(&route("GET /users/{user}")), None);
    assert_eq!(list_of(&route("POST /search/issues")), None);
}

type Answers = Box<dyn Fn(&str) -> io::Result<Answer>>;

/// GitHub's GraphQL as a function of the query; every call recorded.
struct Fake {
    answer: Answers,
    calls: RefCell<Vec<String>>,
}

impl Transport for Fake {
    fn call(&self, _: &Via<'_>, method: &str, path: &str, body: Option<&[u8]>) -> io::Result<Answer> {
        assert_eq!((method, path), ("POST", "/graphql"));
        let v: Value = serde_json::from_slice(body.unwrap()).unwrap();
        let q = v["query"].as_str().unwrap().to_string();
        self.calls.borrow_mut().push(q.clone());
        (self.answer)(&q)
    }
}

fn ok(body: Value) -> io::Result<Answer> {
    Ok(Answer { status: 200, location: None, body: body.to_string().into_bytes() })
}

/// `r0` public 5, `r1` private 6, `r2` `null`.
fn github(_: &str) -> io::Result<Answer> {
    ok(json!({ "data": {
        "r0": { "databaseId": 5, "visibility": "PUBLIC" },
        "r1": { "databaseId": 6, "visibility": "PRIVATE" },
        "r2": null,
    }, "errors": [{ "type": "NOT_FOUND", "path": ["r2"] }] }))
}

const VIA: Via<'static> = Via { credential: "github-work", private: false };

fn s(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[test]
fn visibility_is_one_batched_call_cached_per_credential() {
    let fake = Fake { answer: Box::new(github), calls: RefCell::default() };
    let cache = Mutex::new(Cache::default());
    let at = |now: u64| Live { cache: &cache, transport: &fake, state: Path::new("/nonexistent"), now };
    let repos = s(&["cli/cli", "x/y", "gone/away"]);
    let want = BTreeMap::from([
        ("cli/cli".to_string(), Visible { id: 5, public: true }),
        ("x/y".to_string(), Visible { id: 6, public: false }),
    ]);
    assert_eq!(at(1000).visibility(&VIA, &repos), want);
    assert_eq!(
        *fake.calls.borrow(),
        [r#"query{r0:repository(owner:"cli",name:"cli"){databaseId visibility} r1:repository(owner:"x",name:"y"){databaseId visibility} r2:repository(owner:"gone",name:"away"){databaseId visibility}}"#]
    );
    assert_eq!(at(1000 + MISSING_TTL - 1).visibility(&VIA, &repos), want, "found and missing both cached");
    assert_eq!(fake.calls.borrow().len(), 1);
    at(1000 + MISSING_TTL).visibility(&VIA, &repos);
    assert_eq!(fake.calls.borrow().last().unwrap(), r#"query{r0:repository(owner:"gone",name:"away"){databaseId visibility}}"#);
    at(1000 + TTL).visibility(&VIA, &s(&["cli/cli"]));
    assert_eq!(fake.calls.borrow().len(), 3, "a found one past its TTL is asked again");
    let other = Via { credential: "other", ..VIA };
    at(1000).visibility(&other, &s(&["cli/cli"]));
    assert_eq!(fake.calls.borrow().len(), 4, "per credential");
}

#[test]
fn a_failed_lookup_resolves_nothing_for_a_minute() {
    let fake = Fake { answer: Box::new(|_| Err(io::Error::other("down"))), calls: RefCell::default() };
    let cache = Mutex::new(Cache::default());
    let at = |now: u64| Live { cache: &cache, transport: &fake, state: Path::new("/nonexistent"), now };
    assert!(at(1000).visibility(&VIA, &s(&["cli/cli"])).is_empty());
    assert!(at(1000 + FAILED_TTL - 1).visibility(&VIA, &s(&["cli/cli"])).is_empty());
    assert_eq!(fake.calls.borrow().len(), 1);
    at(1000 + FAILED_TTL).visibility(&VIA, &s(&["cli/cli"]));
    assert_eq!(fake.calls.borrow().len(), 2);

    let seen = |status: u16, body: &'static str| {
        let fake = Fake { answer: Box::new(move |_| Ok(Answer { status, location: None, body: body.into() })), calls: RefCell::default() };
        fetch_visibility(&fake, &VIA, &s(&["a/b"]))
    };
    assert_eq!(seen(502, r#"{"data":{}}"#), [("a/b".to_string(), Seen::Failed)]);
    assert_eq!(seen(200, r#"{"data":null,"errors":[]}"#), [("a/b".to_string(), Seen::Failed)]);
    assert_eq!(seen(200, r#"{"data":{"r0":{"databaseId":"x"}}}"#), [("a/b".to_string(), Seen::Failed)]);
}

#[test]
fn only_names_fence_reads_reach_the_query_and_batches_are_capped() {
    let fake = Fake { answer: Box::new(github), calls: RefCell::default() };
    let got = fetch_visibility(&fake, &VIA, &s(&["a\"){x}/b", "c/d\\"]));
    assert_eq!(got, [("a\"){x}/b".to_string(), Seen::Missing), ("c/d\\".to_string(), Seen::Missing)]);
    assert!(fake.calls.borrow().is_empty(), "nothing asked");

    let many: Vec<String> = (0..MAX_BATCH + 5).map(|i| format!("o/r{i}")).collect();
    let cache = Mutex::new(Cache::default());
    let fake = Fake { answer: Box::new(|_| ok(json!({ "data": {} }))), calls: RefCell::default() };
    Live { cache: &cache, transport: &fake, state: Path::new("/nonexistent"), now: 1 }.visibility(&VIA, &many);
    let calls = fake.calls.borrow();
    let aliases: Vec<usize> = calls.iter().map(|q| q.matches(":repository(").count()).collect();
    assert_eq!(aliases, [MAX_BATCH, 5]);
}
