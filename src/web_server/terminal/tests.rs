use super::*;

const SESSION: &str = "1797262784-0a1f";

fn query(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let pairs: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    move |name| pairs.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
}

fn request(program: &'static str) -> TerminalRequest {
    TerminalRequest { instance: "-x".into(), session: SESSION.into(), program, cols: 1, rows: 1 }
}

#[test]
fn the_exec_argv_has_dashdash_before_the_name_so_neither_parses_as_a_flag() {
    assert_eq!(
        exec_args(&request("zidane"), Place::Container),
        ["exec", "--from-elsewhere", "containers", "--session", SESSION, "-i", "-t", "--", "@/-x", "env", "TERM=xterm-256color", "COLORTERM=truecolor", "zidane"]
    );
    let shell = exec_args(&request("shell"), Place::Container);
    assert_eq!(shell[shell.len() - 3..], crate::commands::exec::SHELL_FALLBACK_CMD, "exec's own login shell");
}

#[test]
fn on_the_host_the_exec_enters_a_sandboxed_instance_only_and_picks_the_shell_itself() {
    let head = ["exec", "--from-elsewhere", "sandboxed", "--session", SESSION, "-i", "-t", "--", "@/-x"];
    assert_eq!(exec_args(&request("shell"), Place::OnHost), head);
    assert_eq!(exec_args(&request("zidane"), Place::OnHost), [&head[..], &["zidane"]].concat());
}

#[test]
fn the_query_is_checked() {
    let base = [("instance", "web-1"), ("session", SESSION), ("cols", "80"), ("rows", "24")];
    assert_eq!(
        parse_terminal(query(&base)),
        Ok(TerminalRequest { instance: "web-1".into(), session: SESSION.into(), program: "shell", cols: 80, rows: 24 })
    );
    assert_eq!(parse_terminal(query(&[base[0], base[1], base[2], base[3], ("program", "zidane")])).unwrap().program, "zidane");
    assert_eq!(parse_terminal(query(&[base[0], base[1], base[2], base[3], ("program", "vim")])), Err("program must be one of shell, zidane".into()));
    assert_eq!(parse_terminal(query(&[("instance", "a"), base[1], ("cols", "0"), base[3]])), Err("cols and rows must be 1 to 1000".into()));
    assert_eq!(parse_terminal(query(&[("instance", "a"), base[1], base[2], ("rows", "1001")])), Err("cols and rows must be 1 to 1000".into()));
    assert_eq!(parse_terminal(query(&[("instance", "a"), ("session", "nope"), base[2], base[3]])), Err("session must be <unix secs:010>-<4 hex>".into()));
    assert_eq!(parse_terminal(query(&[base[1], base[2], base[3]])), Err("instance must be a name".into()));
}

#[test]
fn only_well_formed_messages_are_kept() {
    assert_eq!(parse_message(r#"{"type":"input","data":"x"}"#), Some(Input::Data("x".into())));
    assert_eq!(parse_message(r#"{"type":"resize","cols":10,"rows":5}"#), Some(Input::Resize(10, 5)));
    assert_eq!(parse_message(r#"{"type":"resize","cols":10.0,"rows":5}"#), Some(Input::Resize(10, 5)));
    for bad in [r#"{"type":"resize","cols":1e6,"rows":5}"#, r#"{"type":"resize","cols":1.5,"rows":5}"#, "not json", r#"{"type":"eval"}"#, r#"{"type":"input","data":1}"#, "[]"] {
        assert_eq!(parse_message(bad), None, "{bad}");
    }
}

#[test]
fn text_is_sent_whole_a_split_code_point_held_and_garbage_replaced() {
    let mut held = b"a\xc3".to_vec();
    assert_eq!(whole_text(&mut held), "a");
    held.extend_from_slice(b"\xa9b");
    assert_eq!(whole_text(&mut held), "\u{e9}b");
    assert!(held.is_empty());
    let mut held = b"x\xffy\xe2\x82".to_vec();
    assert_eq!(whole_text(&mut held), "x\u{fffd}y");
    assert_eq!(held, b"\xe2\x82");
}

#[test]
fn a_socket_closed_before_the_spawn_spawns_nothing() {
    use crate::web_server::fake::Script;
    use crate::web_server::http::{self, Conn, Request};
    use crate::web_server::ws;
    use std::io::{BufRead, BufReader};
    use std::net::{TcpListener, TcpStream};

    let script = Script::new("exit 0");
    let (done, finished) = mpsc::channel();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let spawner = script.clone();
    let done = Mutex::new(done);
    thread::spawn(move || {
        http::serve(
            listener,
            Arc::new(move |request: Request, conn: Conn| {
                let (reader, writer) = ws::accept(&request, conn).unwrap().split();
                writer.close(ws::POLICY, "device revoked").unwrap();
                attach(reader, writer, &*spawner, &self::request("shell"), Place::Container, ChildSlot::default(), Duration::from_millis(100));
                done.lock().unwrap().send(()).unwrap();
            }),
        )
    });
    let stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut conn = BufReader::new(stream);
    let head = "GET /api/terminal HTTP/1.1\r\nHost: h\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
    conn.get_mut().write_all(head.as_bytes()).unwrap();
    let mut line = String::new();
    while line != "\r\n" {
        line.clear();
        conn.read_line(&mut line).unwrap();
    }
    let mut close = [0u8; 2 + 2 + 14];
    conn.read_exact(&mut close).unwrap();
    assert_eq!((close[0], &close[4..]), (0x88, &b"device revoked"[..]));
    conn.get_mut().write_all(&[0x88, 0x80, 0, 0, 0, 0]).unwrap();
    finished.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(script.spawned().is_empty());
}

#[test]
fn a_terminals_command_never_carries_the_tailnet_auth_key() {
    let mut cmd = CommandBuilder::new("devsandbox");
    cmd.env("TS_AUTHKEY", "tskey-a");
    cmd.env("TS_AUTH_KEY", "tskey-b");
    cmd.env("PATH", "/bin");
    without_auth_key(&mut cmd);
    assert_eq!((cmd.get_env("TS_AUTHKEY"), cmd.get_env("TS_AUTH_KEY")), (None, None));
    assert_eq!(cmd.get_env("PATH"), Some(std::ffi::OsStr::new("/bin")));
    let built = pty_command(vec!["devsandbox".into(), "exec".into()], None);
    assert_eq!((built.get_env("TS_AUTHKEY"), built.get_env("TS_AUTH_KEY")), (None, None));
    assert_eq!(built.get_env("TERM"), Some(std::ffi::OsStr::new("xterm-256color")));
}
