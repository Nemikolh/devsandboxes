//! What still runs in an instance with no container
//! (docs/architecture/instances/lifecycle.md, *What still runs*): its
//! sessions ([`session`]) and its runs, the `exec`s without a terminal and
//! the lifecycle commands. No process watches over the runs: a record is
//! written when one starts, and whoever reads the records drops those with
//! nothing left.
//!
//! Records live in the instance's own dir, which its sandbox hides, by
//! instance id, so a rename loses none. [`found`] is the one place that says
//! which processes belong to one, and only what it finds is ever signalled:
//! everything in the run's pid namespace or Seatbelt sandbox, and without
//! one, what is known to come from it and still is in its terminal session.

use std::cell::OnceCell;
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::devsbd::records::{self, KILL_WAIT, MAX_META_BYTES, Meta, STARTING_GRACE};
use crate::runtime::procs::Run;
use crate::snapshot::HostActivity;

mod process;
pub(crate) mod session;

use process::Process;

pub(crate) use process::RUN_NAME;

pub(crate) const RUN_VAR: &str = "DEVSANDBOX_RUN";

const HANGUP_WAIT: Duration = Duration::from_secs(2);

const STEP: Duration = Duration::from_millis(25);

const MAX_SURVIVORS: usize = 20;

#[derive(Default)]
pub(crate) struct Table(OnceCell<Vec<Process>>);

impl Table {
    fn all(&self) -> &[Process] {
        self.0.get_or_init(process::table)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Found {
    first: Option<u32>,
    inside: Vec<Process>,
}

impl Found {
    fn on_terminal_of(self, meta: &Meta) -> Vec<Process> {
        let leads = |p: &&Process| Some(p.ppid) == self.first && p.sid == p.pid;
        let program = self.inside.iter().filter(leads).min_by_key(|p| (p.started(), p.pid)).map(|p| p.pid);
        self.inside.into_iter().filter(|p| Some(p.sid) == meta.pid || Some(p.sid) == program).collect()
    }
}

struct Facts<'a> {
    all: &'a [Process],
    marked: &'a dyn Fn(&Process) -> bool,
}

fn found_in(meta: &Meta, facts: &Facts) -> Found {
    let still = |pid: u32, p: &Process| p.pid == pid && meta.born.iter().any(|(b, stamp)| *b == pid && *stamp == p.stamp);
    let descends = |inside: &mut Vec<Process>, joins: &dyn Fn(&Process, &[Process]) -> bool| {
        loop {
            let more: Vec<Process> =
                facts.all.iter().filter(|p| !inside.iter().any(|i| i.pid == p.pid) && joins(p, inside)).cloned().collect();
            if more.is_empty() {
                return;
            }
            inside.extend(more);
        }
    };
    if let Some(init) = meta.init {
        if !facts.all.iter().any(|p| still(init, p)) {
            return Found::default();
        }
        let mut inside = Vec::new();
        descends(&mut inside, &|p, inside| p.ppid == init || inside.iter().any(|i| i.pid == p.ppid));
        return Found { first: Some(init), inside };
    }
    let own_session = meta.pid.filter(|pid| meta.pgid == Some(*pid));
    let Some(sid) = own_session.or(meta.sid) else { return Found::default() };
    let known: Vec<&(u32, String)> = meta.born.iter().filter(|(pid, _)| Some(*pid) != meta.supervisor).collect();
    let mut inside: Vec<Process> = facts.all.iter().filter(|p| known.iter().any(|(pid, _)| still(*pid, p)) || (facts.marked)(p)).cloned().collect();
    let sid_is_ours = own_session.is_some() && inside.iter().any(|p| p.sid == sid);
    descends(&mut inside, &|p, inside| {
        p.sid == sid
            && (sid_is_ours
                || known.iter().any(|(_, stamp)| p.came_from(stamp))
                || inside.iter().any(|i| i.pid == p.ppid || p.came_from(&i.stamp)))
    });
    Found { first: None, inside }
}

fn found(meta: &Meta, id: &str, table: &Table) -> Found {
    let sid = meta.pid.filter(|pid| meta.pgid == Some(*pid)).or(meta.sid);
    let marked = |p: &Process| process::in_sandbox_of(p.pid, id) || (Some(p.sid) == sid && process::carries(p.pid, RUN_VAR, id));
    found_in(meta, &Facts { all: table.all(), marked: &marked })
}

fn is_still(meta: &Meta, pid: Option<u32>) -> bool {
    pid.is_some_and(|pid| meta.born.iter().any(|(b, stamp)| *b == pid && process::is_still(pid, stamp)))
}

fn born(pid: u32) -> String {
    process::stamp(pid).map(|stamp| format!("born {pid} {stamp}\n")).unwrap_or_default()
}

fn meta_in(dir: &Path) -> io::Result<Meta> {
    records::read_capped(&dir.join("meta"), MAX_META_BYTES).map(|text| records::parse_meta(&text))
}

fn starting(meta: &Meta) -> bool {
    meta.pid.is_none() && meta.ended.is_none() && records::now().saturating_sub(meta.started.unwrap_or(0)) < STARTING_GRACE
}

fn private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

pub(crate) struct Kept {
    dir: PathBuf,
}

impl Kept {
    pub(crate) fn of(instance_id: &str) -> Result<Kept> {
        Ok(Kept::at(&crate::commands::login::data_dir()?, instance_id))
    }

