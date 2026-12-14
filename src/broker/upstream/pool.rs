//! Idle upstream connections kept for pass-through requests
//! ([`super::Request::passthrough`]): a connection goes back once its
//! response body has ended where its framing says, nothing read past it,
//! and comes out for the next bodiless `GET`/`HEAD` to the same authority
//! within [`IDLE_FOR`]. At most [`MAX_IDLE`] per authority; a reused one
//! that fails before an answer is retried once on a new connection by the
//! caller. Nothing credentialed ever uses it.

use std::collections::HashMap;
use std::io::{self, BufReader, Read};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::{ClientConnection, StreamOwned};

use crate::broker::body::BodyReader;
use crate::broker::head::Framing;

pub type Tls = StreamOwned<ClientConnection, TcpStream>;

pub const IDLE_FOR: Duration = Duration::from_secs(30);

pub const MAX_IDLE: usize = 8;

#[derive(Default)]
pub struct Pool(Mutex<HashMap<String, Vec<(Instant, Tls)>>>);

impl Pool {
    pub fn take(&self, authority: &str) -> Option<Tls> {
        let mut idle = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let conns = idle.get_mut(authority)?;
        conns.retain(|(since, _)| since.elapsed() < IDLE_FOR);
        let conn = conns.pop().map(|(_, tls)| tls);
        if conns.is_empty() {
            idle.remove(authority);
        }
        conn
    }

    fn put(&self, authority: &str, tls: Tls) {
        let mut idle = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let conns = idle.entry(authority.to_string()).or_default();
        conns.retain(|(since, _)| since.elapsed() < IDLE_FOR);
        if conns.len() >= MAX_IDLE {
            conns.remove(0);
        }
        conns.push((Instant::now(), tls));
    }

    #[cfg(test)]
    pub fn idle(&self, authority: &str) -> usize {
        self.0.lock().unwrap().get(authority).map_or(0, Vec::len)
    }
}

pub struct Returning {
    body: Option<BodyReader<BufReader<Tls>>>,
    pool: Arc<Pool>,
    authority: String,
}

impl Returning {
    pub fn new(conn: BufReader<Tls>, framing: Framing, pool: Arc<Pool>, authority: String) -> Returning {
        let mut r = Returning { body: Some(BodyReader::new(conn, framing)), pool, authority };
        r.give_back();
        r
    }

    fn give_back(&mut self) {
        if !self.body.as_ref().is_some_and(BodyReader::is_done) {
            return;
        }
        let conn = self.body.take().map(BodyReader::into_inner);
        if let Some(conn) = conn.filter(|c| c.buffer().is_empty()) {
            self.pool.put(&self.authority, conn.into_inner());
        }
    }
}

impl Read for Returning {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(body) = self.body.as_mut() else { return Ok(0) };
        let n = body.read(buf)?;
        self.give_back();
        Ok(n)
    }
}
