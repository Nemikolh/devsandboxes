//! `devsandbox guard ls|keep|dismiss`: what the git guard set aside, and the
//! user's answer to one item (`git_guard::keep`): kept as theirs, put back,
//! or left set aside. Local only. After a command on a terminal ([`asks`])
//! that succeeded, [`ask_noted`] asks the same about each unanswered item of
//! the noted checkouts (`git_guard::noted`: those its guard passes covered,
//! and for a verb sent to the daemon those of its local instance, whether or
//! not a pass ran), oldest first; a cancel leaves the rest unanswered for
//! the next command. After a failed one, whose tells left out the commands
//! since a question was to follow, [`tell_noted`] names them instead.
//! Everything shown is sandbox-written text made one safe line
//! (`git_guard::one_line`), and keeping takes the arrows and Enter, with
//! what was typed ahead during the command discarded first: no key typed
//! before the question shows can keep a change.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Serialize;

use super::Envelope;
use crate::ask::{Answer, Choice, Node};
use crate::git_guard::keep::{self, Kept, Listed};
use crate::style::{Role, Style};

#[derive(Debug, PartialEq, Serialize)]
struct Listing {
    items: Vec<Item>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Item {
    id: String,
    instance: String,
    checkout: String,
    path: String,
    time: String,
    findings: Vec<String>,
    put_back: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    kept: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    removed: Option<String>,
    answer: &'static str,
}

impl Item {
    fn of(listed: &Listed) -> Item {
        let m = &listed.manifest;
        Item {
            id: m.id.clone(),
            instance: m.instance.clone(),
            checkout: m.checkout.display().to_string(),
            path: m.path.display().to_string(),
            time: m.time.clone(),
            findings: m.findings.iter().map(ToString::to_string).collect(),
            put_back: m.put_back.clone(),
            kept: listed.kept().map(|p| p.display().to_string()),
            removed: m.removed.clone(),
            answer: match m.answer {
                None => "pending",
                Some(crate::git_guard::Answer::Kept) => "kept",
                Some(crate::git_guard::Answer::Dismissed) => "dismissed",
            },
        }
    }
}

pub fn ls(json: bool) -> Result<()> {
    let (listed, warnings) = keep::list()?;
    for warning in warnings {
        crate::warning!("{warning}");
    }
    let items: Vec<Item> = listed.iter().map(Item::of).collect();
    if json {
        println!("{}", serde_json::to_string_pretty(&Envelope::new(Listing { items })).context("serialize guard ls")?);
    } else {
        print!("{}", render(crate::style::Style::stdout(), &items));
    }
    Ok(())
}

fn render(style: Style, items: &[Item]) -> String {
    if items.is_empty() {
        return format!("{}\n", style.dim("the git guard has set nothing aside"));
    }
    let mut out = String::new();
    for item in items {
        let id = style.dim(&item.id);
        let time = style.dim(&item.time);
        let instance = style.paint(Role::Name, &item.instance);
        out.push_str(&format!("{id}  {time}  instance `{instance}`  {}\n", one_line(&item.path)));
        for finding in &item.findings {
            out.push_str(&format!("    {}\n", one_line(finding)));
        }
        out.push_str(&format!("    {} {}\n", style.dim("put back:"), one_line(&item.put_back)));
        match (&item.kept, &item.removed) {
            (Some(kept), _) => out.push_str(&format!("    {} {}\n", style.dim("kept in:"), style.ok(&one_line(kept)))),
            (None, Some(why)) => out.push_str(&format!("    {} {}\n", style.dim("removed:"), style.warn(&one_line(why)))),
            (None, None) => {}
        }
        let answer = match item.answer {
            "kept" => style.ok("kept: you made this change"),
            "dismissed" => style.dim("left set aside"),
            _ => style.warn("none yet"),
        };
        out.push_str(&format!("    {} {answer}\n", style.dim("answer:")));
    }
    out
}

pub fn keep(id: &str) -> Result<()> {
    let kept = keep::keep(id).map_err(|e| anyhow::anyhow!(one_line(&format!("{e:#}"))))?;
    println!("{}", Style::stdout().ok(&one_line(&kept_line(&kept))));
    warn_inbox(kept.inbox);
    Ok(())
}

pub fn dismiss(id: &str) -> Result<()> {
    let d = keep::dismiss(id)?;
    println!("{}", Style::stdout().ok(&one_line(&dismissed_line(&d.manifest))));
    warn_inbox(d.inbox);
    Ok(())
}

fn warn_inbox(warning: Option<String>) {
    if let Some(warning) = warning {
        crate::warning!("{warning}");
    }
}

pub(crate) fn dismissed_line(m: &crate::git_guard::Manifest) -> String {
    format!("left `{}` as devsandbox put it back ({}); it won't ask about it again", m.path.display(), m.id)
}

pub(crate) fn asks(stdin_tty: bool, stderr_tty: bool, json: bool, in_process: bool) -> bool {
    stdin_tty && stderr_tty && !json && !in_process
}

fn noted_pending() -> Vec<Listed> {
    let checkouts = crate::git_guard::noted();
    if checkouts.is_empty() {
        return Vec::new();
    }
    match keep::list() {
        Ok((listed, _)) => pending(listed, &checkouts),
        Err(e) => {
            crate::warning!("cannot list what devsandbox set aside: {}", one_line(&format!("{e:#}")));
            Vec::new()
        }
    }
}

pub fn ask_noted() {
    let style = Style::stderr();
    let items = noted_pending();
    if !items.is_empty() {
        discard_typed_ahead();
    }
    for item in items {
        let id = &item.manifest.id;
        let answer = crate::ask::review(fold(&item), QUESTION, &choices(), DEFAULT);
        match answer.map(action) {
            Ok(Action::Keep) => match keep::keep(id) {
                Ok(kept) => {
                    eprintln!("{}", style.ok(&one_line(&kept_line(&kept))));
                    warn_inbox(kept.inbox);
                }
                Err(e) => crate::warning!("{}; it stays set aside, and the next command asks again", one_line(&format!("{e:#}"))),
            },
            Ok(Action::Dismiss) => match keep::dismiss(id) {
                Ok(d) => {
                    eprintln!("{}", style.dim(&one_line(&dismissed_line(&d.manifest))));
                    warn_inbox(d.inbox);
                }
                Err(e) => crate::warning!("{}", one_line(&format!("{e:#}"))),
            },
            Ok(Action::Stop) => return,
            Err(e) => {
                crate::warning!("{e:#}");
                return;
            }
        }
    }
}

#[cfg(unix)]
fn discard_typed_ahead() {
    unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) };
}

