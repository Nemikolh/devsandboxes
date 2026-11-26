use super::*;

fn names() -> BTreeSet<String> {
    ["o/r".to_string(), "o/other.js".to_string()].into()
}

#[test]
fn a_search_is_scoped_only_to_the_fences_repos_with_nothing_widening_it() {
    let scoped_ones = [
        "repo:o/r",
        "repo:O/R the",
        "the repo:o/r",
        "repo:o/r repo:o/other.js is:private in:title",
        "repo:\"o/r\" x",
        "repo:o/r \"x OR is:private\"",
        "repo:o/r \"(a)\" \"NOT\"",
        "repo:o/r  type:pr  author:alice  -foo",
        "repo:o/r https://example.com label:\"good first issue\"",
        "repo:o/r sort:updated-desc is:open",
    ];
    for q in scoped_ones {
        assert!(scoped(q, &names()), "{q:?}");
    }
    let unscoped = [
        "",
        "the",
        "is:private the",
        "repo:x/y the",
        "repo:o/r repo:x/y",
        "repo:o/r.git",
        "repo:o/r/x",
        "repo:o",
        "repo:",
        "repo: o/r",
        "repo:\"o/r",
        "repo:\"o/r x\"",
        "repo:o/r\"x\"",
        "Repo:o/r",
        "REPO:o/r",
        "repo:o/r OR is:private",
        "repo:o/r or is:private",
        "repo:o/r AND x",
        "repo:o/r and x",
        "repo:o/r NOT x",
        "repo:o/r not x",
        "repo:o/r (x)",
        "(repo:o/r) x",
        "repo:o/r x)",
        "repo:o/r -repo:o/other.js",
        "repo:o/r -is:private",
        "repo:o/r org:x",
        "repo:o/r ORG:x",
        "repo:o/r user:x",
        "repo:o/r owner:x",
        "repo:o/r enterprise:x",
        "repo:o/r \"unterminated",
        "repo:o/r a\"b c\"",
        "repo:o/r \"a\"\"b\"",
        "repo:o/r \"a\\\" OR x",
        "repo:o/r\tx",
        "repo:o/r\nOR\nx",
        "repo:o/r\u{a0}OR\u{a0}x",
        "repo:o/r x\u{3000}org:y",
        "repo:o/r \u{7}",
        "repo:o/r ke\"y\":x",
        "repo:o/r :x",
        "repo:o/r k@y:x",
    ];
    for q in unscoped {
        assert!(!scoped(q, &names()), "{q:?}");
    }
    assert!(!scoped("repo:o/r", &BTreeSet::new()), "an empty fence scopes nothing");
}

#[test]
fn tokens_keep_quoted_runs_whole() {
    let t = tokens("repo:\"o/r\"  \"a b\" k:v x").unwrap();
    assert_eq!(
        t,
        [
            Token::Qualifier { key: "repo", value: "o/r" },
            Token::Text("\"a b\""),
            Token::Qualifier { key: "k", value: "v" },
            Token::Text("x"),
        ]
    );
}
