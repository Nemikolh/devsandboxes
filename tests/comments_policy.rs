//! Comments stay at the boundaries (docs/architecture/decisions.md,
//! _Comments only at boundaries_), checked over every file git tracks or
//! would track: no plain comment in Rust; `///` only on boundary items;
//! module headers within [`MAX_HEADER`] lines; and every exception (a
//! longer header, a doc on another item, any other comment in a script,
//! stylesheet, manifest or workflow) counted per file in [`BASELINE`],
//! which the counts must match: a growth is a reviewed edit of it, a
//! removal lowers it. This file's fixtures are comments in strings, so it
//! is skipped.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const MAX_HEADER: usize = 20;
const BASELINE: &str = "tests/comments_baseline.txt";
const DTS: &str = "npm/devsandboxes/index.d.ts";

#[derive(Debug, Default, PartialEq)]
struct Counts {
    header: usize,
    doc: usize,
    comment: usize,
    plain: Vec<usize>,
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn files(root: &Path) -> Vec<String> {
    let out = Command::new("git")
        .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard"])
        .current_dir(root)
        .output()
        .expect("git ls-files");
    assert!(out.status.success(), "git ls-files: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout)
        .unwrap()
        .split('\0')
        .filter(|p| !p.is_empty() && root.join(p).is_file())
        .map(str::to_string)
        .collect()
}

fn skipped(path: &str) -> bool {
    path.starts_with("tests/fixtures/") || path == "tests/comments_policy.rs" || path.ends_with("pnpm-lock.yaml")
}

#[derive(Clone, Copy)]
enum Syntax {
    Rust,
    Slash,
    Hash,
}

fn syntax(path: &str) -> Option<Syntax> {
    match Path::new(path).extension()?.to_str()? {
        "rs" => Some(Syntax::Rust),
        "ts" | "tsx" | "js" | "mjs" | "cjs" | "css" | "astro" | "html" => Some(Syntax::Slash),
        "sh" | "toml" | "yml" | "yaml" | "py" => Some(Syntax::Hash),
        _ => None,
    }
}

fn directive(text: &str) -> bool {
    let t = text.trim_start_matches(['/', '*', '!']).trim_start();
    ["@ts-", "eslint-", "biome-ignore", "prettier-ignore", "shellcheck", "<reference"]
        .iter()
        .any(|d| t.starts_with(d))
}

fn ident(s: &str) -> &str {
    let end = s.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(s.len());
    &s[..end]
}

fn dts_names(dts: &str) -> BTreeSet<String> {
    dts.lines()
        .filter_map(|l| {
            let t = l.trim_start();
            let t = t.strip_prefix("export ").unwrap_or(t);
            let t = t.strip_prefix("declare ").unwrap_or(t);
            let rest = t.strip_prefix("interface ").or_else(|| t.strip_prefix("type "))?;
            Some(ident(rest).to_string()).filter(|n| !n.is_empty())
        })
        .collect()
}

fn item_name(line: &str) -> Option<&str> {
    let mut t = line.trim_start();
    if let Some(rest) = t.strip_prefix("pub") {
        t = rest.trim_start();
        if t.starts_with('(') {
            t = t[t.find(')')? + 1..].trim_start();
        }
    }
    let rest = t.strip_prefix("struct ").or_else(|| t.strip_prefix("enum "))?;
    Some(ident(rest.trim_start()))
}

fn clap_derive(attrs: &str) -> bool {
    attrs.contains("derive(")
        && attrs
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| matches!(w, "Parser" | "Args" | "Subcommand" | "ValueEnum"))
}

fn nesting(line: &str, open: char, close: char) -> i32 {
    let chars: Vec<char> = line.chars().collect();
    let (mut n, mut i) = (0, 0);
    while i < chars.len() {
        match chars[i] {
            '"' => {
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    i += if chars[i] == '\\' { 2 } else { 1 };
                }
            }
            '\'' if chars.get(i + 1) == Some(&'\\') => {
                i += 2;
                while i < chars.len() && chars[i] != '\'' {
                    i += 1;
                }
            }
            '\'' if chars.get(i + 2) == Some(&'\'') => i += 2,
            '/' if chars.get(i + 1) == Some(&'/') => break,
            c if c == open => n += 1,
            c if c == close => n -= 1,
            _ => {}
        }
        i += 1;
    }
    n
}

