//! Which container runtime an instance is made on, and moving it when its
//! sandbox's `runtime` changed (docs/architecture/runtimes.md, *Pinning*).
//! A pin is never traded for another runtime: one that can't be used is
//! refused before anything is made. A move removes the container first, so
//! what it loses, and what can be told would stop it, is known before that;
//! services go only once a listing says the container is gone, and the record
//! follows only once nothing of the instance is left: never two containers for
//! one record, nor a record naming a runtime it isn't on.

use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::commands::services::TakenPort;
use crate::commands::stop::own_service;
use crate::commands::{listings, Listing};
use crate::runtime::installed::{installed_on, missing_note};
use crate::runtime::{of, ContainerRow, Runtime};
use crate::state::Instance;

const ANSWER_WITHIN: Duration = Duration::from_secs(10);

pub(crate) fn runtime_for(prior: Option<&Instance>, pin: Option<Runtime>, default: Runtime) -> Runtime {
    pin.or(prior.and_then(|i| i.runtime)).unwrap_or(default)
}

pub(crate) fn ask(runtimes: &[Runtime]) -> Vec<(Runtime, Listing)> {
    listings(runtimes, ANSWER_WITHIN, |rt| {
        if !installed_on(rt) {
            bail!(missing_note(rt));
        }
        of(rt).list(true, "")
    })
}

fn key_of(rt: Runtime) -> String {
    format!("`runtime = \"{}\"`", rt.key())
}

pub(super) fn check(sandbox: &str, pin: Runtime, ask: impl FnOnce(&[Runtime]) -> Vec<(Runtime, Listing)>) -> Result<()> {
    let refused = |e| anyhow::anyhow!("sandbox `{sandbox}` asks for {}, which can't be used here: {e:#}", key_of(pin));
    ask(&[pin]).into_iter().try_for_each(|(_, rows)| rows.map(drop)).map_err(refused)
}

pub(super) fn check_services(
    sandbox: &str,
    services: &[String],
    on: Runtime,
    ask: impl FnOnce(&[Runtime]) -> Vec<(Runtime, Listing)>,
) -> Result<()> {
    let names = services.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", ");
    let refused = |e| {
        anyhow::anyhow!("sandbox `{sandbox}`: its services ({names}) run in containers on {}, which can't be used here: {e:#}", of(on).name())
    };
    ask(&[on]).into_iter().try_for_each(|(_, rows)| rows.map(drop)).map_err(refused)
}

#[derive(Debug, PartialEq)]
pub(crate) enum Rehome {
    Stay(Runtime),
    Move { from: Runtime, to: Runtime, services: Vec<String> },
}

pub(crate) fn moves(info: &Instance, pin: Option<Runtime>, default: Runtime) -> bool {
    !info.on_host() && runtime_for(Some(info), pin, default) != info.runtime.unwrap_or(default)
}

pub(crate) fn rehome(
    key: &str,
    info: &Instance,
    project: &str,
    pin: Option<Runtime>,
    default: Runtime,
    ports: impl FnOnce() -> Result<Vec<TakenPort>>,
    ask: impl FnOnce(&[Runtime]) -> Vec<(Runtime, Listing)>,
) -> Result<Rehome> {
    let container = info.contained(key, "it has no runtime to move from")?.name;
    let from = info.runtime.unwrap_or(default);
    let to = runtime_for(Some(info), pin, default);
    if from == to {
        return Ok(Rehome::Stay(from));
    }
    let (old, new) = (of(from).name(), of(to).name());
    let refused = format!("cannot move `{key}` from {old} to {new}, nothing was changed");
    let mut listed = Vec::new();
    for (rt, rows) in ask(&[from, to]) {
        listed.push(rows.map_err(|e| {
            let way_out = if rt == from {
                format!(
                    "; bring {old} back, or `devsandbox rm --force {key}` forgets the instance: its container stays on \
                     {old}, and uncommitted changes in its worktrees are discarded"
                )
            } else {
                String::new()
            };
            anyhow::anyhow!("{refused}: {} can't be used: {e:#}{way_out}", of(rt).name())
        })?);
    }
    let [there, here] = &listed[..] else { bail!("{refused}: {old} and {new} did not both answer") };
    if holds(here, &container) {
        if info.runtime.is_none() && !holds(there, &container) {
            return Ok(Rehome::Stay(to));
        }
        bail!(
            "{refused}: {new} already has a container `{}`; remove it there if it isn't the same one, or take the \
             sandbox's {} back",
            container,
            key_of(to)
        );
    }
    if !info.volumes.is_empty() {
        bail!(
            "{refused}: its named volumes stay on {old} ({}); take the sandbox's {} back to keep it there, or \
             `devsandbox rm {key}`, which deletes those volumes, then `devsandbox run {} --name {key}`",
            info.volumes.join(", "),
            key_of(to),
            info.sandbox
        );
    }
    let goes = |r: &ContainerRow| r.name == container || own_service(r, project, &info.instance_id);
    for wanted in ports()? {
        if here.iter().any(|r| r.name == wanted.container && r.is_running()) {
            continue;
        }
        let stay = there.iter().filter(|r| !goes(r)).map(|r| (old, r));
        let holder = stay.chain(here.iter().map(|r| (new, r)));
        let Some((on, row)) = holder.into_iter().find(|(_, r)| r.is_running() && r.host_ports.contains(&wanted.port)) else {
            continue;
        };
        bail!(
            "{refused}: its service `{}` publishes host port {}, which `{}` on {on} keeps; {} on the sandbox keeps it \
             where it is, a service `ports` entry without the host port gets a free one, or free the port: for a \
             service, stop every instance using it, `{key}` included, then `devsandbox gc` removes it, and the isolated \
             services of every stopped instance, with their data",
            wanted.service,
            wanted.port,
            row.name,
            key_of(from)
        );
    }
    let services = there
        .iter()
        .filter(|r| own_service(r, project, &info.instance_id))
        .map(|r| r.label("devsandbox.service").unwrap_or(&r.name).to_string())
        .collect();
    Ok(Rehome::Move { from, to, services })
}

