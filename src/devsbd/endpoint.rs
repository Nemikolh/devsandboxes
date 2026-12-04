//! The `channel::ENDPOINT` stream's handshake (docs/architecture/helper/protocol.md,
//! _Endpoints_), shared by the host and the helper (devsbd includes it via
//! `#[path]`; std only, its JSON through `rpc.rs`'s codec). The host writes
//! one [`Request`] line naming the in-container socket to dial, or (to a
//! helper advertising `caps::ENDPOINT_COMMAND`) the command to spawn; the
//! helper answers one line, `{"ok":true}` or `{"error":"<why>"}`. After `ok`
//! the stream is the socket's (or the command's stdio) bytes both ways; after
//! an error the helper closes.

use std::io::{self, Read};

use super::rpc::{decode_json, encode_json, Json, Obj};

/// Upper bound on an answer line, newline included.
pub const MAX_LINE: usize = 4096;

/// Upper bound on a request line, newline included: a command's argv
/// ([`MAX_COMMAND`]) plus its cwd, user, env and caller.
pub const MAX_REQUEST: usize = 64 * 1024;

/// Most variables in a command's `env`.
pub const MAX_ENV: usize = 256;

/// Most arguments in a command, its program included.
pub const MAX_ARGS: usize = 64;

/// In bytes.
pub const MAX_ARG: usize = 4096;

/// As encoded on the wire (its JSON array), in bytes.
pub const MAX_COMMAND: usize = 32 * 1024;

/// Upper bound, in bytes, on the `Eof` reason a failed command's stream
/// ends with (`exited <code>: <stderr tail>`); the host cuts a longer one.
pub const MAX_REASON: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// `{"socket"}`: the in-container unix socket to dial.
    Socket(String),
    /// `{"command","cwd","user"?,"env"?,"caller"}`: spawn `command` in
    /// `cwd` as `user` (absent: the helper's own user), `env` (an object,
    /// `devsandbox exec`'s env) over the helper's, then `caller` in its
    /// `DEVSANDBOX_CALLER`; its stdin and stdout are the stream.
    Command { command: Vec<String>, cwd: String, user: Option<String>, env: Vec<(String, String)>, caller: String },
}

impl Request {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Request::Socket(socket) => line(Obj::new().with("socket", socket.as_str())),
            Request::Command { command, cwd, user, env, caller } => {
                let mut obj = Obj::new().with("command", command.clone()).with("cwd", cwd.as_str());
                if let Some(user) = user {
                    obj = obj.with("user", user.as_str());
                }
                if !env.is_empty() {
                    obj = obj.with("env", env.clone());
                }
                line(obj.with("caller", caller.as_str()))
            }
        }
    }

    /// One line, its `\n` included; the socket path ([`check_socket`]) and
    /// the command ([`check_command`], [`check_env`], cwd, user, caller) are
    /// checked since the helper dials or runs whatever it names.
    pub fn parse(line: &[u8]) -> Result<Request, String> {
        let obj = parse_obj(line, "endpoint request", MAX_REQUEST)?;
        match (obj.get("socket"), obj.get("command")) {
            (Some(_), Some(_)) => Err("endpoint request with both `socket` and `command`".into()),
            (Some(_), None) => {
                let socket = obj.str("socket").ok_or("endpoint request without a `socket` string")?;
                check_socket(socket)?;
                Ok(Request::Socket(socket.to_string()))
            }
            (None, Some(_)) => {
                let command = obj.strs("command").ok_or("endpoint request: `command` is not an array of strings")?;
                check_command(command)?;
                let cwd = obj.str("cwd").ok_or("endpoint request without a `cwd` string")?;
                if !cwd.starts_with('/') || cwd.contains('\0') {
                    return Err(format!("endpoint cwd `{}` must be an absolute path", cwd.escape_debug()));
                }
                let user = match obj.get("user") {
                    None => None,
                    Some(Json::Str(u)) if !u.is_empty() && !u.contains('\0') => Some(u.clone()),
                    Some(_) => return Err("endpoint request: `user` must be a non-empty string".into()),
                };
                let env = match obj.get("env") {
                    None => Vec::new(),
                    Some(_) => obj.map("env").ok_or("endpoint request: `env` must map names to strings")?,
                };
                check_env(&env)?;
                let caller = obj.str("caller").filter(|c| !c.is_empty() && !c.contains('\0'));
                let caller = caller.ok_or("endpoint request without a `caller` string")?;
                Ok(Request::Command { command: command.to_vec(), cwd: cwd.to_string(), user, env, caller: caller.to_string() })
            }
            (None, None) => Err("endpoint request without a `socket` or a `command`".into()),
        }
    }
}

