use std::io::{BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::*;
use crate::broker::body::BodyReader;
use crate::broker::head::{self, Framing};
use crate::broker::presence::ref_asked;

const A: &str = "85cb967a1e305cc7f7e56f8aba884c0fd82aa1e1";
const B: &str = "4ce1a9accd8f46eba39ed239be12d0fb2fd7d22d";
const Z: &str = "0000000000000000000000000000000000000000";
const A256: &str = "e586a16f96505eb6a31c6190c857347339b540f3999b539ed7a401212358eba6";
const Z256: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const CAPS: &str = " report-status-v2 side-band-64k quiet object-format=sha1 agent=git/2.56.1-Linux";

pub(crate) const SIGNED_PUSH: &[u8] = b"005dpush-cert\0 report-status-v2 side-band-64k quiet object-format=sha1 agent=git/2.56.1-Linux\
001ccertificate version 0.1\n004fpusher SHA256:XZtnUnWvW6YsrPVhlZxHPQPNbPayh723Ltmn9yglAnk 1796918474 +0000\n\
0029pushee http://127.0.0.1:18731/r.git/\n003enonce 1796918474-436fddb4dd96eaa2f4c50af7d8845af54516f963\n0005\n\
00680000000000000000000000000000000000000000 85cb967a1e305cc7f7e56f8aba884c0fd82aa1e1 refs/heads/signed\n\
0022-----BEGIN SSH SIGNATURE-----\n004bU1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAgBpxx+p36mQVfUnIjOIM/7pfYgI\n\
004bILofC0jdCw84CLUiUAAAADZ2l0AAAAAAAAAAZzaGE1MTIAAABTAAAAC3NzaC1lZDI1NTE5\n\
004bAAAAQBRXIk4XnReLTHzAsHRRIlwuLiEDpmwn0LfitGxOg2x3FRHzx1w7GONxDam8rGjD0M\n001bogkpADNn7Khq5pTxmAAwc=\n\
0020-----END SSH SIGNATURE-----\n0012push-cert-end\n0000PACK";

pub(crate) fn pkt(data: impl AsRef<[u8]>) -> Vec<u8> {
    let data = data.as_ref();
    let mut out = format!("{:04x}", data.len() + 4).into_bytes();
    out.extend_from_slice(data);
    out
}

fn request(lines: &[String], rest: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = lines.iter().flat_map(pkt).collect();
    out.extend_from_slice(b"0000");
    out.extend_from_slice(rest);
    out
}

fn command(old: &str, new: &str, name: &str) -> Command {
    Command { old: old.into(), new: new.into(), name: name.into() }
}

fn parsed(raw: &[u8]) -> (Push, Vec<u8>) {
    let mut r = raw;
    match parse(&mut r) {
        Ok(Request::Push(p)) => {
            assert_eq!(p.consumed as usize + r.len(), raw.len(), "consumed counts what was read");
            (p, r.to_vec())
        }
        other => panic!("{other:?}"),
    }
}

fn malformed(raw: &[u8]) -> (String, Push) {
    match parse(&mut &raw[..]) {
        Err(Error::Malformed { why, seen }) => (why, seen),
        other => panic!("{:?}: {other:?}", String::from_utf8_lossy(raw)),
    }
}

#[test]
fn commands_and_capabilities_up_to_the_pack() {
    let raw = request(
        &[format!("{Z} {A} refs/heads/main\0{CAPS}"), format!("{A} {B} refs/heads/dev"), format!("{A} {Z} refs/tags/v1")],
        b"PACK\0\0\0\x02",
    );
    let (p, rest) = parsed(&raw);
    assert_eq!(rest, b"PACK\0\0\0\x02");
    assert_eq!(
        p.commands,
        [command(Z, A, "refs/heads/main"), command(A, B, "refs/heads/dev"), command(A, Z, "refs/tags/v1")]
    );
    assert_eq!(p.commands.iter().map(Command::op).collect::<Vec<_>>(), [RefOp::Create, RefOp::Update, RefOp::Delete]);
    assert_eq!(
        p.caps,
        Capabilities {
            report_status_v2: true,
            side_band_64k: true,
            quiet: true,
            object_format: Some(ObjectFormat::Sha1),
            ..Capabilities::default()
        }
    );
    assert!(p.shallow.is_empty() && !p.push_cert);

    let all = " report-status report-status-v2 side-band-64k side-band atomic push-options quiet object-format=sha1 x=y";
    let (p, _) = parsed(&request(&[format!("{Z} {A} refs/heads/main\0{all}\n"), format!("{A} {B} refs/heads/x\n")], b""));
    let c = &p.caps;
    assert!(c.report_status && c.report_status_v2 && c.side_band_64k && c.side_band && c.atomic && c.push_options && c.quiet);
    assert_eq!(p.commands[1].name, "refs/heads/x", "a trailing LF is stripped");

    let (p, _) = parsed(&request(&[format!("{Z} {A} refs/heads/main")], b"PACK"));
    assert_eq!(p.caps, Capabilities::default(), "no capabilities");
}

#[test]
fn sha256_ids() {
    let (p, rest) = parsed(&request(&[format!("{Z256} {A256} refs/heads/main\0 report-status object-format=sha256")], b"PACK"));
    assert_eq!((p.caps.object_format, p.commands[0].op(), rest.as_slice()), (Some(ObjectFormat::Sha256), RefOp::Create, &b"PACK"[..]));
    for (lines, why) in [
        (vec![format!("{Z} {A} refs/heads/main\0 object-format=sha256")], "isn't `<old-id> <new-id> <ref>`"),
        (vec![format!("{Z256} {A256} refs/heads/main\0 report-status")], "isn't `<old-id> <new-id> <ref>`"),
        (vec![format!("{Z256} {A256} refs/heads/main")], "isn't `<old-id> <new-id> <ref>`"),
        (vec![format!("{Z} {A} refs/heads/main\0 object-format=md5")], "`object-format=md5`: only sha1 or sha256"),
        (vec![format!("shallow {A}"), format!("shallow {A256}"), format!("{Z} {A} refs/heads/x")], "object ids of 40 and 64"),
        (vec![format!("shallow {A}"), format!("{Z256} {A256} refs/heads/x\0 object-format=sha256")], "shallow object ids that aren't 64"),
    ] {
        let (got, _) = malformed(&request(&lines, b""));
        assert!(got.contains(why), "{lines:?}: {got}");
    }
}

#[test]
fn shallow_lines_come_first() {
    let (p, rest) = parsed(&request(&[format!("shallow {A}\n"), format!("shallow {B}\n"), format!("{A} {B} refs/heads/x\0{CAPS}")], b"PACK"));
    assert_eq!((p.shallow, p.commands.len(), rest.as_slice()), (vec![A.to_string(), B.to_string()], 1, &b"PACK"[..]));
    let (why, seen) = malformed(&request(&[format!("{A} {B} refs/heads/x\0{CAPS}"), format!("shallow {A}")], b""));
    assert!(why.contains("`shallow 85cb") && why.contains("isn't `<old-id>"), "{why}");
    assert_eq!(seen.commands.len(), 1);
    let (p, rest) = parsed(&request(&[format!("shallow {A}")], b""));
    assert!(p.commands.is_empty() && rest.is_empty(), "a shallow repo with nothing to push");
}

#[test]
fn a_signed_push_names_its_commands() {
    let (p, rest) = parsed(SIGNED_PUSH);
    assert!(p.push_cert);
    assert_eq!(rest, b"PACK");
    assert_eq!(p.commands, [command(Z, A, "refs/heads/signed")]);
    assert!(p.caps.report_status_v2 && p.caps.side_band_64k);

    let cut = SIGNED_PUSH.windows(17).position(|w| w == b"0012push-cert-end").unwrap();
    let mut flushed = SIGNED_PUSH[..cut].to_vec();
    flushed.extend_from_slice(b"0000");
    assert_eq!(malformed(&flushed).0, "a flush inside the push-cert");
    let bad = request(&[format!("push-cert\0{CAPS}"), "x\n".into(), "\n".into(), "not a command\n".into(), "push-cert-end\n".into()], b"");
    assert!(malformed(&bad).0.contains("`not a command` isn't"));
}

#[test]
fn the_probe_is_a_lone_flush() {
    assert_eq!(parse(&mut &b"0000"[..]).unwrap(), Request::Probe);
    assert_eq!(malformed(b"0000PACK").0, "bytes past a command list with no command");
}

#[test]
fn chunked_and_gzip_bodies_decode_first() {
    let raw = request(&[format!("{Z} {A} refs/tags/v1\0{CAPS}"), format!("{A} {Z} refs/heads/old")], b"PACKrest");
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&raw).unwrap();
    let gz = gz.finish().unwrap();
    let mut chunked = Vec::new();
    for c in gz.chunks(7) {
        chunked.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
        chunked.extend_from_slice(c);
        chunked.extend_from_slice(b"\r\n");
    }
    chunked.extend_from_slice(b"0\r\n\r\n");
    let mut decoded = flate2::read::GzDecoder::new(BodyReader::new(&chunked[..], Framing::Chunked));
    let Request::Push(p) = parse(&mut decoded).unwrap() else { panic!("a push") };
    assert_eq!(p.commands, [command(Z, A, "refs/tags/v1"), command(A, Z, "refs/heads/old")]);
    let mut rest = Vec::new();
    decoded.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, b"PACKrest");
}