fn holds(rows: &[ContainerRow], container: &str) -> bool {
    rows.iter().any(|r| r.name == container)
}

pub(crate) fn consent(key: &str, rehome: &Rehome, tty: bool, confirm: impl FnOnce(&str) -> Result<bool>) -> Result<bool> {
    let Rehome::Move { from, to, services } = rehome else { return Ok(true) };
    if services.is_empty() {
        return Ok(true);
    }
    let (old, new, names) = (of(*from).name(), of(*to).name(), services.join(", "));
    if !tty {
        bail!(
            "moving `{key}` from {old} to {new} deletes the data of its services ({names}), so it has to be confirmed; \
             nothing was changed: run `devsandbox rebuild {key}` in a terminal on this machine, \
             from its config's directory"
        );
    }
    confirm(&format!("move `{key}` from {old} to {new}? its services on {old} are removed and their data is deleted: {names}"))
}

pub(crate) fn move_note(key: &str, from: Runtime, to: Runtime, volumes: &[String], globals: &[String]) -> String {
    let (old, new) = (of(from).name(), of(to).name());
    let named = [("shared volumes", volumes), ("global services", globals)];
    let kept: Vec<String> =
        named.iter().filter(|(_, names)| !names.is_empty()).map(|(what, names)| format!("{what} ({})", names.join(", "))).collect();
    let kept = match kept[..] {
        [] => String::new(),
        _ => format!(
            "; the {} it uses stay on {old} with their data, nothing of them is deleted, and {new} uses its own, empty \
             unless it has them already",
            kept.join(" and ")
        ),
    };
    format!("note: moving `{key}` from {old} to {new}{kept}; {}", back(from))
}

