use std::io::{Read, Write};
use std::net::Shutdown;
use std::ops::DerefMut;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};

use super::*;

const LIMIT: usize = 64 * 1024;

#[derive(Default)]
pub(crate) struct Clear {
    inbox: Vec<u8>,
    outbox: Vec<u8>,
    eof: bool,
}

impl Tls for Clear {
    fn receive(&mut self, rd: &mut dyn Read) -> io::Result<usize> {
        let mut buf = [0u8; CHUNK];
        let n = rd.read(&mut buf)?;
        self.eof |= n == 0;
        self.inbox.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn transmit(&mut self, wr: &mut dyn Write) -> io::Result<usize> {
        let n = wr.write(&self.outbox)?;
        self.outbox.drain(..n);
        Ok(n)
    }

    fn read_plain(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.inbox.is_empty() {
            return if self.eof { Ok(0) } else { Err(io::ErrorKind::WouldBlock.into()) };
        }
        let n = buf.len().min(self.inbox.len());
        buf[..n].copy_from_slice(&self.inbox[..n]);
        self.inbox.drain(..n);
        Ok(n)
    }

    fn write_plain(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(LIMIT.saturating_sub(self.outbox.len()));
        self.outbox.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn wants_receive(&self) -> bool {
        self.inbox.is_empty()
    }

    fn wants_transmit(&self) -> bool {
        !self.outbox.is_empty()
    }

    fn close(&mut self) {}
}

pub(crate) fn bridge<T, D, S>(mut tls: T, mut sock: S, early: Vec<u8>) -> (UnixStream, JoinHandle<io::Result<End>>)
where
    T: DerefMut<Target = ConnectionCommon<D>> + Send + 'static,
    S: Socket + Send + 'static,
{
    let (app, mut inner) = UnixStream::pair().unwrap();
    let pumped = thread::spawn(move || {
        let tls = Side { tls: &mut *tls, sock: &mut sock, early };
        let clear = Side { tls: &mut Clear::default(), sock: &mut inner, early: Vec::new() };
        pump(tls, clear, Bounds { idle: Duration::from_secs(60), max: MAX_SESSION })
    });
    (app, pumped)
}

pub(crate) fn pattern(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed).wrapping_add((i >> 13) as u8)).collect()
}

pub(crate) fn read_all(mut from: UnixStream) -> JoinHandle<Vec<u8>> {
    from.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    thread::spawn(move || {
        let mut got = Vec::new();
        from.read_to_end(&mut got).unwrap();
        got
    })
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/broker").join(name)
}

fn configs() -> (Arc<ServerConfig>, Arc<ClientConfig>) {
    let provider = || Arc::new(rustls::crypto::ring::default_provider());
    let chain = CertificateDer::pem_file_iter(fixture("localhost.pem")).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    let key = PrivateKeyDer::from_pem_file(fixture("localhost.key")).unwrap();
    let server = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_file(fixture("ca.pem")).unwrap()).unwrap();
    let client = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (Arc::new(server), Arc::new(client))
}

fn client_tls(config: &Arc<ClientConfig>) -> ClientConnection {
    ClientConnection::new(config.clone(), ServerName::try_from("localhost").unwrap()).unwrap()
}

const LONG: Bounds = Bounds { idle: Duration::from_secs(60), max: MAX_SESSION };

struct Line {
    client: UnixStream,
    server: UnixStream,
    middle: JoinHandle<io::Result<End>>,
    ends: [JoinHandle<io::Result<End>>; 2],
}

fn handshaken(server: &Arc<ServerConfig>, client: &Arc<ClientConfig>) -> ((ClientConnection, UnixStream), (ServerConnection, UnixStream)) {
    let (mut c_sock, mut s_sock) = UnixStream::pair().unwrap();
    let mut s = ServerConnection::new(server.clone()).unwrap();
    let serving = thread::spawn(move || {
        while s.is_handshaking() {
            s.complete_io(&mut s_sock).unwrap();
        }
        (s, s_sock)
    });
    let mut c = client_tls(client);
    while c.is_handshaking() {
        c.complete_io(&mut c_sock).unwrap();
    }
    ((c, c_sock), serving.join().unwrap())
}

fn line(bounds: Bounds, early: Vec<u8>) -> Line {
    let (server_config, client_config) = configs();
    let ((client_tls, to_middle), (mut facing_client, mut from_client)) = handshaken(&server_config, &client_config);
    let ((mut facing_server, mut to_server), (server_tls, from_middle)) = handshaken(&server_config, &client_config);
    let (client, client_end) = bridge(client_tls, to_middle, Vec::new());
    let (server, server_end) = bridge(server_tls, from_middle, Vec::new());
    let middle = thread::spawn(move || {
        let a = Side { tls: &mut *facing_client, sock: &mut from_client, early };
        let b = Side { tls: &mut *facing_server, sock: &mut to_server, early: Vec::new() };
        pump(a, b, bounds)
    });
    for s in [&client, &server] {
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(60))).unwrap();
    }
    Line { client, server, middle, ends: [client_end, server_end] }
}

impl Line {
    fn ended(self) -> End {
        let Line { client, server, middle, ends } = self;
        drop((client, server));
        let end = middle.join().unwrap().unwrap();
        for e in ends {
            e.join().unwrap().unwrap();
        }
        end
    }
}