    pub(crate) fn at(data: &Path, instance_id: &str) -> Kept {
        Kept { dir: crate::commands::run::os_sandbox::own_dir(data, instance_id) }
    }

    fn runs(&self) -> PathBuf {
        self.dir.join("runs")
    }

    fn sessions(&self) -> PathBuf {
        self.dir.join("sessions")
    }

    fn settle(&self, table: &Table) -> Result<Vec<(String, Meta)>> {
        for id in records::run_ids(&self.sessions())? {
            let dir = self.sessions().join(&id);
            let Ok(meta) = meta_in(&dir) else { continue };
            let lost = meta.ended.is_none() && meta.pid.is_some() && !is_still(&meta, meta.supervisor);
            if lost && !found(&meta, &id, table).inside.is_empty() {
                private_dir(&self.runs())?;
                let _ = fs::rename(&dir, self.runs().join(&id));
            }
        }
        let mut live = Vec::new();
        for id in records::run_ids(&self.runs())? {
            let dir = self.runs().join(&id);
            let Ok(meta) = meta_in(&dir) else { continue };
            if starting(&meta) || is_still(&meta, meta.pid) || !found(&meta, &id, table).inside.is_empty() {
                live.push((id, meta));
            } else {
                let _ = fs::remove_dir_all(&dir);
            }
        }
        Ok(live)
    }

    fn live_sessions(&self) -> Result<Vec<(String, Meta)>> {
        let ids = records::run_ids(&self.sessions())?;
        let all = ids.into_iter().filter_map(|id| meta_in(&self.sessions().join(&id)).ok().map(|meta| (id, meta)));
        Ok(all.filter(|(_, meta)| meta.ended.is_none() && (is_still(meta, meta.supervisor) || starting(meta))).collect())
    }

    pub(crate) fn activity(&self, table: &Table) -> Result<HostActivity> {
        Ok(HostActivity { runs: self.settle(table)?.len(), sessions: self.live_sessions()?.len() })
    }

    pub(crate) fn runs_listed(&self, table: &Table) -> Result<Vec<Run>> {
        let live = self.settle(table)?;
        let listed = live.into_iter().rev().take(records::MAX_LS_RUNS).map(|(id, meta)| Run {
            state: "running".into(),
            started: records::format_utc(meta.started.unwrap_or(0)),
            argv: records::render_argv(&records::read_argv(&self.runs().join(&id)).unwrap_or_default()).trim_start().into(),
            id,
        });
        let mut listed: Vec<Run> = listed.collect();
        listed.reverse();
        Ok(listed)
    }

    fn everything(&self, table: &Table) -> Result<Vec<(Found, bool)>> {
        let sessions = self.live_sessions()?.into_iter().map(|r| (r, true));
        let runs = self.settle(table)?.into_iter().map(|r| (r, false));
        Ok(sessions.chain(runs).map(|((id, meta), session)| (found(&meta, &id, table), session)).collect())
    }

    pub(crate) fn listing(&self) -> Result<crate::serve::api::ProcsListing> {
        use crate::runtime::procs::parse_sessions;
        let processes = self.processes()?.into_iter().map(|(pid, ppid, args)| crate::serve::api::Process { pid, ppid, args });
        Ok(crate::serve::api::ProcsListing {
            processes: processes.collect(),
            signalable: true,
            runs: self.runs_listed(&Table::default())?,
            sessions: Some(parse_sessions(&self.sessions_listed()?)),
        })
    }

