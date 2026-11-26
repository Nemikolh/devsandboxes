use serde_json::json;

use super::*;
use crate::broker::graphql::{parse, Operation};

const R: &str = "dsbx__t: __typename dsbx__id: databaseId dsbx__vis: visibility";

fn marked(q: &str) -> String {
    let m = mark(q, &Map::new()).unwrap_or_else(|e| panic!("{q}: {e}")).query;
    assert_eq!(unmarked(&m), q, "only insertions");
    m
}

/// `m` with each marker run (from ` dsbx__t: __typename` to the `}` closing
/// its selection set) cut out.
fn unmarked(m: &str) -> String {
    let start = " dsbx__t: __typename";
    let mut out = String::new();
    let mut rest = m;
    while let Some(at) = rest.find(start) {
        out.push_str(&rest[..at]);
        let mut depth = 0usize;
        let mut end = at;
        for (i, c) in rest[at..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' if depth == 0 => {
                    end = at + i;
                    break;
                }
                '}' => depth -= 1,
                _ => {}
            }
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn refused(q: &str, want: &str) {
    match mark(q, &Map::new()) {
        Err(e) => assert!(e.contains(want), "{want:?} not in {e:?}"),
        Ok(m) => panic!("{want:?}: marked {}", m.query),
    }
}

fn owner(ty: &str, f: &str, inner: &str) -> String {
    format!("dsbx__{ty}__{f}: {f} {{ {inner} }}")
}

#[test]
fn every_selection_set_names_its_type() {
    assert_eq!(marked("query{viewer{login}}"), "query{viewer{login dsbx__t: __typename} dsbx__t: __typename}");
    assert_eq!(marked("{ viewer { login } }"), "{ viewer { login  dsbx__t: __typename}  dsbx__t: __typename}");
}

#[test]
fn a_repository_carries_its_id_and_visibility_and_an_owned_object_its_owner() {
    let q = r#"{repository(owner:"a",name:"b"){issue(number:1){title}}}"#;
    let issue = owner("Issue", "repository", R);
    assert_eq!(
        marked(q),
        format!(r#"{{repository(owner:"a",name:"b"){{issue(number:1){{title dsbx__t: __typename {issue}}} {R}}} dsbx__t: __typename}}"#)
    );
}

#[test]
fn a_hand_owned_type_is_placed_by_its_abstract_owners_markers() {
    let m = marked(r#"{node(id:"x"){... on ClosedEvent{id}}}"#);
    let closable = format!(
        "dsbx__t: __typename ... on RepositoryNode {{ {} }} ... on Milestone {{ {} }}",
        owner("RepositoryNode", "repository", R),
        owner("Milestone", "repository", R)
    );
    assert!(m.contains(&format!("{{id dsbx__t: __typename {}}}", owner("ClosedEvent", "closable", &closable))), "{m}");
}

#[test]
fn an_abstract_type_marks_each_possible_type_that_needs_it() {
    let m = marked(r#"query{search(query:"x",type:ISSUE,first:1){nodes{__typename}}}"#);
    let nodes = format!(
        "dsbx__t: __typename ... on RepositoryNode {{ {} }} ... on Repository {{ dsbx__id: databaseId dsbx__vis: visibility }}",
        owner("RepositoryNode", "repository", R)
    );
    assert_eq!(
        m,
        format!(r#"query{{search(query:"x",type:ISSUE,first:1){{nodes{{__typename {nodes}}} dsbx__t: __typename}} dsbx__t: __typename}}"#)
    );
    for q in [r#"query{node(id:"x"){id}}"#, r#"query{nodes(ids:["x"]){id}}"#] {
        let m = marked(q);
        for want in [
            format!("... on RepositoryNode {{ {} }}", owner("RepositoryNode", "repository", R)),
            format!("... on GitObject {{ {} }}", owner("GitObject", "repository", R)),
            "... on Repository { dsbx__id: databaseId dsbx__vis: visibility }".to_string(),
            format!("... on ReleaseAsset {{ {} }}", owner("ReleaseAsset", "release", &format!("dsbx__t: __typename {}", owner("Release", "repository", R)))),
        ] {
            assert!(m.contains(&want), "{want} not in {m}");
        }
        // Covered by `RepositoryNode`; a `Free` or `Denied` type needs nothing.
        for not in ["... on Issue {", "... on User {", "... on Gist {"] {
            assert!(!m.contains(not), "{not} in {m}");
        }
    }
}

#[test]
fn fragments_are_marked_by_their_type_condition() {
    let q = r#"query{viewer{...U ... on User{name} ...{login}} node(id:"x"){...I} repository(owner:"a",name:"b"){issue(number:1){...I}}} fragment U on User{id} fragment I on Issue{title}"#;
    let issue = owner("Issue", "repository", R);
    let m = marked(q);
    assert!(m.contains("...U ... on User{name dsbx__t: __typename} ...{login dsbx__t: __typename} dsbx__t: __typename}"), "{m}");
    assert!(m.contains("fragment U on User{id dsbx__t: __typename}"), "{m}");
    assert!(m.ends_with(&format!("fragment I on Issue{{title dsbx__t: __typename {issue}}}")), "{m}");
    assert!(m.contains(&format!("issue(number:1){{...I dsbx__t: __typename {issue}}} {R}}}")), "{m}");
    assert!(m.contains(r#"node(id:"x"){...I dsbx__t: __typename ... on "#), "{m}");
}

#[test]
fn aliases_directives_strings_and_comments_stay_as_sent() {
    let q = "query Q($n: Int = 1, $s: Boolean!) {\n  # a comment with } and {\n  r: repository(owner: \"\\u00e9\\\"}\", name: \"\"\"x } \\\"\"\" y\"\"\"), {\n    issue(number: $n) @include(if: $s) { t: title, ... @skip(if: true) { body } }\n  }\n}\n";
    let m = marked(q);
    assert!(m.contains("t: title, ... @skip(if: true) { body  dsbx__t: __typename"), "{m}");
    assert!(m.contains("# a comment with } and {\n"), "{m}");
}

#[test]
fn a_mutation_is_marked_from_its_root() {
    let q = r#"mutation{createIssue(input:{repositoryId:"x",title:"t"}){issue{id}}}"#;
    let issue = owner("Issue", "repository", R);
    let m = marked(q);
    assert_eq!(
        m,
        format!(r#"mutation{{createIssue(input:{{repositoryId:"x",title:"t"}}){{issue{{id dsbx__t: __typename {issue}}} dsbx__t: __typename}} dsbx__t: __typename}}"#)
    );
    match parse(json!({ "query": m }).to_string().as_bytes()) {
        // The root's own marker reads as a top-level field: policy decides
        // on the document as sent, not this one.
        Ok(Operation::Mutation(f)) => {
            assert_eq!(f.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["createIssue", "__typename"])
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn introspection_is_left_unmarked() {
    assert_eq!(marked("{__schema{types{name}}}"), "{__schema{types{name}} dsbx__t: __typename}");
    assert_eq!(
        marked(r#"{__type(name:"Issue"){fields{name}} viewer{id}}"#),
        r#"{__type(name:"Issue"){fields{name}} viewer{id dsbx__t: __typename} dsbx__t: __typename}"#
    );
}

#[test]
fn introspection_response_names_are_reported_from_every_query_selection() {
    let names = |q: &str| mark(q, &Map::new()).unwrap_or_else(|e| panic!("{q}: {e}")).introspection.into_iter().collect::<Vec<_>>();
    assert_eq!(names("{viewer{login}}"), Vec::<String>::new());
    assert_eq!(
        names(r#"{__schema{types{name}} t: __type(name:"Issue"){name} ... on Query{i: __schema{queryType{name}}} ...F} fragment F on Query{__type(name:"X"){name}}"#),
        ["__schema", "__type", "i", "t"]
    );
}

#[test]
fn what_the_marker_pass_refuses() {
    refused("{viewer{dsbx__t: login}}", "naming `dsbx__t`");
    refused("{viewer{dsbx__id}}", "naming `dsbx__id`");
    refused("{viewer{...F}} fragment F on User{x: dsbx__vis}", "naming `dsbx__vis`");
    refused("{__schema{dsbx__t: types{name}}}", "naming `dsbx__t`");
    refused("{viewer{nope}}", "`User.nope` isn't in the broker's GitHub schema");
    refused(r#"{search(query:"x",type:ISSUE,first:1){nodes{title}}}"#, "`SearchResultItem.title` isn't in");
    refused("{viewer{... on Nope{id}}}", "`on Nope`");
    refused("{viewer{...F}} fragment F on String{id}", "`on String`");
    refused("{viewer}", "`Query.viewer` is a `User`: it needs a selection set");
    refused("{viewer{login{x}}}", "`User.login` is a leaf");
    refused("{viewer{__typename{x}}}", "`User.__typename` is a leaf");
    refused("mutation{__schema{types{name}}}", "`Mutation.__schema` isn't in");
    // What `parse` refuses of the document.
    refused("{a{b}} {c{d}}", "of 2 operations");
    refused("subscription{viewer{id}}", "a GraphQL subscription");
    refused("{viewer{...F}}", "undefined fragment `F`");
    refused("{viewer{login", "doesn't parse");
}

#[test]
fn a_compare_against_another_fork_is_refused() {
    let with = |q: &str, vars: serde_json::Value| mark(q, vars.as_object().unwrap());
    let cmp = |head: &str| format!(r#"{{repository(owner:"a",name:"b"){{ref(qualifiedName:"main"){{compare(headRef:{head}){{aheadBy}}}}}}}}"#);
    let fork = "names another fork of the network";
    assert!(with(&cmp(r#""main""#), json!({})).is_ok());
    assert!(with(&cmp(r#""alice:main""#), json!({})).unwrap_err().contains(fork));
    assert!(with(&cmp(r#""""alice:main""""#), json!({})).unwrap_err().contains("isn't a string"), "a block string");

    // Through a variable, its value or the operation's default.
    let var = |default: &str| {
        format!(r#"query($h: String{default}){{repository(owner:"a",name:"b"){{ref(qualifiedName:"main"){{compare(headRef:$h){{aheadBy}}}}}}}}"#)
    };
    assert!(with(&var(""), json!({ "h": "main" })).is_ok());
    assert!(with(&var(""), json!({ "h": "alice:main" })).unwrap_err().contains(fork));
    assert!(with(&var(r#" = "alice:main""#), json!({})).unwrap_err().contains(fork));
    assert!(with(&var(r#" = "alice:main""#), json!({ "h": "main" })).is_ok());
    assert!(with(&var(r#" = "main""#), json!({})).is_ok());
    assert!(with(&var(""), json!({})).unwrap_err().contains("isn't a string"), "no value, no default");
    assert!(with(&var(""), json!({ "h": 1 })).unwrap_err().contains("isn't a string"));

    // Under an alias, an inline fragment or a named one.
    let q = r#"{repository(owner:"a",name:"b"){r: ref(qualifiedName:"main"){c: compare(headRef:"alice:main"){aheadBy}}}}"#;
    assert!(with(q, json!({})).unwrap_err().contains(fork));
    let q = r#"{node(id:"x"){... on Ref{compare(headRef:"alice:main"){aheadBy}}}}"#;
    assert!(with(q, json!({})).unwrap_err().contains(fork));
    let q = r#"query($h: String!){node(id:"x"){...F}} fragment F on Ref{compare(headRef:$h){aheadBy}}"#;
    assert!(with(q, json!({ "h": "alice:repo:main" })).unwrap_err().contains(fork));
    assert!(with(q, json!({ "h": "main" })).is_ok());
}

#[test]
fn every_search_query_is_reported() {
    let with = |q: &str, vars: serde_json::Value| mark(q, vars.as_object().unwrap()).map(|m| m.searches);
    let s = |q: &str| format!(r#"search(query:{q},type:ISSUE){{issueCount}}"#);
    assert_eq!(with(&format!("{{{}}}", s(r#""repo:o/r x""#)), json!({})), Ok(vec!["repo:o/r x".to_string()]));
    assert_eq!(with("{viewer{login}}", json!({})), Ok(vec![]));
    let q = format!(r#"query($q: String!, $d: String = "dflt"){{a: {} b: {} ...F ... on Query{{{}}}}} fragment F on Query{{{}}}"#, s("$q"), s("$d"), s(r#""inline""#), s(r#""frag""#));
    let mut got = with(&q, json!({ "q": "var" })).unwrap();
    got.sort();
    assert_eq!(got, ["dflt", "frag", "inline", "var"]);
    let refused = "a `Query.search` whose `query` isn't a string";
    for (q, vars) in [
        (format!("{{{}}}", s(r#""""block""""#)), json!({})),
        (format!("query($q: String){{{}}}", s("$q")), json!({})),
        (format!("query($q: String){{{}}}", s("$q")), json!({ "q": 1 })),
        ("{search(type:ISSUE){issueCount}}".to_string(), json!({})),
    ] {
        assert_eq!(with(&q, vars), Err(refused.into()), "{q}");
    }
}

#[test]
fn every_type_is_marked_without_an_owner_cycle() {
    let doc = document("{viewer{id}}").unwrap();
    let vars = Map::new();
    let mut m = Markers::new(&doc.ops[0], &vars);
    let types: Vec<&str> = schema::interfaces().chain(schema::interfaces().flat_map(|i| schema::possible(i).iter().map(String::as_str))).collect();
    for ty in types {
        let e = m.extra(ty);
        if let Some(Class::Owned(path)) = schema::class_of(ty) {
            assert!(e.starts_with(&format!("dsbx__{ty}__{}: ", path[0])), "{ty}: {e}");
        }
    }
}

#[test]
fn marked_documents_stay_small() {
    let timeline = r#"query{repository(owner:"a",name:"b"){issue(number:1){timelineItems(first:10){nodes{__typename}}}}}"#;
    for (q, max) in [
        (r#"query{node(id:"x"){id}}"#, 32 * 1024),
        (r#"query{nodes(ids:["x"]){id}}"#, 32 * 1024),
        (r#"query{search(query:"x",type:ISSUE,first:1){nodes{__typename}}}"#, 1024),
        (timeline, 16 * 1024),
    ] {
        let n = marked(q).len();
        assert!(n <= max, "{q}: {n} bytes");
    }
}

#[test]
fn a_marked_gh_query_parses_and_isnt_marked_twice() {
    let q = r#"query PullRequestByNumber($owner: String!, $repo: String!, $pr_number: Int!) {
	repository(owner: $owner, name: $repo) {
		pullRequest(number: $pr_number) {
			id,number,title,state,body,url,author{login,...on User{id,name}}
			closingIssuesReferences(first: 100) { nodes { id, number, repository { id, name, owner { id, login } } } totalCount }
			commits(last: 1) { nodes { commit { oid, statusCheckRollup { contexts(first: 100) {
				nodes { __typename, ...on StatusContext { context, state }, ...on CheckRun { name, status, conclusion } }
				pageInfo { hasNextPage, endCursor }
			} } } } }
			reviewRequests(first: 100) { nodes { requestedReviewer { __typename, ...on User { login }, ...on Team { name, slug } } } }
			labels(first: 100) { nodes { id, name, color }, totalCount }
			...Reviews
		}
	}
}
fragment Reviews on PullRequest { reviews(first: 100) { nodes { author { login }, state, body } } }"#;
    let m = marked(q);
    let body = json!({ "query": m, "variables": { "owner": "a", "repo": "b", "pr_number": 1 } });
    assert_eq!(parse(body.to_string().as_bytes()), Ok(Operation::Query));
    refused(&m, "names starting with `dsbx__` are the broker's");
}