#[test]
fn pkt_lines_are_bounded() {
    for (raw, why) in [
        (&b"fff1"[..], "a pkt-line over 65520 bytes"),
        (b"0004", "a pkt-line of length 4"),
        (b"0001", "a pkt-line of length 1"),
        (b"00g0", "a pkt-line length `00g0` that isn't 4 hex digits"),
        (b"+0a0", "a pkt-line length `+0a0` that isn't 4 hex digits"),
    ] {
        assert_eq!(malformed(raw).0, why);
    }
    let mut longest = format!("{Z} {A} refs/heads/").into_bytes();
    longest.resize(MAX_PKT - 4, b'x');
    assert_eq!(malformed(&request(&[String::from_utf8(longest).unwrap()], b"")).0, format!("a ref name over {MAX_REF} bytes"));
    let mut name = "refs/heads/".to_string();
    name.extend(std::iter::repeat_n('x', MAX_REF - name.len()));
    assert_eq!(parsed(&request(&[format!("{Z} {A} {name}")], b"")).0.commands[0].name, name);
}

#[test]
fn commands_are_bounded() {
    let lines: Vec<String> = (0..=MAX_COMMANDS).map(|i| format!("{Z} {A} refs/tags/t{i}")).collect();
    let (why, seen) = malformed(&request(&lines, b""));
    assert_eq!((why.as_str(), seen.commands.len()), (format!("more than {MAX_COMMANDS} commands").as_str(), MAX_COMMANDS));
    assert_eq!(parsed(&request(&lines[..MAX_COMMANDS], b"")).0.commands.len(), MAX_COMMANDS);

    let long = "x".repeat(MAX_REF - 20);
    let lines: Vec<String> = (0..MAX_COMMAND_LIST as usize / MAX_REF + 2).map(|i| format!("{Z} {A} refs/tags/{i}{long}")).collect();
    let (why, seen) = malformed(&request(&lines, b""));
    assert_eq!(why, format!("a command list over {MAX_COMMAND_LIST} bytes"));
    assert!(seen.consumed <= MAX_COMMAND_LIST);
}