pub(crate) fn back(from: Runtime) -> String {
    format!("to move it back, set {} on the sandbox and rebuild (taking the key out leaves it where it is)", key_of(from))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Part {
    Container,
    ServicesAndNetwork,
}

pub(crate) fn leave(
    key: &str,
    info: &Instance,
    project: &str,
    from: Runtime,
    remove: impl Fn(Part),
    list: impl Fn() -> Listing,
    record: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let container = info.contained(key, "it has no runtime to leave")?.name;
    let old = of(from).name();
    let retry = format!("`{key}` is still recorded on {old}; `devsandbox rebuild {key}` retries the move");
    let listed = || list().with_context(|| format!("cannot tell what {old} removed of `{key}`; {retry}"));
    remove(Part::Container);
    if holds(&listed()?, &container) {
        bail!("{old} did not remove {container}; {retry}");
    }
    remove(Part::ServicesAndNetwork);
    let rows = listed()?;
    let left: Vec<&str> =
        rows.iter().filter(|r| own_service(r, project, &info.instance_id)).map(|r| r.name.as_str()).collect();
    if !left.is_empty() {
        bail!("{old} did not remove {}; {retry}", left.join(", "));
    }
    record().with_context(|| format!("cannot record the move; {retry}"))
}

pub(super) fn drift_note(pin: Option<Runtime>, on: Runtime) -> String {
    match pin.filter(|pin| *pin != on) {
        Some(pin) => format!(
            " (it stays on {}, and its config asks for {}: a rebuild moves it)",
            of(on).name(),
            key_of(pin)
        ),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const D: Runtime = Runtime::Docker;
    const P: Runtime = Runtime::Podman;

    fn instance(runtime: Option<Runtime>, volumes: &[&str]) -> Instance {
        let value = serde_json::json!({
            "sandbox": "app", "instance_id": "web-id", "project": "proj", "container": "devsandbox-web-id",
            "runtime": runtime, "folder": "/f", "base_folder": "/f", "branch_created": true, "workspace": "/w",
            "volumes": volumes, "created_unix": 0,
        });
        serde_json::from_value(value).unwrap()
    }

    fn container() -> ContainerRow {
        ContainerRow { name: "devsandbox-web-id".into(), ..Default::default() }
    }

    fn service(name: &str, instance: &str) -> ContainerRow {
        let labels = [("project", "proj"), ("instance", instance), ("service", name)];
        let labels = labels.into_iter().map(|(k, v)| (format!("devsandbox.{k}"), v.to_string())).collect();
        ContainerRow { name: format!("devsandbox-svc-{instance}-{name}"), labels, ..Default::default() }
    }

    type Asked = Vec<(Runtime, Listing)>;

    fn unasked(_: &[Runtime]) -> Asked {
        panic!("asked a runtime with nothing to move")
    }

    fn on(docker: Vec<ContainerRow>, podman: Vec<ContainerRow>) -> impl FnOnce(&[Runtime]) -> Asked {
        move |asked| {
            assert_eq!(asked, [D, P]);
            vec![(D, Ok(docker)), (P, Ok(podman))]
        }
    }

    fn no_ports() -> Result<Vec<TakenPort>> {
        Ok(Vec::new())
    }

    fn publishing(row: ContainerRow, port: &str, state: &str) -> ContainerRow {
        ContainerRow { host_ports: vec![port.into()], state: state.into(), ..row }
    }

    #[test]
    fn the_pin_wins_then_the_record_then_the_default() {
        let recorded = instance(Some(P), &[]);
        let legacy = instance(None, &[]);
        for default in Runtime::ALL {
            assert_eq!(runtime_for(None, None, default), default);
            assert_eq!(runtime_for(None, Some(P), default), P, "whatever `DEVSANDBOX_RUNTIME` made the default");
            assert_eq!(runtime_for(Some(&recorded), None, default), P);
            assert_eq!(runtime_for(Some(&recorded), Some(D), default), D);
            assert_eq!(runtime_for(Some(&legacy), None, default), default);
        }
    }

    #[test]
    fn a_pin_that_cant_be_used_is_refused_by_name() {
        assert!(check("web", P, |asked| asked.iter().map(|rt| (*rt, Ok(Vec::new()))).collect()).is_ok());
        for why in ["`podman` isn't on PATH", crate::snapshot::NO_ANSWER] {
            let e = check("web", P, |_| vec![(P, Err(anyhow::anyhow!(why)))]).unwrap_err().to_string();
            assert_eq!(e, format!("sandbox `web` asks for `runtime = \"podman\"`, which can't be used here: {why}"));
        }
    }

    #[test]
    fn services_with_no_runtime_to_run_on_are_refused_by_name() {
        let services = ["db".to_string(), "cache".to_string()];
        assert!(check_services("web", &services, P, |asked| asked.iter().map(|rt| (*rt, Ok(Vec::new()))).collect()).is_ok());
        let e = check_services("web", &services, P, |_| vec![(P, Err(anyhow::anyhow!("no socket")))]).unwrap_err().to_string();
        assert_eq!(e, "sandbox `web`: its services (`db`, `cache`) run in containers on podman, which can't be used here: no socket");
    }

    #[test]
    fn an_instance_stays_unless_a_pin_names_another_runtime() {
        for default in Runtime::ALL {
            let stays = |info: &Instance, pin| rehome("web", info, "proj", pin, default, no_ports, unasked).unwrap();
            assert_eq!(stays(&instance(Some(P), &["v"]), Some(P)), Rehome::Stay(P));
            assert_eq!(stays(&instance(Some(P), &["v"]), None), Rehome::Stay(P), "no pin: it stays where it is");
            assert_eq!(stays(&instance(None, &["v"]), None), Rehome::Stay(default));
            assert_eq!(stays(&instance(None, &["v"]), Some(default)), Rehome::Stay(default));
        }
    }

    #[test]
    fn a_pin_on_another_runtime_moves_it_naming_the_services_it_leaves() {
        let rows = vec![container(), service("db", "web-id"), service("db", "other"), service("shared", "")];
        let moved = rehome("web", &instance(Some(D), &[]), "proj", Some(P), P, no_ports, on(rows, vec![])).unwrap();
        assert_eq!(moved, Rehome::Move { from: D, to: P, services: vec!["db".into()] });
        let gone = rehome("web", &instance(Some(D), &[]), "proj", Some(P), D, no_ports, on(vec![], vec![])).unwrap();
        assert_eq!(gone, Rehome::Move { from: D, to: P, services: vec![] }, "its container is already gone");
    }

    #[test]
    fn a_host_port_kept_on_either_runtime_refuses_the_move() {
        let global = || ContainerRow { name: "devsandbox-svc-proj-db".into(), ..service("db", "") };
        let moved = |wanted: ContainerRow, docker: Vec<ContainerRow>, podman: Vec<ContainerRow>| {
            let ports = || Ok(vec![TakenPort { service: "db".into(), container: wanted.name, port: "5432".into() }]);
            rehome("web", &instance(Some(D), &[]), "proj", Some(P), D, ports, on(docker, podman)).map_err(|e| e.to_string())
        };
        let running = |row| publishing(row, "5432", "running");
        let e = moved(global(), vec![container(), running(global())], vec![]).unwrap_err();
        for part in ["nothing was changed", "`db` publishes host port 5432", "`devsandbox-svc-proj-db` on docker", "`runtime = \"docker\"`", "`devsandbox gc`"] {
            assert!(e.contains(part), "{part}: {e}");
        }
        assert!(moved(global(), vec![running(global())], vec![running(global())]).is_ok(), "its copy there has the port already");
        assert!(moved(global(), vec![publishing(global(), "5432", "exited")], vec![]).is_ok());
        assert!(moved(global(), vec![publishing(global(), "5433", "running")], vec![]).is_ok());
        let own = service("db", "web-id");
        assert!(moved(own.clone(), vec![running(own.clone()), running(container())], vec![]).is_ok(), "they go with it");
        assert!(moved(own.clone(), vec![running(service("db", "other"))], vec![]).is_err());
        let e = moved(own, vec![], vec![running(service("db", "other"))]).unwrap_err();
        assert!(e.contains("on podman keeps"), "{e}");
    }

    #[test]
    fn deleting_a_services_data_takes_a_yes_in_a_terminal() {
        let unasked = |_: &str| -> Result<bool> { panic!("asked") };
        let moving = |services: &[&str]| Rehome::Move { from: D, to: P, services: services.iter().map(|s| s.to_string()).collect() };
        for tty in [true, false] {
            assert!(consent("web", &Rehome::Stay(D), tty, unasked).unwrap());
            assert!(consent("web", &moving(&[]), tty, unasked).unwrap());
        }
        for answer in [true, false] {
            let asked = |question: &str| {
                assert!(question.contains("db, cache") && question.contains("data is deleted"), "{question}");
                Ok(answer)
            };
            assert_eq!(consent("web", &moving(&["db", "cache"]), true, asked).unwrap(), answer);
        }
        let e = consent("web", &moving(&["db"]), false, unasked).unwrap_err().to_string();
        assert!(e.contains("(db)") && e.contains("nothing was changed") && e.contains("`devsandbox rebuild web` in a terminal"), "{e}");
    }

    #[test]
    fn the_note_names_what_stays_behind_and_the_way_back() {
        let bare = move_note("web", D, P, &[], &[]);
        assert!(bare.starts_with("note: moving `web` from docker to podman; to move it back, set `runtime = \"docker\"`"), "{bare}");
        let note = move_note("web", D, P, &["cache".into(), "models".into()], &["db".into()]);
        assert!(note.contains("the shared volumes (cache, models) and global services (db) it uses stay on docker"), "{note}");
        assert!(note.contains("nothing of them is deleted") && note.contains("podman uses its own, empty unless"), "{note}");
        assert!(!move_note("web", D, P, &[], &["db".into()]).contains("shared volumes"));
    }

    #[test]
    fn a_move_is_refused_with_volumes_a_taken_name_or_a_runtime_down() {
        let refused = |info: &Instance, asked: Asked| {
            let e = rehome("web", info, "proj", Some(P), D, no_ports, |_| asked).unwrap_err();
            let e = format!("{e:#}");
            assert!(e.contains("`web` from docker to podman, nothing was changed"), "{e}");
            e
        };
        let volumes = refused(&instance(Some(D), &["pg-web", "cache-web"]), vec![(D, Ok(vec![container()])), (P, Ok(vec![]))]);
        for part in ["pg-web, cache-web", "`runtime = \"podman\"`", "`devsandbox rm web`, which deletes", "`devsandbox run app --name web`"] {
            assert!(volumes.contains(part), "{part}: {volumes}");
        }
        let taken = refused(&instance(Some(D), &[]), vec![(D, Ok(vec![container()])), (P, Ok(vec![container()]))]);
        assert!(taken.contains("podman already has a container `devsandbox-web-id`"), "{taken}");
        let down = || Err(anyhow::anyhow!("no socket"));
        let old = refused(&instance(Some(D), &[]), vec![(D, down()), (P, Ok(vec![]))]);
        assert!(old.contains("docker can't be used: no socket; bring docker back, or `devsandbox rm --force web`"), "{old}");
        let new = refused(&instance(Some(D), &[]), vec![(D, Ok(vec![container()])), (P, down())]);
        assert!(new.ends_with("podman can't be used: no socket"), "{new}");
    }

    #[test]
    fn a_record_without_a_runtime_is_found_where_its_container_is() {
        let legacy = |volumes: &[&str], docker, podman| {
            rehome("web", &instance(None, volumes), "proj", Some(P), D, no_ports, on(docker, podman))
        };
        assert_eq!(legacy(&["v"], vec![], vec![container()]).unwrap(), Rehome::Stay(P), "it was on podman all along");
        let moved = Rehome::Move { from: D, to: P, services: vec![] };
        assert_eq!(legacy(&[], vec![container()], vec![]).unwrap(), moved);
        assert!(legacy(&["v"], vec![container()], vec![]).is_err());
        assert!(legacy(&[], vec![container()], vec![container()]).is_err(), "which one is it?");
    }

    #[test]
    fn a_move_goes_on_only_past_what_a_listing_says_is_gone() {
        let info = instance(Some(D), &[]);
        let steps = RefCell::new(Vec::new());
        let run = |answers: Vec<Listing>, recorded: Result<()>| {
            steps.borrow_mut().clear();
            let answers = RefCell::new(answers.into_iter());
            let step = |name: &str| steps.borrow_mut().push(name.to_string());
            let list = || {
                step("list");
                answers.borrow_mut().next().unwrap()
            };
            let record = || {
                step("record");
                recorded
            };
            leave("web", &info, "proj", D, |part| step(&format!("{part:?}")), list, record).map_err(|e| format!("{e:#}"))
        };
        let down = || Err(anyhow::anyhow!("no socket"));
        let own = || service("db", "web-id");
        let others = || vec![service("db", "other"), service("shared", "")];
        let container_only = ["Container", "list"];
        let to_the_end = ["Container", "list", "ServicesAndNetwork", "list"];

        run(vec![Ok(vec![own()]), Ok(others())], Ok(())).unwrap();
        assert_eq!(*steps.borrow(), ["Container", "list", "ServicesAndNetwork", "list", "record"]);

        let e = run(vec![Ok(vec![container(), own()])], Ok(())).unwrap_err();
        assert_eq!(*steps.borrow(), container_only, "its services are kept with it");
        assert!(e.contains("docker did not remove devsandbox-web-id; `web` is still recorded on docker"), "{e}");
        let e = run(vec![down()], Ok(())).unwrap_err();
        assert_eq!(*steps.borrow(), container_only, "docker stopped answering: its services are kept");
        assert!(e.contains("`devsandbox rebuild web` retries") && e.contains("no socket"), "{e}");

        let e = run(vec![Ok(vec![own()]), Ok(vec![own()])], Ok(())).unwrap_err();
        assert_eq!(*steps.borrow(), to_the_end, "not recorded");
        assert!(e.contains("did not remove devsandbox-svc-web-id-db"), "{e}");
        run(vec![Ok(vec![]), down()], Ok(())).unwrap_err();
        assert_eq!(*steps.borrow(), to_the_end, "not recorded");
        run(vec![Ok(vec![]), Ok(vec![])], Err(anyhow::anyhow!("disk full"))).unwrap_err();
    }

    #[test]
    fn the_drift_warning_names_both_runtimes_only_when_they_differ() {
        assert_eq!(drift_note(None, D), "");
        assert_eq!(drift_note(Some(D), D), "");
        let note = drift_note(Some(P), D);
        assert!(note.contains("stays on docker") && note.contains("`runtime = \"podman\"`"), "{note}");
    }
}
