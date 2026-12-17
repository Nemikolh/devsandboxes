//! The `serve-web` side of the Tailscale sidecar's protocol
//! (docs/architecture/web/server.md, *The tailnet node*): the preamble
//! line the sidecar writes before each connection's decrypted stream
//! (`read_preamble`), and its stdout status lines (`parse_status`).
//!
//! Both are parsed as strictly as `devsbts/` writes them (`Preamble`,
//! `EscapeField`, `StatusLine` there; a field must be exactly what
//! `EscapeField` writes for its value): anything else is refused, never
//! guessed at, since the preamble names the peer the door counts and
//! pairing shows. `read_preamble` reads a byte at a time up to its
//! newline and never past it: the HTTP request follows on the same stream.

use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr};

pub const PREAMBLE_MAX: usize = 512;

const PREFIX: &[u8] = b"devsbts1 ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preamble {
    pub address: IpAddr,
    pub node: Option<String>,
    pub login: Option<String>,
}

pub fn read_preamble(stream: &mut impl Read) -> io::Result<Preamble> {
    let mut line = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the sidecar's preamble ended early"));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
        if line.len() >= PREAMBLE_MAX {
            return Err(invalid(format!("the sidecar's preamble is longer than {PREAMBLE_MAX} bytes")));
        }
    }
    parse_preamble(&line)
}

fn parse_preamble(line: &[u8]) -> io::Result<Preamble> {
    let rest = line.strip_prefix(PREFIX).ok_or_else(|| invalid("not a devsbts1 preamble"))?;
    let fields: Vec<&[u8]> = rest.split(|&b| b == b' ').collect();
    let [address, node, login] = fields[..] else {
        return Err(invalid(format!("the sidecar's preamble has {} fields, not 3", fields.len())));
    };
    let no_address = || invalid("the sidecar's preamble names no peer address");
    let address_text = unescape(address)?.ok_or_else(no_address)?;
    let address = address_text.parse::<IpAddr>().map_err(|_| no_address())?;
    let mapped = matches!(address, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some());
    if mapped || address.to_string() != address_text {
        return Err(invalid("the sidecar's preamble names its peer address in a form it never writes"));
    }
    Ok(Preamble { address, node: unescape(node)?, login: unescape(login)? })
}

fn unescape(field: &[u8]) -> io::Result<Option<String>> {
    if field == b"-" {
        return Ok(None);
    }
    if field.is_empty() {
        return Err(invalid("the sidecar's preamble has an empty field"));
    }
    let mut out = Vec::with_capacity(field.len());
    let mut bytes = field.iter();
    while let Some(&b) = bytes.next() {
        match b {
            b'%' => {
                let hex = [*bytes.next().unwrap_or(&0), *bytes.next().unwrap_or(&0)];
                let decoded = std::str::from_utf8(&hex)
                    .ok()
                    .filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()))
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                    .ok_or_else(|| invalid("the sidecar's preamble has a bad %XX escape"))?;
                out.push(decoded);
            }
            b if b.is_ascii_alphanumeric() || b"-._~@:".contains(&b) => out.push(b),
            _ => return Err(invalid("the sidecar's preamble has a byte it never escapes raw")),
        }
    }
    let value = String::from_utf8(out).map_err(|_| invalid("the sidecar's preamble has a field that isn't UTF-8"))?;
    if escape_field(&value).as_bytes() != field {
        return Err(invalid("the sidecar's preamble has a field escaped in a form it never writes"));
    }
    Ok(Some(value))
}

fn escape_field(value: &str) -> String {
    match value {
        "" => return "-".into(),
        "-" => return "%2D".into(),
        _ => {}
    }
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~@:".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn invalid(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

#[allow(dead_code, reason = "not read until serve-web runs the Tailscale sidecar")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    NeedsLogin { url: String },
    Connecting,
    CertsOff,
    Ready { dns_name: String, address: Ipv4Addr },
}

