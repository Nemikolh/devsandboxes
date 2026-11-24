//! `devsandbox endpoint <instance> <name>`: this process's stdin and stdout
//! piped to an instance's endpoint, through the daemon's `endpoint.open`
//! (docs/reference/api.md, *Endpoints*), like `ssh -W`: a transport any
//! client can spawn. Stdout carries the endpoint's bytes and nothing else;
//! errors and warnings go to stderr. The daemon wakes a stopped instance
//! first unless `--no-start`; its start's output stays in the daemon
//! (`serve.log`, the build log), so nothing reaches stdout before the
//! endpoint's bytes.

use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::commands::resolve_instance;
use crate::serve::client::{self, Conn};
use crate::serve::endpoint::Stream;
use crate::serve::machines::{Where, parse_name};
use crate::state::State;

pub fn endpoint(instance: &str, name: &str, start: bool) -> Result<()> {
    if client::in_process() {
        bail!("`devsandbox endpoint` needs devsandbox serve, not --in-process");
    }
    let instance = local_name(instance)?;
    let key = resolve_instance(&State::load()?, &instance)?;
    let conn = client::connect(&crate::serve::endpoint::socket_dir()?, "cli")
        .context("`devsandbox endpoint` needs devsandbox serve")?;
    let (stream, early) = open(conn, &key, name, start)?;
    pipe(io::stdin(), io::stdout().lock(), stream, &early)
}

/// The instance part of `arg`: a bare name or `@/<name>`; a machine's
/// endpoints aren't reachable yet.
fn local_name(arg: &str) -> Result<String> {
    match parse_name(arg)? {
        (Where::Machine(_), _) => bail!("endpoints on a machine: {}", crate::NOT_SUPPORTED_YET),
        (_, name) => Ok(name),
    }
}

/// `endpoint.open` for `instance` (its exact `state.toml` key) on `conn`,
/// woken first when `start`: the endpoint's stream and the bytes of it read
/// with the answer, or the daemon's refusal as the error.
pub(crate) fn open(mut conn: Conn, instance: &str, name: &str, start: bool) -> Result<(Stream, Vec<u8>)> {
    let r = conn.call("endpoint.open", json!({ "instance": instance, "name": name, "start": start }))?;
    if let Some(e) = r.error {
        bail!("{}", e.message);
    }
    Ok(conn.into_stream())
}

/// Copy `input` to `stream` (its EOF a half-close of the stream's write
/// side) and `early`, then `stream`, to `output`, flushed per read, until
/// the stream ends. A closed `output` (EPIPE) ends it quietly: the reader
/// is done. The input side's thread is left behind, blocked on a read the
/// process's exit ends.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machines_instance_is_refused() {
        let e = local_name("box/web").unwrap_err().to_string();
        assert!(e.contains("endpoints on a machine") && e.contains(crate::NOT_SUPPORTED_YET), "{e}");
        assert_eq!(local_name("web").unwrap(), "web");
        assert_eq!(local_name("@/web").unwrap(), "web");
        assert!(local_name("box/").is_err());
    }

    /// Input reaches the endpoint, its EOF as a half-close; the early bytes
    /// and the endpoint's come out in order, and the endpoint's EOF ends it.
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

    /// The endpoint ending first ends the pipe though input is still open.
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
}
