use serde_json::{Value, json};

use super::*;
use crate::broker::graphql::mark::mark;

fn repo(id: u64, vis: &str) -> Value {
    json!({ "dsbx__t": "Repository", "dsbx__id": id, "dsbx__vis": vis, "name": format!("r{id}") })
}

fn ids() -> BTreeSet<u64> {
    BTreeSet::from([1])
}

fn run(data: Value, introspection: &[&str]) -> (Value, usize) {
    let names = introspection.iter().map(|s| s.to_string()).collect();
    let body = json!({ "data": data }).to_string();
    let p = prune(body.as_bytes(), &ids(), &names).unwrap();
    let mut v: Value = serde_json::from_slice(&p.body).unwrap();
    (v["data"].take(), p.pruned)
}

fn query(fields: Value) -> Value {
    let mut o = fields;
    o["dsbx__t"] = json!("Query");
    o
}

#[test]
fn a_repository_is_kept_in_the_fence_or_public() {
    let (out, n) = run(
        query(json!({
            "a": repo(1, "PRIVATE"),
            "b": repo(2, "PUBLIC"),
            "c": repo(3, "PRIVATE"),
            "d": repo(4, "INTERNAL"),
            "e": { "dsbx__t": "Repository", "dsbx__id": null, "dsbx__vis": "PRIVATE" },
        })),
        &[],
    );
    assert_eq!(out, json!({ "a": { "name": "r1" }, "b": { "name": "r2" }, "c": null, "d": null, "e": null }));
    assert_eq!(n, 3);
}

#[test]
fn an_owned_object_follows_its_owner() {
    let issue = |r: Value| json!({ "dsbx__t": "Issue", "title": "t", "dsbx__Issue__repository": r });
    let (out, n) = run(
        query(json!({
            "in": issue(repo(1, "PRIVATE")),
            "public": issue(repo(2, "PUBLIC")),
            "out": issue(repo(3, "PRIVATE")),
            "null_owner": issue(Value::Null),
            "scalar_owner": issue(json!("x")),
            "no_owner": { "dsbx__t": "Issue", "title": "t" },
        })),
        &[],
    );
    assert_eq!(
        out,
        json!({
            "in": { "title": "t" },
            "public": { "title": "t" },
            "out": null,
            "null_owner": null,
            "scalar_owner": null,
            "no_owner": null,
        })
    );
    assert_eq!(n, 4);
}

#[test]
fn every_owner_key_present_must_keep() {
    assert!(owner_types("Issue").contains(&"RepositoryNode"));
    let issue = |a: Value, b: Value| {
        json!({ "dsbx__t": "Issue", "id": "i", "dsbx__Issue__repository": a, "dsbx__RepositoryNode__repository": b })
    };
    let (out, n) = run(
        query(json!({
            "both": issue(repo(1, "PRIVATE"), repo(1, "PRIVATE")),
            "one_out": issue(repo(1, "PRIVATE"), repo(3, "PRIVATE")),
            "interface_only": { "dsbx__t": "Issue", "id": "i", "dsbx__RepositoryNode__repository": repo(1, "PRIVATE") },
            // An owner key for another field places nothing.
            "other_field": { "dsbx__t": "Issue", "id": "i", "dsbx__Issue__author": repo(1, "PRIVATE") },
        })),
        &[],
    );
    assert_eq!(out, json!({ "both": { "id": "i" }, "one_out": null, "interface_only": { "id": "i" }, "other_field": null }));
    assert_eq!(n, 2);
}

#[test]
fn a_nested_owner_is_decided_by_its_own_markers() {
    let event = |r: Value| {
        json!({
            "dsbx__t": "ClosedEvent",
            "id": "e",
            "dsbx__ClosedEvent__closable": { "dsbx__t": "Issue", "dsbx__RepositoryNode__repository": r },
        })
    };
    let (out, n) = run(
        query(json!({
            "in": event(repo(1, "PRIVATE")),
            "out": event(repo(3, "PRIVATE")),
            "owner_unplaced": { "dsbx__t": "ClosedEvent", "id": "e", "dsbx__ClosedEvent__closable": { "dsbx__t": "Issue" } },
        })),
        &[],
    );
    assert_eq!(out, json!({ "in": { "id": "e" }, "out": null, "owner_unplaced": null }));
    assert_eq!(n, 2);
}