/// The helper's line: `Ok` once the socket is dialed or the command
/// spawned, else why not.
pub fn encode_answer(answer: &Result<(), String>) -> Vec<u8> {
    match answer {
        Ok(()) => line(Obj::new().with("ok", true)),
        Err(why) => line(Obj::new().with("error", why.as_str())),
    }
}

/// `Ok(Err(why))` is the helper's refusal; `Err` a line that isn't an answer.
pub fn parse_answer(line: &[u8]) -> Result<Result<(), String>, String> {
    let obj = parse_obj(line, "endpoint answer", MAX_LINE)?;
    if let Some(why) = obj.str("error") {
        return Ok(Err(why.to_string()));
    }
    match obj.bool("ok") {
        Some(true) => Ok(Ok(())),
        _ => Err("endpoint answer is neither `ok` nor `error`".into()),
    }
}

/// Absolute, no `..` segment, no NUL: the same rule `src/endpoints.rs`
/// applies to a feature's declaration, checked again where the path is
/// dialed.
pub fn check_socket(socket: &str) -> Result<(), String> {
    if !socket.starts_with('/') || socket.contains('\0') || socket.split('/').any(|seg| seg == "..") {
        return Err(format!("endpoint socket `{}` must be an absolute path without `..`", socket.escape_debug()));
    }
    Ok(())
}

/// A command endpoint's argv: 1 to [`MAX_ARGS`] arguments of at most
/// [`MAX_ARG`] bytes, [`MAX_COMMAND`] encoded, the program an absolute path,
/// no NUL anywhere (it couldn't reach `execve`). The rule `src/endpoints.rs`
/// applies to a feature's declaration, checked again where it runs.
pub fn check_command(command: &[String]) -> Result<(), String> {
    let Some(program) = command.first() else { return Err("`command` is empty".into()) };
    if command.len() > MAX_ARGS {
        return Err(format!("`command` has {} arguments, at most {MAX_ARGS}", command.len()));
    }
    if !program.starts_with('/') {
        return Err(format!("`command`'s program `{}` must be an absolute path", program.escape_debug()));
    }
    if let Some(i) = command.iter().position(|a| a.len() > MAX_ARG) {
        return Err(format!("`command` argument {i} is longer than {MAX_ARG} bytes"));
    }
    if command.iter().any(|a| a.contains('\0')) {
        return Err("`command` arguments can't hold a NUL".into());
    }
    if encode_json(&Json::Strs(command.to_vec())).len() > MAX_COMMAND {
        return Err(format!("`command` is longer than {MAX_COMMAND} bytes"));
    }
    Ok(())
}

/// At most [`MAX_ENV`] variables, names non-empty without `=` or NUL,
/// values without NUL: what `execve`'s environment can carry.
pub fn check_env(env: &[(String, String)]) -> Result<(), String> {
    if env.len() > MAX_ENV {
        return Err(format!("`env` has {} variables, at most {MAX_ENV}", env.len()));
    }
    for (name, value) in env {
        if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
            return Err(format!("`env` variable `{}` is not a name without `=` and a value without NUL", name.escape_debug()));
        }
    }
    Ok(())
}

/// Read one handshake line of at most `max` bytes off `r` a byte at a time,
/// so nothing past its newline is taken (the stream's bytes follow it).
pub fn read_line(r: &mut impl Read, max: usize) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while line.last() != Some(&b'\n') {
        if line.len() == max {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("no endpoint line in the first {max} bytes")));
        }
        match r.read(&mut byte) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stream ended inside its endpoint line")),
            Ok(_) => line.push(byte[0]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(line)
}

fn line(obj: Obj) -> Vec<u8> {
    let mut out = encode_json(&Json::Obj(obj)).into_bytes();
    out.push(b'\n');
    out
}