#[test]
fn payloads_far_past_every_buffer_cross_both_ways_at_once_in_order() {
    let l = line(LONG, Vec::new());
    let up = pattern(1, 24 << 20);
    let down = pattern(2, 24 << 20);
    let read_exact = |from: &UnixStream, len: usize| {
        let mut from = from.try_clone().unwrap();
        thread::spawn(move || {
            let mut got = vec![0u8; len];
            from.read_exact(&mut got).unwrap();
            got
        })
    };
    let got_up = read_exact(&l.server, up.len());
    let got_down = read_exact(&l.client, down.len());
    let write = |to: &UnixStream, bytes: &[u8]| {
        let (mut to, bytes) = (to.try_clone().unwrap(), bytes.to_vec());
        thread::spawn(move || to.write_all(&bytes).unwrap())
    };
    for w in [write(&l.client, &up), write(&l.server, &down)] {
        w.join().unwrap();
    }
    assert!(got_up.join().unwrap() == up, "every byte, in order, client to upstream");
    assert!(got_down.join().unwrap() == down, "every byte, in order, upstream to client");
    l.client.shutdown(Shutdown::Write).unwrap();
    assert!(read_all(l.server.try_clone().unwrap()).join().unwrap().is_empty(), "the client's close reaches the upstream");
    assert_eq!(l.ended(), End::Client);
}

fn buffer(s: &UnixStream, option: libc::c_int) -> usize {
    let mut value: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let got = unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, option, (&raw mut value).cast(), &mut len) };
    assert_eq!(got, 0, "{}", io::Error::last_os_error());
    value as usize
}

#[test]
fn a_side_that_stops_reading_stops_the_other_being_read() {
    let l = line(LONG, Vec::new());
    let (a, b) = UnixStream::pair().unwrap();
    let hops = 4;
    let kernel = hops * (buffer(&a, libc::SO_SNDBUF) + buffer(&b, libc::SO_RCVBUF));
    let pumps = 3;
    let per_pump = CHUNK + LIMIT + 2 * CHUNK;
    let write = 64 * 1024;
    let bound = kernel + pumps * per_pump + write;
    let accepted = Arc::new(AtomicUsize::new(0));
    let counted = accepted.clone();
    let mut writer = l.client.try_clone().unwrap();
    let flood = thread::spawn(move || {
        let chunk = vec![7u8; write];
        for _ in 0..1024 {
            writer.write_all(&chunk).unwrap();
            counted.fetch_add(chunk.len(), Ordering::SeqCst);
        }
        writer.shutdown(Shutdown::Write).unwrap();
    });
    thread::sleep(Duration::from_millis(1500));
    let held = accepted.load(Ordering::SeqCst);
    assert!(
        held <= bound,
        "{held} bytes taken in while the upstream reads nothing, past {hops} socket pairs' buffers ({kernel}), \
         {pumps} pumps' carry and rustls buffers ({per_pump} each) and one write: the chain buffers without bound"
    );
    let got = read_all(l.server.try_clone().unwrap()).join().unwrap();
    flood.join().unwrap();
    assert_eq!(got.len(), 64 << 20);
    l.ended();
}

#[test]
fn either_side_closing_ends_both_after_what_it_sent() {
    for client_closes in [true, false] {
        let l = line(LONG, Vec::new());
        let (closer, other) = match client_closes {
            true => (&l.client, &l.server),
            false => (&l.server, &l.client),
        };
        (&*closer).write_all(b"last words").unwrap();
        closer.shutdown(Shutdown::Write).unwrap();
        let got = read_all(other.try_clone().unwrap()).join().unwrap();
        assert_eq!(got, b"last words", "client closes: {client_closes}");
        let closer_sees = read_all(closer.try_clone().unwrap()).join().unwrap();
        assert!(closer_sees.is_empty());
        let end = l.ended();
        assert_eq!(end, if client_closes { End::Client } else { End::Upstream });
    }
}

#[test]
fn a_session_ends_once_no_byte_moves_either_way_for_the_idle_bound() {
    let idle = Duration::from_millis(400);
    let l = line(Bounds { idle, max: MAX_SESSION }, Vec::new());
    let started = Instant::now();
    let mut client = l.client.try_clone().unwrap();
    let server = read_all(l.server.try_clone().unwrap());
    for _ in 0..8 {
        client.write_all(b".").unwrap();
        thread::sleep(Duration::from_millis(150));
    }
    let active = started.elapsed();
    assert_eq!(server.join().unwrap(), b"........", "a byte one way keeps the session up");
    assert!(started.elapsed() >= active && active > idle * 2);
    let quiet = started.elapsed() - active;
    assert!(quiet < Duration::from_secs(10), "{quiet:?}");
    assert!(read_all(l.client.try_clone().unwrap()).join().unwrap().is_empty());
    drop(client);
    assert_eq!(l.ended(), End::Idle);
}

#[test]
fn bytes_read_before_the_switch_go_first() {
    let l = line(LONG, b"early ".to_vec());
    (&l.client).write_all(b"then the rest").unwrap();
    l.client.shutdown(Shutdown::Write).unwrap();
    assert_eq!(read_all(l.server.try_clone().unwrap()).join().unwrap(), b"early then the rest");
    l.ended();
}

#[test]
fn a_session_ends_at_its_maximum_age_however_busy() {
    let max = Duration::from_millis(700);
    let l = line(Bounds { idle: Duration::from_secs(60), max }, Vec::new());
    let started = Instant::now();
    let mut client = l.client.try_clone().unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    let ticking = thread::spawn(move || {
        while !stopped.load(Ordering::SeqCst) && client.write_all(b".").is_ok() && started.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(50));
        }
    });
    let got = read_all(l.server.try_clone().unwrap()).join().unwrap();
    stop.store(true, Ordering::SeqCst);
    let took = started.elapsed();
    assert!(!got.is_empty() && took >= max && took < Duration::from_secs(10), "{} bytes, {took:?}", got.len());
    assert!(read_all(l.client.try_clone().unwrap()).join().unwrap().is_empty(), "the client's side is closed too");
    ticking.join().unwrap();
    assert_eq!(l.ended(), End::Aged);
}
