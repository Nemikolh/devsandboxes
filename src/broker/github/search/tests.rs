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
fn a_search_outside_the_fence_is_made_public_only_or_goes_anonymous() {
    let public = |q: &str| Search::Public { q: format!("{q} is:public") };
    let code = |repos: &[&str]| Search::Code { repos: repos.iter().map(|r| r.to_string()).collect() };
    let cases = [
        // (q, any other search, a code search)
        ("repo:o/r the", Search::Scoped, Search::Scoped),
        ("repo:o/r is:private", Search::Scoped, Search::Scoped),
        ("the", public("the"), Search::Anonymous),
        ("org:x the", public("org:x the"), Search::Anonymous),
        ("user:x owner:y enterprise:z", public("user:x owner:y enterprise:z"), Search::Anonymous),
        ("repo:o/r org:x", public("repo:o/r org:x"), Search::Anonymous),
        ("repo:x/y the", public("repo:x/y the"), code(&["x/y"])),
        ("repo:X/Y repo:o/r repo:x/y", public("repo:X/Y repo:o/r repo:x/y"), code(&["x/y"])),
        ("repo:x/y repo:a/b", public("repo:x/y repo:a/b"), code(&["a/b", "x/y"])),
        ("repo:x/y org:x", public("repo:x/y org:x"), Search::Anonymous),
        ("repo:x/y user:x", public("repo:x/y user:x"), Search::Anonymous),
        ("is:public the", public("is:public the"), Search::Anonymous),
        ("is:pr is:open the", public("is:pr is:open the"), Search::Anonymous),
        ("\"is:private\" the", public("\"is:private\" the"), Search::Anonymous),
        ("is:private the", Search::Anonymous, Search::Anonymous),
        ("is:PRIVATE", Search::Anonymous, Search::Anonymous),
        ("IS:internal", Search::Anonymous, Search::Anonymous),
        ("is:\"private\"", Search::Anonymous, Search::Anonymous),
        ("visibility:public", Search::Anonymous, Search::Anonymous),
        ("Visibility:private", Search::Anonymous, Search::Anonymous),
        ("repo:x/y is:private", Search::Anonymous, code(&["x/y"])),
        ("-is:public the", Search::Anonymous, Search::Anonymous),
        ("the -label:x", Search::Anonymous, Search::Anonymous),
        ("a OR b", Search::Anonymous, Search::Anonymous),
        ("repo:x/y OR x", Search::Anonymous, Search::Anonymous),
        ("a not b", Search::Anonymous, Search::Anonymous),
        ("(a)", Search::Anonymous, Search::Anonymous),
        ("a\\ b", Search::Anonymous, Search::Anonymous),
        ("a\tb", Search::Anonymous, Search::Anonymous),
        ("\"a", Search::Anonymous, Search::Anonymous),
        ("Repo:x/y", Search::Anonymous, Search::Anonymous),
        ("repo:x", Search::Anonymous, Search::Anonymous),
        ("repo:x/y.git", Search::Anonymous, Search::Anonymous),
    ];
    for (q, other, code_search) in cases {
        assert_eq!(decide(false, q, &names()), other, "{q:?}");
        assert_eq!(decide(true, q, &names()), code_search, "code: {q:?}");
    }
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
