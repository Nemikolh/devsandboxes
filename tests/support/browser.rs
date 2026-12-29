//! A paired browser for the end to end tests: what the web dashboard's page
//! does against a real `devsandbox serve-web`, over plain sockets. It has
//! the daemon start that server and pairs ([`Browser::new`], given what runs
//! the CLI), ends sessions and opens terminals ([`Tab`], a WebSocket). Every
//! read has a deadline.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const WITHIN: Duration = Duration::from_secs(20);

pub struct Browser {
    at: String,
    pub id: String,
    pub token: String,
}

fn sent(at: &str, head: &str, body: &str) -> TcpStream {
    let mut stream = TcpStream::connect(at).unwrap_or_else(|e| panic!("no web server on {at}: {e}"));
    stream.set_read_timeout(Some(WITHIN)).unwrap();
    stream.write_all(format!("{head}\r\nHost: {at}\r\nOrigin: http://{at}\r\n{body}").as_bytes()).unwrap();
    stream
}

fn post(at: &str, path: &str, cookie: &str, body: &Value) -> (u16, String, Value) {
    let body = body.to_string();
    let rest = format!("Cookie: {cookie}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let mut answer = String::new();
    sent(at, &format!("POST {path} HTTP/1.1"), &rest).read_to_string(&mut answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
    (status(head), head.to_string(), serde_json::from_str(body).unwrap_or(Value::Null))
}

fn status(head: &str) -> u16 {
    head.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or_else(|| panic!("no status: {head}"))
}

fn cookie(head: &str, name: &str) -> String {
    let set = head.lines().filter_map(|l| l.strip_prefix("Set-Cookie: "));
    let found = set.filter_map(|c| c.split(';').next()?.strip_prefix(name)?.strip_prefix('=')).find(|v| !v.is_empty());
    found.unwrap_or_else(|| panic!("no {name} cookie: {head}")).to_string()
}

impl Browser {
    pub fn new(devsandbox: &dyn Fn(&[&str]) -> String) -> Browser {
        let asked = |args: &[&str]| serde_json::from_str::<Value>(&devsandbox(args)).unwrap()["data"].take();
        let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port().to_string();
        devsandbox(&["web", "start", "--reach", "local", "--port", &free]);
        let deadline = Instant::now() + WITHIN;
        let at = loop {
            let status = asked(&["web", "status", "--json"]);
            let url = status["urls"][0].as_str().unwrap_or_default();
            let at = url.trim_start_matches("http://").trim_end_matches('/').to_string();
            if !at.is_empty() && TcpStream::connect(&at).is_ok() {
                break at;
            }
            assert!(Instant::now() < deadline, "no web server: {status}");
            std::thread::sleep(Duration::from_millis(50));
        };
        let (_, head, opened) = post(&at, "/api/pair", "", &json!({}));
        let asking = format!("devsandbox_pair={}", cookie(&head, "devsandbox_pair"));
        devsandbox(&["web", "approve", opened["code"].as_str().unwrap_or_else(|| panic!("no code: {head} {opened}"))]);
        let (_, head, waited) = post(&at, "/api/pair/wait", &asking, &json!({}));
        assert_eq!(waited, json!({"state": "approved"}));
        let id = asked(&["web", "devices", "--json"])["devices"][0]["id"].as_str().unwrap().to_string();
        Browser { at, id, token: cookie(&head, "devsandbox_web") }
    }

    fn cookie(&self) -> String {
        format!("devsandbox_web={}", self.token)
    }

    #[allow(dead_code, reason = "not every test ends a session from the page")]
    pub fn ends(&self, instance: &str, session: &str) -> (u16, Value) {
        let (status, _, body) = post(&self.at, "/api/sessions/end", &self.cookie(), &json!({"instance": instance, "session": session}));
        (status, body)
    }

    pub fn terminal(&self, instance: &str, session: &str) -> Result<Tab, u16> {
        let rest = format!(
            "Cookie: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n",
            self.cookie()
        );
        let mut stream = sent(&self.at, &format!("GET /api/terminal?instance={instance}&session={session}&cols=80&rows=24 HTTP/1.1"), &rest);
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0u8];
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        match status(&String::from_utf8_lossy(&head)) {
            101 => Ok(Tab { stream, shown: String::new() }),
            refused => Err(refused),
        }
    }
}

pub struct Tab {
    stream: TcpStream,
    shown: String,
}

impl Tab {
    fn read(&mut self) -> (u8, Vec<u8>) {
        let mut head = [0u8; 2];
        self.stream.read_exact(&mut head).unwrap_or_else(|e| panic!("{e} after:\n{}", self.shown));
        let mut long = [0u8; 8];
        let len = match head[1] & 0x7f {
            126 => {
                self.stream.read_exact(&mut long[6..]).unwrap();
                u64::from_be_bytes(long)
            }
            127 => {
                self.stream.read_exact(&mut long).unwrap();
                u64::from_be_bytes(long)
            }
            short => u64::from(short),
        };
        let mut payload = vec![0u8; len as usize];
        self.stream.read_exact(&mut payload).unwrap();
        (head[0] & 0x0f, payload)
    }

    pub fn types(&mut self, keys: &str) {
        let message = json!({"type": "input", "data": keys}).to_string();
        assert!(message.len() < 126, "one short frame");
        let mut frame = vec![0x81, 0x80 | message.len() as u8, 0, 0, 0, 0];
        frame.extend(message.as_bytes());
        self.stream.write_all(&frame).unwrap();
    }

    #[track_caller]
    pub fn shows(&mut self, text: &str) {
        let deadline = Instant::now() + WITHIN;
        while !self.shown.contains(text) {
            assert!(Instant::now() < deadline, "no {text:?} in:\n{}", self.shown);
            match self.read() {
                (0x1, payload) => self.shown.push_str(&String::from_utf8_lossy(&payload)),
                (0x8, payload) => panic!("closed ({}) before {text:?}:\n{}", String::from_utf8_lossy(&payload[2..]), self.shown),
                _ => {}
            }
        }
    }

    #[allow(dead_code, reason = "not every test sees a terminal closed")]
    pub fn closed(mut self) -> (u16, String) {
        loop {
            if let (0x8, payload) = self.read() {
                return (u16::from_be_bytes([payload[0], payload[1]]), String::from_utf8_lossy(&payload[2..]).into_owned());
            }
        }
    }
}
