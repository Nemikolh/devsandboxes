use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::*;

fn objects() -> impl Iterator<Item = &'static str> {
    graph().objects.keys().map(String::as_str)
}

fn is_node(ty: &str) -> bool {
    possible("Node").iter().any(|t| t == ty)
}

#[test]
fn every_reachable_object_type_is_classified_once() {
    let mut problems = Vec::new();
    for ty in objects() {
        let derived = derived(ty);
        let hand = hand(ty);
        match (derived, hand.len()) {
            (Some(_), 0) | (None, 1) => {}
            (None, 0) => problems.push(format!("{ty}: unclassified")),
            (d, _) => problems.push(format!("{ty}: classified {d:?} and by hand {hand:?}")),
        }
    }
    let hand_entries = OWNED.iter().map(|(t, _)| *t).chain(FREE.iter().copied()).chain(CONTAINED.iter().copied());
    for ty in hand_entries.chain(DENIED.iter().copied()) {
        if !is_object(ty) {
            problems.push(format!("{ty}: in a hand table, not an object type of the graph"));
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The object types an `Owned` type's path ends on: the object, or the
/// possible types of the interface or union, `Denied` ones aside (they
/// prune, so the owned object does).
fn owners(ty: &'static str, path: &[&str]) -> Result<Vec<&'static str>, String> {
    let mut cur = ty;
    for f in path {
        let Some(next) = field_type(cur, f).filter(|t| is_composite(t)) else {
            return Err(format!("`{cur}.{f}` isn't a composite field"));
        };
        if is_list(cur, f) {
            return Err(format!("`{cur}.{f}` is a list"));
        }
        if takes_required_argument(cur, f) {
            return Err(format!("`{cur}.{f}` takes a required argument"));
        }
        cur = next;
    }
    let ends: Vec<&'static str> = if is_abstract(cur) {
        possible(cur).iter().map(String::as_str).collect()
    } else {
        vec![cur]
    };
    let mut out = Vec::new();
    for end in ends {
        match class_of(end) {
            Some(Class::Repository | Class::Owned(_)) => out.push(end),
            Some(Class::Denied) if is_abstract(cur) => {}
            other => return Err(format!("ends on `{end}`, {other:?}")),
        }
    }
    if out.is_empty() {
        return Err(format!("`{cur}` answers only `Denied` types"));
    }
    Ok(out)
}

#[test]
fn every_owned_path_resolves_to_a_repository_without_cycles() {
    let mut problems = Vec::new();
    let mut edges: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for ty in objects() {
        if let Some(Class::Owned(path)) = class_of(ty) {
            match owners(ty, path) {
                Ok(o) => {
                    edges.insert(ty, o);
                }
                Err(why) => problems.push(format!("{ty} {path:?}: {why}")),
            }
        }
    }
    // Every chain of owners ends on a `Repository`.
    fn visit<'a>(
        ty: &'a str,
        edges: &BTreeMap<&'a str, Vec<&'a str>>,
        stack: &mut Vec<&'a str>,
        done: &mut BTreeSet<&'a str>,
        problems: &mut Vec<String>,
    ) {
        if done.contains(ty) || ty == "Repository" {
            return;
        }
        if stack.contains(&ty) {
            problems.push(format!("owner cycle: {stack:?} -> {ty}"));
            return;
        }
        stack.push(ty);
        for next in edges.get(ty).into_iter().flatten() {
            visit(next, edges, stack, done, problems);
        }
        stack.pop();
        done.insert(ty);
    }
    let mut done = BTreeSet::new();
    for ty in edges.keys() {
        visit(ty, &edges, &mut Vec::new(), &mut done, &mut problems);
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// Whether a `Free` type's own fields carry repository data can't be read
/// off the schema. What can: the types listed as `CONTAINED` (repository
/// data with no owner path) are only ever under an object placed
/// otherwise, so a new path to one from a `Free` parent fails here.
#[test]
fn contained_types_are_reached_only_under_a_placed_owner() {
    let mut problems = Vec::new();
    let mut from: BTreeMap<&str, &str> = BTreeMap::new();
    let mut todo: VecDeque<&str> = VecDeque::from(["Query", "Mutation"]);
    let mut seen: BTreeSet<&str> = todo.iter().copied().collect();
    while let Some(ty) = todo.pop_front() {
        let next: Vec<&'static str> = if is_abstract(ty) {
            possible(ty).iter().map(String::as_str).collect()
        } else if class_of(ty) == Some(Class::Free) {
            fields_of(ty).unwrap().values().map(String::as_str).filter(|t| is_composite(t)).collect()
        } else {
            continue;
        };
        for t in next {
            if seen.insert(t) {
                from.insert(t, ty);
                todo.push_back(t);
            }
        }
    }
    for ty in CONTAINED {
        if is_node(ty) {
            problems.push(format!("{ty}: a `Node`, so `node(id:)` reaches it alone"));
        }
        if seen.contains(ty) {
            let mut path = vec![*ty];
            while let Some(p) = from.get(path[path.len() - 1]) {
                path.push(p);
            }
            path.reverse();
            problems.push(format!("{ty}: reached through `Free` types only: {}", path.join(" > ")));
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn a_repository_lookup_is_not_ownership() {
    for ty in ["Query", "User", "Organization"] {
        assert_eq!(field_type(ty, "repository"), Some("Repository"));
        assert!(takes_required_argument(ty, "repository"), "{ty}");
        assert_eq!(class_of(ty), Some(Class::Free), "{ty}");
    }
    assert_eq!(class_of("Issue"), Some(Class::Owned(&["repository"])));
    assert_eq!(class_of("Repository"), Some(Class::Repository));
    assert_eq!(class_of("IssueConnection"), Some(Class::Free));
    assert_eq!(class_of("Gist"), Some(Class::Denied));
}

#[test]
fn repository_info_owners_are_repositories() {
    assert_eq!(possible("RepositoryInfo"), ["Repository".to_string()]);
    assert_eq!(field_type("RepositoryInvitation", "repository"), Some("RepositoryInfo"));
    assert_eq!(owners("RepositoryInvitation", &["repository"]), Ok(vec!["Repository"]));
}

#[test]
fn introspection_answers_without_being_walked() {
    assert_eq!(field_type("Issue", "__typename"), Some("String"));
    assert_eq!(field_type("SearchResultItem", "__typename"), Some("String"));
    assert_eq!(field_type("Node", "__typename"), Some("String"));
    assert_eq!(field_type("Query", "__schema"), Some("__Schema"));
    assert_eq!(field_type("Query", "__type"), Some("__Type"));
    assert!(!is_composite("__Schema") && !is_composite("__Type"));
    assert_eq!(class_of("__Schema"), None);
    assert_eq!(field_type("String", "__typename"), None);
    assert_eq!(field_type("Issue", "__schema"), None);
}

#[test]
fn abstract_and_composite() {
    assert!(is_abstract("Node") && is_abstract("SearchResultItem"));
    assert!(!is_abstract("Issue") && is_composite("Issue"));
    assert!(!is_composite("String") && !is_composite("RepositoryVisibility"));
    assert!(possible("SearchResultItem").iter().any(|t| t == "Issue"));
    assert!(possible("Issue").is_empty());
    assert!(is_list("Repository", "issueTemplates"));
    assert!(!is_list("Issue", "repository"));
}

/// The graph holds what the fence's own `node(id:)` lookup selects.
#[test]
fn the_graph_holds_the_node_query_fields() {
    assert_eq!(field_type("Query", "node"), Some("Node"));
    for f in ["databaseId", "id", "nameWithOwner", "visibility"] {
        assert!(field_type("Repository", f).is_some_and(|t| !is_composite(t)), "Repository.{f}");
    }
    let query = super::super::NODE_QUERY;
    let mut checked = 0;
    for part in query.split("...on ").skip(1) {
        let (ty, rest) = part.split_once('{').unwrap();
        assert!(is_composite(ty), "{ty}");
        if ty == "Repository" {
            continue;
        }
        assert!(rest.starts_with("repository{"), "{part}");
        assert_eq!(field_type(ty, "repository"), Some("Repository"), "{ty}.repository");
        checked += 1;
    }
    assert!(checked >= 6, "{query}");
    assert_eq!(field_type("PullRequest", "headRepository"), Some("Repository"));
    assert!(super::super::PULL_HEAD_QUERY.contains("...on PullRequest{headRepository{databaseId}}"));
}