#[allow(dead_code, reason = "not called until serve-web runs the Tailscale sidecar")]
pub fn parse_status(line: &str) -> Option<Status> {
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    match (word, rest) {
        ("connecting", "") if !line.contains(' ') => Some(Status::Connecting),
        ("certs-off", "") if !line.contains(' ') => Some(Status::CertsOff),
        ("needs-login", url) => {
            let clean = url.len() > "https://".len()
                && url.starts_with("https://")
                && !url.chars().any(|c| c.is_whitespace() || c.is_control());
            clean.then(|| Status::NeedsLogin { url: url.to_string() })
        }
        ("ready", rest) => {
            let (dns_name, address) = rest.split_once(' ')?;
            let address = address.parse::<Ipv4Addr>().ok()?;
            is_dns_name(dns_name).then(|| Status::Ready { dns_name: dns_name.to_string(), address })
        }
        _ => None,
    }
}

fn is_dns_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('.').all(|label| {
            !label.is_empty() && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> io::Result<Preamble> {
        read_preamble(&mut line.as_bytes())
    }

    fn preamble(address: &str, node: Option<&str>, login: Option<&str>) -> Preamble {
        Preamble {
            address: address.parse().unwrap(),
            node: node.map(str::to_string),
            login: login.map(str::to_string),
        }
    }

    #[test]
    fn reads_the_lines_the_sidecar_writes() {
        let cases = [
            (
                "devsbts1 100.101.2.3 sams-iphone sam@example.com\n",
                preamble("100.101.2.3", Some("sams-iphone"), Some("sam@example.com")),
            ),
            ("devsbts1 fd7a:115c:a1e0::1 My%20Phone a%25b\n", preamble("fd7a:115c:a1e0::1", Some("My Phone"), Some("a%b"))),
            ("devsbts1 100.64.0.1 %2D -\n", preamble("100.64.0.1", Some("-"), None)),
            (
                "devsbts1 100.64.0.1 Sam%E2%80%99s%20iPhone user%2Btag@github\n",
                preamble("100.64.0.1", Some("Sam\u{2019}s iPhone"), Some("user+tag@github")),
            ),
            ("devsbts1 100.64.0.1 a%0Ab%00c%7F %252D\n", preamble("100.64.0.1", Some("a\nb\0c\x7f"), Some("%2D"))),
            ("devsbts1 100.64.0.1 Zo%C3%AB -x-\n", preamble("100.64.0.1", Some("Zo\u{eb}"), Some("-x-"))),
        ];
        for (line, want) in cases {
            assert_eq!(parse(line).unwrap(), want, "{line:?}");
        }
    }

    #[test]
    fn reads_lines_the_sidecar_cut_to_fit() {
        let cases = [
            (
                format!("devsbts1 fd7a:115c:a1e0:ab12:4843:cd96:6258:b240 {} {}\n", "%C3%A9".repeat(38), "u".repeat(231)),
                510,
                preamble("fd7a:115c:a1e0:ab12:4843:cd96:6258:b240", Some(&"\u{e9}".repeat(38)), Some(&"u".repeat(231))),
            ),
            (
                format!("devsbts1 100.64.0.1 short {}\n", "%C3%BC".repeat(80)),
                507,
                preamble("100.64.0.1", Some("short"), Some(&"\u{fc}".repeat(80))),
            ),
            (
                format!("devsbts1 100.64.0.1 {} me\n", "x".repeat(488)),
                PREAMBLE_MAX,
                preamble("100.64.0.1", Some(&"x".repeat(488)), Some("me")),
            ),
        ];
        for (line, len, want) in cases {
            assert_eq!(line.len(), len);
            assert_eq!(parse(&line).unwrap(), want, "{line:?}");
        }
    }

    #[test]
    fn refuses_a_line_past_the_bound_without_reading_on() {
        let line = format!("devsbts1 100.64.0.1 {} me\nGET", "x".repeat(489));
        let mut stream = line.as_bytes();
        let err = read_preamble(&mut stream).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(stream.len(), line.len() - PREAMBLE_MAX);
    }

    #[test]
    fn leaves_the_http_stream_after_it_unread() {
        let mut stream: &[u8] = b"devsbts1 100.64.0.1 n l\nGET / HTTP/1.1\r\nHost: x\r\n\r\n";
        assert_eq!(read_preamble(&mut stream).unwrap(), preamble("100.64.0.1", Some("n"), Some("l")));
        assert_eq!(stream, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    }

    #[test]
    fn refuses_anything_else() {
        for line in [
            "devsbts1 - n l\n",
            "devsbts2 100.64.0.1 n l\n",
            "devsbts1  100.64.0.1 n l\n",
            "100.64.0.1 n l\n",
            "devsbts1 100.64.0.1 n\n",
            "devsbts1 100.64.0.1 n l x\n",
            "devsbts1 100.64.0.1 n l \n",
            "devsbts1 100.64.0.1 n l\r\n",
            "devsbts1 100.64.0.1 n%2 l\n",
            "devsbts1 100.64.0.1 n%zz l\n",
            "devsbts1 100.64.0.1 n% l\n",
            "devsbts1 100.64.0.1 %FF l\n",
            "devsbts1 100.64.0.1 a+b l\n",
            "devsbts1 sams-iphone n l\n",
            "devsbts1 fe80::1%25en0 n l\n",
            "devsbts1 %2D n l\n",
            "devsbts1 100.64.0.1 n l",
            "",
            "devsbts1 100.64.0.1 %2d l\n",
            "devsbts1 100.64.0.1 %41 l\n",
            "devsbts1 100.64.0.1 a%2Db l\n",
            "devsbts1 100.64.0.1 n %c3%ab\n",
            "devsbts1 ::ffff:100.64.0.1 n l\n",
            "devsbts1 FD7A::1 n l\n",
            "devsbts1 0:0:0:0:0:0:0:1 n l\n",
            "devsbts1 100%2E64.0.1 n l\n",
            "devsbts1 %31%30%30.64.0.1 n l\n",
            "devsbts1 100.064.0.1 n l\n",
        ] {
            assert!(parse(line).is_err(), "{line:?}");
        }
    }

    #[test]
    fn parses_the_status_lines_the_sidecar_writes() {
        assert_eq!(parse_status("connecting"), Some(Status::Connecting));
        assert_eq!(parse_status("certs-off"), Some(Status::CertsOff));
        assert_eq!(
            parse_status("needs-login https://login.tailscale.com/a/1b2c3d4e5f"),
            Some(Status::NeedsLogin { url: "https://login.tailscale.com/a/1b2c3d4e5f".into() })
        );
        assert_eq!(
            parse_status("ready devsandbox-mac.tail1234.ts.net 100.101.0.7"),
            Some(Status::Ready { dns_name: "devsandbox-mac.tail1234.ts.net".into(), address: Ipv4Addr::new(100, 101, 0, 7) })
        );
    }

    #[test]
    fn refuses_any_other_status_line() {
        for line in [
            "",
            "connecting ",
            "connecting now",
            "certs-off x",
            "Connecting",
            "needs-login",
            "needs-login ",
            "needs-login https://",
            "needs-login http://login.tailscale.com/a/1",
            "needs-login javascript:alert(1)",
            "needs-login https://login.tailscale.com/a/1 x",
            "needs-login https://login.tailscale.com/a/\t1",
            "needs-login https://login.tailscale.com/a/\u{7}1",
            "ready",
            "ready devsandbox-mac.tail1234.ts.net",
            "ready devsandbox-mac.tail1234.ts.net fd7a:115c:a1e0::1",
            "ready devsandbox-mac.tail1234.ts.net 100.101.0.7 x",
            "ready devsandbox-mac.tail1234.ts.net. 100.101.0.7",
            "ready  100.101.0.7",
            "ready dev sandbox 100.101.0.7",
            "unknown",
        ] {
            assert_eq!(parse_status(line), None, "{line:?}");
        }
    }
}