#[test]
fn a_truncated_body_is_malformed_and_reader_errors_pass_through() {
    let raw = request(&[format!("shallow {A}"), format!("{Z} {A} refs/heads/main\0{CAPS}"), format!("{A} {B} refs/heads/x")], b"");
    for end in 0..raw.len() {
        let (why, seen) = malformed(&raw[..end]);
        assert_eq!(why, "the body ends inside the command list", "at {end}");
        assert_eq!(seen.consumed as usize, end);
    }
    let cut = b"5\r\n00b20";
    match parse(&mut BodyReader::new(&cut[..], Framing::Chunked)) {
        Err(Error::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof),
        other => panic!("{other:?}"),
    }
}

#[test]
fn commands_are_strict() {
    let first = format!("{Z} {A} refs/heads/main\0{CAPS}");
    for (bad, why) in [
        (format!("{A} {B} refs/heads/x\0 report-status"), "capabilities past the first command"),
        (format!("{A} {B} HEAD"), "`HEAD` isn't a full ref (`refs/…`)"),
        (format!("{A} {B} refs/heads/a b"), "holds a space or a control character"),
        (format!("{A} {B} refs/heads/a\x01"), "`refs/heads/a?` holds a space"),
        (format!("{A} {B} refs/heads/a\n\n"), "holds a space or a control character"),
        (format!("{A} {B}"), "isn't `<old-id> <new-id> <ref>`"),
        (format!("{A}  {B} refs/heads/x"), "isn't `<old-id> <new-id> <ref>`"),
        (format!("{} {B} refs/heads/x", &A[1..]), "isn't `<old-id> <new-id> <ref>`"),
        (format!("{}g {B} refs/heads/x", &A[1..]), "isn't `<old-id> <new-id> <ref>`"),
    ] {
        let (got, seen) = malformed(&request(&[first.clone(), bad.clone()], b""));
        assert!(got.contains(why), "{bad:?}: {got}");
        assert_eq!(seen.commands, [command(Z, A, "refs/heads/main")], "what came before is kept");
        assert!(seen.caps.side_band_64k);
        assert!(!got.contains(['\0', '\x01', '\n']), "{got:?}");
    }
    let mut odd = format!("{A} {B} refs/heads/").into_bytes();
    odd.push(0xff);
    let mut raw = pkt(first);
    raw.extend(pkt(odd));
    raw.extend_from_slice(b"0000");
    assert!(malformed(&raw).0.contains("isn't UTF-8"));
}