#[test]
fn a_longer_owner_path_follows_the_owned_types_hops() {
    let p = Prune { fence_ids: &ids(), introspection: &BTreeSet::new(), pruned: 0 };
    let hop = |r: Value| json!({ "dsbx__t": "Release", "dsbx__X__repository": r });
    assert!(p.owner_kept("X", &hop(repo(1, "PRIVATE")), &["repository"]));
    assert!(!p.owner_kept("X", &hop(repo(3, "PRIVATE")), &["repository"]));
    assert!(!p.owner_kept("X", &json!({ "dsbx__t": "Release", "dsbx__Release__repository": repo(1, "PRIVATE") }), &["repository"]));
    assert!(!p.owner_kept("X", &Value::Null, &["repository"]));
}

#[test]
fn denied_unclassified_and_unmarked_objects_are_pruned() {
    let (out, n) = run(
        query(json!({
            "gist": { "dsbx__t": "Gist", "name": "g" },
            "nope": { "dsbx__t": "Nope" },
            "interface": { "dsbx__t": "Node", "id": "x" },
            "untyped": { "dsbx__t": 3 },
            "unmarked": { "login": "a" },
            "viewer": { "dsbx__t": "User", "login": "a" },
        })),
        &[],
    );
    assert_eq!(
        out,
        json!({ "gist": null, "nope": null, "interface": null, "untyped": null, "unmarked": null, "viewer": { "login": "a" } })
    );
    assert_eq!(n, 5);
    assert_eq!(run(json!({ "viewer": { "dsbx__t": "User" } }), &[]), (Value::Null, 1));
}

#[test]
fn introspection_is_kept_untouched_on_query_only() {
    let schema = json!({ "types": [{ "name": "Issue", "fields": [{ "name": "title" }] }] });
    let (out, n) = run(
        query(json!({
            "__schema": schema,
            "t": { "name": "Issue" },
            "aliased": repo(3, "PRIVATE"),
            "viewer": { "dsbx__t": "User", "__schema": schema, "t": { "name": "x" } },
        })),
        &["__schema", "t", "aliased"],
    );
    assert_eq!(out, json!({ "__schema": schema, "t": { "name": "Issue" }, "aliased": null, "viewer": { "__schema": null, "t": null } }));
    assert_eq!(n, 3);
}

#[test]
fn a_list_keeps_its_length_and_markers_go_everywhere() {
    let (out, n) = run(
        query(json!({
            "search": {
                "dsbx__t": "SearchResultItemConnection",
                "issueCount": 3,
                "nodes": [repo(1, "PRIVATE"), repo(3, "PRIVATE"), [repo(2, "PUBLIC"), null], 7],
                "pageInfo": { "dsbx__t": "PageInfo", "endCursor": "c" },
            },
        })),
        &[],
    );
    assert_eq!(
        out,
        json!({
            "search": {
                "issueCount": 3,
                "nodes": [{ "name": "r1" }, null, [{ "name": "r2" }, null], 7],
                "pageInfo": { "endCursor": "c" },
            },
        })
    );
    assert_eq!(n, 1);
}

