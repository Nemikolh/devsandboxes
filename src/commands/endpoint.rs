//! `devsandbox endpoint [<machine>/]<instance> <name>`: this process's stdin
//! and stdout piped to an instance's endpoint, through the daemon's
//! `endpoint.open` (docs/reference/api.md, *Endpoints*), like `ssh -W`: a
//! transport any client can spawn. With a machine the instance is that
//! member's (exact name or id), opened by the daemon over the fleet; nothing
//! of it is read here. Stdout carries the endpoint's bytes and nothing else;
//! errors and warnings go to stderr. The daemon wakes a stopped instance
//! first unless `--no-start`; its start's output stays in the daemon
//! (`serve.log`, the build log), so nothing reaches stdout before the
//! endpoint's bytes. [`pipe`] ends with the endpoint's stream; the input
//! thread is left behind, blocked on a read the process's exit ends.
//!
//! `--listen <path>` serves the endpoint on a unix socket of this host
//! instead, for clients that connect rather than spawn (`codex --remote
//! unix://<path>`): [`serve`] opens one endpoint stream per accepted
//! connection, on its own daemon connection, and [`splice`]s the two until
//! both directions end. A refused open closes that connection only; at most
//! [`MAX_CONNECTIONS`] are spliced at once; a failed accept is logged and
//! retried. The endpoint's name is checked against a local instance's record
//! and the daemon reached once up front, so a setup that can't work fails
//! before listening. [`bind`] refuses a path that holds anything but a stale socket,
//! and one that appears while it binds; the socket is the fleet link's
//! ([`Socket`]), removed on exit while still its own. SIGINT and SIGTERM end
//! it (`run::cancel`).

use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::commands::resolve_instance;
use crate::commands::run::cancel;
use crate::serve::client::{self, Conn};
use crate::serve::endpoint::{Stream, accept_timeout};
use crate::serve::fleet::link::{Existing, Socket};
use crate::serve::machines::{Where, parse_name};
use crate::state::State;

pub(crate) const MAX_CONNECTIONS: usize = 64;

const STOP_POLL: Duration = Duration::from_millis(200);

pub fn endpoint(instance: &str, name: &str, start: bool, listen: Option<&Path>) -> Result<()> {
    if client::in_process() {
        bail!("`devsandbox endpoint` needs devsandbox serve, not --in-process");
    }
    let (machine, key) = match target_name(instance)? {
        (Some(machine), instance) => (Some(machine), instance),
        (None, instance) => {
            let state = State::load()?;
            let key = resolve_instance(&state, &instance)?;
            if listen.is_some() {
                declared(&state, &key, name)?;
            }
            (None, key)
        }
    };
    let dir = crate::serve::endpoint::socket_dir()?;
    let conn = client::connect(&dir, "cli").context("`devsandbox endpoint` needs devsandbox serve")?;
    let Some(path) = listen else {
        let (stream, early) = open(conn, machine.as_deref(), &key, name, start)?;
        return pipe(io::stdin(), io::stdout().lock(), stream, &early);
    };
    drop(conn);
    let guard = cancel::catch();
    let socket = bind(path)?;
    let label = match &machine {
        Some(machine) => format!("{machine}/{key}/{name}"),
        None => format!("{key}/{name}"),
    };
    eprintln!("listening on {} for {label}", path.display());
    let name = name.to_string();
    let opener = move || {
        let conn = client::connect(&dir, "cli").context("cannot reach devsandbox serve")?;
        open(conn, machine.as_deref(), &key, &name, start)
    };
    let served = serve(&socket, &label, MAX_CONNECTIONS, opener, cancel::requested);
    drop(socket);
    drop(guard);
    served
}

fn declared(state: &State, key: &str, name: &str) -> Result<()> {
    match state.instances.get(key) {
        Some(instance) => crate::endpoints::find(&instance.endpoints, key, name).map(|_| ()).map_err(anyhow::Error::msg),
        None => bail!("no instance `{key}`"),
    }
}

