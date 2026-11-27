//! A request's path against a claim's routes: the strict path check every
//! call passes before policy reads anything else, and the match that maps a
//! method and path to a scope, a `never` route or `other`
//! (docs/plans/active/github-and-sentry-access.md, *Matching*).
//!
//! The query string takes part only where a route constrains it
//! (`?service=git-receive-pack`: that parameter, once, with that raw
//! value). Segments compare raw, percent-encoding and case included: a
//! route's literal segments are unreserved characters only
//! (`claim::check_path`), so an encoded form of one never matches it and
//! lands in `other`, never in a wider scope. The one exception is the dot
//! check: `%2e` in any case is refused like `.`, so no encoded dot-segment
//! reaches an upstream that would resolve it.
//!
//! `{repo}` takes two segments, `owner/repo`, strict as
//! `fence::normalize` reads them (case-folded, `.git`/`.wiki.git`
//! dropped, no encoded character). Past it, `%2F` is decoded once and
//! the decoded path matched (gh sends `git/ref/tags%2Fv1`); a double
//! encoding (`%25XX`) or a dot-segment or `//` after decoding is refused.
//! Anywhere else, a variable's segment holding an encoded `/` or `\`
//! (`%2F`, `%5C`, any case) is refused: an upstream that decodes it before
//! routing would reach a route the claim never listed
//! (`/users/me%2Fevents`).

use serde::Deserialize;

use crate::credentials::claim::{self, Method, Pinned, Route};
use crate::credentials::fence;

/// The variable that names a repo: two segments, attributed by the fence.
pub const REPO: &str = "{repo}";

/// Why a path is refused before policy: dot-segments, encoded dots and
/// empty segments (`//`) anywhere, which an upstream may resolve to a
/// path the route match never saw.
pub fn check_path(path: &str) -> Result<(), &'static str> {
    let path = path_only(path);
    if !path.starts_with('/') {
        return Err("a path that isn't absolute");
    }
    if path.to_ascii_lowercase().contains("%2e") {
        return Err("an encoded dot (`%2e`) in the path");
    }
    let segments: Vec<&str> = path[1..].split('/').collect();
    for (i, seg) in segments.iter().enumerate() {
        match *seg {
            "." | ".." => return Err("a dot-segment (`.` or `..`) in the path"),
            "" if i + 1 < segments.len() => return Err("an empty segment (`//`) in the path"),
            _ => {}
        }
    }
    Ok(())
}