fn parse_obj(line: &[u8], what: &str, max: usize) -> Result<Obj, String> {
    if line.len() > max {
        return Err(format!("{what} longer than {max} bytes"));
    }
    let text = std::str::from_utf8(line).map_err(|_| format!("{what} is not utf-8"))?;
    let text = text.strip_suffix('\n').ok_or_else(|| format!("{what} without its newline"))?;
    match decode_json(text).map_err(|e| format!("{what}: {e}"))? {
        Json::Obj(obj) => Ok(obj),
        _ => Err(format!("{what} is not a JSON object")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn command(argv: &[&str], user: Option<&str>) -> Request {
        Request::Command {
            command: argv.iter().map(|a| a.to_string()).collect(),
            cwd: "/workspaces/web".into(),
            user: user.map(str::to_string),
            env: Vec::new(),
            caller: "user".into(),
        }
    }

    #[test]
    fn request_round_trips_and_has_its_wire_shape() {
        let req = Request::Socket("/run/zidane/agent.sock".into());
        assert_eq!(req.encode(), b"{\"socket\":\"/run/zidane/agent.sock\"}\n");
        assert_eq!(Request::parse(&req.encode()).unwrap(), req);

        let req = command(&["/usr/local/bin/claude", "-p", "a \"quoted\"\nline"], Some("vscode"));
        let wire = "{\"command\":[\"/usr/local/bin/claude\",\"-p\",\"a \\\"quoted\\\"\\nline\"],\"cwd\":\"/workspaces/web\",\"user\":\"vscode\",\"caller\":\"user\"}\n";
        assert_eq!(String::from_utf8(req.encode()).unwrap(), wire);
        assert_eq!(Request::parse(&req.encode()).unwrap(), req);
        let own = command(&["/bin/agent"], None);
        assert_eq!(own.encode(), b"{\"command\":[\"/bin/agent\"],\"cwd\":\"/workspaces/web\",\"caller\":\"user\"}\n");
        assert_eq!(Request::parse(&own.encode()).unwrap(), own);

        let Request::Command { command, cwd, user, caller, .. } = own else { unreachable!() };
        let env = vec![("GIT_CONFIG_COUNT".to_string(), "1".to_string()), ("EMPTY".into(), "".into())];
        let with_env = Request::Command { command, cwd, user, env, caller };
        let wire = "{\"command\":[\"/bin/agent\"],\"cwd\":\"/workspaces/web\",\"env\":{\"GIT_CONFIG_COUNT\":\"1\",\"EMPTY\":\"\"},\"caller\":\"user\"}\n";
        assert_eq!(String::from_utf8(with_env.encode()).unwrap(), wire);
        assert_eq!(Request::parse(&with_env.encode()).unwrap(), with_env);
    }

    #[test]
    fn request_rejects_bad_sockets_and_bad_lines() {
        for socket in ["relative.sock", "/run/../etc/x", "/run/a\0b", ""] {
            let line = Request::Socket(socket.into()).encode();
            assert!(Request::parse(&line).is_err(), "{socket:?}");
        }
        for line in [&b"{\"socket\":\"/a\"}"[..], b"[]\n", b"{}\n", b"{\"socket\":1}\n", b"\xff\n"] {
            assert!(Request::parse(line).is_err(), "{line:?}");
        }
        let long = Request::Socket(format!("/{}", "a".repeat(MAX_REQUEST))).encode();
        assert!(Request::parse(&long).unwrap_err().contains("longer than"));
    }

    #[test]
    fn request_rejects_bad_commands() {
        let err = |line: &str| Request::parse(format!("{line}\n").as_bytes()).unwrap_err();
        assert!(err(r#"{"socket":"/a","command":["/b"],"cwd":"/","caller":"user"}"#).contains("both"));
        assert!(err(r#"{"command":[],"cwd":"/","caller":"user"}"#).contains("empty"));
        assert!(err(r#"{"command":"/b","cwd":"/","caller":"user"}"#).contains("array of strings"));
        assert!(err(r#"{"command":["b"],"cwd":"/","caller":"user"}"#).contains("absolute"));
        assert!(err(r#"{"command":["/b","\u0000"],"cwd":"/","caller":"user"}"#).contains("NUL"));
        assert!(err(r#"{"command":["/b"],"caller":"user"}"#).contains("`cwd`"));
        assert!(err(r#"{"command":["/b"],"cwd":"w","caller":"user"}"#).contains("absolute"));
        assert!(err(r#"{"command":["/b"],"cwd":"/"}"#).contains("`caller`"));
        assert!(err(r#"{"command":["/b"],"cwd":"/","caller":""}"#).contains("`caller`"));
        assert!(err(r#"{"command":["/b"],"cwd":"/","user":"","caller":"user"}"#).contains("`user`"));
        assert!(err(r#"{"command":["/b"],"cwd":"/","user":1,"caller":"user"}"#).contains("`user`"));
        assert!(err(r#"{"command":["/b"],"cwd":"/","env":["A=1"],"caller":"user"}"#).contains("`env` must map"));
        assert!(err(r#"{"command":["/b"],"cwd":"/","env":{"A":1},"caller":"user"}"#).contains("`env` must map"));
        assert!(err(r#"{"command":["/b"],"cwd":"/","env":{"A=B":"1"},"caller":"user"}"#).contains("`A=B`"));
        assert!(err(r#"{"command":["/b"],"cwd":"/","env":{"":"1"},"caller":"user"}"#).contains("`env` variable"));
        assert!(err(r#"{"command":["/b"],"cwd":"/","env":{"A":"\u0000"},"caller":"user"}"#).contains("`A`"));
    }

    #[test]
    fn env_is_bounded() {
        let env = |n: usize| -> Vec<(String, String)> { (0..n).map(|i| (format!("V{i}"), "x".into())).collect() };
        assert_eq!(check_env(&env(MAX_ENV)), Ok(()));
        assert!(check_env(&env(MAX_ENV + 1)).unwrap_err().contains("at most 256"));
        let huge = Request::Command {
            command: vec!["/b".into()],
            cwd: "/".into(),
            user: None,
            env: vec![("BIG".into(), "x".repeat(MAX_REQUEST))],
            caller: "user".into(),
        };
        assert!(Request::parse(&huge.encode()).unwrap_err().contains("longer than"), "the line bounds the env's size");
    }

    #[test]
    fn commands_are_bounded() {
        let argv = |n: usize, len: usize| -> Vec<String> {
            std::iter::once("/bin/a".to_string()).chain((1..n).map(|_| "x".repeat(len))).collect()
        };
        assert_eq!(check_command(&argv(MAX_ARGS, 8)), Ok(()));
        assert!(check_command(&argv(MAX_ARGS + 1, 8)).unwrap_err().contains("at most 64"));
        assert_eq!(check_command(&argv(2, MAX_ARG)), Ok(()));
        assert!(check_command(&argv(2, MAX_ARG + 1)).unwrap_err().contains("argument 1 is longer"));
        assert!(check_command(&argv(9, MAX_ARG)).unwrap_err().contains("longer than 32768"), "each fits, not their sum");
        let biggest = Request::Command {
            command: argv(8, MAX_ARG - 8),
            cwd: format!("/{}", "w".repeat(4096)),
            user: Some("u".repeat(256)),
            env: (0..64).map(|i| (format!("VARIABLE_{i}"), "v".repeat(200))).collect(),
            caller: "instance:0123456789abcdef".into(),
        };
        assert!(Request::parse(&biggest.encode()).is_ok(), "a full command fits a request line");
    }

    #[test]
    fn answers_round_trip() {
        assert_eq!(encode_answer(&Ok(())), b"{\"ok\":true}\n");
        assert_eq!(parse_answer(&encode_answer(&Ok(()))).unwrap(), Ok(()));
        let refused = Err("connection refused".to_string());
        assert_eq!(encode_answer(&refused), b"{\"error\":\"connection refused\"}\n");
        assert_eq!(parse_answer(&encode_answer(&refused)).unwrap(), refused);
        for line in [&b"{}\n"[..], b"{\"ok\":false}\n", b"ok\n"] {
            assert!(parse_answer(line).is_err(), "{line:?}");
        }
    }

    #[test]
    fn read_line_stops_at_the_newline_and_is_bounded() {
        let mut r = Cursor::new(b"{\"ok\":true}\nraw bytes".to_vec());
        assert_eq!(read_line(&mut r, MAX_LINE).unwrap(), b"{\"ok\":true}\n");
        let mut rest = String::new();
        r.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "raw bytes");

        let err = read_line(&mut Cursor::new(vec![b'a'; MAX_LINE + 1]), MAX_LINE).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(read_line(&mut Cursor::new([&[b'a'; MAX_LINE][..], b"\n"].concat()), MAX_REQUEST).is_ok());
        let err = read_line(&mut Cursor::new(b"{\"ok\"".to_vec()), MAX_LINE).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}