fn target_name(arg: &str) -> Result<(Option<String>, String)> {
    Ok(match parse_name(arg)? {
        (Where::Machine(machine), name) => (Some(machine), name),
        (_, name) => (None, name),
    })
}

pub(crate) fn open(mut conn: Conn, machine: Option<&str>, instance: &str, name: &str, start: bool) -> Result<(Stream, Vec<u8>)> {
    let mut params = json!({ "instance": instance, "name": name, "start": start });
    if let Some(machine) = machine {
        params["machine"] = json!(machine);
    }
    let r = conn.call("endpoint.open", params)?;
    if let Some(e) = r.error {
        bail!("{}", e.message);
    }
    Ok(conn.into_stream())
}

pub(crate) fn pipe(input: impl Read + Send + 'static, mut output: impl Write, stream: Stream, early: &[u8]) -> Result<()> {
    let up = stream.try_clone().context("cannot clone the endpoint stream")?;
    std::thread::Builder::new()
        .name("endpoint-up".into())
        .spawn(move || feed(input, up))
        .context("cannot start the endpoint's input thread")?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut chunk = early.to_vec();
    loop {
        if !chunk.is_empty() {
            match output.write_all(&chunk).and_then(|()| output.flush()) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(()),
                Err(e) => return Err(e).context("cannot write to stdout"),
            }
        }
        chunk.clear();
        match (&stream).read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => chunk.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e).context("the endpoint's stream broke"),
        }
    }
}

fn feed(mut input: impl Read, up: Stream) {
    let _ = io::copy(&mut input, &mut &up);
    let _ = up.shutdown(Shutdown::Write);
}

pub(crate) fn bind(path: &Path) -> Result<Socket> {
    let existing = match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Existing::Refuse,
        Err(e) => return Err(e).with_context(|| format!("cannot inspect {}", path.display())),
        Ok(m) if !m.file_type().is_socket() => bail!("{} exists and is not a socket", path.display()),
        Ok(_) => match UnixStream::connect(path) {
            Ok(_) => bail!("{} is in use", path.display()),
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => Existing::Replace,
            Err(e) => return Err(e).with_context(|| format!("cannot check {}", path.display())),
        },
    };
    Socket::place(path, existing)
}

struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(live: &Arc<AtomicUsize>, cap: usize) -> Option<Slot> {
        if live.fetch_add(1, Ordering::SeqCst) >= cap {
            live.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Slot(live.clone()))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) fn serve(
    socket: &Socket,
    label: &str,
    cap: usize,
    open: impl Fn() -> Result<(Stream, Vec<u8>)> + Send + Sync + 'static,
    stop: impl Fn() -> bool,
) -> Result<()> {
    let open = Arc::new(open);
    let live = Arc::new(AtomicUsize::new(0));
    while !stop() {
        let client = match accept_timeout(&socket.listener, STOP_POLL) {
            Ok(Some(client)) => client,
            Ok(None) => continue,
            Err(e) => {
                eprintln!("{label}: accept failed: {e}");
                std::thread::sleep(STOP_POLL);
                continue;
            }
        };
        let Some(slot) = Slot::take(&live, cap) else {
            eprintln!("{label}: {cap} connections already open, closing a new one");
            continue;
        };
        let (open, who) = (open.clone(), label.to_string());
        let spawned = std::thread::Builder::new().name("endpoint-conn".into()).spawn(move || {
            let _slot = slot;
            match open() {
                Ok((stream, early)) => splice(client, stream, &early),
                Err(e) => eprintln!("{who}: {e:#}"),
            }
        });
        if let Err(e) = spawned {
            eprintln!("{label}: cannot start a connection's thread: {e}");
        }
    }
    Ok(())
}

