//! `devsandbox fetch [<machine>/]<instance>`: bring an instance's branch and
//! WIP back into the local checkout it came from, as hidden refs.
//!
//! - A local instance on `checkout = "clone"` (docs/architecture/instances/worktrees.md,
//!   *Clones*): each clone it binds, its `folder` and each `folders` clone
//!   ([`clone_trees`]), lands in that folder's checkout
//!   (`code::fetch::clone_back`), in process, no daemon. One that binds the
//!   checkout has nothing to bring back and is refused.
//! - A placed one (docs/architecture/daemon/fleet.md, *Fetch-back*): a
//!   client of this host's daemon's `placements.fetch` only, the links to
//!   the worker being the daemon's. [`lines`] is also what a placed
//!   instance's `rm` says before it's forwarded.
//!
//! A bare name is this host's instance when `resolve_instance` matches one,
//! else a placement's.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::serve::fleet::code::fetch::{CLI_WAIT, FetchedBack, PLACEMENTS_FETCH, clone_back, clone_prefix};
use crate::serve::machines::{Where, parse_name};
use crate::serve::{client, endpoint};
use crate::state::{Instance, State};

pub fn fetch(name: &str) -> Result<()> {
    let state = State::load()?;
    match target(name, &state)? {
        Target::Local(name) => local(&state, &name),
        Target::Placed(machine, instance) => placed(machine, instance),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Target {
    Local(String),
    Placed(Option<String>, String),
}

fn target(name: &str, state: &State) -> Result<Target> {
    Ok(match parse_name(name)? {
        (Where::Machine(m), i) => Target::Placed(Some(m), i),
        (Where::Local, i) => Target::Local(i),
        (Where::Any, i) if super::instance_matches(state, &i).is_empty() => Target::Placed(None, i),
        (Where::Any, i) => Target::Local(i),
    })
}

fn placed(machine: Option<String>, instance: String) -> Result<()> {
    let mut conn = client::connect(&endpoint::socket_dir()?, "cli").context("`devsandbox fetch` of a placed instance needs devsandbox serve")?;
    let params = json!({ "machine": machine, "instance": instance });
    let r = conn
        .call_within(PLACEMENTS_FETCH, params, CLI_WAIT)?
        .with_context(|| format!("no answer from devsandbox serve within {} min", CLI_WAIT.as_secs() / 60))?;
    if let Some(e) = r.error {
        bail!("{}", e.message);
    }
    let got: FetchedBack = serde_json::from_value(r.result.unwrap_or_default()).context("unexpected placements.fetch answer")?;
    for line in lines(crate::style::Style::stdout(), &got) {
        println!("{line}");
    }
    Ok(())
}

fn local(state: &State, name: &str) -> Result<()> {
    let key = super::resolve_instance(state, name)?;
    let inst = &state.instances[&key];
    let trees = clone_trees(inst);
    if trees.is_empty() {
        bail!(
            "`{key}` binds your checkout, so its work is there already: fetch takes an instance on a clone \
             (`checkout = \"clone\"`) or one this host placed on a machine (`<machine>/<instance>`)"
        );
    }
    let prefix = clone_prefix(&key)?;
    let id = if inst.instance_id.is_empty() { key.as_str() } else { inst.instance_id.as_str() };
    let mut failed = Vec::new();
    let style = crate::style::Style::stdout();
    for t in trees {
        match clone_back(t.tree, id, t.recorded, t.checkout, &prefix) {
            Ok(got) => {
                for line in landed_lines(style, &key, t.checkout, &got.refs, got.fetched) {
                    println!("{line}");
                }
            }
            Err(e) => failed.push(format!("{}: {e:#}", t.checkout.display())),
        }
    }
    if !failed.is_empty() {
        bail!("cannot fetch `{key}` into {}", failed.join("; "));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct Tree<'a> {
    tree: &'a Path,
    checkout: &'a Path,
    recorded: Option<&'a str>,
}

fn clone_trees(inst: &Instance) -> Vec<Tree<'_>> {
    let main = inst.checkout.as_deref().map(|checkout| Tree {
        tree: &inst.folder,
        checkout,
        recorded: inst.worktree.as_ref().and(inst.branch.as_deref()),
    });
    let folders = inst.folders.iter().filter_map(|f| {
        Some(Tree { tree: f.worktree.as_deref().unwrap_or(&f.base), checkout: f.checkout.as_deref()?, recorded: None })
    });
    main.into_iter().chain(folders).collect()
}

pub(crate) fn lines(style: crate::style::Style, got: &FetchedBack) -> Vec<String> {
    landed_lines(style, &format!("{}/{}", got.machine, got.instance), &got.folder, &got.refs, got.fetched)
}

fn landed_lines(style: crate::style::Style, who: &str, folder: &Path, refs: &BTreeMap<String, String>, fetched: u64) -> Vec<String> {
    let mut out = vec![if fetched == 0 {
        style.dim(&format!("{who}: nothing new; refs in {}", folder.display()))
    } else {
        style.ok(&format!("fetched {who} into {} ({fetched} bytes)", folder.display()))
    }];
    for (name, id) in refs {
        out.push(format!("  {}", style.dim(&format!("{name} → {}", &id[..id.len().min(12)]))));
    }
    if let Some(wip) = refs.keys().find(|n| n.ends_with("/wip")) {
        out.push(format!("look: git -C {} log {wip}", folder.display()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(body: &str) -> State {
        toml::from_str(body).unwrap()
    }

    const WEB: &str = "[instance.web]\nsandbox = \"web\"\ninstance_id = \"web\"\ncontainer = \"c\"\nfolder = \"/f\"\nworkspace = \"/w\"\ncreated_unix = 0\n";

    #[test]
    fn the_target_is_local_when_this_host_has_it() {
        let s = state(WEB);
        assert_eq!(target("lap/web-2", &s).unwrap(), Target::Placed(Some("lap".into()), "web-2".into()));
        assert_eq!(target("web-2", &s).unwrap(), Target::Placed(None, "web-2".into()));
        assert_eq!(target("web", &s).unwrap(), Target::Local("web".into()));
        assert_eq!(target("lap/web", &s).unwrap(), Target::Placed(Some("lap".into()), "web".into()), "a machine names a placement");
        assert_eq!(target("@/web-2", &s).unwrap(), Target::Local("web-2".into()));
        assert!(target("lap/", &s).is_err());
    }

    #[test]
    fn a_bind_instance_is_refused() {
        let err = format!("{:#}", local(&state(WEB), "web").unwrap_err());
        assert!(err.contains("binds your checkout") && err.contains("checkout = \"clone\""), "{err}");
    }

    #[test]
    fn the_clone_trees_are_the_folder_and_each_folders_clone() {
        let s = state(&format!(
            "{WEB}checkout = \"/u/web\"\nbase_folder = \"/c/web\"\n\
             [[instance.web.folders]]\ntarget = \"/w/lib\"\nbase = \"/c/lib\"\ncheckout = \"/u/lib\"\n\
             [[instance.web.folders]]\ntarget = \"/w/doc\"\nbase = \"/c/doc\"\ncheckout = \"/u/doc\"\nworktree = \"/t/doc\"\n\
             [[instance.web.folders]]\ntarget = \"/w/plain\"\nbase = \"/u/plain\"\n"
        ));
        let p = Path::new;
        assert_eq!(
            clone_trees(&s.instances["web"]),
            [
                Tree { tree: p("/f"), checkout: p("/u/web"), recorded: None },
                Tree { tree: p("/c/lib"), checkout: p("/u/lib"), recorded: None },
                Tree { tree: p("/t/doc"), checkout: p("/u/doc"), recorded: None },
            ]
        );
        let wt = state(&format!("{WEB}checkout = \"/u/web\"\nworktree = \"/f\"\nbranch = \"sandbox/web\"\n"));
        assert_eq!(clone_trees(&wt.instances["web"]), [Tree { tree: p("/f"), checkout: p("/u/web"), recorded: Some("sandbox/web") }]);
        let direct = state(&format!("{WEB}checkout = \"/u/web\"\nbranch = \"main\"\n"));
        assert_eq!(clone_trees(&direct.instances["web"])[0].recorded, None, "a direct clone's branch is its HEAD's");
    }

    #[test]
    fn the_refs_print_with_how_to_look() {
        let mut got = FetchedBack {
            machine: "lap".into(),
            instance: "web-2".into(),
            folder: "/w/web".into(),
            refs: [
                ("refs/devsandbox/lap/web-2/heads/joan/web-2".to_string(), "a".repeat(40)),
                ("refs/devsandbox/lap/web-2/wip".to_string(), "b".repeat(40)),
            ]
            .into(),
            fetched: 1234,
        };
        let plain = crate::style::Style::plain();
        assert_eq!(
            lines(plain, &got),
            [
                "fetched lap/web-2 into /w/web (1234 bytes)",
                "  refs/devsandbox/lap/web-2/heads/joan/web-2 → aaaaaaaaaaaa",
                "  refs/devsandbox/lap/web-2/wip → bbbbbbbbbbbb",
                "look: git -C /w/web log refs/devsandbox/lap/web-2/wip",
            ]
        );
        got.fetched = 0;
        assert_eq!(lines(plain, &got)[0], "lap/web-2: nothing new; refs in /w/web");
    }

    #[test]
    fn landed_lines_colors_success_and_nothing_new() {
        let on = crate::style::Style { on: true };
        let got = FetchedBack { machine: "lap".into(), instance: "web-2".into(), folder: "/w/web".into(), refs: BTreeMap::new(), fetched: 10 };
        assert_eq!(lines(on, &got)[0], "\x1b[32mfetched lap/web-2 into /w/web (10 bytes)\x1b[0m");
        let none = FetchedBack { fetched: 0, ..got };
        assert_eq!(lines(on, &none)[0], "\x1b[2mlap/web-2: nothing new; refs in /w/web\x1b[0m");
    }
}