/// The target's path without its query.
pub fn path_only(target: &str) -> &str {
    target.split_once('?').map_or(target, |(p, _)| p)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Match {
    No,
    /// With the normalized `owner/repo` its `{repo}` took.
    Yes(Option<String>),
    /// Past `{repo}` the path decodes to one an upstream may resolve
    /// differently.
    Refused(&'static str),
}

/// `{var}` takes one non-empty segment, [`REPO`] two; a literal one equals
/// it byte for byte; a trailing `/` must match too.
pub fn matches(route_path: &str, path: &str) -> Match {
    let (want_path, want_query) = route_path.split_once('?').map_or((route_path, None), |(p, q)| (p, Some(q)));
    let want: Vec<&str> = want_path.split('/').collect();
    let got: Vec<&str> = path_only(path).split('/').collect();
    let query_ok = || want_query.is_none_or(|q| query_holds(q, path));
    let Some(at) = want.iter().position(|w| *w == REPO) else {
        return match segments_match(&want, &got) && query_ok() {
            true => encoded_slash(&want, &got).map_or(Match::Yes(None), Match::Refused),
            false => Match::No,
        };
    };
    if got.len() < at + 2 || !segments_match(&want[..at], &got[..at]) {
        return Match::No;
    }
    if let Some(why) = encoded_slash(&want[..at], &got[..at]) {
        return Match::Refused(why);
    }
    let Some(repo) = fence::normalize(got[at], got[at + 1]) else { return Match::No };
    let rest = match decoded_rest(&got[at + 2..]) {
        Ok(rest) => rest,
        Err(why) => return Match::Refused(why),
    };
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    match segments_match(&want[at + 1..], &rest) && query_ok() {
        true => Match::Yes(Some(repo)),
        false => Match::No,
    }
}

/// `path` with the two segments `route_path`'s `{repo}` took replaced by
/// `full_name` (a `.git` or `.wiki.git` suffix kept, the query too): a
/// renamed repo's call sent to its current name. `None` when the route has
/// no `{repo}` or `full_name` isn't one [`fence::normalize`] reads.
pub fn with_repo(route_path: &str, path: &str, full_name: &str) -> Option<String> {
    let at = path_only(route_path).split('/').position(|w| w == REPO)?;
    let (owner, repo) = full_name.split_once('/')?;
    fence::normalize(owner, repo)?;
    let (p, query) = path.split_once('?').map_or((path, None), |(p, q)| (p, Some(q)));
    let mut got: Vec<String> = p.split('/').map(str::to_string).collect();
    let old = got.get(at + 1)?;
    let suffix = [".wiki.git", ".git"].into_iter().find(|s| old.ends_with(s)).unwrap_or("");
    got[at] = owner.to_string();
    got[at + 1] = format!("{repo}{suffix}");
    let p = got.join("/");
    Some(match query {
        Some(q) => format!("{p}?{q}"),
        None => p,
    })
}

/// The segment `path` gave `var` (a whole `{name}`) in `route_path`, which
/// [`matches`] it: raw, or past `{repo}` as `matches` decoded it. `None`
/// when the route doesn't hold `var`.
pub fn var_value(route_path: &str, path: &str, var: &str) -> Option<String> {
    let want: Vec<&str> = path_only(route_path).split('/').collect();
    let got: Vec<&str> = path_only(path).split('/').collect();
    let i = want.iter().position(|w| *w == var)?;
    match want.iter().position(|w| *w == REPO) {
        Some(at) if at < i => decoded_rest(got.get(at + 2..)?).ok()?.get(i - at - 1).cloned(),
        _ => got.get(i).map(|s| s.to_string()),
    }
}

fn segments_match(want: &[&str], got: &[&str]) -> bool {
    want.len() == got.len()
        && want.iter().zip(got).all(|(w, g)| match w.strip_prefix('{').and_then(|v| v.strip_suffix('}')) {
            Some(_) => !g.is_empty(),
            None => w == g,
        })
}

/// Why a variable's segment in `got`, which [`segments_match`] `want`, is
/// refused: an encoded `/` or `\`.
fn encoded_slash(want: &[&str], got: &[&str]) -> Option<&'static str> {
    let var = |w: &str| w.starts_with('{') && w.ends_with('}');
    let slash = |g: &str| {
        let g = g.to_ascii_lowercase();
        g.contains("%2f") || g.contains("%5c")
    };
    want.iter()
        .zip(got)
        .any(|(w, g)| var(w) && slash(g))
        .then_some("an encoded `/` or `\\` (`%2F`, `%5C`) in a route variable outside a repo's path")
}

/// The segments past the repo with `%2F` decoded once.
fn decoded_rest(raw: &[&str]) -> Result<Vec<String>, &'static str> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let joined = raw.join("/");
    let b = joined.as_bytes();
    let double = (0..b.len().saturating_sub(4))
        .any(|i| b[i] == b'%' && b[i + 1..i + 3] == *b"25" && b[i + 3..i + 5].iter().all(u8::is_ascii_hexdigit));
    if double {
        return Err("a double-encoded character (`%25XX`) past the repo");
    }
    let decoded = joined.replace("%2F", "/").replace("%2f", "/");
    let segments: Vec<String> = decoded.split('/').map(str::to_string).collect();
    for (i, seg) in segments.iter().enumerate() {
        match seg.as_str() {
            "." | ".." => return Err("a dot-segment past the repo once `%2F` is decoded"),
            "" if i + 1 < segments.len() => return Err("an empty segment past the repo once `%2F` is decoded"),
            _ => {}
        }
    }
    Ok(segments)
}

/// `name=value` is in the target's query exactly once for `name`, raw.
fn query_holds(constraint: &str, target: &str) -> bool {
    let Some((name, value)) = constraint.split_once('=') else { return false };
    let mut values = target
        .split_once('?')
        .map(|(_, q)| q)
        .into_iter()
        .flat_map(|q| q.split('&'))
        .filter(|pair| pair.split_once('=').map_or(*pair, |(k, _)| k) == name)
        .map(|pair| pair.split_once('=').map_or("", |(_, v)| v));
    values.next() == Some(value) && values.next().is_none()
}

