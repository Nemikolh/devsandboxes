//! `devsandbox guard ls|keep`: what the git guard set aside, and putting one
//! item back as the user's (`git_guard::keep`). Local only.

use anyhow::{Context, Result};
use serde::Serialize;

use super::Envelope;
use crate::git_guard::keep::{self, Kept, Listed};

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

fn render(style: crate::style::Style, items: &[Item]) -> String {
    use crate::style::Role;
    if items.is_empty() {
        return format!("{}\n", style.dim("the git guard has set nothing aside"));
    }
    let mut out = String::new();
    for item in items {
        let id = style.dim(&item.id);
        let time = style.dim(&item.time);
        let instance = style.paint(Role::Name, &item.instance);
        out.push_str(&format!("{id}  {time}  instance `{instance}`  {}\n", item.path));
        for finding in &item.findings {
            out.push_str(&format!("    {finding}\n"));
        }
        out.push_str(&format!("    {} {}\n", style.dim("put back:"), item.put_back));
        match (&item.kept, &item.removed) {
            (Some(kept), _) => out.push_str(&format!("    {} {}\n", style.dim("kept in:"), style.ok(kept))),
            (None, Some(why)) => out.push_str(&format!("    {} {}\n", style.dim("removed:"), style.warn(why))),
            (None, None) => {}
        }
    }
    out
}

pub fn keep(id: &str) -> Result<()> {
    let kept = keep::keep(id)?;
    println!("{}", crate::style::Style::stdout().ok(&kept_line(&kept)));
    Ok(())
}

fn kept_line(kept: &Kept) -> String {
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
        }
    }

    #[test]
    fn ls_renders_every_finding_and_where_the_item_is() {
        let plain = crate::style::Style::plain();
        assert_eq!(render(plain, &[]), "the git guard has set nothing aside\n");
        let got = render(plain, &[item(Some("/d/G-1/item"), None), item(None, Some("bigger than 8 MiB"))]);
        let one = "G-1  1970-01-01T00:00:03Z  instance `web`  /r/.git/config\n    core.fsmonitor = x\n    alias.y = z\n    put back: its last good copy\n";
        assert_eq!(got, format!("{one}    kept in: /d/G-1/item\n{one}    removed: bigger than 8 MiB\n"));
        let json = serde_json::to_value(item(None, None)).unwrap();
        assert!(json.get("kept").is_none() && json["findings"][1] == "alias.y = z", "{json}");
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
            kept_line(&Kept { manifest, restored, by_hand: None, held, unheld })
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
            kept_line(&Kept { manifest, restored: false, by_hand, held: vec![], unheld }),
            "not putting G-1 back: /d/G-1/item is a directory or too big to check, so the git guard can't vouch for what it holds; \
             move it to `/r/.git/hooks/x` by hand if you want it; it holds nothing for: hook `x` (not in the record) (found again at the next check)"
        );
    }
}