#[cfg(not(unix))]
fn discard_typed_ahead() {}

pub fn tell_noted() {
    for item in noted_pending() {
        crate::warning!("{}", hint_line(&item.manifest));
    }
}

fn hint_line(m: &crate::git_guard::Manifest) -> String {
    one_line(&format!(
        "`{}` is still set aside ({}): if you made that change, `devsandbox guard keep {}` keeps it; \
         `devsandbox guard dismiss {}` leaves it set aside",
        m.path.display(),
        m.id,
        m.id,
        m.id
    ))
}

const QUESTION: &str = "Did you make this change?";
const DEFAULT: usize = 1;

fn choices() -> [Choice; 2] {
    [Choice::new("Keep it: I made this change"), Choice::new("Leave it set aside").hotkey('l')]
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Keep,
    Dismiss,
    Stop,
}

fn action(answer: Answer) -> Action {
    match answer {
        Answer::Picked(0) => Action::Keep,
        Answer::Picked(_) => Action::Dismiss,
        Answer::Cancelled => Action::Stop,
    }
}

fn one_line(text: &str) -> String {
    crate::git_guard::one_line(text)
}

fn pending(listed: Vec<Listed>, checkouts: &[PathBuf]) -> Vec<Listed> {
    let mut out: Vec<Listed> =
        listed.into_iter().filter(|l| l.manifest.answer.is_none() && checkouts.contains(&l.manifest.checkout)).collect();
    out.sort_by(|a, b| (&a.manifest.time, &a.manifest.id).cmp(&(&b.manifest.time, &b.manifest.id)));
    out
}

fn fold(listed: &Listed) -> Vec<Node> {
    let m = &listed.manifest;
    let findings = m.findings.iter().map(|f| Node::new(one_line(&f.to_string())).role(Role::Warn));
    let mut did = vec![Node::new(one_line(&format!("put back {}", m.put_back)))];
    did.push(Node::new(one_line(&match (&m.removed, listed.kept()) {
        (Some(why), _) => format!("removed the change: {why}"),
        (None, Some(kept)) => format!("kept the change in {}", kept.display()),
        (None, None) => "moved it into the sandbox's own git config: its hooks run in the sandbox, not in your host git".to_string(),
    })));
    vec![
        Node::new(one_line(&format!("a sandbox changed {}", m.path.display())))
            .role(Role::Name)
            .hint(one_line(&format!("instance `{}`, {}", m.instance, m.time))),
        Node::new("what changed, which your own git reads").children(findings).opened(),
        Node::new("what devsandbox did").children(did).opened(),
    ]
}

