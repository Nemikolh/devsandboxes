//! `devsbd session new|attach|supervise|ls|rm|prune`: a container's interactive
//! sessions (docs/architecture/helper/in-container.md). The sessions
//! themselves, their wire and their client are `pty_session.rs`, shared with
//! devsandbox; here are their commands, and how one is started and ended in a
//! container.
//!
//! Each session is a directory `DIR/<id>/` (id: `control::valid_run_id`, the
//! caller picks it) in the runs format (`records.rs`), plus the supervisor's
//! socket.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use crate::control::{self, valid_run_id};
use crate::pty_session::{self, session_dir, terminal, NotStarted, HUP_WAIT};
pub(crate) use crate::pty_session::{Done, End, SizeFn, NO_SESSION_EXIT};
#[cfg(test)]
pub(crate) use crate::pty_session::SIZE_POLL;
use crate::runs::{self, Container, State};

pub const DIR: &str = "/var/lib/devsandbox/sessions";

const USAGE: &str = "usage: devsbd session new --id <id> [--cwd DIR] -- <cmd>...\n\
       devsbd session attach <id>\n\
       devsbd session ls\n\
       devsbd session rm <id>\n\
       devsbd session prune [--keep N]";

pub fn run(args: &[String]) -> i32 {
    let root = Path::new(DIR);
    let cmd = match parse(args) {
        Ok(cmd) => cmd,
        Err(e) => {
            eprintln!("devsbd session: {e}\n{USAGE}");
            return control::EXIT_USAGE;
        }
    };
    let result = match cmd {
        Cmd::New { id, cwd, argv } => {
            let exe = match std::env::current_exe() {
                Ok(exe) => exe,
                Err(e) => return failed(e),
            };
            let started = create_with(root, &id, &argv, cwd.as_deref(), |id| Ok(supervisor_cmd(&exe, id)));
            return match started {
                Ok(mut child) => terminal("devsbd session", |input, out, size| join(root, &id, child.as_mut(), input, out, size)),
                Err(e) => failed(e),
            };
        }
        Cmd::Attach { id } => return terminal("devsbd session", |input, out, size| attach(root, &id, input, out, size)),
        Cmd::Supervise { id } => supervise(root, &id),
        Cmd::Ls => ls(root).and_then(|text| io::stdout().write_all(text.as_bytes())),
        Cmd::Rm { id } => return rm_code(root, &id),
        Cmd::Prune { keep } => runs::prune(root, keep).map(|n| println!("removed {n}")),
    };
    match result {
        Ok(()) => control::EXIT_OK,
        Err(e) => failed(e),
    }
}

pub(crate) fn supervisor_cmd(exe: &Path, id: &str) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(["session", "supervise", id]);
    cmd
}

fn failed(e: io::Error) -> i32 {
    eprintln!("devsbd session: {e}");
    control::EXIT_FAILED
}