#[test]
fn each_command_has_its_ref_operation() {
    let gh = crate::credentials::home::tests::github().pinned;
    let asked = |old, new, name| {
        let c = command(old, new, name);
        ref_asked(&gh, &c.name, c.op())
    };
    assert!(asked(Z, A, "refs/tags/v1"));
    assert!(asked(A, B, "refs/tags/v1"));
    assert!(asked(A, Z, "refs/tags/v1"));
    assert!(asked(A, Z, "refs/heads/main"));
    assert!(!asked(Z, A, "refs/heads/main"));
    assert!(!asked(A, B, "refs/heads/main"));
}

fn status(lines: &[&str]) -> Vec<u8> {
    let mut out: Vec<u8> = lines.iter().flat_map(|l| pkt(format!("{l}\n"))).collect();
    out.extend_from_slice(b"0000");
    out
}

fn bands(mut raw: &[u8]) -> (Vec<u8>, Vec<u8>, usize) {
    let (mut one, mut two, mut longest) = (Vec::new(), Vec::new(), 0);
    loop {
        let len = usize::from_str_radix(std::str::from_utf8(&raw[..4]).unwrap(), 16).unwrap();
        if len == 0 {
            assert_eq!(raw.len(), 4, "the flush ends it");
            return (one, two, longest);
        }
        longest = longest.max(len);
        match raw[4] {
            1 => one.extend_from_slice(&raw[5..len]),
            2 => two.extend_from_slice(&raw[5..len]),
            b => panic!("band {b}"),
        }
        raw = &raw[len..];
    }
}