pub(crate) fn kept_line(kept: &Kept) -> String {
    let m = &kept.manifest;
    let list = |flags: &[crate::git_guard::Flag]| flags.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ");
    let mut out = match (&m.removed, kept.restored, &kept.by_hand) {
        (_, true, _) => format!("put `{}` back ({})", m.path.display(), m.id),
        (_, false, Some(item)) => format!(
            "not putting {} back: {} is a directory or too big to check, so the git guard can't vouch for what it holds; \
             move it to `{}` by hand if you want it",
            m.id,
            item.display(),
            m.path.display()
        ),
        (Some(why), false, None) => format!("nothing of {} to put back at `{}` (removed: {why})", m.id, m.path.display()),
        (None, false, None) => format!("nothing of {} to put back at `{}`", m.id, m.path.display()),
    };
    if !kept.held.is_empty() {
        out.push_str(&format!("; the git guard now holds as yours: {}", list(&kept.held)));
    }
    if !kept.unheld.is_empty() {
        out.push_str(&format!("; it holds nothing for: {} (found again at the next check)", list(&kept.unheld)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item_answered(kept: Option<&str>, removed: Option<&str>, answer: &'static str) -> Item {
        Item { answer, ..item(kept, removed) }
    }

    fn item(kept: Option<&str>, removed: Option<&str>) -> Item {
        Item {
            id: "G-1".into(),
            instance: "web".into(),
            checkout: "/r/.git".into(),
            path: "/r/.git/config".into(),
            time: "1970-01-01T00:00:03Z".into(),
            findings: vec!["core.fsmonitor = x".into(), "alias.y = z".into()],
            put_back: "its last good copy".into(),
            kept: kept.map(Into::into),
            removed: removed.map(Into::into),
            answer: "pending",
        }
    }

    #[test]
    fn ls_renders_every_finding_and_where_the_item_is() {
        let plain = crate::style::Style::plain();
        assert_eq!(render(plain, &[]), "the git guard has set nothing aside\n");
        let got = render(plain, &[item(Some("/d/G-1/item"), None), item(None, Some("bigger than 8 MiB"))]);
        let one = "G-1  1970-01-01T00:00:03Z  instance `web`  /r/.git/config\n    core.fsmonitor = x\n    alias.y = z\n    put back: its last good copy\n";
        let pending = "    answer: none yet\n";
        assert_eq!(got, format!("{one}    kept in: /d/G-1/item\n{pending}{one}    removed: bigger than 8 MiB\n{pending}"));
        let json = serde_json::to_value(item(None, None)).unwrap();
        assert!(json.get("kept").is_none() && json["findings"][1] == "alias.y = z", "{json}");
        assert_eq!(json["answer"], "pending");
    }

    #[test]
    fn ls_shows_sandbox_written_text_as_one_line_with_no_escape() {
        let item = Item {
            path: "/r/.git/hooks/x\x1b]0;pwned\x07\x1b[6n\ny".into(),
            findings: vec!["hook `\x1b[2J\u{9b}6n`".into()],
            put_back: "nothing: \x1b[31mred".into(),
            ..item(None, Some("gone\x1b[1A"))
        };
        let got = render(crate::style::Style::plain(), &[item]);
        assert!(!got.chars().any(|c| c.is_control() && c != '\n'), "{got:?}");
        assert_eq!(got.lines().count(), 5, "{got}");
        assert!(got.contains("/r/.git/hooks/x]0;pwned[6n y\n    hook `[2J6n`\n"), "{got}");
    }

    #[test]
    fn ls_shows_each_answer() {
        let plain = crate::style::Style::plain();
        let got = render(plain, &[item_answered(None, None, "kept"), item_answered(None, None, "dismissed")]);
        let lines: Vec<&str> = got.lines().filter(|l| l.contains("answer:")).collect();
        assert_eq!(lines, ["    answer: kept: you made this change", "    answer: left set aside"]);
        let m = |answer: Option<crate::git_guard::Answer>| {
            let mut m = manifest("G-1", "t", "/r/.git");
            m.answer = answer;
            Item::of(&Listed { dir: "/d/G-1".into(), manifest: m }).answer
        };
        assert_eq!(m(None), "pending");
        assert_eq!(m(Some(crate::git_guard::Answer::Kept)), "kept");
        assert_eq!(m(Some(crate::git_guard::Answer::Dismissed)), "dismissed");
    }

    fn manifest(id: &str, time: &str, checkout: &str) -> crate::git_guard::Manifest {
        toml::from_str(&format!(
            "id = \"{id}\"\ninstance = \"web\"\ncheckout = \"{checkout}\"\nroot = \"/r\"\npath = \"/r/.git/config\"\ntime = \"{time}\"\n\
             put_back = \"its last good copy\"\n[[finding]]\nkind = \"key\"\nkey = \"core.fsmonitor\"\nvalue = \"/tmp/pwn\"\n"
        ))
        .unwrap()
    }

    #[test]
    fn asks_only_on_a_terminal_off_json_and_outside_the_daemon() {
        assert!(asks(true, true, false, false));
        assert!(!asks(false, true, false, false), "stdin not a terminal");
        assert!(!asks(true, false, false, false), "stderr not a terminal");
        assert!(!asks(true, true, true, false), "stdout owed to --json");
        assert!(!asks(true, true, false, true), "a daemon subprocess (--in-process)");
    }

    #[test]
    fn asks_about_the_unanswered_items_of_the_noted_checkouts_oldest_first() {
        let listed = |id: &str, time: &str, checkout: &str, answer| {
            let mut manifest = manifest(id, time, checkout);
            manifest.answer = answer;
            Listed { dir: format!("/d/{id}").into(), manifest }
        };
        let all = || {
            vec![
                listed("G-4", "2026-01-04T00:00:00Z", "/r/.git", None),
                listed("G-3", "2026-01-03T00:00:00Z", "/other/.git", None),
                listed("G-2", "2026-01-02T00:00:00Z", "/r/.git", Some(crate::git_guard::Answer::Dismissed)),
                listed("G-1", "2026-01-01T00:00:00Z", "/r/.git", None),
                listed("G-0", "2026-01-01T00:00:00Z", "/plain", None),
            ]
        };
        let ids = |checkouts: &[&str]| -> Vec<String> {
            let checkouts: Vec<PathBuf> = checkouts.iter().map(PathBuf::from).collect();
            pending(all(), &checkouts).iter().map(|l| l.manifest.id.clone()).collect()
        };
        assert_eq!(ids(&["/r/.git"]), ["G-1", "G-4"]);
        assert_eq!(ids(&["/plain", "/r/.git"]), ["G-0", "G-1", "G-4"]);
        assert!(ids(&[]).is_empty());
    }

    #[test]
    fn the_question_shows_the_path_findings_what_was_put_back_and_the_instance() {
        let plain = crate::style::Style::plain();
        let lines = |listed: &Listed| crate::ask::fold::Fold::new(fold(listed)).plain_lines(plain);
        let set_aside = Listed { dir: "/d/G-1".into(), manifest: manifest("G-1", "T", "/r/.git") };
        assert_eq!(
            lines(&set_aside),
            [
                "a sandbox changed /r/.git/config (instance `web`, T)",
                "▾ what changed, which your own git reads",
                "  core.fsmonitor = /tmp/pwn",
                "▾ what devsandbox did",
                "  put back its last good copy",
                "  kept the change in /d/G-1/item",
            ]
        );
        let moved = Listed { manifest: crate::git_guard::Manifest { moved: true, ..set_aside.manifest.clone() }, ..set_aside };
        assert!(lines(&moved)[5].contains("its hooks run in the sandbox, not in your host git"), "{:?}", lines(&moved));
    }

    #[test]
    fn sandbox_written_text_reaches_the_question_as_one_line_with_no_escape() {
        let mut m = manifest("G-1", "T", "/r/.git");
        m.path = "/r/.git/hooks/\x1b[2J\x1b]0;pwned\x07\x1b[6n\npost-checkout".into();
        m.findings = vec![crate::git_guard::Flag::New { what: "hook `\x1b[1A\x1b[2Kk\u{9b}6n`".into() }];
        m.put_back = "nothing: \x1b[31mred\r\nline".into();
        let tree = fold(&Listed { dir: "/d/G-1".into(), manifest: m.clone() });
        let mut texts = Vec::new();
        let mut walk = tree.iter().collect::<Vec<_>>();
        while let Some(node) = walk.pop() {
            texts.push(node.label.clone());
            texts.extend(node.hint.clone());
            walk.extend(&node.children);
        }
        for text in texts.iter().chain([&hint_line(&m)]) {
            assert!(!text.chars().any(char::is_control), "{text:?}");
        }
        assert!(texts.contains(&"a sandbox changed /r/.git/hooks/[2J]0;pwned[6n post-checkout".to_string()), "{texts:?}");
    }

    #[test]
    fn the_default_leaves_it_set_aside_and_keeping_has_no_hotkey() {
        let choices = choices();
        assert_eq!(choices.clone().map(|c| c.label), ["Keep it: I made this change", "Leave it set aside"]);
        assert_eq!(choices[DEFAULT].label, "Leave it set aside");
        assert_eq!(action(Answer::Picked(DEFAULT)), Action::Dismiss);
        let keep = choices.iter().position(|c| c.label.starts_with("Keep")).unwrap();
        assert_eq!(action(Answer::Picked(keep)), Action::Keep);
        assert_eq!(choices[keep].key, None, "a key typed ahead never keeps a change");
        assert_eq!(action(Answer::Cancelled), Action::Stop);
    }

    #[test]
    fn after_a_failed_command_each_pending_item_names_its_commands() {
        assert_eq!(
            hint_line(&manifest("G-1", "T", "/r/.git")),
            "`/r/.git/config` is still set aside (G-1): if you made that change, `devsandbox guard keep G-1` keeps it; \
             `devsandbox guard dismiss G-1` leaves it set aside"
        );
    }

    #[test]
    fn ls_colors_the_instance_name_and_whether_it_was_kept() {
        let on = crate::style::Style { on: true };
        let got = render(on, &[item(Some("/d/G-1/item"), None), item(None, Some("bigger than 8 MiB"))]);
        assert!(got.contains("instance `\x1b[1;36mweb\x1b[0m`"), "{got}");
        assert!(got.contains("\x1b[2mkept in:\x1b[0m \x1b[32m/d/G-1/item\x1b[0m"), "{got}");
        assert!(got.contains("\x1b[2mremoved:\x1b[0m \x1b[33mbigger than 8 MiB\x1b[0m"), "{got}");
    }

    #[test]
    fn keep_says_only_what_it_held() {
        use crate::git_guard::Flag;
        let text = |removed: Option<&str>| -> String {
            let manifest: crate::git_guard::Manifest = toml::from_str(&format!(
                "id = \"G-1\"\ninstance = \"web\"\ncheckout = \"/r/.git\"\nroot = \"/r\"\npath = \"/r/.git/hooks/x\"\ntime = \"t\"\nput_back = \"nothing\"\n{}",
                removed.map(|why| format!("removed = \"{why}\"\n")).unwrap_or_default()
            ))
            .unwrap();
            let new = Flag::New { what: "hook `x`".into() };
            let key = Flag::Key { key: "alias.y".into(), value: Some("z".into()) };
            let restored = removed.is_none();
            let (held, unheld) = if restored { (vec![new, key], vec![]) } else { (vec![key], vec![new]) };
            kept_line(&Kept { manifest, restored, by_hand: None, held, unheld, inbox: None })
        };
        assert_eq!(text(None), "put `/r/.git/hooks/x` back (G-1); the git guard now holds as yours: hook `x` (not in the record); alias.y = z");
        assert_eq!(
            text(Some("too big")),
            "nothing of G-1 to put back at `/r/.git/hooks/x` (removed: too big); the git guard now holds as yours: alias.y = z; \
             it holds nothing for: hook `x` (not in the record) (found again at the next check)"
        );
        let manifest: crate::git_guard::Manifest = toml::from_str(
            "id = \"G-1\"\ninstance = \"web\"\ncheckout = \"/r/.git\"\nroot = \"/r\"\npath = \"/r/.git/hooks/x\"\ntime = \"t\"\nput_back = \"nothing\"\n",
        )
        .unwrap();
        let unheld = vec![Flag::New { what: "hook `x`".into() }];
        let by_hand = Some("/d/G-1/item".into());
        assert_eq!(
            kept_line(&Kept { manifest, restored: false, by_hand, held: vec![], unheld, inbox: None }),
            "not putting G-1 back: /d/G-1/item is a directory or too big to check, so the git guard can't vouch for what it holds; \
             move it to `/r/.git/hooks/x` by hand if you want it; it holds nothing for: hook `x` (not in the record) (found again at the next check)"
        );
    }
}