fn scan_rust(text: &str, wire: &BTreeSet<String>, all_boundary: bool) -> Counts {
    let mut c = Counts::default();
    let (mut docs, mut attrs, mut attr_open) = (0, String::new(), 0);
    let mut boundary: Option<i32> = None;
    for (i, line) in text.lines().enumerate() {
        let t = line.trim_start();
        if t.starts_with("//!") {
            c.header += 1;
        } else if t.starts_with("///") && !t.starts_with("////") {
            docs += 1;
        } else if t.starts_with("//") || t.starts_with("/*") {
            c.plain.push(i + 1);
        } else if attr_open > 0 || t.starts_with("#[") {
            attrs.push_str(t);
            attr_open += nesting(t, '[', ']');
        } else if !t.is_empty() {
            let opens = boundary.is_none()
                && item_name(t).is_some_and(|name| wire.contains(name) || clap_derive(&attrs));
            if !(all_boundary || opens || boundary.is_some()) {
                c.doc += docs;
            }
            docs = 0;
            attrs.clear();
            if opens {
                boundary = Some(0);
            }
            if let Some(depth) = boundary.as_mut() {
                *depth += nesting(t, '{', '}');
                if *depth <= 0 && (t.contains('}') || t.ends_with(';')) {
                    boundary = None;
                }
            }
        }
    }
    c
}

fn scan_other(text: &str, syntax: Syntax) -> Counts {
    let mut c = Counts::default();
    let blocks: &[(&str, &str)] = match syntax {
        Syntax::Slash => &[("/*", "*/"), ("{/*", "*/"), ("<!--", "-->")],
        _ => &[],
    };
    let line_marker = if matches!(syntax, Syntax::Hash) { "#" } else { "//" };
    let (mut close, mut template, mut code) = (None::<&str>, false, false);
    for (i, line) in text.lines().enumerate() {
        let t = line.trim();
        let comment = if let Some(end) = close {
            if t.contains(end) {
                close = None;
            }
            Some(t)
        } else if template {
            None
        } else if i == 0 && t.starts_with("#!") {
            continue;
        } else if let Some(rest) = t.strip_prefix(line_marker) {
            Some(rest)
        } else if let Some((open, end)) = blocks.iter().find(|(open, _)| t.starts_with(open)) {
            if !t[open.len()..].contains(end) {
                close = Some(end);
            }
            Some(&t[open.len()..])
        } else {
            None
        };
        match comment {
            Some(rest) if directive(rest) => {}
            Some(_) if code => c.comment += 1,
            Some(_) => c.header += 1,
            None => {
                if !t.is_empty() && !(t == "---" && !code) {
                    code = true;
                }
                if matches!(syntax, Syntax::Slash) && (t.matches('`').count() - t.matches("\\`").count()) % 2 == 1 {
                    template = !template;
                }
            }
        }
    }
    c
}

fn normalize(path: &Path) -> String {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out.display().to_string()
}

fn helper_shared(root: &Path, files: &[String]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for f in files.iter().filter(|f| f.starts_with("devsbd/") && f.ends_with(".rs")) {
        let text = fs::read_to_string(root.join(f)).unwrap();
        for line in text.lines() {
            if let Some(rest) = line.trim_start().strip_prefix("#[path = \"")
                && let Some((rel, _)) = rest.split_once('"')
            {
                out.insert(normalize(&Path::new(f).parent().unwrap().join(rel)));
            }
        }
    }
    out
}

fn counts(root: &Path) -> (BTreeMap<(String, String), usize>, Vec<String>) {
    let files = files(root);
    let wire = dts_names(&fs::read_to_string(root.join(DTS)).unwrap());
    let shared = helper_shared(root, &files);
    let (mut out, mut plain) = (BTreeMap::new(), Vec::new());
    for f in &files {
        let Some(syntax) = syntax(f).filter(|_| !skipped(f)) else { continue };
        let Ok(text) = fs::read_to_string(root.join(f)) else { continue };
        let mut c = match syntax {
            Syntax::Rust => {
                scan_rust(&text, &wire, f == "src/config.rs" || f.starts_with("test-utils/") || shared.contains(f))
            }
            other => scan_other(&text, other),
        };
        if f == DTS {
            c.comment = 0;
        }
        plain.extend(c.plain.iter().map(|n| format!("{f}:{n}")));
        for (kind, n) in [("header", c.header), ("doc", c.doc), ("comment", c.comment)] {
            if n > 0 && (kind != "header" || n > MAX_HEADER) {
                out.insert((f.clone(), kind.to_string()), n);
            }
        }
    }
    (out, plain)
}