#[test]
fn report_status_v1_and_v2() {
    let cmds = [command(A, B, "refs/heads/main"), command(Z, A, "refs/tags/v1")];
    let want = status(&["unpack ok", &format!("ng refs/heads/main {OTHER_REFUSED}"), "ng refs/tags/v1 tag pushes are asked"]);
    let v1 = Capabilities { report_status: true, ..Capabilities::default() };
    assert_eq!(report(&v1, &cmds, Some("refs/tags/v1"), "tag pushes are asked", None).unwrap(), want);
    let v2 = Capabilities { report_status_v2: true, ..Capabilities::default() };
    assert_eq!(report(&v2, &cmds, Some("refs/tags/v1"), "tag pushes are asked", None).unwrap(), want);
    assert_eq!(
        report(&v1, &cmds, None, "a push-cert", None).unwrap(),
        status(&["unpack ok", "ng refs/heads/main a push-cert", "ng refs/tags/v1 a push-cert"])
    );
    assert_eq!(report(&Capabilities::default(), &cmds, None, "x", None), None, "no report negotiated");
    assert_eq!(report(&v1, &[], None, "x", None), None, "nothing to report on");
}

#[test]
fn report_in_side_bands() {
    let cmds = [command(A, B, "refs/heads/main"), command(Z, A, "refs/tags/v1")];
    let plain = report(&Capabilities { report_status: true, ..Capabilities::default() }, &cmds, None, "why", None).unwrap();
    let caps = Capabilities { report_status_v2: true, side_band_64k: true, ..Capabilities::default() };
    let mut want = pkt(b"\x02devsandbox: why\n");
    want.extend(pkt([&b"\x01"[..], &plain].concat()));
    want.extend_from_slice(b"0000");
    assert_eq!(report(&caps, &cmds, None, "why", None).unwrap(), want);

    let many: Vec<Command> = (0..40).map(|i| command(Z, A, &format!("refs/tags/v{i}"))).collect();
    let long = "é".repeat(MAX_REASON);
    let caps = Capabilities { report_status: true, side_band: true, ..Capabilities::default() };
    let (one, two, longest) = bands(&report(&caps, &many, None, &long, None).unwrap());
    assert!(longest <= 1000, "{longest}");
    let plain = report(&Capabilities { report_status: true, ..Capabilities::default() }, &many, None, &long, None).unwrap();
    assert!(plain.len() > 1000);
    assert_eq!(one, plain);
    let progress = String::from_utf8(two).unwrap();
    assert_eq!(progress, format!("devsandbox: {long}\n"), "channel 2 uncut");
}

#[test]
fn reasons_are_one_line_and_cut_before_their_do() {
    let ng = |reason: &str, todo: Option<&str>| ng_reason(reason, todo).1;
    assert_eq!(ng("a\r\nb\x1b[31m\tc\u{85}", None), "a  b [31m c");
    assert_eq!(ng(" \n\x07 ", None), "refused");
    assert_eq!(ng("why", Some("do\nthis")), "why (do this)");
    let long = ng(&"é".repeat(MAX_REASON), None);
    assert!(long.len() <= MAX_REASON && long.len() >= MAX_REASON - 1 && long.chars().all(|c| c == 'é'));

    let todo = "devsbd access wait R-AAAAAAAAAAAA, then retry; on the host: devsandbox access approve R-AAAAAAAAAAAA";
    let (full, short) = ng_reason(&format!("ref `refs/tags/{}` needs it", "x".repeat(500)), Some(todo));
    assert!(short.len() <= MAX_REASON, "{}", short.len());
    assert!(short.starts_with("ref `refs/tags/xxx") && short.ends_with(&format!("xxx… ({todo})")), "{short}");
    assert_eq!(full, format!("ref `refs/tags/{}` needs it ({todo})", "x".repeat(500)));
    let (_, short) = ng_reason("why", Some(&"y".repeat(MAX_REASON)));
    assert_eq!(short.len(), MAX_REASON, "a `do` too long to fit is cut last");

    let caps = Capabilities { report_status: true, side_band_64k: true, ..Capabilities::default() };
    let (one, two, _) = bands(&report(&caps, &[command(Z, A, "refs/tags/v1")], None, &"r".repeat(500), Some(todo)).unwrap());
    assert!(String::from_utf8(one).unwrap().contains(&format!("… ({todo})\n")));
    assert_eq!(String::from_utf8(two).unwrap(), format!("devsandbox: {} ({todo})\n", "r".repeat(500)));
}