    fn processes(&self) -> Result<Vec<(String, String, String)>> {
        let table = Table::default();
        let pids: Vec<String> =
            self.everything(&table)?.iter().flat_map(|(found, _)| &found.inside).map(|p| p.pid.to_string()).collect();
        if pids.is_empty() {
            return Ok(Vec::new());
        }
        let out = std::process::Command::new("ps")
            .args(["-ww", "-o", "pid,ppid,args", "-p", &pids.join(",")])
            .stdin(std::process::Stdio::null())
            .output()
            .context("cannot run `ps`")?;
        Ok(crate::runtime::procs::parse_top(&String::from_utf8_lossy(&out.stdout)))
    }

    pub(crate) fn signal(&self, pid: u32, signal: libc::c_int) -> Result<()> {
        let table = Table::default();
        if !self.everything(&table)?.iter().any(|(found, _)| found.inside.iter().any(|p| p.pid == pid && process::is_still(pid, &p.stamp))) {
            bail!("no process {pid} in it");
        }
        process::signal(pid, signal).with_context(|| format!("cannot signal {pid}"))
    }

    pub(crate) fn end_all(&self) -> Result<HostActivity> {
        let had = self.activity(&Table::default())?;
        if had.is_empty() {
            return Ok(had);
        }
        let mine = std::process::id();
        if self.everything(&Table::default())?.iter().any(|(found, _)| found.inside.iter().any(|p| p.pid == mine)) {
            bail!("this command runs in it, and would end with it: run it from a terminal outside");
        }
        for (found, session) in self.everything(&Table::default())? {
            ask_to_end(&found.inside, if session { libc::SIGHUP } else { libc::SIGTERM });
        }
        if !self.gone_within(HANGUP_WAIT)? {
            let deadline = Instant::now() + KILL_WAIT;
            loop {
                for (found, _) in self.everything(&Table::default())? {
                    kill(&found);
                }
                if self.gone_within(Duration::from_millis(200))? {
                    break;
                }
                if Instant::now() >= deadline {
                    let left: Vec<String> = self.everything(&Table::default())?.iter().flat_map(|(f, _)| &f.inside).map(|p| p.pid.to_string()).collect();
                    if !left.is_empty() {
                        bail!("still running after a kill: {}", left.join(", "));
                    }
                    for (_, meta) in self.live_sessions()? {
                        end_supervisor(&meta);
                    }
                    break;
                }
            }
        }
        self.settle(&Table::default())?;
        Ok(had)
    }

    fn gone_within(&self, wait: Duration) -> Result<bool> {
        let deadline = Instant::now() + wait;
        loop {
            if self.activity(&Table::default())?.is_empty() {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(STEP);
        }
    }

    pub(crate) fn record(&self, argv: &[String]) -> Recording {
        let id = crate::commands::exec::mint_session_id(records::now());
        let dir = self.runs().join(&id);
        let written = private_dir(&self.runs()).and_then(|()| fs::create_dir(&dir)).and_then(|()| records::init(&dir, argv, records::now())).and_then(
            |()| records::append(&dir, &format!("sid {}\n", unsafe { libc::getsid(0) })),
        );
        let dir = match written {
            Ok(()) => Some(dir),
            Err(e) => {
                crate::warning!("what this leaves running won't be known, as it can't be recorded: {e}");
                let _ = fs::remove_dir_all(&dir);
                None
            }
        };
        Recording { id, dir }
    }

    fn leave_behind(&self, id: &str) -> Result<()> {
        let session = self.sessions().join(id);
        let left = found(&meta_in(&session)?, id, &Table::default());
        if left.inside.is_empty() {
            return Ok(());
        }
        private_dir(&self.runs())?;
        let new = self.runs().join(format!(".new-{id}"));
        let _ = fs::remove_dir_all(&new);
        fs::create_dir(&new)?;
        for file in ["argv", "meta"] {
            fs::copy(session.join(file), new.join(file))?;
        }
        records::append(&new, &survivors(&left))?;
        fs::rename(&new, self.runs().join(id))?;
        Ok(())
    }
}

fn survivors(left: &Found) -> String {
    match left.first {
        Some(_) => String::new(),
        None => left.inside.iter().take(MAX_SURVIVORS).map(|p| format!("born {} {}\n", p.pid, p.stamp)).collect(),
    }
}

fn ask_to_end(processes: &[Process], signal: libc::c_int) {
    for p in processes.iter().filter(|p| process::is_still(p.pid, &p.stamp)) {
        let _ = process::signal(p.pid, signal);
        let _ = process::signal(p.pid, libc::SIGCONT);
    }
}

fn kill(found: &Found) {
    if let Some(first) = found.first {
        let _ = process::signal(first, libc::SIGKILL);
        return;
    }
    for p in found.inside.iter().filter(|p| process::is_still(p.pid, &p.stamp)) {
        let _ = process::signal(p.pid, libc::SIGKILL);
    }
}

fn end_supervisor(meta: &Meta) {
    if let Some(pid) = meta.supervisor.filter(|_| is_still(meta, meta.supervisor)) {
        let _ = process::signal(pid, libc::SIGKILL);
    }
}

pub(crate) struct Recording {
    id: String,
    dir: Option<PathBuf>,
}

impl Recording {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn started(&self, pid: u32, init: Option<u32>) {
        let Some(dir) = &self.dir else { return };
        if let Err(e) = records::append(dir, &started(pid, init)) {
            crate::warning!("what this leaves running won't be known, as it can't be recorded: {e}");
        }
    }

