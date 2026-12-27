//! `devsbd daemon`'s proxy ports (docs/architecture/helper/in-container.md,
//! *Proxy ports*): the `HTTPS_PROXY` the container's tools use. A
//! `CONNECT host:443` to a host the port binds becomes an `HTTP_PROXY`
//! stream to the broker (intercept); every other target is dialed from the
//! container, directly or through the proxy it had (the broker file's
//! `proxy` entries), so the route never widens what the container reaches.
//! The intercept's `200` is written only once the host accepts the stream
//! (`broker::open`). A bound host with no route, or one the host doesn't
//! accept, gets a 503 saying why, except a fallback host (the package
//! cache's), which is dialed like an unbound one.
//!
//! The protocol itself, shared with the daemon's own proxy, is
//! [`crate::httpproxy`]'s.

use std::io::{self, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicU32;
use std::sync::Arc;

use crate::broker::{respond, Route};
use crate::httpproxy::{open_forward, open_tunnel, parse_request, read_head, relay, Request, Upstreams, ESTABLISHED, HEAD_TIMEOUT};
use crate::proto::ProxyHeader;

pub const CONTAINERS: &str = "the container's";

pub struct ProxyPort {
    pub hosts: Vec<String>,
    pub fallback: Vec<String>,
    pub upstreams: Arc<Upstreams>,
}

pub fn serve(listener: TcpListener, port: &Arc<ProxyPort>, route: &Route, ids: &Arc<AtomicU32>) {
    for conn in crate::handoff::incoming(&listener) {
        let (port, route, ids) = (Arc::clone(port), Arc::clone(route), Arc::clone(ids));
        std::thread::spawn(move || handle(conn, &port, &route, &ids));
    }
}

fn handle(mut conn: TcpStream, port: &ProxyPort, route: &Route, ids: &AtomicU32) {
    let _ = conn.set_nodelay(true);
    let _ = conn.set_read_timeout(Some(HEAD_TIMEOUT));
    let head = match read_head(&mut conn) {
        Ok(head) => head,
        Err(e) if e.kind() == io::ErrorKind::InvalidData => return respond(conn, "400 Bad Request", &format!("{e}\n")),
        Err(_) => return,
    };
    let request = match parse_request(&head) {
        Ok(request) => request,
        Err(why) => return respond(conn, "400 Bad Request", &format!("{why}\n")),
    };
    let _ = conn.set_read_timeout(None);
    match request {
        Request::Connect { host, port: 443 } if port.hosts.contains(&host) => {
            let header = ProxyHeader::Intercept { host: host.clone(), port: 443 }.encode();
            let (conn, body) = match crate::broker::open(route, ids, conn, &header, ESTABLISHED) {
                Ok(()) => return,
                Err(refused) => refused,
            };
            if port.fallback.contains(&host) {
                return tunnel(conn, &port.upstreams, &host, 443);
            }
            respond(conn, "503 Service Unavailable", &body);
        }
        Request::Connect { host, port: target } => tunnel(conn, &port.upstreams, &host, target),
        Request::Forward(fwd) => match open_forward(&port.upstreams, &fwd) {
            Ok((mut upstream, head)) => {
                if upstream.write_all(&head).is_ok() {
                    relay(conn, upstream);
                }
            }
            Err(why) => respond(conn, "502 Bad Gateway", &format!("{why}\n")),
        },
    }
}

fn tunnel(mut conn: TcpStream, upstreams: &Upstreams, host: &str, port: u16) {
    match open_tunnel(upstreams, host, port) {
        Ok(upstream) => {
            if conn.write_all(ESTABLISHED).is_ok() {
                relay(conn, upstream);
            }
        }
        Err(why) => respond(conn, "502 Bad Gateway", &format!("{why}\n")),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::httpproxy::{base64, MAX_HEAD};
    use std::io::Read;
    use std::net::{Ipv4Addr, Shutdown};
    use std::sync::mpsc;
    use std::time::Duration;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    pub(crate) fn proxy_port(hosts: &[&str], env: &[(String, String)], route: Route) -> u16 {
        proxy_port_with(hosts, &[], env, route)
    }

    fn proxy_port_with(hosts: &[&str], fallback: &[&str], env: &[(String, String)], route: Route) -> u16 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = Arc::new(ProxyPort {
            hosts: hosts.iter().map(|h| h.to_string()).collect(),
            fallback: fallback.iter().map(|h| h.to_string()).collect(),
            upstreams: Arc::new(Upstreams::from_env(CONTAINERS, env)),
        });
        let ids = Arc::new(AtomicU32::new(1));
        std::thread::spawn(move || serve(listener, &cfg, &route, &ids));
        port
    }

    fn no_route() -> Route {
        Arc::new(|| None)
    }

    fn echo_server() -> u16 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                std::thread::spawn(move || {
                    let mut got = Vec::new();
                    conn.read_to_end(&mut got).unwrap();
                    conn.write_all(&got.to_ascii_uppercase()).unwrap();
                });
            }
        });
        port
    }

    fn head_server(answer: &'static [u8]) -> (u16, mpsc::Receiver<String>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let head = read_head(&mut conn).unwrap();
                    tx.send(String::from_utf8(head).unwrap()).unwrap();
                    conn.write_all(answer).unwrap();
                    let mut rest = Vec::new();
                    let _ = conn.read_to_end(&mut rest);
                    let _ = conn.write_all(&rest.to_ascii_uppercase());
                });
            }
        });
        (port, rx)
    }

    fn closed_port() -> u16 {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port()
    }

    fn exchange(port: u16, head: &str, body: &[u8]) -> String {
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        client.write_all(head.as_bytes()).unwrap();
        if head.starts_with("CONNECT") {
            let mut answer = [0u8; 12];
            client.read_exact(&mut answer).unwrap();
            if &answer != b"HTTP/1.1 200" {
                let mut rest = String::new();
                let _ = client.read_to_string(&mut rest);
                return format!("{}{rest}", String::from_utf8_lossy(&answer));
            }
            let mut rest = vec![0u8; ESTABLISHED.len() - 12];
            client.read_exact(&mut rest).unwrap();
        }
        let _ = client.write_all(body);
        let _ = client.shutdown(Shutdown::Write);
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        answer
    }

    #[test]
    fn a_bound_host_on_another_port_is_dialed_directly_as_only_443_goes_to_the_broker() {
        let echo = echo_server();
        let port = proxy_port(&["localhost"], &[], no_route());
        assert_eq!(exchange(port, &format!("CONNECT localhost:{echo} HTTP/1.1\r\n\r\n"), b"hi"), "HI");
    }

    #[test]
    fn unbound_targets_are_dialed_directly() {
        let echo = echo_server();
        let port = proxy_port(&["localhost"], &[], no_route());
        assert_eq!(exchange(port, &format!("CONNECT 127.0.0.1:{echo} HTTP/1.1\r\n\r\n"), b"hi"), "HI");
        assert_eq!(exchange(port, &format!("CONNECT LocalHost.:{echo} HTTP/1.1\r\n\r\n"), b"hi"), "HI");
    }

    #[test]
    fn unbound_targets_go_through_the_containers_proxy() {
        let (upstream, heads) = head_server(b"HTTP/1.1 200 OK\r\n\r\n");
        let env = env(&[("HTTPS_PROXY", &format!("http://us%40er:pw@127.0.0.1:{upstream}"))]);
        let port = proxy_port(&["github.com"], &env, no_route());
        assert_eq!(exchange(port, "CONNECT Example.test:8443 HTTP/1.1\r\nHost: x\r\n\r\n", b"tls"), "TLS");
        let head = heads.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            head,
            format!("CONNECT example.test:8443 HTTP/1.1\r\nHost: example.test:8443\r\nProxy-Authorization: Basic {}\r\n\r\n", base64(b"us@er:pw"))
        );
    }

    #[test]
    fn no_proxy_targets_skip_the_containers_proxy() {
        let echo = echo_server();
        let env = env(&[("https_proxy", &format!("http://127.0.0.1:{}", closed_port())), ("no_proxy", "localhost,127.0.0.1")]);
        let port = proxy_port(&[], &env, no_route());
        assert_eq!(exchange(port, &format!("CONNECT 127.0.0.1:{echo} HTTP/1.1\r\n\r\n"), b"hi"), "HI");
        let refused = exchange(port, "CONNECT elsewhere.test:443 HTTP/1.1\r\n\r\n", b"");
        assert!(refused.starts_with("HTTP/1.1 502 Bad Gateway\r\n") && refused.contains("dialing the container's proxy"), "{refused}");
    }

    #[test]
    fn absolute_form_requests_are_forwarded() {
        let (origin, heads) = head_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        let port = proxy_port(&["127.0.0.1"], &[], no_route());
        let head = format!("POST http://127.0.0.1:{origin}/x?y=1 HTTP/1.1\r\nHost: 127.0.0.1:{origin}\r\nProxy-Connection: keep-alive\r\nContent-Length: 4\r\n\r\n");
        let answer = exchange(port, &head, b"body");
        assert_eq!(answer, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nokBODY");
        assert_eq!(
            heads.recv_timeout(Duration::from_secs(5)).unwrap(),
            format!("POST /x?y=1 HTTP/1.1\r\nHost: 127.0.0.1:{origin}\r\nContent-Length: 4\r\nConnection: close\r\n\r\n")
        );

        let (upstream, heads) = head_server(b"HTTP/1.1 204 No Content\r\n\r\n");
        let env = env(&[("http_proxy", &format!("http://u:p@127.0.0.1:{upstream}"))]);
        let port = proxy_port(&[], &env, no_route());
        let answer = exchange(port, "GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n", b"");
        assert_eq!(answer, "HTTP/1.1 204 No Content\r\n\r\n");
        assert_eq!(
            heads.recv_timeout(Duration::from_secs(5)).unwrap(),
            format!("GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\nProxy-Authorization: Basic {}\r\nConnection: close\r\n\r\n", base64(b"u:p"))
        );
    }

    #[test]
    fn failed_dials_get_a_502() {
        let port = proxy_port(&[], &[], no_route());
        let dead = closed_port();
        let answer = exchange(port, &format!("CONNECT 127.0.0.1:{dead} HTTP/1.1\r\n\r\n"), b"");
        assert!(answer.starts_with("HTTP/1.1 502 Bad Gateway\r\n") && answer.contains(&format!("dialing 127.0.0.1:{dead}")), "{answer}");
        let answer = exchange(port, &format!("GET http://127.0.0.1:{dead}/ HTTP/1.1\r\n\r\n"), b"");
        assert!(answer.starts_with("HTTP/1.1 502 Bad Gateway\r\n"), "{answer}");

        let (upstream, _heads) = head_server(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
        let env = env(&[("HTTPS_PROXY", &format!("http://127.0.0.1:{upstream}"))]);
        let port = proxy_port(&[], &env, no_route());
        let answer = exchange(port, "CONNECT a.test:443 HTTP/1.1\r\n\r\n", b"");
        assert!(answer.contains("the container's proxy answered 403 to CONNECT a.test:443"), "{answer}");
    }

    #[test]
    fn a_bound_host_with_no_route_gets_a_503_and_bad_heads_a_400() {
        let port = proxy_port(&["github.com"], &[], no_route());
        let answer = exchange(port, "CONNECT GITHUB.com:443 HTTP/1.1\r\n\r\n", b"");
        assert!(answer.starts_with("HTTP/1.1 503 Service Unavailable\r\n"), "{answer}");
        let answer = exchange(port, "GET / HTTP/1.1\r\nHost: github.com\r\n\r\n", b"");
        assert!(answer.starts_with("HTTP/1.1 400 Bad Request\r\n") && answer.contains("isn't a proxy request"), "{answer}");
        let oversize = format!("CONNECT a.io:443 HTTP/1.1\r\nX: {}", "a".repeat(MAX_HEAD));
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        client.write_all(oversize.as_bytes()).unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{answer}");
    }

    #[test]
    fn a_fallback_host_with_no_route_is_tunneled_and_a_claim_host_still_gets_a_503() {
        let (containers_proxy_as_registry, heads) = head_server(b"HTTP/1.1 200 OK\r\n\r\n");
        let env = env(&[("HTTPS_PROXY", &format!("http://127.0.0.1:{containers_proxy_as_registry}"))]);
        let port = proxy_port_with(&["github.com", "registry.npmjs.org"], &["registry.npmjs.org"], &env, no_route());
        assert_eq!(exchange(port, "CONNECT Registry.npmjs.org:443 HTTP/1.1\r\n\r\n", b"tls"), "TLS");
        let head = heads.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(head.starts_with("CONNECT registry.npmjs.org:443 HTTP/1.1\r\n"), "{head}");
        let answer = exchange(port, "CONNECT github.com:443 HTTP/1.1\r\n\r\n", b"");
        assert!(answer.starts_with("HTTP/1.1 503 Service Unavailable\r\n"), "{answer}");
        assert!(heads.try_recv().is_err(), "a claim host never goes direct");
    }

    pub(crate) fn host_route(refusals: &[&'static str], then_accept: bool) -> (Route, mpsc::Receiver<ProxyHeader>) {
        use crate::mux::Mux;
        use std::collections::VecDeque;
        use std::os::unix::net::UnixStream;
        let (d_r, h_w) = std::io::pipe().unwrap();
        let (h_r, d_w) = std::io::pipe().unwrap();
        let (daemon, host) = (Mux::new(d_w), Mux::new(h_w));
        let d = Arc::clone(&daemon);
        std::thread::spawn(move || d.serve(d_r, |_, _| Err("")));
        let script = std::sync::Mutex::new(refusals.iter().copied().collect::<VecDeque<_>>());
        let (tx, headers) = mpsc::channel();
        std::thread::spawn(move || {
            host.serve(h_r, move |_, _| {
                if let Some(reason) = script.lock().unwrap().pop_front() {
                    return Err(reason);
                }
                if !then_accept {
                    return Err("");
                }
                let (ours, mut handler) = UnixStream::pair().unwrap();
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(ProxyHeader::read(&mut handler).unwrap());
                    let mut body = Vec::new();
                    handler.read_to_end(&mut body).unwrap();
                    handler.write_all(&body.to_ascii_uppercase()).unwrap();
                });
                Ok(ours.into())
            })
        });
        (Arc::new(move || Some(Arc::clone(&daemon))), headers)
    }

    #[test]
    fn a_refused_intercept_gets_a_503_saying_why_and_no_200() {
        let (route, _headers) = host_route(&[], false);
        let port = proxy_port(&["github.com"], &[], route);
        let answer = exchange(port, "CONNECT github.com:443 HTTP/1.1\r\n\r\n", b"");
        assert!(answer.starts_with("HTTP/1.1 503 Service Unavailable\r\n"), "{answer}");
        assert!(answer.ends_with("\r\n\r\nthe devsandbox host refused the connection\n"), "{answer}");
    }

    #[test]
    fn a_refused_fallback_host_is_tunneled_directly() {
        let (containers_proxy_as_registry, heads) = head_server(b"HTTP/1.1 200 OK\r\n\r\n");
        let env = env(&[("HTTPS_PROXY", &format!("http://127.0.0.1:{containers_proxy_as_registry}"))]);
        let (route, _headers) = host_route(&[], false);
        let port = proxy_port_with(&["registry.npmjs.org"], &["registry.npmjs.org"], &env, route);
        assert_eq!(exchange(port, "CONNECT registry.npmjs.org:443 HTTP/1.1\r\n\r\n", b"tls"), "TLS");
        let head = heads.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(head.starts_with("CONNECT registry.npmjs.org:443 HTTP/1.1\r\n"), "{head}");
    }

    #[test]
    fn a_busy_host_is_retried_until_it_accepts() {
        let busy = crate::proto::REFUSED_BUSY;
        let (route, headers) = host_route(&[busy, busy, busy], true);
        let port = proxy_port(&["github.com"], &[], route);
        assert_eq!(exchange(port, "CONNECT github.com:443 HTTP/1.1\r\n\r\n", b"tls"), "TLS");
        assert_eq!(headers.recv_timeout(Duration::from_secs(5)).unwrap(), ProxyHeader::Intercept { host: "github.com".into(), port: 443 });
    }
}