fn baseline(text: &str) -> BTreeMap<(String, String), usize> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let mut parts = l.split_whitespace();
            let (Some(path), Some(kind), Some(n), None) = (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                panic!("{BASELINE}: not `<path> <kind> <count>`: {l}")
            };
            ((path.to_string(), kind.to_string()), n.parse().unwrap())
        })
        .collect()
}

#[test]
fn no_plain_comments_in_rust() {
    let (_, plain) = counts(&root());
    assert!(
        plain.is_empty(),
        "plain comments in Rust: move what they say into a test, a name, the module header, \
         the area's architecture doc or decisions.md:\n{}",
        plain.join("\n")
    );
}

#[test]
fn comments_match_the_baseline() {
    let root = root();
    let (actual, _) = counts(&root);
    let expected = baseline(&fs::read_to_string(root.join(BASELINE)).unwrap());
    let keys: BTreeSet<_> = actual.keys().chain(expected.keys()).collect();
    let (mut grew, mut shrank) = (Vec::new(), Vec::new());
    for key @ (path, kind) in keys {
        let (now, was) = (actual.get(key).copied().unwrap_or(0), expected.get(key).copied().unwrap_or(0));
        let line = format!("  {path} {kind} {now} (baseline {was})");
        if now > was {
            grew.push(line);
        } else if now < was {
            shrank.push(line);
        }
    }
    assert!(
        grew.is_empty(),
        "comments past {BASELINE} (headers over {MAX_HEADER} lines, `///` off boundary items, \
         comments outside a file's header): cut them, or raise the line only if the user agrees \
         they belong:\n{}",
        grew.join("\n")
    );
    assert!(shrank.is_empty(), "{BASELINE} is stale, lower these lines (0: delete it):\n{}", shrank.join("\n"));
}

#[test]
fn rust_docs_count_off_boundary_items() {
    let wire = BTreeSet::from(["Row".to_string()]);
    let text = "//! Header.\n\
                //! Two.\n\
                /// Wire.\n\
                #[derive(Serialize)]\n\
                pub struct Row {\n\
                    /// Field.\n\
                    pub a: Inner,\n\
                }\n\
                /// Help.\n\
                #[derive(Debug, clap::Args)]\n\
                pub(crate) struct Flags { /// Flag.\n\
                    b: bool,\n\
                }\n\
                /// Internal.\n\
                fn f() { let s = \"{\"; }\n\
                    // plain\n";
    let c = scan_rust(text, &wire, false);
    assert_eq!(c, Counts { header: 2, doc: 1, comment: 0, plain: vec![16] });
    assert_eq!(scan_rust(text, &wire, true).doc, 0);
}

#[test]
fn other_comments_split_header_from_body_and_skip_strings() {
    let ts = "// Header one.\n\
              /// <reference types=\"vite/client\" />\n\
              \n\
              /* Header two. */\n\
              const a = `\n\
              // in a template\n\
              `;\n\
              /** Doc.\n\
               * more */\n\
              // @ts-expect-error\n\
              x; // trailing is code\n";
    assert_eq!(scan_other(ts, Syntax::Slash), Counts { header: 2, doc: 0, comment: 2, plain: vec![] });
    let astro = "---\n// Header.\nimport A from 'a';\n---\n<!-- body -->\n<p>{/* also */}</p>\n";
    assert_eq!(scan_other(astro, Syntax::Slash), Counts { header: 1, doc: 0, comment: 1, plain: vec![] });
    let sh = "#!/bin/sh\n# Header.\n# shellcheck disable=SC2034\nset -e\n# body\necho '#no'\n";
    assert_eq!(scan_other(sh, Syntax::Hash), Counts { header: 1, doc: 0, comment: 1, plain: vec![] });
}

#[test]
fn dts_names_and_items_parse() {
    let names = dts_names("export interface A {\n}\nexport type B = 1;\ndeclare interface C<T> {}\n");
    assert_eq!(names, BTreeSet::from(["A".into(), "B".into(), "C".into()]));
    assert_eq!(item_name("pub(in crate::x) enum E {"), Some("E"));
    assert_eq!(item_name("fn struct_like() {"), None);
}