    pub(crate) fn ended(self) {
        let Some(dir) = self.dir else { return };
        let left = meta_in(&dir).map(|meta| {
            let deadline = Instant::now() + Duration::from_millis(50);
            loop {
                if meta.init.is_some() && !is_still(&meta, meta.init) {
                    return Found::default();
                }
                let left = found(&meta, &self.id, &Table::default());
                if left.first.is_none() || !left.inside.is_empty() || Instant::now() >= deadline {
                    return left;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let _ = match left {
            Ok(left) if !left.inside.is_empty() => records::append(&dir, &format!("{}ended {}\n", survivors(&left), records::now())),
            _ => fs::remove_dir_all(&dir),
        };
    }
}

fn started(pid: u32, init: Option<u32>) -> String {
    let init = init.map(|init| format!("{}init {init}\n", born(init))).unwrap_or_default();
    format!("{init}{}pid {pid}\n", born(pid))
}

pub(crate) fn activity(instance_id: &str, table: &Table) -> HostActivity {
    Kept::of(instance_id).and_then(|kept| kept.activity(table)).unwrap_or_default()
}

pub(crate) fn end_for(key: &str, instance_id: &str) -> Result<HostActivity> {
    Kept::of(instance_id)?.end_all().with_context(|| format!("cannot end what runs in `{key}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: u32, ppid: u32, sid: u32) -> Process {
        Process { pid, ppid, sid, stamp: format!("{pid}.0/{pid}@b"), parent: Some(ppid.into()) }
    }

    fn inside(meta: &str, all: &[Process], marked: &[u32]) -> (Option<u32>, Vec<u32>) {
        let found = found_in(&records::parse_meta(meta), &Facts { all, marked: &|p| marked.contains(&p.pid) });
        let mut pids: Vec<u32> = found.inside.iter().map(|p| p.pid).collect();
        pids.sort();
        (found.first, pids)
    }

    #[test]
    fn a_namespace_holds_all_that_descends_from_its_first_process() {
        let all = [process(10, 5, 5), process(11, 10, 5), process(12, 11, 5), process(13, 12, 13), process(14, 11, 14), process(20, 5, 5)];
        let meta = "born 11 11.0/11@b\ninit 11\nborn 10 10.0/10@b\npid 10\nsid 5\n";
        assert_eq!(inside(meta, &all, &[]), (Some(11), vec![12, 13, 14]), "detached or not, and never bwrap or the first one");
        let reused = meta.replace("born 11 11.0/11@b", "born 11 3.0/3@b");
        assert_eq!(inside(&reused, &all, &[]), (None, vec![]), "another process has its pid now");
    }

    #[test]
    fn a_sessions_terminal_is_its_programs_and_not_what_detached_from_it() {
        let on = |all: &[Process], meta: &str| {
            let found = found_in(&records::parse_meta(meta), &Facts { all, marked: &|_| false });
            found.on_terminal_of(&records::parse_meta(meta)).iter().map(|p| p.pid).collect::<Vec<_>>()
        };
        let contained = "born 11 11.0/11@b\ninit 11\nborn 10 10.0/10@b\npid 10\npgid 10\n";
        let detached = process(14, 11, 14);
        let program = process(12, 11, 12);
        let all = [process(10, 5, 10), process(11, 10, 10), detached.clone(), program, process(13, 12, 12), process(15, 14, 14)];
        assert_eq!(on(&all, contained), [12, 13], "the first to lead a session inside is the program");
        let wrapped = [process(20, 11, 20), Process { stamp: "9.0/9@b".into(), ..process(30, 11, 30) }, process(11, 10, 10)];
        assert_eq!(on(&wrapped, contained), [30], "first by its start, as pids are given again");
        assert_eq!(on(&[process(11, 10, 10), process(12, 11, 10)], contained), [12], "before it took the terminal");
        let bare = "born 10 10.0/10@b\npid 10\npgid 10\n";
        assert_eq!(on(&[process(10, 9, 10), process(12, 10, 10)], bare), [10, 12]);
    }

    #[test]
    fn a_session_of_its_own_holds_what_is_in_it_while_one_of_its_processes_is_known() {
        let all = [process(10, 9, 10), process(12, 1, 10), process(13, 10, 13), process(9, 1, 9)];
        let meta = "born 9 9.0/9@b\nsupervisor 9\nborn 10 10.0/10@b\npid 10\npgid 10\n";
        assert_eq!(inside(meta, &all, &[]), (None, vec![10, 12]));
        assert_eq!(inside(meta, &all, &[13]).1, [10, 12, 13], "marked: wherever it went");
        assert_eq!(inside(meta, &all[1..], &[]).1, [0u32; 0], "its number may be another session's by now");
        assert_eq!(inside(&format!("{meta}born 12 12.0/12@b\n"), &all[1..], &[]).1, [12]);
    }

    #[test]
    fn without_a_session_of_its_own_only_what_comes_from_it_counts() {
        let all = [process(3, 1, 3), process(10, 9, 3), process(12, 10, 3), process(14, 12, 14), process(15, 3, 3)];
        let meta = "sid 3\nborn 10 10.0/10@b\npid 10\n";
        assert_eq!(inside(meta, &all, &[]).1, [10, 12], "not the caller's shell, nor what left the terminal");
        let orphan = Process { ppid: 1, ..process(12, 10, 3) };
        assert_eq!(inside(meta, &[all[0].clone(), orphan, all[4].clone()], &[]).1, [12], "known by who started it");
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dsv-on-host-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_run_is_known_while_something_of_it_runs_and_forgotten_after() {
        let data = scratch("runs");
        let kept = Kept::at(&data, "web-1");
        let live = || kept.activity(&Table::default()).unwrap();
        assert!(live().is_empty() && !data.exists(), "looking makes nothing");
        let run = kept.record(&["sh".into(), "-c".into(), "x y".into()]);
        let mut child = std::process::Command::new("sh").args(["-c", "sleep 30 & sleep 30"]).env(RUN_VAR, run.id()).spawn().unwrap();
        run.started(child.id(), None);
        std::thread::sleep(Duration::from_millis(200));
        let running = live();
        let listed = kept.runs_listed(&Table::default()).unwrap();
        let seen = kept.processes().unwrap().len();
        let foreign = kept.signal(std::process::id(), 0);
        child.kill().unwrap();
        child.wait().unwrap();
        run.ended();
        let left = live();
        let ended = kept.end_all();
        fs::remove_dir_all(&data).unwrap();
        assert_eq!((running, left), (HostActivity { sessions: 0, runs: 1 }, HostActivity { sessions: 0, runs: 1 }));
        assert_eq!((listed[0].argv.as_str(), listed[0].state.as_str(), seen), ("sh -c x y", "running", 3));
        assert!(foreign.is_err(), "not one of its processes");
        assert_eq!(ended.unwrap(), HostActivity { sessions: 0, runs: 1 });
    }

    #[test]
    fn a_run_that_left_nothing_leaves_no_record() {
        let data = scratch("nothing");
        let kept = Kept::at(&data, "web-1");
        let run = kept.record(&["true".into()]);
        let mut child = std::process::Command::new("true").spawn().unwrap();
        run.started(child.id(), None);
        child.wait().unwrap();
        run.ended();
        let left = records::run_ids(&kept.runs()).unwrap();
        fs::remove_dir_all(&data).unwrap();
        assert!(left.is_empty(), "{left:?}");
    }
}