#[test]
fn the_response_head() {
    let r = String::from_utf8(response(b"0000", true)).unwrap();
    assert_eq!(
        r,
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-receive-pack-result\r\nCache-Control: no-cache\r\n\
         Content-Length: 4\r\nConnection: close\r\n\r\n0000"
    );
    assert!(!String::from_utf8(response(b"", false)).unwrap().contains("Connection"));
}

pub(crate) fn temp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dsv-receive-pack-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> Output {
    let mut cmd = Process::new("git");
    cmd.current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("NO_PROXY", "*")
        .env("no_proxy", "*");
    for v in ["http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY", "GIT_DIR", "GIT_WORK_TREE"] {
        cmd.env_remove(v);
    }
    cmd.output().unwrap()
}

pub(crate) fn ok(dir: &Path, args: &[&str]) -> String {
    let out = git(dir, args);
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

pub(crate) fn pseudo_random(n: usize) -> Vec<u8> {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

#[derive(Clone)]
enum Answer {
    Backend,
    Refuse { refused: Option<String>, reason: String, drop_caps: Vec<&'static str> },
}

#[derive(Debug)]
struct Seen {
    framing: Framing,
    body: Vec<u8>,
}

fn serve(root: &Path, answer: Answer) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (root, record) = (root.to_path_buf(), seen.clone());
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { return };
            exchange(conn, &root, &answer, &record);
        }
    });
    (url, seen)
}

fn exchange(conn: TcpStream, root: &Path, answer: &Answer, seen: &Mutex<Vec<Seen>>) {
    conn.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut r = BufReader::new(conn.try_clone().unwrap());
    let mut w = conn;
    let Some(head) = head::read_head(&mut r).unwrap() else { return };
    if head.expect_continue {
        w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
    }
    let mut body = Vec::new();
    BodyReader::new(&mut r, head.framing).read_to_end(&mut body).unwrap();
    let path = head.target.path().to_string();
    let reply = if path.ends_with("/git-receive-pack") {
        seen.lock().unwrap().push(Seen { framing: head.framing, body: body.clone() });
        match (answer, parse(&mut &body[..])) {
            (Answer::Refuse { refused, reason, .. }, Ok(Request::Push(p))) => {
                response(&report(&p.caps, &p.commands, refused.as_deref(), reason, None).unwrap(), true)
            }
            _ => backend(root, &head, &body, &[]),
        }
    } else {
        let drop: &[&str] = match answer {
            Answer::Refuse { drop_caps, .. } => drop_caps,
            Answer::Backend => &[],
        };
        backend(root, &head, &body, drop)
    };
    w.write_all(&reply).unwrap();
}

pub(crate) fn backend(root: &Path, head: &head::RequestHead, body: &[u8], drop_caps: &[&str]) -> Vec<u8> {
    let target = head.target.path();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut cgi = Process::new("git");
    cgi.arg("http-backend")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_PROJECT_ROOT", root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", path)
        .env("REQUEST_METHOD", &head.method)
        .env("QUERY_STRING", query)
        .env("CONTENT_LENGTH", body.len().to_string())
        .env("REMOTE_USER", "t")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(t) = head::header(&head.headers, "content-type") {
        cgi.env("CONTENT_TYPE", String::from_utf8_lossy(t).into_owned());
    }
    let mut child = cgi.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let body = body.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&body);
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    let at = out.stdout.windows(4).position(|w| w == b"\r\n\r\n").expect("a CGI head");
    let (cgi_head, rest) = (&out.stdout[..at], &out.stdout[at + 4..]);
    let (mut status, mut fields) = ("200 OK".to_string(), String::new());
    for line in String::from_utf8_lossy(cgi_head).lines() {
        match line.split_once(':') {
            Some((n, v)) if n.eq_ignore_ascii_case("status") => status = v.trim().to_string(),
            Some((n, _)) if n.eq_ignore_ascii_case("content-length") => {}
            _ => fields.push_str(&format!("{line}\r\n")),
        }
    }
    let rest = if drop_caps.is_empty() { rest.to_vec() } else { without_caps(rest, drop_caps) };
    let mut reply =
        format!("HTTP/1.1 {status}\r\n{fields}Content-Length: {}\r\nConnection: close\r\n\r\n", rest.len()).into_bytes();
    reply.extend_from_slice(&rest);
    reply
}