fn rm_code(root: &Path, id: &str) -> i32 {
    match rm(root, id) {
        Ok(()) => control::EXIT_OK,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            eprintln!("devsbd session: {e}");
            NO_SESSION_EXIT
        }
        Err(e) => failed(e),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Cmd {
    New { id: String, cwd: Option<String>, argv: Vec<String> },
    Attach { id: String },
    Supervise { id: String },
    Ls,
    Rm { id: String },
    Prune { keep: usize },
}

fn parse(args: &[String]) -> Result<Cmd, String> {
    let (sub, rest) = args.split_first().ok_or("missing subcommand")?;
    let (mut id, mut cwd, mut argv, mut keep) = (None, None, None, None);
    let mut words: Vec<String> = Vec::new();
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") && f.len() > 2 => (f, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        let mut value = || match inline.clone().or_else(|| it.next().cloned()) {
            Some(v) if !v.is_empty() => Ok(v),
            _ => Err(format!("{flag} needs a value")),
        };
        match (sub.as_str(), flag) {
            ("new", "--") => {
                argv = Some(it.by_ref().cloned().collect::<Vec<_>>());
                break;
            }
            ("new", "--id") => once(&mut id, value()?, flag)?,
            ("new", "--cwd") => once(&mut cwd, value()?, flag)?,
            ("prune", "--keep") => {
                let v = value()?;
                once(&mut keep, v.parse::<u64>().map_err(|_| format!("{flag}: bad number `{v}`"))?, flag)?
            }
            (_, f) if f.starts_with('-') && f.len() > 1 => return Err(format!("unknown option `{f}`")),
            _ => words.push(arg.clone()),
        }
    }
    let checked = |id: String| if valid_run_id(&id) { Ok(id) } else { Err(format!("bad session id `{id}`")) };
    let one_id = |words: &mut Vec<String>| match words.as_slice() {
        [_] => checked(words.remove(0)),
        _ => Err("takes exactly one <id>".to_string()),
    };
    match sub.as_str() {
        "new" => {
            if !words.is_empty() {
                return Err("the command goes after `--`".into());
            }
            let id = checked(id.ok_or("missing --id <id>")?)?;
            match argv {
                Some(argv) if !argv.is_empty() => Ok(Cmd::New { id, cwd, argv }),
                _ => Err("missing `-- <cmd>...`".into()),
            }
        }
        "attach" => Ok(Cmd::Attach { id: one_id(&mut words)? }),
        "supervise" => Ok(Cmd::Supervise { id: one_id(&mut words)? }),
        "ls" if words.is_empty() => Ok(Cmd::Ls),
        "ls" => Err("takes no arguments".into()),
        "rm" => Ok(Cmd::Rm { id: one_id(&mut words)? }),
        "prune" if words.is_empty() => {
            Ok(Cmd::Prune { keep: usize::try_from(keep.unwrap_or(0)).unwrap_or(usize::MAX) })
        }
        "prune" => Err("takes no arguments".into()),
        other => Err(format!("unknown subcommand `{other}`")),
    }
}

fn once<T>(slot: &mut Option<T>, value: T, flag: &str) -> Result<(), String> {
    match slot.replace(value) {
        Some(_) => Err(format!("{flag} given twice")),
        None => Ok(()),
    }
}

fn supervise(root: &Path, id: &str) -> io::Result<()> {
    let start = |slave: &fs::File, argv: &[String]| {
        let not = |e: io::Error| NotStarted {
            message: format!("devsbd: cannot run `{}`: {e}\n", argv.first().map_or("", String::as_str)),
            code: 127,
        };
        let (program, rest) = argv.split_first().ok_or_else(|| not(io::Error::other("empty argv")))?;
        let mut cmd = Command::new(program);
        cmd.args(rest);
        pty_session::put_on(&mut cmd, slave).and_then(|()| cmd.spawn()).map(|child| (child, String::new())).map_err(not)
    };
    pty_session::supervise(&Container, root, id, start, |_| String::new())
}

pub(crate) fn create_with(
    root: &Path,
    id: &str,
    argv: &[String],
    cwd: Option<&str>,
    supervisor: impl FnOnce(&str) -> io::Result<Command>,
) -> io::Result<Option<Child>> {
    pty_session::create_with(&Container, root, id, argv, cwd, supervisor)
}

pub(crate) fn join_end(
    root: &Path,
    id: &str,
    child: Option<&mut Child>,
    input: impl Read + Send + 'static,
    out: Box<dyn Write + Send>,
    size: Option<SizeFn>,
    on_connect: impl FnOnce(&UnixStream),
) -> End {
    pty_session::join_end(&Container, root, id, child, input, out, size, on_connect)
}

pub(crate) fn ls(root: &Path) -> io::Result<String> {
    pty_session::ls(&Container, root)
}

fn attach(
    root: &Path,
    id: &str,
    input: impl Read + Send + 'static,
    out: Box<dyn Write + Send>,
    size: Option<SizeFn>,
) -> Done {
    join(root, id, None, input, out, size)
}

fn join(
    root: &Path,
    id: &str,
    child: Option<&mut Child>,
    input: impl Read + Send + 'static,
    out: Box<dyn Write + Send>,
    size: Option<SizeFn>,
) -> Done {
    join_end(root, id, child, input, out, size, |_| {}).done(id)
}

fn wait_stopped(dir: &Path, id: &str, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        let (_, state) = runs::load_state(dir, id)?;
        if state != State::Running {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(runs::POLL);
    }
}