/// The target's query has a parameter `name` (ASCII case ignored) once its
/// `%XX` escapes are decoded, whatever its value. `;` separates too: some
/// servers still split on it.
pub fn query_names(target: &str, name: &str) -> bool {
    let Some((_, query)) = target.split_once('?') else { return false };
    query
        .split(['&', ';'])
        .map(|pair| pair.split_once('=').map_or(pair, |(k, _)| k))
        .any(|k| percent_decoded(k).eq_ignore_ascii_case(name.as_bytes()))
}

/// The value of the target's query parameter `name`, `+` read as a space
/// and `%XX` decoded once; `Err` saying why when it's missing, given more
/// than once (a `name[…]` form counted too, its name matched as
/// [`query_names`] does) or isn't UTF-8. Splits on `&` only.
pub fn query_value(target: &str, name: &str) -> Result<String, String> {
    let query = target.split_once('?').map_or("", |(_, q)| q);
    let mut found = Vec::new();
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = percent_decoded(&k.replace('+', " "));
        if !k.get(..name.len()).is_some_and(|p| p.eq_ignore_ascii_case(name.as_bytes())) {
            continue;
        }
        match k.get(name.len()) {
            None => found.push((false, v)),
            Some(b'[') => found.push((true, v)),
            Some(_) => {}
        }
    }
    match found[..] {
        [] => Err(format!("no `{name}` query parameter")),
        _ if found.iter().any(|(bracket, _)| *bracket) => Err(format!("a `{name}[…]` query parameter")),
        [(_, v)] => String::from_utf8(percent_decoded(&v.replace('+', " ")))
            .map_err(|_| format!("a `{name}` query parameter that isn't UTF-8")),
        _ => Err(format!("more than one `{name}` query parameter")),
    }
}

/// `target` with the value of its `name` parameter, the one
/// [`query_value`] read, replaced by `encoded`; every other pair kept as
/// sent.
pub fn with_query_value(target: &str, name: &str, encoded: &str) -> String {
    let Some((p, query)) = target.split_once('?') else { return target.to_string() };
    let pairs: Vec<String> = query
        .split('&')
        .map(|pair| {
            let k = pair.split_once('=').map_or(pair, |(k, _)| k);
            match percent_decoded(&k.replace('+', " ")).eq_ignore_ascii_case(name.as_bytes()) {
                true => format!("{k}={encoded}"),
                false => pair.to_string(),
            }
        })
        .collect();
    format!("{p}?{}", pairs.join("&"))
}

/// `%XX` decoded once; a `%` without two hex digits stays as is.
fn percent_decoded(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
        match (b[i], b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(h), Some(l)) => {
                out.push((h << 4) | l);
                i += 3;
            }
            (c, ..) => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

pub fn match_route(route: &Route, m: &str, path: &str) -> Match {
    match route {
        Route::Http { method: rm, path: rp } if Method::parse(m) == Some(*rm) => matches(rp, path),
        _ => Match::No,
    }
}

/// Whether `route` is this HTTP request.
pub fn is(route: &Route, m: &str, path: &str) -> bool {
    matches!(match_route(route, m, path), Match::Yes(_))
}

/// The git smart-HTTP service a request is part of: `…/info/refs` with one
/// `service=git-upload-pack|git-receive-pack`, or a `POST` to
/// `…/git-upload-pack|git-receive-pack`.
pub fn git_service(m: &str, target: &str) -> Option<&'static str> {
    const SERVICES: [&str; 2] = ["git-upload-pack", "git-receive-pack"];
    let path = path_only(target);
    if path.ends_with("/info/refs") && matches!(m, "GET" | "HEAD") {
        return SERVICES.into_iter().find(|s| query_holds(&format!("service={s}"), target));
    }
    let last = path.rsplit('/').next()?;
    SERVICES.into_iter().find(|s| m == "POST" && *s == last)
}

/// The git-lfs batch API: `POST …/info/lfs/objects/batch`.
pub fn lfs_batch(m: &str, target: &str) -> bool {
    m == "POST" && path_only(target).ends_with("/info/lfs/objects/batch")
}

