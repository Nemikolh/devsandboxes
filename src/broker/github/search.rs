//! How a search goes under the repo fence
//! (docs/architecture/credentials/broker.md, *REST lists* and *GraphQL*):
//! a search's counts (`total_count`, `issueCount`, …) and `Link` pages
//! count every match, the items the fence removes included, so one goes
//! with the credential only when every match is the fence's or public:
//! scoped to the fence, made public-only (`is:public` appended: of
//! conflicting visibility qualifiers GitHub reads the last), or a code
//! search (no `is:public` there) naming public repositories only.
//!
//! GitHub ORs repeated `repo:` qualifiers, and `repo:` with `org:` or
//! `user:`, and its issue search takes boolean operators and parentheses,
//! so `repo:fence/x OR is:private` would escape a check that a fence repo
//! is named, and `x OR y is:public` one that `is:public` holds for every
//! match. Whatever could widen the scope isn't scoped; whatever GitHub
//! might read otherwise than [`tokens`] does goes without the credential.

use std::collections::BTreeSet;

use crate::credentials::fence;

const WIDENING: &[&str] = &["org", "user", "owner", "enterprise"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Search {
    Scoped,
    Public { q: String },
    Code { repos: Vec<String> },
    Anonymous,
}

#[derive(Debug, PartialEq, Eq)]
enum Token<'a> {
    Text(&'a str),
    Qualifier { key: &'a str, value: &'a str },
}

pub fn scoped(q: &str, names: &BTreeSet<String>) -> bool {
    decide(false, q, names) == Search::Scoped
}

pub fn decide(code: bool, q: &str, names: &BTreeSet<String>) -> Search {
    let Some(tokens) = tokens(q) else { return Search::Anonymous };
    let mut repos = 0;
    let mut outside = BTreeSet::new();
    let mut widened = false;
    let mut visibility = false;
    for t in tokens {
        match t {
            Token::Text(t) if ["or", "and", "not"].iter().any(|o| t.eq_ignore_ascii_case(o)) => return Search::Anonymous,
            Token::Text(_) => {}
            Token::Qualifier { key, .. } if key != "repo" && key.eq_ignore_ascii_case("repo") => return Search::Anonymous,
            Token::Qualifier { key: "repo", value } => {
                let named = value.split_once('/').and_then(|(o, r)| fence::normalize(o, r));
                match named {
                    Some(n) if n == value.to_ascii_lowercase() => {
                        repos += 1;
                        if !names.contains(&n) {
                            outside.insert(n);
                        }
                    }
                    _ => return Search::Anonymous,
                }
            }
            Token::Qualifier { key, .. } if key.starts_with('-') => return Search::Anonymous,
            Token::Qualifier { key, value } if key.eq_ignore_ascii_case("is") => {
                visibility |= ["private", "internal"].iter().any(|v| value.eq_ignore_ascii_case(v));
            }
            Token::Qualifier { key, .. } if key.eq_ignore_ascii_case("visibility") => visibility = true,
            Token::Qualifier { key, .. } if WIDENING.iter().any(|w| key.eq_ignore_ascii_case(w)) => widened = true,
            Token::Qualifier { .. } => {}
        }
    }
    if repos > 0 && outside.is_empty() && !widened {
        Search::Scoped
    } else if code && repos > 0 && !widened {
        Search::Code { repos: outside.into_iter().collect() }
    } else if code || visibility {
        Search::Anonymous
    } else {
        Search::Public { q: format!("{q} is:public") }
    }
}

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
