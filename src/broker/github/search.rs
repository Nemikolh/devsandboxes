//! Whether a search is scoped to the repo fence
//! (docs/architecture/credentials/broker.md, *REST lists* and *GraphQL*):
//! only a scoped one goes with the credential, as a search's counts
//! (`total_count`, `issueCount`, …) and `Link` pages count every match,
//! the items the fence removes included.
//!
//! GitHub ORs repeated `repo:` qualifiers, and `repo:` with `org:` or
//! `user:`, and its issue search takes boolean operators and parentheses,
//! so `repo:fence/x OR is:private` would escape a check that a fence repo
//! is named. Whatever could widen the scope, or that GitHub might read
//! otherwise than [`tokens`] does, is unscoped.

use std::collections::BTreeSet;

use crate::credentials::fence;

/// Qualifiers that add repositories to a search's scope.
const WIDENING: &[&str] = &["org", "user", "owner", "enterprise"];

#[derive(Debug, PartialEq, Eq)]
enum Token<'a> {
    Text(&'a str),
    /// A quoted value without its quotes.
    Qualifier { key: &'a str, value: &'a str },
}

/// `q` (URL-decoded) holds at least one `repo:` qualifier (its key
/// lowercase), each naming one of `names` (normalized fence entries), and
/// no `OR`, `AND`, `NOT` (any case), parenthesis, negated qualifier or
/// [`WIDENING`] one (any case).
pub fn scoped(q: &str, names: &BTreeSet<String>) -> bool {
    let Some(tokens) = tokens(q) else { return false };
    let mut repos = 0;
    for t in tokens {
        match t {
            Token::Text(t) if ["or", "and", "not"].iter().any(|o| t.eq_ignore_ascii_case(o)) => return false,
            Token::Text(_) => {}
            // Were GitHub's keys case-sensitive, `REPO:` would be text.
            Token::Qualifier { key, .. } if key != "repo" && key.eq_ignore_ascii_case("repo") => return false,
            Token::Qualifier { key: "repo", value } => {
                let named = value.split_once('/').and_then(|(o, r)| fence::normalize(o, r));
                // `normalize` drops a `.git` GitHub's search wouldn't.
                match named {
                    Some(n) if n == value.to_ascii_lowercase() && names.contains(&n) => repos += 1,
                    _ => return false,
                }
            }
            Token::Qualifier { key, .. } if key.starts_with('-') || WIDENING.iter().any(|w| key.eq_ignore_ascii_case(w)) => {
                return false;
            }
            Token::Qualifier { .. } => {}
        }
    }
    repos > 0
}

/// `q` split GitHub-style: on spaces, a double-quoted run one token. `None`
/// for anything GitHub might split or join otherwise: a backslash, any
/// other whitespace or control character, a parenthesis outside quotes, an
/// unterminated quote, a quote anywhere but around a whole token or a
/// qualifier's whole value, a qualifier key that isn't ASCII letters,
/// digits, `_` and `-`. A qualifier GitHub reads as text might leave a
/// search unscoped, so none is guessed at.
fn tokens(q: &str) -> Option<Vec<Token<'_>>> {
    let mut raw = Vec::new();
    let mut start = None;
    let mut quoted = false;
    for (i, c) in q.char_indices() {
        if c == '\\' || c.is_control() || (c.is_whitespace() && c != ' ') {
            return None;
        }
        match c {
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' | ')' => return None,
            ' ' => {
                raw.extend(start.take().map(|s| &q[s..i]));
                continue;
            }
            _ => {}
        }
        start.get_or_insert(i);
    }
    if quoted {
        return None;
    }
    raw.extend(start.map(|s| &q[s..]));
    raw.into_iter().map(token).collect()
}

fn token(t: &str) -> Option<Token<'_>> {
    let whole = |s: &'_ str| s.len() >= 2 && s.starts_with('"') && s.ends_with('"') && s.matches('"').count() == 2;
    if t.starts_with('"') {
        return whole(t).then_some(Token::Text(t));
    }
    let Some((key, value)) = t.split_once(':') else {
        return (!t.contains('"')).then_some(Token::Text(t));
    };
    let key_ok = !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    let value = match value.contains('"') {
        true if whole(value) => &value[1..value.len() - 1],
        true => return None,
        false => value,
    };
    key_ok.then_some(Token::Qualifier { key, value })
}

#[cfg(test)]
mod tests;