fn without_caps(mut adv: &[u8], drop: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    while !adv.is_empty() {
        let len = usize::from_str_radix(std::str::from_utf8(&adv[..4]).unwrap(), 16).unwrap();
        if len == 0 {
            out.extend_from_slice(b"0000");
            adv = &adv[4..];
            continue;
        }
        let line = &adv[4..len];
        match line.iter().position(|&b| b == 0) {
            Some(nul) => {
                let caps = std::str::from_utf8(&line[nul + 1..]).unwrap();
                let kept: Vec<&str> = caps.trim_end().split(' ').filter(|c| !drop.contains(c)).collect();
                out.extend(pkt([&line[..=nul], kept.join(" ").as_bytes(), b"\n"].concat()));
            }
            None => out.extend(pkt(line)),
        }
        adv = &adv[len..];
    }
    out
}

fn pushes(seen: &Mutex<Vec<Seen>>) -> Vec<Seen> {
    std::mem::take(&mut *seen.lock().unwrap())
}

pub(crate) fn bare(root: &Path, name: &str, format: &str) {
    ok(root, &["init", "-q", "--bare", &format!("--object-format={format}"), name]);
    ok(&root.join(name), &["config", "http.receivepack", "true"]);
}

#[test]
fn real_pushes_parse() {
    let root = temp("real");
    bare(&root, "r.git", "sha1");
    let work = root.join("work");
    ok(&root, &["init", "-q", "work"]);
    ok(&work, &["commit", "-q", "--allow-empty", "-m", "a"]);
    ok(&work, &["tag", "-a", "-m", "t", "v1"]);
    std::fs::write(work.join("big"), pseudo_random(4000)).unwrap();
    ok(&work, &["add", "big"]);
    ok(&work, &["commit", "-q", "-m", "b"]);
    let (first, second) = (ok(&work, &["rev-parse", "HEAD~"]), ok(&work, &["rev-parse", "HEAD"]));
    let tag = ok(&work, &["rev-parse", "v1"]);
    let (url, seen) = serve(&root, Answer::Backend);
    let url = format!("{url}/r.git");

    ok(&work, &["push", "-q", &url, "HEAD~:refs/heads/main"]);
    let [p] = pushes(&seen).try_into().unwrap();
    assert!(matches!(p.framing, Framing::Length(_)));
    let (push, rest) = parsed(&p.body);
    assert_eq!(push.commands, [command(Z, &first, "refs/heads/main")]);
    assert!(push.caps.report_status_v2 && push.caps.side_band_64k && push.caps.object_format == Some(ObjectFormat::Sha1));
    assert!(rest.starts_with(b"PACK"));

    ok(&work, &["-c", "http.postBuffer=1024", "push", "-q", &url, "HEAD:refs/heads/main", "HEAD:refs/heads/x", "v1"]);
    let [probe, p] = pushes(&seen).try_into().unwrap();
    assert_eq!(parse(&mut &probe.body[..]).unwrap(), Request::Probe);
    assert_eq!(p.framing, Framing::Chunked);
    let (push, rest) = parsed(&p.body);
    assert_eq!(
        push.commands,
        [command(&first, &second, "refs/heads/main"), command(Z, &second, "refs/heads/x"), command(Z, &tag, "refs/tags/v1")]
    );
    assert_eq!(push.commands.iter().map(Command::op).collect::<Vec<_>>(), [RefOp::Update, RefOp::Create, RefOp::Create]);
    assert!(rest.starts_with(b"PACK"));

    ok(&work, &["push", "-q", &url, ":refs/heads/x", ":refs/tags/v1"]);
    let [p] = pushes(&seen).try_into().unwrap();
    let (push, rest) = parsed(&p.body);
    assert_eq!(push.commands, [command(&second, Z, "refs/heads/x"), command(&tag, Z, "refs/tags/v1")]);
    assert!(push.commands.iter().all(|c| c.op() == RefOp::Delete));
    assert!(rest.is_empty(), "no pack for deletions only");

    ok(&root, &["clone", "-q", "--depth", "1", &format!("file://{}", work.display()), "shallow"]);
    let shallow = root.join("shallow");
    ok(&shallow, &["commit", "-q", "--allow-empty", "-m", "c"]);
    ok(&shallow, &["push", "-q", &url, "HEAD:refs/heads/s"]);
    let [p] = pushes(&seen).try_into().unwrap();
    let (push, rest) = parsed(&p.body);
    assert_eq!(push.shallow, [second]);
    assert_eq!(push.commands[0].name, "refs/heads/s");
    assert!(rest.starts_with(b"PACK"));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn real_sha256_push_parses() {
    let root = temp("sha256");
    bare(&root, "s.git", "sha256");
    let work = root.join("work");
    ok(&root, &["init", "-q", "--object-format=sha256", "work"]);
    ok(&work, &["commit", "-q", "--allow-empty", "-m", "a"]);
    let head = ok(&work, &["rev-parse", "HEAD"]);
    let (url, seen) = serve(&root, Answer::Backend);
    ok(&work, &["push", "-q", &format!("{url}/s.git"), "HEAD:refs/heads/main"]);
    let [p] = pushes(&seen).try_into().unwrap();
    let (push, rest) = parsed(&p.body);
    assert_eq!(push.caps.object_format, Some(ObjectFormat::Sha256));
    assert_eq!(push.commands, [command(Z256, &head, "refs/heads/main")]);
    assert!(rest.starts_with(b"PACK"));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn git_prints_the_refusal_on_each_ref() {
    let root = temp("refused");
    let work = root.join("work");
    ok(&root, &["init", "-q", "work"]);
    ok(&work, &["commit", "-q", "--allow-empty", "-m", "a"]);
    ok(&work, &["tag", "v1"]);
    let reason = "tag pushes need\nyour approval\x07";
    for (drop_caps, side_band) in [
        (vec![], true),
        (vec!["side-band-64k"], false),
        (vec!["report-status-v2", "side-band-64k"], false),
    ] {
        let name = format!("r{}.git", drop_caps.len());
        bare(&root, &name, "sha1");
        let answer = Answer::Refuse { refused: Some("refs/tags/v1".into()), reason: reason.into(), drop_caps: drop_caps.clone() };
        let (url, seen) = serve(&root, answer);
        let out = git(&work, &["push", &format!("{url}/{name}"), "HEAD:refs/heads/main", "v1"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{drop_caps:?}: {stderr}");
        assert!(stderr.contains(" ! [remote rejected] v1 -> v1 (tag pushes need your approval)"), "{drop_caps:?}: {stderr}");
        assert!(stderr.contains(&format!(" ! [remote rejected] HEAD -> main ({OTHER_REFUSED})")), "{drop_caps:?}: {stderr}");
        assert_eq!(stderr.contains("remote: devsandbox: tag pushes need your approval"), side_band, "{drop_caps:?}: {stderr}");
        let [p] = pushes(&seen).try_into().unwrap();
        let (push, _) = parsed(&p.body);
        assert_eq!(
            (push.caps.report_status, push.caps.report_status_v2, push.caps.side_band_64k),
            (drop_caps.len() == 2, drop_caps.len() < 2, side_band),
            "{drop_caps:?}"
        );
        assert_eq!(ok(&root.join(&name), &["for-each-ref"]), "", "nothing reached the repo");
    }
    std::fs::remove_dir_all(&root).unwrap();
}