pub(crate) fn splice(client: Stream, endpoint: Stream, early: &[u8]) {
    let (Ok(client2), Ok(endpoint2)) = (client.try_clone(), endpoint.try_clone()) else { return };
    let early = early.to_vec();
    let down = std::thread::Builder::new().name("endpoint-down".into()).spawn(move || {
        match (&client2).write_all(&early).and_then(|()| io::copy(&mut &endpoint2, &mut &client2)) {
            Ok(_) => {
                let _ = client2.shutdown(Shutdown::Write);
            }
            Err(_) => cut(&client2, &endpoint2),
        }
    });
    let Ok(down) = down else {
        cut(&client, &endpoint);
        return;
    };
    match io::copy(&mut &client, &mut &endpoint) {
        Ok(_) => {
            let _ = endpoint.shutdown(Shutdown::Write);
        }
        Err(_) => cut(&client, &endpoint),
    }
    let _ = down.join();
}

fn cut(client: &Stream, endpoint: &Stream) {
    let _ = client.shutdown(Shutdown::Both);
    let _ = endpoint.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_prefix_names_the_remote_instance() {
        assert_eq!(target_name("box/web").unwrap(), (Some("box".into()), "web".into()));
        assert_eq!(target_name("box/id-123").unwrap(), (Some("box".into()), "id-123".into()));
        assert_eq!(target_name("web").unwrap(), (None, "web".into()));
        assert_eq!(target_name("@/web").unwrap(), (None, "web".into()), "this host");
        assert!(target_name("box/").is_err());
    }

    #[test]
    fn bytes_go_both_ways_and_each_eof_is_passed_on() {
        let (stream, far) = Stream::pair().unwrap();
        let (input, input_far) = Stream::pair().unwrap();
        let (output, output_far) = Stream::pair().unwrap();
        let piped = std::thread::spawn(move || pipe(input, output, stream, b"hi "));
        (&input_far).write_all(b"up").unwrap();
        input_far.shutdown(Shutdown::Write).unwrap();
        let mut got = Vec::new();
        (&far).read_to_end(&mut got).unwrap();
        assert_eq!(got, b"up");
        (&far).write_all(b"down").unwrap();
        drop(far);
        piped.join().unwrap().unwrap();
        let mut got = Vec::new();
        (&output_far).read_to_end(&mut got).unwrap();
        assert_eq!(got, b"hi down");
    }

    #[test]
    fn the_endpoints_eof_ends_it_with_input_open() {
        let (stream, far) = Stream::pair().unwrap();
        let (input, _input_far) = Stream::pair().unwrap();
        let (output, output_far) = Stream::pair().unwrap();
        let piped = std::thread::spawn(move || pipe(input, output, stream, b""));
        (&far).write_all(b"bye").unwrap();
        far.shutdown(Shutdown::Write).unwrap();
        piped.join().unwrap().unwrap();
        let mut got = Vec::new();
        (&output_far).read_to_end(&mut got).unwrap();
        assert_eq!(got, b"bye");
    }

    #[test]
    fn a_closed_output_ends_it_quietly() {
        let (stream, far) = Stream::pair().unwrap();
        let (input, _input_far) = Stream::pair().unwrap();
        let (output, output_far) = Stream::pair().unwrap();
        drop(output_far);
        let piped = std::thread::spawn(move || pipe(input, output, stream, b""));
        (&far).write_all(b"lost").unwrap();
        piped.join().unwrap().unwrap();
    }

    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dsv-ep-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct Serving {
        path: PathBuf,
        stop: Arc<AtomicBool>,
        served: Option<std::thread::JoinHandle<Result<()>>>,
    }

    impl Drop for Serving {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(served) = self.served.take() {
                served.join().unwrap().unwrap();
            }
        }
    }

    fn serving(tag: &str, cap: usize, open: impl Fn() -> Opened + Send + Sync + 'static) -> Serving {
        let path = scratch(tag).join("l.sock");
        let socket = bind(&path).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let served = std::thread::spawn(move || serve(&socket, "web/agent", cap, open, || stopped.load(Ordering::SeqCst)));
        Serving { path, stop, served: Some(served) }
    }

    type Opened = Result<(Stream, Vec<u8>)>;

    fn daemon(early: &'static [u8]) -> (impl Fn() -> Opened + Send + Sync + 'static, mpsc::Receiver<Stream>) {
        let (tx, rx) = mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        let open = move || {
            let (near, far) = Stream::pair()?;
            tx.lock().unwrap().send(far)?;
            Ok((near, early.to_vec()))
        };
        (open, rx)
    }

    fn read_n(stream: &Stream, n: usize) -> Vec<u8> {
        let mut got = vec![0u8; n];
        (&*stream).read_exact(&mut got).unwrap();
        got
    }

    #[test]
    fn each_connection_gets_its_own_open_and_bytes_dont_mix() {
        let (open, opens) = daemon(b"");
        let s = serving("two", MAX_CONNECTIONS, open);
        let a = UnixStream::connect(&s.path).unwrap();
        let far_a = opens.recv().unwrap();
        let b = UnixStream::connect(&s.path).unwrap();
        let far_b = opens.recv().unwrap();
        (&a).write_all(b"from a").unwrap();
        (&b).write_all(b"from b").unwrap();
        assert_eq!(read_n(&far_b, 6), b"from b");
        assert_eq!(read_n(&far_a, 6), b"from a");
        (&far_a).write_all(b"to a").unwrap();
        (&far_b).write_all(b"to b").unwrap();
        assert_eq!(read_n(&a, 4), b"to a");
        assert_eq!(read_n(&b, 4), b"to b");
        assert!(opens.try_recv().is_err());
    }

    #[test]
    fn half_closes_are_passed_on_both_ways_after_the_early_bytes() {
        let (open, opens) = daemon(b"hi ");
        let s = serving("half", MAX_CONNECTIONS, open);
        let client = UnixStream::connect(&s.path).unwrap();
        let far = opens.recv().unwrap();
        (&client).write_all(b"up").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut got = Vec::new();
        (&far).read_to_end(&mut got).unwrap();
        assert_eq!(got, b"up");
        (&far).write_all(b"down").unwrap();
        far.shutdown(Shutdown::Write).unwrap();
        let mut got = Vec::new();
        (&client).read_to_end(&mut got).unwrap();
        assert_eq!(got, b"hi down");

        let client = UnixStream::connect(&s.path).unwrap();
        let far = opens.recv().unwrap();
        far.shutdown(Shutdown::Write).unwrap();
        let mut got = Vec::new();
        (&client).read_to_end(&mut got).unwrap();
        assert_eq!(got, b"hi ");
        (&client).write_all(b"late").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut got = Vec::new();
        (&far).read_to_end(&mut got).unwrap();
        assert_eq!(got, b"late");
    }

    #[test]
    fn a_refused_open_closes_only_that_connection() {
        let (open, opens) = daemon(b"");
        let first = AtomicBool::new(true);
        let s = serving("refused", MAX_CONNECTIONS, move || {
            if first.swap(false, Ordering::SeqCst) {
                bail!("no endpoint `agent`");
            }
            open()
        });
        let refused = UnixStream::connect(&s.path).unwrap();
        let mut got = Vec::new();
        (&refused).read_to_end(&mut got).unwrap();
        assert!(got.is_empty());
        let client = UnixStream::connect(&s.path).unwrap();
        let far = opens.recv().unwrap();
        (&far).write_all(b"ok").unwrap();
        assert_eq!(read_n(&client, 2), b"ok");
    }

    #[test]
    fn a_connection_over_the_cap_is_closed() {
        let (open, opens) = daemon(b"");
        let s = serving("cap", 1, open);
        let held = UnixStream::connect(&s.path).unwrap();
        let far = opens.recv().unwrap();
        let over = UnixStream::connect(&s.path).unwrap();
        let mut got = Vec::new();
        (&over).read_to_end(&mut got).unwrap();
        assert!(got.is_empty());
        assert!(opens.try_recv().is_err());
        (&far).write_all(b"still").unwrap();
        assert_eq!(read_n(&held, 5), b"still");
    }

    #[test]
    fn the_socket_is_private_and_removed_on_drop_only_while_its_own() {
        let path = scratch("own").join("l.sock");
        let socket = bind(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        drop(socket);
        assert!(!path.exists());

        let socket = bind(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "someone else's").unwrap();
        drop(socket);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "someone else's");
    }

    #[test]
    fn a_stale_socket_is_replaced_and_a_live_one_or_a_file_refused() {
        let dir = scratch("existing");
        let path = dir.join("l.sock");
        drop(UnixListener::bind(&path).unwrap());
        let socket = bind(&path).unwrap();
        assert!(UnixStream::connect(&path).is_ok());

        let e = bind(&path).err().unwrap().to_string();
        assert!(e.contains("is in use"), "{e}");
        drop(socket);

        std::fs::write(&path, "data").unwrap();
        let e = bind(&path).err().unwrap().to_string();
        assert!(e.contains("is not a socket"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "data");
    }

    #[test]
    fn a_path_that_appears_while_binding_is_kept_not_replaced() {
        let dir = scratch("appeared");
        let path = dir.join("l.sock");
        std::fs::write(&path, "theirs").unwrap();
        let e = Socket::place(&path, Existing::Refuse).err().unwrap().to_string();
        assert!(e.contains("already exists"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs");

        std::fs::remove_file(&path).unwrap();
        let first = Socket::place(&path, Existing::Refuse).unwrap();
        assert!(Socket::place(&path, Existing::Refuse).is_err());
        assert!(UnixStream::connect(&path).is_ok());
        drop(first);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "no temp file left");
    }

    #[test]
    fn a_path_too_long_for_a_socket_is_refused_naming_it() {
        let dir = scratch("long");
        let path = dir.join(format!("{}.sock", "x".repeat(crate::serve::fleet::link::max_socket_path())));
        let e = bind(&path).err().unwrap().to_string();
        assert!(e.contains(&path.display().to_string()) && e.contains("too long for a unix socket"), "{e}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn a_panicking_connection_frees_its_slot() {
        let (open, opens) = daemon(b"");
        let first = AtomicBool::new(true);
        let s = serving("panic", 1, move || {
            if first.swap(false, Ordering::SeqCst) {
                panic!("the open blew up");
            }
            open()
        });
        let lost = UnixStream::connect(&s.path).unwrap();
        let mut got = Vec::new();
        (&lost).read_to_end(&mut got).unwrap();
        let client = UnixStream::connect(&s.path).unwrap();
        let far = opens.recv().unwrap();
        (&far).write_all(b"ok").unwrap();
        assert_eq!(read_n(&client, 2), b"ok");
    }

    #[test]
    fn an_undeclared_endpoint_is_refused_listing_the_declared_ones() {
        let state: State = toml::from_str(
            "[instance.web]\nsandbox = \"web\"\ncontainer = \"devsandbox-web\"\nfolder = \"/w\"\nworkspace = \"/w\"\n\
             created_unix = 1\n\
             [[instance.web.endpoints]]\nname = \"agent\"\ncommand = [\"/bin/agent\"]\n\
             [[instance.web.endpoints]]\nname = \"zidane\"\nsocket = \"/run/zidane.sock\"\n\
             [instance.bare]\nsandbox = \"web\"\ncontainer = \"devsandbox-bare\"\nfolder = \"/w\"\nworkspace = \"/w\"\n\
             created_unix = 1\n",
        )
        .unwrap();
        declared(&state, "web", "agent").unwrap();
        let e = declared(&state, "web", "nope").unwrap_err().to_string();
        assert_eq!(e, "`web` has no endpoint `nope`: it declares `agent`, `zidane`");
        let e = declared(&state, "bare", "agent").unwrap_err().to_string();
        assert_eq!(e, "`bare` has no endpoint `agent`: it declares none");
    }
}