pub(crate) fn rm(root: &Path, id: &str) -> io::Result<()> {
    let dir = session_dir(root, id)?;
    if let Ok((meta, State::Running)) = runs::load_state(&dir, id)
        && let Some(pgid) = runs::kill_target(&meta, runs::proc_stat)
    {
        runs::signal_group(pgid, runs::SIGHUP)?;
        if !wait_stopped(&dir, id, HUP_WAIT)? {
            runs::signal_group(pgid, runs::SIGKILL)?;
            if !wait_stopped(&dir, id, runs::KILL_WAIT)? {
                return Err(io::Error::other(format!("session `{id}` is still running after the kill")));
            }
        }
    }
    fs::remove_dir_all(&dir)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::pty_session::{encode, ended, Record, CREATOR_WAIT, DETACHED_EXIT, ENDED_GRACE, HELLO_WAIT, VERSION_EXIT, WIRE_VERSION};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};

    fn prune_settled(root: &Path, now: u64) {
        pty_session::prune_settled(&Container, root, now);
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    pub(crate) fn short_temp_root_for_sun_path_limit(tag: &str) -> PathBuf {
        let root = PathBuf::from(format!("/tmp/devsbd-ses-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn parses_forms() {
        let p = |a: &[&str]| parse(&strings(a));
        let id = "1790000000-a1b2";
        assert_eq!(
            p(&["new", "--id", id, "--cwd=/w", "--", "sh", "-c", "echo --x"]),
            Ok(Cmd::New { id: id.into(), cwd: Some("/w".into()), argv: strings(&["sh", "-c", "echo --x"]) })
        );
        assert_eq!(p(&["attach", id]), Ok(Cmd::Attach { id: id.into() }));
        assert_eq!(p(&["supervise", id]), Ok(Cmd::Supervise { id: id.into() }));
        assert_eq!(p(&["ls"]), Ok(Cmd::Ls));
        assert_eq!(p(&["rm", id]), Ok(Cmd::Rm { id: id.into() }));
        assert_eq!(p(&["prune"]), Ok(Cmd::Prune { keep: 0 }));
        assert_eq!(p(&["prune", "--keep", "5"]), Ok(Cmd::Prune { keep: 5 }));
        assert_eq!(p(&["prune", "--keep=0"]), Ok(Cmd::Prune { keep: 0 }));
        assert!(p(&["prune", "x"]).unwrap_err().contains("no arguments"));
        assert!(p(&["prune", "--keep", "-1"]).unwrap_err().contains("bad number"));
        assert!(p(&["prune", "--keep", "1", "--keep", "2"]).unwrap_err().contains("twice"));
        assert!(p(&["ls", "--keep", "1"]).unwrap_err().contains("unknown option"));
        assert!(p(&["new", "--", "sh"]).unwrap_err().contains("missing --id"));
        assert!(p(&["new", "--id", "x", "--", "sh"]).unwrap_err().contains("bad session id"));
        assert!(p(&["new", "--id", id]).unwrap_err().contains("missing `--"));
        assert!(p(&["new", "--id", id, "sh"]).unwrap_err().contains("after `--`"));
        assert!(p(&["new", "--id", id, "--id", id, "--", "sh"]).unwrap_err().contains("twice"));
        assert!(p(&["attach"]).unwrap_err().contains("exactly one"));
        assert!(p(&["attach", "../x"]).unwrap_err().contains("bad session id"));
        assert!(p(&["rm", id, "--force"]).unwrap_err().contains("unknown option"));
        assert!(p(&["ls", "x"]).unwrap_err().contains("no arguments"));
        assert!(p(&["nope"]).unwrap_err().contains("unknown subcommand"));
    }

    #[test]
    #[ignore]
    fn supervisor_process() {
        let (Ok(root), Ok(id)) =
            (std::env::var("DEVSBD_TEST_SESSIONS_ROOT"), std::env::var("DEVSBD_TEST_SESSION_ID"))
        else {
            return;
        };
        supervise(Path::new(&root), &id).unwrap();
    }

    pub(crate) fn test_supervisor(root: &Path, id: &str) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "--ignored", "sessions::tests::supervisor_process", id])
            .env("DEVSBD_TEST_SESSIONS_ROOT", root)
            .env("DEVSBD_TEST_SESSION_ID", id);
        cmd
    }

    fn create_test(root: &Path, id: &str, argv: &[String], cwd: Option<&str>) -> io::Result<Option<Child>> {
        create_with(root, id, argv, cwd, |id| Ok(test_supervisor(root, id)))
    }

    fn start(root: &Path, id: &str, script: &str) -> Child {
        create_test(root, id, &strings(&["sh", "-c", script]), None).unwrap().expect("a new session")
    }

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Sink {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    struct TestClient {
        input: UnixStream,
        output: Sink,
        done: mpsc::Receiver<Done>,
    }

    impl TestClient {
        fn send(&mut self, bytes: &str) {
            self.input.write_all(bytes.as_bytes()).unwrap();
        }
        fn wait(&self) -> Done {
            self.done.recv_timeout(Duration::from_secs(20)).expect("client finished")
        }
        fn wait_output(&self, needle: &str) {
            let t = Instant::now();
            while !self.output.text().contains(needle) {
                assert!(t.elapsed() < Duration::from_secs(20), "no `{needle}` in {:?}", self.output.text());
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    fn client(root: &Path, id: &str, child: Option<Child>, size: Option<SizeFn>) -> TestClient {
        let output = Sink::default();
        client_to(root, id, child, size, output.clone(), Box::new(output))
    }

    fn client_to(
        root: &Path,
        id: &str,
        child: Option<Child>,
        size: Option<SizeFn>,
        output: Sink,
        out: Box<dyn Write + Send>,
    ) -> TestClient {
        let (input, theirs) = UnixStream::pair().unwrap();
        let (tx, done) = mpsc::channel();
        let (root, id) = (root.to_path_buf(), id.to_string());
        std::thread::spawn(move || {
            let mut child = child;
            let _ = tx.send(join(&root, &id, child.as_mut(), theirs, out, size));
        });
        TestClient { input, output, done }
    }

    struct Stalled(Arc<AtomicBool>);
    impl Write for Stalled {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            self.0.store(true, Ordering::Relaxed);
            loop {
                std::thread::park();
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub(crate) fn wait_for(what: &str, cond: impl Fn() -> bool) {
        let t = Instant::now();
        while !cond() {
            assert!(t.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub(crate) fn meta(root: &Path, id: &str) -> runs::Meta {
        crate::records::parse_meta(&fs::read_to_string(root.join(id).join("meta")).unwrap())
    }

    #[test]
    fn echo_round_trip_and_exit_codes() {
        let root = short_temp_root_for_sun_path_limit("echo");
        let id = "1790000000-0001";
        let mut c = client(&root, id, Some(start(&root, id, "read l; echo got:$l; exit 3")), None);
        c.send("hi\n");
        let done = c.wait();
        assert_eq!(done, Done { code: 3, note: None }, "{:?}", c.output.text());
        assert!(c.output.text().contains("got:hi"), "{:?}", c.output.text());
        assert_eq!(ended(&root.join(id)), Some(State::Exited(3)));
        assert!(!root.join(id).join("sock").exists(), "socket removed");
        assert_eq!(client(&root, id, None, None).wait(), Done { code: 3, note: None }, "attaching to an ended session: its code at once");
        assert!(
            create_with(&root, id, &strings(&["true"]), None, |_| unreachable!()).unwrap().is_none(),
            "`new` on a taken id attaches instead"
        );

        let id = "1790000000-0002";
        assert_eq!(client(&root, id, Some(start(&root, id, "kill -9 $$")), None).wait().code, 137, "killed by a signal: 128 + n");
        let id = "1790000000-0003";
        assert_eq!(client(&root, id, Some(start(&root, id, "exit 7")), None).wait().code, 7);
        let id = "1790000000-0004";
        let child = create_test(&root, id, &strings(&["/nonexistent/cmd"]), None).unwrap();
        let c = client(&root, id, child, None);
        assert_eq!(c.wait().code, 127, "a command that can't run: 127, the error shown");
        assert!(c.output.text().contains("cannot run `/nonexistent/cmd`"), "{:?}", c.output.text());
        let id = "1790000000-0005";
        assert!(create_test(&root, id, &strings(&["true"]), Some("/nonexistent/dir")).is_err());
        assert!(!root.join(id).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_creator_sees_the_first_output_at_its_size() {
        let root = short_temp_root_for_sun_path_limit("first");
        for n in 0..5 {
            let id = format!("1790000000-000{n}");
            let child = create_test(&root, &id, &strings(&["echo", "hello-early"]), None).unwrap();
            let c = client(&root, &id, child, None);
            assert_eq!(c.wait(), Done { code: 0, note: None }, "{:?}", c.output.text());
            assert!(c.output.text().contains("hello-early"), "{:?}", c.output.text());
        }
        let id = "1790000000-0010";
        let c = client(&root, id, Some(start(&root, id, "echo at-once; exit 6")), None);
        assert_eq!(c.wait().code, 6);
        assert!(c.output.text().contains("at-once"), "{:?}", c.output.text());

        let id = "1790000000-0011";
        let size_fn: SizeFn = Box::new(|| Some((100, 30)));
        let c = client(&root, id, Some(start(&root, id, "stty size")), Some(size_fn));
        assert_eq!(c.wait().code, 0);
        assert!(c.output.text().contains("30 100"), "{:?}", c.output.text());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn with_no_creator_the_command_still_runs() {
        let root = short_temp_root_for_sun_path_limit("nocreator");
        let id = "1790000000-0001";
        let t = Instant::now();
        let mut sup = start(&root, id, "exit 9");
        let status = sup.wait().unwrap();
        assert!(status.success(), "{status:?}");
        assert!(t.elapsed() >= CREATOR_WAIT, "spawned after the wait: {:?}", t.elapsed());
        let m = meta(&root, id);
        assert!(m.ended.is_some() && m.pid.is_some(), "{m:?}");
        assert_eq!(m.exit, Some(State::Exited(9)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn attach_to_unknown_is_no_session() {
        let root = short_temp_root_for_sun_path_limit("unknown");
        let done = client(&root, "1790000000-ffff", None, None).wait();
        assert_eq!(done.code, NO_SESSION_EXIT);
        assert!(done.note.unwrap().contains("no session"));
        assert_eq!(client(&root, "../etc", None, None).wait().code, NO_SESSION_EXIT);
    }

    #[test]
    fn resize_reaches_the_program() {
        let root = short_temp_root_for_sun_path_limit("size");
        let id = "1790000000-0001";
        let size = Arc::new(Mutex::new((100u16, 30u16)));
        let s = size.clone();
        let size_fn: SizeFn = Box::new(move || Some(*s.lock().unwrap()));
        let mut c = client(&root, id, Some(start(&root, id, "read a; stty size; read b; stty size")), Some(size_fn));
        c.send("\n");
        c.wait_output("30 100");
        *size.lock().unwrap() = (120, 40);
        std::thread::sleep(SIZE_POLL * 3);
        c.send("\n");
        c.wait_output("40 120");
        assert_eq!(c.wait().code, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reattach_at_the_same_size_shows_the_program_a_changed_size_before_the_real_one() {
        let root = short_temp_root_for_sun_path_limit("nudge");
        let id = "1790000000-0001";
        let size_fn = || -> SizeFn { Box::new(|| Some((100, 30))) };
        let stop = root.join("stop");
        let script = format!(
            "trap 'echo winch:$(stty size)' WINCH; echo ready; while [ ! -e '{}' ]; do sleep 0.02; done",
            stop.display()
        );
        let a = client(&root, id, Some(start(&root, id, &script)), Some(size_fn()));
        a.wait_output("ready");
        let b = client(&root, id, None, Some(size_fn()));
        b.wait_output("winch:29 100");
        b.wait_output("winch:30 100");
        assert_eq!(a.wait().code, DETACHED_EXIT);
        fs::write(&stop, "").unwrap();
        assert_eq!(b.wait().code, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_new_attach_takes_over() {
        let root = short_temp_root_for_sun_path_limit("takeover");
        let id = "1790000000-0001";
        let a = client(&root, id, Some(start(&root, id, "read l; echo got:$l; exit 5")), None);
        let dir = root.join(id);
        wait_for("the first attach", || dir.join("client").exists());
        let mut b = client(&root, id, None, None);
        let done = a.wait();
        assert_eq!(done.code, DETACHED_EXIT);
        assert!(done.note.unwrap().contains("attached elsewhere"));
        b.send("x\n");
        assert_eq!(b.wait().code, 5);
        assert!(b.output.text().contains("got:x"), "{:?}", b.output.text());
        assert!(!a.output.text().contains("got:x"));

        let id = "1790000000-0002";
        let stuck = Arc::new(AtomicBool::new(false));
        let script = "read l; head -c 2000000 /dev/zero | tr '\\0' x; read l; exit 6";
        let mut a = client_to(
            &root,
            id,
            Some(start(&root, id, script)),
            None,
            Sink::default(),
            Box::new(Stalled(stuck.clone())),
        );
        wait_for("the first attach", || root.join(id).join("client").exists());
        a.send("\n");
        wait_for("the stalled write", || stuck.load(Ordering::Relaxed));
        let mut b = client(&root, id, None, None);
        let t = Instant::now();
        let done = a.wait();
        assert_eq!(done.code, DETACHED_EXIT, "{done:?}");
        assert!(t.elapsed() < Duration::from_secs(10), "took {:?}", t.elapsed());
        b.send("\n");
        assert_eq!(b.wait().code, 6);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reattach_gets_the_modes_still_on_first() {
        let root = short_temp_root_for_sun_path_limit("modes");
        let id = "1790000000-0001";
        let script = "printf '\\033[?1049h\\033[?1000h\\033[?1006h\\033[?1000l'; echo set; read l; exit 4";
        let a = client(&root, id, Some(start(&root, id, script)), None);
        a.wait_output("set");
        let mut b = client(&root, id, None, None);
        assert_eq!(a.wait().code, DETACHED_EXIT);
        b.wait_output("\x1b[?1049h\x1b[?1006h");
        b.send("\n");
        assert_eq!(b.wait().code, 4);
        assert!(b.output.text().starts_with("\x1b[?1049h\x1b[?1006h"), "{:?}", b.output.text());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lost_after_the_supervisor_dies() {
        let root = short_temp_root_for_sun_path_limit("lost");
        let id = "1790000000-0001";
        let a = client(&root, id, Some(start(&root, id, "sleep 300")), None);
        let dir = root.join(id);
        wait_for("the attach", || dir.join("client").exists());
        wait_for("the command", || meta(&root, id).pgid.is_some());
        let m = meta(&root, id);
        runs::signal_group(m.supervisor.unwrap(), runs::SIGKILL).unwrap();
        let done = a.wait();
        assert_eq!(done.code, NO_SESSION_EXIT);
        assert!(done.note.unwrap().contains("lost the connection"));
        assert!(dir.join("sock").exists());
        assert_eq!(client(&root, id, None, None).wait().code, NO_SESSION_EXIT);
        #[cfg(target_os = "linux")]
        wait_for("lost in ls", || ls(&root).unwrap().starts_with(&format!("{id} lost - ")));
        let _ = runs::signal_group(m.pgid.unwrap(), runs::SIGKILL);
        let _ = fs::remove_dir_all(&root);
    }

    fn fake_session(root: &Path, id: &str, meta: &str) {
        let dir = root.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("argv"), "arg sh\n").unwrap();
        fs::write(dir.join("meta"), meta).unwrap();
    }

    #[test]
    fn new_prunes_lost_and_long_ended_sessions() {
        let root = short_temp_root_for_sun_path_limit("prune");
        prune_settled(&root, runs::now());
        let now = runs::now();
        let ended = |ago: u64| format!("started 1790000000\nended {}\nexit 3\n", now - ago);
        fake_session(&root, "1790000000-0000", &ended(ENDED_GRACE + 1));
        fake_session(&root, "1790000001-0000", &ended(ENDED_GRACE - 60));
        fake_session(&root, "1790000002-0000", "started 1790000002\nsupervisor 4294967\n");
        fake_session(&root, "1790000003-0000", "started 1790000003\n");
        let mut sup = Command::new("sh").args(["-c", "sleep 30; :", "1790000003-0000"]).spawn().unwrap();
        runs::append(&root.join("1790000003-0000"), &format!("supervisor {}\n", sup.id())).unwrap();
        #[cfg(target_os = "linux")]
        wait_for("the fake supervisor", || runs::is_supervisor(sup.id(), "1790000003-0000"));
        fs::create_dir_all(root.join("1790000004-0000/meta")).unwrap();
        let left = || runs::run_ids(&root).unwrap();

        let id = "1790000005-0000";
        assert_eq!(client(&root, id, Some(start(&root, id, "exit 0")), None).wait().code, 0);
        #[cfg(target_os = "linux")]
        assert_eq!(left(), ["1790000001-0000", "1790000003-0000", "1790000004-0000", id]);
        #[cfg(not(target_os = "linux"))]
        assert_eq!(left(), ["1790000001-0000", "1790000004-0000", id]);
        assert_eq!(client(&root, "1790000001-0000", None, None).wait().code, 3);
        prune_settled(&root, runs::now());
        assert_eq!(left().len(), if cfg!(target_os = "linux") { 4 } else { 3 }, "nothing more to prune");
        prune_settled(&root, runs::now() + ENDED_GRACE + 1);
        #[cfg(target_os = "linux")]
        assert_eq!(left(), ["1790000003-0000", "1790000004-0000"]);

        fake_session(&root, "1790000006-0000", &ended(0));
        fake_session(&root, "1790000007-0000", &ended(0));
        assert_eq!(runs::prune(&root, 1).unwrap(), 1);
        assert!(left().contains(&"1790000007-0000".to_string()));
        assert_eq!(runs::prune(&root, 0).unwrap(), 1);
        #[cfg(target_os = "linux")]
        assert_eq!(left(), ["1790000003-0000", "1790000004-0000"]);
        let _ = sup.kill();
        let _ = sup.wait();
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ls_keeps_an_old_live_session_past_many_ended_ones() {
        let root = short_temp_root_for_sun_path_limit("ls-live");
        let live = "1790000000-0001";
        let _child = start(&root, live, "sleep 300");
        wait_for("the command", || meta(&root, live).pgid.is_some());
        let done = format!("started 1790000001\nended {}\nexit 0\n", runs::now() - ENDED_GRACE - 1);
        for n in 0..runs::MAX_LS_RUNS + 10 {
            fake_session(&root, &format!("{:010}-0000", 1790000001 + n), &done);
        }
        assert!(!ls(&root).unwrap().contains(live), "hidden before the prune");
        let id = "1800000000-0001";
        assert_eq!(client(&root, id, Some(start(&root, id, "exit 0")), None).wait().code, 0);
        assert_eq!(runs::run_ids(&root).unwrap(), [live, id]);
        assert!(ls(&root).unwrap().starts_with(&format!("{live} running detached ")));
        rm(&root, live).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn output_while_detached_never_blocks() {
        let root = short_temp_root_for_sun_path_limit("drain");
        let id = "1790000000-0001";
        let lines = "i=0; while [ $i -lt 3000 ]; do echo line-$i-0123456789012345678901234567890123456789; i=$((i+1)); done";
        let script = format!("{lines}; echo > m1; read a; {lines}; echo > m2; read b; echo got:$b; exit 4");
        let dir = root.join(id);
        let work = short_temp_root_for_sun_path_limit("drain-w");
        fs::create_dir_all(&work).unwrap();
        let child = create_test(&root, id, &strings(&["sh", "-c", &script]), Some(work.to_str().unwrap()));
        let child = child.unwrap().unwrap();
        wait_for("output with no client", || work.join("m1").exists());
        let mut stalled = UnixStream::connect(dir.join("sock")).unwrap();
        stalled.write_all(&encode(&Record::Hello(WIRE_VERSION))).unwrap();
        stalled.write_all(&encode(&Record::Size { cols: 80, rows: 24 })).unwrap();
        stalled.write_all(&encode(&Record::Data(b"\n".to_vec()))).unwrap();
        wait_for("output to a stalled client", || work.join("m2").exists());
        let mut b = client(&root, id, None, None);
        b.send("x\n");
        assert_eq!(b.wait().code, 4);
        assert!(b.output.text().contains("got:x"), "{:?}", b.output.text());
        drop((stalled, child));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn another_wire_version_never_displaces_the_attached_client() {
        let root = short_temp_root_for_sun_path_limit("version");
        let id = "1790000000-0001";
        let script = "read l; echo got:$l; read l; echo got:$l; exit 8";
        let mut a = client(&root, id, Some(start(&root, id, script)), None);
        let dir = root.join(id);
        wait_for("the attach", || dir.join("client").exists());
        wait_for("the command", || meta(&root, id).pgid.is_some());
        assert_eq!(meta(&root, id).proto, Some(WIRE_VERSION));

        let real = fs::read_to_string(dir.join("meta")).unwrap();
        let ours = format!("proto {WIRE_VERSION}\n");
        for (text, theirs) in [(real.replace(&ours, "proto 200\n"), "proto 200"), (real.replace(&ours, ""), "proto none")] {
            fs::write(dir.join("meta"), text).unwrap();
            let done = client(&root, id, None, None).wait();
            assert_eq!(done.code, VERSION_EXIT);
            let note = done.note.unwrap();
            assert!(note.contains(&format!("({theirs}, this is {WIRE_VERSION}); end it with session rm")), "{note}");
        }
        fs::write(dir.join("meta"), &real).unwrap();
        a.send("x\n");
        a.wait_output("got:x");

        let dial = || {
            let s = UnixStream::connect(dir.join("sock")).unwrap();
            s.set_read_timeout(Some(HELLO_WAIT + Duration::from_secs(5))).unwrap();
            s
        };
        let answer = |mut s: UnixStream| {
            let mut got = Vec::new();
            s.read_to_end(&mut got).expect("closed by the supervisor");
            got
        };
        let mut s = dial();
        s.write_all(&encode(&Record::Hello(WIRE_VERSION + 1))).unwrap();
        assert_eq!(answer(s), encode(&Record::Hello(WIRE_VERSION)));
        let mut s = dial();
        s.write_all(&encode(&Record::Data(b"y\n".to_vec()))).unwrap();
        assert_eq!(answer(s), b"");
        let t = Instant::now();
        assert_eq!(answer(dial()), b"");
        assert!(t.elapsed() >= HELLO_WAIT - Duration::from_millis(200), "{:?}", t.elapsed());
        assert!(dir.join("client").exists(), "still attached");

        a.send("z\n");
        assert_eq!(a.wait().code, 8);
        assert!(a.output.text().contains("got:z"), "{:?}", a.output.text());

        fake_session(&root, "1790000000-0002", "started 1790000000\nended 1790000001\nexit 3\n");
        assert_eq!(client(&root, "1790000000-0002", None, None).wait(), Done { code: 3, note: None });
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rm_ends_a_running_session() {
        let root = short_temp_root_for_sun_path_limit("rm");
        let id = "1790000000-0001";
        let _child = start(&root, id, "sleep 300");
        wait_for("the command", || meta(&root, id).pgid.is_some());
        wait_for("running in ls", || ls(&root).unwrap().starts_with(&format!("{id} running detached ")));
        let pgid = meta(&root, id).pgid.unwrap();
        rm(&root, id).unwrap();
        assert!(!root.join(id).exists());
        assert!(runs::proc_stat(pgid).is_none(), "command {pgid} still there");
        assert_eq!(rm(&root, id).unwrap_err().kind(), io::ErrorKind::NotFound);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rm_of_an_unknown_session_is_no_session() {
        let root = short_temp_root_for_sun_path_limit("rmcode");
        let id = "1790000000-0001";
        fake_session(&root, id, "started 1790000000\nended 1790000001\nexit 0\n");
        assert_eq!(rm_code(&root, id), control::EXIT_OK);
        assert!(!root.join(id).exists());
        assert_eq!(rm_code(&root, id), NO_SESSION_EXIT);
        assert_eq!(rm_code(&root, "1790000000-0002"), NO_SESSION_EXIT);
        let _ = fs::remove_dir_all(&root);
    }
}