/// A GraphQL request (`POST /graphql`), decided by its document when the
/// claim has GraphQL routes ([`Pinned::graphql`]).
pub fn graphql(m: &str, target: &str) -> bool {
    m == "POST" && path_only(target) == claim::GRAPHQL_PATH
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LfsOp {
    Download,
    Upload,
}

/// The bound on an LFS batch request body the broker reads before policy:
/// git-lfs sends at most 100 objects of an oid and a size per batch.
pub const MAX_LFS_BATCH: u64 = 1024 * 1024;

/// A batch request body's `operation`: a JSON object naming it once, as
/// `download` or `upload`.
pub fn lfs_operation(body: &[u8]) -> Result<LfsOp, &'static str> {
    #[derive(Deserialize)]
    struct Batch {
        operation: String,
    }
    let batch: Batch = serde_json::from_slice(body)
        .map_err(|_| "an LFS batch body that isn't a JSON object naming its `operation` once")?;
    match batch.operation.as_str() {
        "download" => Ok(LfsOp::Download),
        "upload" => Ok(LfsOp::Upload),
        _ => Err("an LFS batch `operation` other than `download` or `upload`"),
    }
}

/// A call that would change something upstream: git's receive-pack, and
/// any method but `GET`/`HEAD` other than upload-pack (a fetch's `POST`).
/// An LFS batch's own answer is its [`LfsOp`], which policy reads.
pub fn is_write(m: &str, target: &str) -> bool {
    match git_service(m, target) {
        Some(s) => s == "git-receive-pack",
        None => !matches!(m, "GET" | "HEAD"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scoped {
    Never,
    Scope(String),
    /// No route of the claim: [`claim::OTHER_SCOPE`].
    Other,
}

impl Scoped {
    pub fn name(&self) -> &str {
        match self {
            Scoped::Never => "never",
            Scoped::Scope(s) => s,
            Scoped::Other => claim::OTHER_SCOPE,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matched {
    pub scoped: Scoped,
    /// `None` for `other`.
    pub route: Option<Route>,
    /// What the route's `{repo}` took.
    pub repo: Option<String>,
}

/// `never` first: a route is in one scope or `never` (`claim::parse`), but
/// two patterns may both match one path, and `never` must win; then a
/// route constraining the query over one that doesn't (`info/refs`'s
/// `?service=`). `Err`: a refused path.
pub fn scope_of(claim: &Pinned, m: &str, path: &str) -> Result<Matched, &'static str> {
    let first = |routes: &mut dyn Iterator<Item = &Route>| -> Result<Option<(Route, Option<String>)>, &'static str> {
        for r in routes {
            match match_route(r, m, path) {
                Match::No => {}
                Match::Yes(repo) => return Ok(Some((r.clone(), repo))),
                Match::Refused(why) => return Err(why),
            }
        }
        Ok(None)
    };
    if let Some((route, repo)) = first(&mut claim.never.iter())? {
        return Ok(Matched { scoped: Scoped::Never, route: Some(route), repo });
    }
    let constrained = |r: &Route| matches!(r, Route::Http { path, .. } if path.contains('?'));
    for pass in [true, false] {
        for (name, s) in &claim.scopes {
            if let Some((route, repo)) = first(&mut s.routes.iter().filter(|r| constrained(r) == pass))? {
                return Ok(Matched { scoped: Scoped::Scope(name.clone()), route: Some(route), repo });
            }
        }
    }
    Ok(Matched { scoped: Scoped::Other, route: None, repo: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sentry() -> Pinned {
        crate::credentials::home::tests::sentry().pinned
    }

    #[test]
    fn strict_paths() {
        for ok in ["/", "/api/0/", "/api/0/projects/a/b/?x=..&y=//", "/a.b/..c/c../%41", "/x?"] {
            assert_eq!(check_path(ok), Ok(()), "{ok}");
        }
        for bad in [
            "/api/0/../x",
            "/api/0/./x",
            "/..",
            "/.",
            "/api/0/%2e%2e/x",
            "/api/0/%2E./x",
            "/api/0/a%2eb/",
            "//api/0/",
            "/api//0/",
            "*",
        ] {
            assert!(check_path(bad).is_err(), "{bad}");
        }
    }

    fn yes(route: &str, path: &str) -> bool {
        matches!(matches(route, path), Match::Yes(_))
    }

    #[test]
    fn route_matching() {
        assert!(yes("/api/0/organizations/{org}/", "/api/0/organizations/acme/"));
        assert!(yes("/api/0/organizations/{org}/", "/api/0/organizations/acme/?cursor=1"));
        assert!(!yes("/api/0/organizations/{org}/", "/api/0/organizations/acme"), "trailing slash");
        assert!(!yes("/api/0/organizations/{org}/", "/api/0/organizations//"), "empty var");
        assert!(!yes("/api/0/organizations/{org}/", "/api/0/organizations/a/b/"));
        assert!(!yes("/api/0/", "/API/0/"), "case-sensitive");
        assert!(!yes("/api/0/", "/%61pi/0/"), "raw, not decoded");
        assert_eq!(matches("/api/{x}/", "/api/a%41b/"), Match::Yes(None), "no decoding without `{{repo}}`");
    }

    #[test]
    fn an_encoded_slash_outside_a_repos_path_is_refused() {
        for (route, path) in [
            ("/users/{user}", "/users/alice%2Fevents"),
            ("/users/{user}", "/users/alice%2freceived_events"),
            ("/gists/{gist_id}", "/gists/abc%2Fcomments"),
            ("/users/{user}", "/users/alice%5Cevents"),
            ("/users/{user}", "/users/alice%5cevents?x=1"),
            ("/orgs/{org}/{repo}/x", "/orgs/a%2Fb/o/r/x"),
        ] {
            assert!(matches!(matches(route, path), Match::Refused(_)), "{path}");
        }
        assert_eq!(matches("/users/{user}", "/users/alice"), Match::Yes(None));
        assert_eq!(matches("/users/{user}", "/users/a%2Fb/c"), Match::No, "another shape isn't this route's");
        assert_eq!(matches("/users/x", "/users/x?q=a%2Fb"), Match::Yes(None), "the query isn't a variable");
    }

    #[test]
    fn repo_takes_two_strict_segments() {
        let repo = |route: &str, path: &str| matches(route, path);
        let r = |s: &str| Match::Yes(Some(s.to_string()));
        assert_eq!(repo("/repos/{repo}/pulls", "/repos/Owner/Repo/pulls"), r("owner/repo"));
        assert_eq!(repo("/{repo}/info/refs", "/o/r.git/info/refs?service=x"), r("o/r"));
        assert_eq!(repo("/{repo}/info/refs", "/o/r.wiki.git/info/refs"), r("o/r"));
        assert_eq!(repo("/{repo}/info/refs", "/O/R/info/refs"), r("o/r"));
        assert_eq!(repo("/repos/{repo}", "/repos/o/r"), r("o/r"));
        assert_eq!(repo("/repos/{repo}", "/repos/o/r/"), Match::No, "trailing slash");
        assert_eq!(repo("/repos/{repo}", "/repos/o"), Match::No);
        assert_eq!(repo("/repos/{repo}/pulls", "/repos/o/r/x/pulls"), Match::No, "exactly two");
        for encoded in ["/repos/o%2Dx/r/pulls", "/repos/o/r%41/pulls", "/repos/o%2Fr/x/pulls", "/repos/o_x/r/pulls"] {
            assert_eq!(repo("/repos/{repo}/pulls", encoded), Match::No, "{encoded}");
        }
    }

    #[test]
    fn past_the_repo_slashes_decode_once() {
        let tags = "/repos/{repo}/git/ref/tags/{tag}";
        assert_eq!(matches(tags, "/repos/o/r/git/ref/tags%2Fv1"), Match::Yes(Some("o/r".into())));
        assert_eq!(matches(tags, "/repos/o/r/git/ref/tags%2fv1"), Match::Yes(Some("o/r".into())));
        assert_eq!(matches(tags, "/repos/o/r/git/ref/tags/v1"), Match::Yes(Some("o/r".into())));
        assert_eq!(matches(tags, "/repos/o/r/git/ref/tags%2Fv1%2Fx"), Match::No);
        let contents = "/repos/{repo}/contents/{path}";
        for bad in [
            "/repos/o/r/contents/tags%252Fv1",
            "/repos/o/r/contents/a%2F..%2Fb",
            "/repos/o/r/contents/..%2Fx",
            "/repos/o/r/contents/a%2F.%2Fb",
            "/repos/o/r/contents/a%2F%2Fb",
        ] {
            assert!(matches!(matches(contents, bad), Match::Refused(_)), "{bad}");
        }
        assert_eq!(matches(contents, "/repos/o/r/contents/a%25b"), Match::Yes(Some("o/r".into())), "a lone `%25`");
    }

    #[test]
    fn a_variables_segment() {
        let v = |route: &str, path: &str| var_value(route, path, "{org}");
        assert_eq!(v("/api/0/organizations/{org}/", "/api/0/organizations/AcMe/?x=1").as_deref(), Some("AcMe"));
        assert_eq!(v("/api/0/projects/{org}/{project}/", "/api/0/projects/a%62c/p/").as_deref(), Some("a%62c"), "raw");
        assert_eq!(v("/api/0/organizations/", "/api/0/organizations/"), None);
        assert_eq!(v("/x/{repo}/{org}/{y}", "/x/o/r/acme%2Fz").as_deref(), Some("acme"), "past `{{repo}}`, decoded");
        assert_eq!(v("/x/{org}/{repo}", "/x/acme/o/r").as_deref(), Some("acme"));
    }

    #[test]
    fn a_renamed_repo_takes_its_current_name_in_the_path() {
        let w = |route: &str, path: &str| with_repo(route, path, "New/Name");
        assert_eq!(w("/repos/{repo}/pulls", "/repos/o/r/pulls").as_deref(), Some("/repos/New/Name/pulls"));
        assert_eq!(
            w("/{repo}/info/refs?service=git-upload-pack", "/o/r.git/info/refs?service=git-upload-pack").as_deref(),
            Some("/New/Name.git/info/refs?service=git-upload-pack")
        );
        assert_eq!(w("/{repo}/git-upload-pack", "/O/R.wiki.git/git-upload-pack").as_deref(), Some("/New/Name.wiki.git/git-upload-pack"));
        assert_eq!(w("/repos/{repo}/contents/{path}", "/repos/o/r/contents/a%2Fb").as_deref(), Some("/repos/New/Name/contents/a%2Fb"));
        assert_eq!(w("/user", "/user"), None);
        assert_eq!(with_repo("/repos/{repo}", "/repos/o/r", "o/../x"), None);
    }

    #[test]
    fn query_constraints() {
        let push = "/{repo}/info/refs?service=git-receive-pack";
        assert!(yes(push, "/o/r.git/info/refs?service=git-receive-pack"));
        assert!(yes(push, "/o/r.git/info/refs?x=1&service=git-receive-pack&y"), "others ignored");
        assert!(!yes(push, "/o/r.git/info/refs?service=git-upload-pack"));
        assert!(!yes(push, "/o/r.git/info/refs"));
        assert!(!yes(push, "/o/r.git/info/refs?service=git-receive-pack&service=git-upload-pack"), "once");
        assert!(!yes(push, "/o/r.git/info/refs?service=git%2Dreceive-pack"), "raw");
        assert!(!yes(push, "/o/r.git/info/refs?Service=git-receive-pack"));
    }

    #[test]
    fn a_query_value_decodes_once_and_is_given_once() {
        let q = |t: &str| query_value(t, "q");
        assert_eq!(q("/search/code?q=repo:o/r+the&per_page=1"), Ok("repo:o/r the".into()));
        assert_eq!(q("/s?per_page=1&q=repo%3Ao%2Fr%20%2B%2541"), Ok("repo:o/r +%41".into()));
        assert_eq!(q("/s?%71=a"), Ok("a".into()));
        assert_eq!(q("/s?q"), Ok("".into()));
        assert_eq!(q("/s?qq=a&xq=b&q=c"), Ok("c".into()));
        for (t, why) in [
            ("/s", "no `q` query parameter"),
            ("/s?x=1", "no `q` query parameter"),
            ("/s?q=a&q=b", "more than one `q` query parameter"),
            ("/s?q=a&Q=b", "more than one `q` query parameter"),
            ("/s?q=a&%71=b", "more than one `q` query parameter"),
            ("/s?q[]=a", "a `q[…]` query parameter"),
            ("/s?q=a&q%5B0%5D=b", "a `q[…]` query parameter"),
            ("/s?q=%FF", "a `q` query parameter that isn't UTF-8"),
        ] {
            assert_eq!(q(t), Err(why.into()), "{t}");
        }
    }

    #[test]
    fn git_services_and_writes() {
        assert_eq!(git_service("GET", "/o/r.git/info/refs?service=git-upload-pack"), Some("git-upload-pack"));
        assert_eq!(git_service("GET", "/o/r/info/refs?service=git-receive-pack"), Some("git-receive-pack"));
        assert_eq!(git_service("GET", "/o/r/info/refs"), None);
        assert_eq!(git_service("POST", "/o/r.git/git-upload-pack"), Some("git-upload-pack"));
        assert_eq!(git_service("GET", "/o/r.git/git-upload-pack"), None);
        assert!(!is_write("POST", "/o/r.git/git-upload-pack"));
        assert!(is_write("POST", "/o/r.git/git-receive-pack"));
        assert!(is_write("GET", "/o/r.git/info/refs?service=git-receive-pack"));
        assert!(!is_write("GET", "/repos/o/r"));
        assert!(!is_write("HEAD", "/repos/o/r"));
        assert!(is_write("POST", "/repos/o/r/pulls"));
        assert!(is_write("POST", "/o/r/info/lfs/objects/batch"));
    }

    #[test]
    fn lfs_batches_and_their_operation() {
        assert!(lfs_batch("POST", "/o/r.git/info/lfs/objects/batch"));
        assert!(lfs_batch("POST", "/o/r/info/lfs/objects/batch?x=1"));
        assert!(!lfs_batch("GET", "/o/r.git/info/lfs/objects/batch"));
        assert!(!lfs_batch("POST", "/o/r.git/info/lfs/objects/batch/"));
        assert!(!lfs_batch("POST", "/o/r.git/info/lfs/locks/verify"));

        let op = |b: &str| lfs_operation(b.as_bytes());
        assert_eq!(op(r#"{"operation":"download","objects":[{"oid":"a","size":1}]}"#), Ok(LfsOp::Download));
        assert_eq!(op(r#"{"transfers":["basic"],"operation":"upload","ref":{"name":"refs/heads/x"}}"#), Ok(LfsOp::Upload));
        for bad in [
            r#"{"operation":"download","operation":"upload"}"#,
            r#"{"operation":"Download"}"#,
            r#"{"operation":"verify"}"#,
            r#"{"operation":1}"#,
            r#"{"objects":[]}"#,
            r#"["operation"]"#,
            r#"{"operation":"download"} x"#,
            "",
        ] {
            assert!(op(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn scopes_never_and_other() {
        let c = sentry();
        let scope = |m: &str, p: &str| scope_of(&c, m, p).unwrap().scoped;
        assert_eq!(scope("GET", "/api/0/"), Scoped::Scope("org.read".into()));
        assert_eq!(scope("GET", "/api/0/organizations/acme/chunk-upload/"), Scoped::Scope("uploads".into()));
        assert_eq!(scope("POST", "/api/0/projects/a/b/keys/"), Scoped::Never);
        assert_eq!(scope("POST", "/api/0/"), Scoped::Other);
        assert_eq!(scope("get", "/api/0/"), Scoped::Other, "methods are case-sensitive");
        assert_eq!(scope("TRACE", "/api/0/"), Scoped::Other);
        assert_eq!(Scoped::Other.name(), "other");
    }

    #[test]
    fn github_scopes_by_service_and_repo() {
        let mut c = crate::credentials::home::tests::github().pinned;
        let m = |c: &Pinned, m: &str, p: &str| scope_of(c, m, p).unwrap();
        let fetch = m(&c, "GET", "/o/r.git/info/refs?service=git-upload-pack");
        assert_eq!((fetch.scoped, fetch.repo.as_deref()), (Scoped::Scope("repo.read".into()), Some("o/r")));
        assert_eq!(m(&c, "GET", "/o/r.git/info/refs?service=git-receive-pack").scoped, Scoped::Scope("git.push".into()));
        assert_eq!(m(&c, "GET", "/o/r.git/info/refs").scoped, Scoped::Other);
        assert_eq!(m(&c, "POST", "/o/r.git/git-receive-pack").scoped, Scoped::Scope("git.push".into()));
        assert_eq!(m(&c, "POST", "/repos/o/r/keys").scoped, Scoped::Never);
        let user = m(&c, "GET", "/user");
        assert_eq!((user.scoped, user.repo), (Scoped::Scope("user.read".into()), None));
        assert!(scope_of(&c, "GET", "/repos/o/r/contents/a%2F..%2Fb").is_err());

        // A constrained route wins over an unconstrained one in another scope.
        c.scopes.get_mut("user.read").unwrap().routes.push(Route::parse("GET /{repo}/info/refs").unwrap());
        assert_eq!(m(&c, "GET", "/o/r/info/refs?service=git-receive-pack").scoped, Scoped::Scope("git.push".into()));
        assert_eq!(m(&c, "GET", "/o/r/info/refs?service=x").scoped, Scoped::Scope("user.read".into()));
    }
}