#[test]
fn errors_and_extensions_stay_as_sent() {
    let body = json!({
        "data": { "dsbx__t": "Query", "a": repo(3, "PRIVATE") },
        "errors": [{ "message": "m", "path": ["a"], "extra": { "dsbx__t": "Repository" } }],
        "extensions": { "cost": { "dsbx__x": 1 } },
    });
    let p = prune(body.to_string().as_bytes(), &ids(), &BTreeSet::new()).unwrap();
    let v: Value = serde_json::from_slice(&p.body).unwrap();
    assert_eq!(v["data"], json!({ "a": null }));
    assert_eq!(v["errors"], body["errors"]);
    assert_eq!(v["extensions"], body["extensions"]);
    let p = prune(br#"{"data":null,"errors":[{"message":"m"}]}"#, &ids(), &BTreeSet::new()).unwrap();
    assert_eq!((p.body.as_slice(), p.pruned), (&br#"{"data":null,"errors":[{"message":"m"}]}"#[..], 0));
}

#[test]
fn a_body_that_isnt_a_json_object_is_refused() {
    for body in [&b"nope"[..], b"[]", b"\"x\"", b"{\"data\":"] {
        assert!(prune(body, &ids(), &BTreeSet::new()).is_err(), "{}", String::from_utf8_lossy(body));
    }
}

#[test]
fn a_marked_query_answered_as_github_would_prunes_to_the_unmarked_answer() {
    let q = r#"query($q: String!) {
  viewer { login }
  repository(owner: "a", name: "in") { name issue(number: 1) { title closedBy: timelineItems(first: 2) { nodes { __typename ... on ClosedEvent { id } } } } }
  search(query: $q, type: REPOSITORY, first: 3) { repositoryCount nodes { ... on Repository { nameWithOwner } } }
  __type(name: "Issue") { name }
}"#;
    let vars = json!({ "q": "repo:a/in" });
    let m = mark(q, vars.as_object().unwrap()).unwrap();
    assert_eq!(m.introspection, BTreeSet::from(["__type".to_string()]));
    // What GitHub answers for the marked document: each marker the
    // document selects, for the concrete types it returns.
    for want in [
        "dsbx__Issue__repository: repository { dsbx__t: __typename dsbx__id: databaseId dsbx__vis: visibility }",
        "... on ClosedEvent { dsbx__ClosedEvent__closable: closable { dsbx__t: __typename ... on RepositoryNode { dsbx__RepositoryNode__repository: repository",
    ] {
        assert!(m.query.contains(want), "{want} not in {}", m.query);
    }
    let owner = repo(1, "PRIVATE");
    let response = json!({
        "data": {
            "dsbx__t": "Query",
            "viewer": { "login": "me", "dsbx__t": "User" },
            "repository": {
                "name": "in",
                "issue": {
                    "title": "t",
                    "closedBy": {
                        "nodes": [
                            {
                                "__typename": "ClosedEvent",
                                "id": "e1",
                                "dsbx__t": "ClosedEvent",
                                "dsbx__ClosedEvent__closable": { "dsbx__t": "Issue", "dsbx__RepositoryNode__repository": owner },
                            },
                            {
                                "__typename": "CrossReferencedEvent",
                                "dsbx__t": "CrossReferencedEvent",
                                "dsbx__CrossReferencedEvent__target": {
                                    "dsbx__t": "Issue",
                                    "dsbx__RepositoryNode__repository": repo(9, "PRIVATE"),
                                },
                            },
                        ],
                        "dsbx__t": "IssueTimelineItemsConnection",
                    },
                    "dsbx__t": "Issue",
                    "dsbx__Issue__repository": owner,
                },
                "dsbx__t": "Repository",
                "dsbx__id": 1,
                "dsbx__vis": "PRIVATE",
            },
            "search": {
                "repositoryCount": 3,
                "nodes": [
                    { "nameWithOwner": "a/in", "dsbx__t": "Repository", "dsbx__id": 1, "dsbx__vis": "PRIVATE" },
                    { "nameWithOwner": "a/secret", "dsbx__t": "Repository", "dsbx__id": 5, "dsbx__vis": "PRIVATE" },
                    { "nameWithOwner": "cli/cli", "dsbx__t": "Repository", "dsbx__id": 6, "dsbx__vis": "PUBLIC" },
                ],
                "dsbx__t": "SearchResultItemConnection",
            },
            "__type": { "name": "Issue" },
        },
    });
    let p = prune(response.to_string().as_bytes(), &ids(), &m.introspection).unwrap();
    let got: Value = serde_json::from_slice(&p.body).unwrap();
    assert_eq!(
        got,
        json!({
            "data": {
                "viewer": { "login": "me" },
                "repository": {
                    "name": "in",
                    "issue": {
                        "title": "t",
                        "closedBy": { "nodes": [{ "__typename": "ClosedEvent", "id": "e1" }, null] },
                    },
                },
                "search": { "repositoryCount": 3, "nodes": [{ "nameWithOwner": "a/in" }, null, { "nameWithOwner": "cli/cli" }] },
                "__type": { "name": "Issue" },
            },
        })
    );
    assert_eq!(p.pruned, 2);
}
