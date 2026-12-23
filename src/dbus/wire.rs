//! The D-Bus wire format, the subset the notifier needs
//! (docs/architecture/daemon/notifications.md): messages and their header
//! fields, bodies over `y b i u s o g v`, arrays, dict entries and
//! structs; written little-endian, read in either byte order. [`decode`]
//! answers any bytes with a message or an error, never a panic: they can
//! come from any peer on the bus. A frame's length is known from its first
//! 16 bytes ([`frame_len`]), so a message this subset can't decode is
//! skipped whole, and one over [`MAX_MESSAGE`] is refused before it's read.

use anyhow::{Result, bail, ensure};

pub const MAX_MESSAGE: usize = 128 << 20;

pub const FIXED: usize = 16;

const MAX_ARRAY: usize = 64 << 20;

const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Byte(u8),
    Bool(bool),
    I32(i32),
    U32(u32),
    Str(String),
    Path(String),
    Sig(String),
    Variant(Box<Value>),
    Array(String, Vec<Value>),
    Entry(Box<Value>, Box<Value>),
    Struct(Vec<Value>),
}

impl Value {
    pub fn signature(&self) -> String {
        match self {
            Value::Byte(_) => "y".into(),
            Value::Bool(_) => "b".into(),
            Value::I32(_) => "i".into(),
            Value::U32(_) => "u".into(),
            Value::Str(_) => "s".into(),
            Value::Path(_) => "o".into(),
            Value::Sig(_) => "g".into(),
            Value::Variant(_) => "v".into(),
            Value::Array(elem, _) => format!("a{elem}"),
            Value::Entry(k, v) => format!("{{{}{}}}", k.signature(), v.signature()),
            Value::Struct(fields) => format!("({})", fields.iter().map(Value::signature).collect::<String>()),
        }
    }

    pub fn str(&self) -> Option<&str> {
        match self {
            Value::Str(s) | Value::Path(s) | Value::Sig(s) => Some(s),
            _ => None,
        }
    }

    pub fn u32(&self) -> Option<u32> {
        match self {
            Value::U32(n) => Some(*n),
            _ => None,
        }
    }

    pub fn strs(&self) -> Option<Vec<&str>> {
        match self {
            Value::Array(_, items) => items.iter().map(Value::str).collect(),
            _ => None,
        }
    }
}

pub fn strs<S: AsRef<str>>(items: &[S]) -> Value {
    Value::Array("s".into(), items.iter().map(|s| Value::Str(s.as_ref().to_string())).collect())
}

pub fn dict(entries: Vec<(&str, Value)>) -> Value {
    let entry = |(k, v): (&str, Value)| Value::Entry(Box::new(Value::Str(k.to_string())), Box::new(Value::Variant(Box::new(v))));
    Value::Array("{sv}".into(), entries.into_iter().map(entry).collect())
}

fn align_of(code: u8) -> usize {
    match code {
        b'y' | b'g' | b'v' => 1,
        b'(' | b'{' | b'x' | b't' | b'd' => 8,
        _ => 4,
    }
}

fn split_type(sig: &str) -> Result<(&str, &str)> {
    ensure!(sig.is_ascii(), "signature {sig:?}");
    let b = sig.as_bytes();
    let mut i = 0;
    while b.get(i) == Some(&b'a') {
        i += 1;
    }
    let end = match b.get(i) {
        Some(b'(' | b'{') => {
            let mut depth = 0usize;
            let mut j = i;
            loop {
                match b.get(j) {
                    Some(b'(' | b'{') => depth += 1,
                    Some(b')' | b'}') => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            break j + 1;
                        }
                    }
                    None => bail!("unbalanced signature `{sig}`"),
                    _ => {}
                }
                j += 1;
            }
        }
        Some(b')' | b'}') => bail!("unbalanced signature `{sig}`"),
        Some(_) => i + 1,
        None => bail!("incomplete signature `{sig}`"),
    };
    ensure!(end - i > 2 || !matches!(b.get(i), Some(b'(' | b'{')), "empty struct in `{sig}`");
    Ok(sig.split_at(end))
}

struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn pad(&mut self, align: usize) {
        while !self.buf.len().is_multiple_of(align) {
            self.buf.push(0);
        }
    }

    fn u32(&mut self, n: u32) {
        self.pad(4);
        self.buf.extend(n.to_le_bytes());
    }

    fn put(&mut self, v: &Value) {
        match v {
            Value::Byte(b) => self.buf.push(*b),
            Value::Bool(b) => self.u32(u32::from(*b)),
            Value::I32(n) => self.u32(*n as u32),
            Value::U32(n) => self.u32(*n),
            Value::Str(s) | Value::Path(s) => {
                self.u32(s.len() as u32);
                self.buf.extend(s.as_bytes());
                self.buf.push(0);
            }
            Value::Sig(s) => {
                self.buf.push(s.len() as u8);
                self.buf.extend(s.as_bytes());
                self.buf.push(0);
            }
            Value::Variant(inner) => {
                self.put(&Value::Sig(inner.signature()));
                self.put(inner);
            }
            Value::Array(elem, items) => {
                self.u32(0);
                let at = self.buf.len() - 4;
                self.pad(elem.bytes().next().map_or(1, align_of));
                let start = self.buf.len();
                for item in items {
                    self.put(item);
                }
                let len = (self.buf.len() - start) as u32;
                self.buf[at..at + 4].copy_from_slice(&len.to_le_bytes());
            }
            Value::Entry(k, v) => {
                self.pad(8);
                self.put(k);
                self.put(v);
            }
            Value::Struct(fields) => {
                self.pad(8);
                for f in fields {
                    self.put(f);
                }
            }
        }
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    at: usize,
    big: bool,
}

impl<'a> Reader<'a> {
    fn pad(&mut self, align: usize) -> Result<()> {
        let next = self.at.next_multiple_of(align);
        ensure!(next <= self.buf.len(), "truncated message");
        self.at = next;
        Ok(())
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.at.checked_add(n).filter(|&e| e <= self.buf.len());
        let Some(end) = end else { bail!("truncated message") };
        let out = &self.buf[self.at..end];
        self.at = end;
        Ok(out)
    }

    fn u32(&mut self) -> Result<u32> {
        self.pad(4)?;
        let b: [u8; 4] = self.take(4)?.try_into()?;
        Ok(if self.big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) })
    }

    fn string(&mut self, len: usize) -> Result<String> {
        let b = self.take(len.saturating_add(1))?;
        ensure!(b[len] == 0, "unterminated string");
        Ok(String::from_utf8(b[..len].to_vec())?)
    }

    fn get(&mut self, sig: &str, depth: usize) -> Result<Value> {
        ensure!(depth <= MAX_DEPTH, "nested too deep");
        let Some(&code) = sig.as_bytes().first() else { bail!("empty signature") };
        let inner = || sig.get(1..sig.len().saturating_sub(1)).ok_or_else(|| anyhow::anyhow!("signature `{sig}`"));
        Ok(match code {
            b'y' => Value::Byte(self.take(1)?[0]),
            b'b' => Value::Bool(match self.u32()? {
                0 => false,
                1 => true,
                n => bail!("boolean {n}"),
            }),
            b'i' => Value::I32(self.u32()? as i32),
            b'u' => Value::U32(self.u32()?),
            b's' => {
                let n = self.u32()? as usize;
                Value::Str(self.string(n)?)
            }
            b'o' => {
                let n = self.u32()? as usize;
                Value::Path(self.string(n)?)
            }
            b'g' => {
                let n = self.take(1)?[0] as usize;
                let s = self.string(n)?;
                ensure!(s.is_ascii(), "signature `{s}`");
                Value::Sig(s)
            }
            b'v' => {
                let Value::Sig(inner) = self.get("g", depth)? else { unreachable!() };
                let (one, rest) = split_type(&inner)?;
                ensure!(rest.is_empty(), "variant of `{inner}`");
                Value::Variant(Box::new(self.get(one, depth + 1)?))
            }
            b'a' => {
                let elem = sig.get(1..).unwrap_or_default();
                let Some(&first) = elem.as_bytes().first() else { bail!("array of nothing") };
                let len = self.u32()? as usize;
                ensure!(len <= MAX_ARRAY, "a {len}-byte array");
                self.pad(align_of(first))?;
                let end = self.at.checked_add(len).filter(|&e| e <= self.buf.len());
                let Some(end) = end else { bail!("truncated message") };
                let mut items = Vec::new();
                while self.at < end {
                    let before = self.at;
                    items.push(self.get(elem, depth + 1)?);
                    ensure!(self.at > before, "an empty array element");
                }
                ensure!(self.at == end, "array overruns its length");
                Value::Array(elem.to_string(), items)
            }
            b'{' => {
                self.pad(8)?;
                let (k, v) = split_type(inner()?)?;
                let (v, rest) = split_type(v)?;
                ensure!(rest.is_empty(), "dict entry `{sig}`");
                Value::Entry(Box::new(self.get(k, depth + 1)?), Box::new(self.get(v, depth + 1)?))
            }
            b'(' => {
                self.pad(8)?;
                let mut rest = inner()?;
                let mut fields = Vec::new();
                while !rest.is_empty() {
                    let (one, more) = split_type(rest)?;
                    fields.push(self.get(one, depth + 1)?);
                    rest = more;
                }
                Value::Struct(fields)
            }
            c => bail!("unsupported type `{}`", c as char),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Call = 1,
    Return = 2,
    Error = 3,
    Signal = 4,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub kind: Kind,
    pub flags: u8,
    pub serial: u32,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub destination: Option<String>,
    pub error_name: Option<String>,
    pub reply_serial: Option<u32>,
    pub sender: Option<String>,
    pub body: Vec<Value>,
}

impl Message {
    fn new(kind: Kind) -> Message {
        Message {
            kind,
            flags: 0,
            serial: 0,
            path: None,
            interface: None,
            member: None,
            destination: None,
            error_name: None,
            reply_serial: None,
            sender: None,
            body: Vec::new(),
        }
    }

    pub fn call(destination: &str, path: &str, interface: &str, member: &str, body: Vec<Value>) -> Message {
        Message {
            path: Some(path.into()),
            interface: Some(interface.into()),
            member: Some(member.into()),
            destination: Some(destination.into()),
            body,
            ..Message::new(Kind::Call)
        }
    }

    #[cfg(test)]
    pub fn signal(path: &str, interface: &str, member: &str, body: Vec<Value>) -> Message {
        Message { path: Some(path.into()), interface: Some(interface.into()), member: Some(member.into()), body, ..Message::new(Kind::Signal) }
    }

    pub fn reply(to: &Message, body: Vec<Value>) -> Message {
        Message { reply_serial: Some(to.serial), destination: to.sender.clone(), body, ..Message::new(Kind::Return) }
    }

    pub fn error(to: &Message, name: &str, text: &str) -> Message {
        Message { kind: Kind::Error, error_name: Some(name.into()), body: vec![Value::Str(text.into())], ..Message::reply(to, Vec::new()) }
    }

    pub fn encode(&self) -> Vec<u8> {
        let field = |code: u8, v: Value| Value::Struct(vec![Value::Byte(code), Value::Variant(Box::new(v))]);
        let text = |code: u8, s: &Option<String>| s.as_ref().map(|s| field(code, Value::Str(s.clone())));
        let sig: String = self.body.iter().map(Value::signature).collect();
        let fields: Vec<Value> = [
            self.path.as_ref().map(|p| field(1, Value::Path(p.clone()))),
            text(2, &self.interface),
            text(3, &self.member),
            text(6, &self.destination),
            text(4, &self.error_name),
            self.reply_serial.map(|n| field(5, Value::U32(n))),
            text(7, &self.sender),
            (!sig.is_empty()).then(|| field(8, Value::Sig(sig))),
        ]
        .into_iter()
        .flatten()
        .collect();
        let mut w = Writer { buf: vec![b'l', self.kind as u8, self.flags, 1] };
        w.u32(0);
        w.u32(self.serial);
        w.put(&Value::Array("(yv)".into(), fields));
        w.pad(8);
        let start = w.buf.len();
        for v in &self.body {
            w.put(v);
        }
        let len = (w.buf.len() - start) as u32;
        w.buf[4..8].copy_from_slice(&len.to_le_bytes());
        w.buf
    }
}

pub fn frame_len(head: &[u8; FIXED]) -> Result<usize> {
    let big = match head[0] {
        b'l' => false,
        b'B' => true,
        b => bail!("byte order {b:#04x}"),
    };
    ensure!(head[3] == 1, "protocol version {}", head[3]);
    let word = |at: usize| {
        let b: [u8; 4] = head[at..at + 4].try_into().unwrap();
        u64::from(if big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) })
    };
    let total = (FIXED as u64 + word(12)).next_multiple_of(8) + word(4);
    ensure!(total <= MAX_MESSAGE as u64, "a {total}-byte message");
    Ok(total as usize)
}

pub fn decode(buf: &[u8]) -> Result<Message> {
    let head: &[u8; FIXED] = buf.get(..FIXED).and_then(|h| h.try_into().ok()).ok_or_else(|| anyhow::anyhow!("truncated message"))?;
    ensure!(frame_len(head)? == buf.len(), "message length mismatch");
    let kind = match buf[1] {
        1 => Kind::Call,
        2 => Kind::Return,
        3 => Kind::Error,
        4 => Kind::Signal,
        k => bail!("message type {k}"),
    };
    let mut r = Reader { buf, at: 4, big: buf[0] == b'B' };
    let body_len = r.u32()? as usize;
    let mut m = Message { flags: buf[2], serial: r.u32()?, ..Message::new(kind) };
    let Value::Array(_, fields) = r.get("a(yv)", 0)? else { bail!("header fields") };
    let mut sig = String::new();
    for f in fields {
        let Value::Struct(f) = f else { bail!("header field") };
        let [Value::Byte(code), Value::Variant(v)] = f.as_slice() else { bail!("header field") };
        match (*code, v.as_ref()) {
            (1, Value::Path(p)) => m.path = Some(p.clone()),
            (2, Value::Str(s)) => m.interface = Some(s.clone()),
            (3, Value::Str(s)) => m.member = Some(s.clone()),
            (4, Value::Str(s)) => m.error_name = Some(s.clone()),
            (5, Value::U32(n)) => m.reply_serial = Some(*n),
            (6, Value::Str(s)) => m.destination = Some(s.clone()),
            (7, Value::Str(s)) => m.sender = Some(s.clone()),
            (8, Value::Sig(s)) => sig = s.clone(),
            (1..=8, v) => bail!("header field {code} of type `{}`", v.signature()),
            _ => {}
        }
    }
    let required = match kind {
        Kind::Call => m.path.is_some() && m.member.is_some(),
        Kind::Signal => m.path.is_some() && m.interface.is_some() && m.member.is_some(),
        Kind::Error => m.error_name.is_some() && m.reply_serial.is_some(),
        Kind::Return => m.reply_serial.is_some(),
    };
    ensure!(required, "a {kind:?} without its required header fields");
    r.pad(8)?;
    ensure!(r.at.checked_add(body_len) == Some(buf.len()), "body length mismatch");
    let mut rest = sig.as_str();
    while !rest.is_empty() {
        let (one, more) = split_type(rest)?;
        m.body.push(r.get(one, 0)?);
        rest = more;
    }
    ensure!(r.at == buf.len(), "body shorter than its length");
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    const BUS: &str = "org.freedesktop.DBus";

    #[test]
    fn hello_encodes_as_the_bus_expects() {
        let hello = Message { serial: 1, ..Message::call(BUS, "/org/freedesktop/DBus", BUS, "Hello", vec![]) };
        let mut want = b"l\x01\x00\x01\x00\x00\x00\x00\x01\x00\x00\x00m\x00\x00\x00".to_vec();
        want.extend(b"\x01\x01o\x00\x15\x00\x00\x00/org/freedesktop/DBus\x00\x00\x00");
        want.extend(b"\x02\x01s\x00\x14\x00\x00\x00org.freedesktop.DBus\x00\x00\x00\x00");
        want.extend(b"\x03\x01s\x00\x05\x00\x00\x00Hello\x00\x00\x00");
        want.extend(b"\x06\x01s\x00\x14\x00\x00\x00org.freedesktop.DBus\x00\x00\x00\x00");
        assert_eq!(hello.encode(), want);
        assert_eq!(decode(&want).unwrap(), hello);
    }

    fn notify(hints: Value) -> Message {
        let body = vec![
            Value::Str("ds".into()),
            Value::U32(0),
            Value::Str("".into()),
            Value::Str("t".into()),
            Value::Str("b".into()),
            strs(&["k", "K"]),
            hints,
            Value::I32(-1),
        ];
        Message { serial: 2, ..Message::call("n", "/n", "n", "Notify", body) }
    }

    const NOTIFY_HEAD: &str = "6c010001 BBBBBBBB 02000000 53000000
                               01016f00 02000000 2f6e0000 00000000
                               02017300 01000000 6e000000 00000000
                               03017300 06000000 4e6f7469 66790000
                               06017300 01000000 6e000000 00000000
                               08016700 0d737573 73736173 617b7376 7d690000";

    const NOTIFY_ARGS: &str = "02000000 64730000 00000000 00000000 00000000
                               01000000 74000000 01000000 62000000
                               0e000000 01000000 6b000000 01000000 4b000000";

    #[test]
    fn notify_encodes_an_empty_dict_with_its_padding() {
        let empty = notify(dict(vec![]));
        let want = hex(&format!("{} 00000000 {NOTIFY_ARGS} 00000000 00000000 ffffffff", NOTIFY_HEAD.replace("BBBBBBBB", "44000000")));
        assert_eq!(empty.encode(), want);
        assert_eq!(decode(&want).unwrap(), empty);
    }

    #[test]
    fn notify_encodes_a_dict_with_a_byte_variant() {
        let hints = notify(dict(vec![("urgency", Value::Byte(1))]));
        let entry = "07000000 75726765 6e637900 01790001";
        let want = hex(&format!("{} 00000000 {NOTIFY_ARGS} 10000000 00000000 {entry} ffffffff", NOTIFY_HEAD.replace("BBBBBBBB", "54000000")));
        assert_eq!(hints.encode(), want);
        assert_eq!(decode(&want).unwrap(), hints);
    }

    #[test]
    fn big_endian_messages_are_read() {
        let mut buf = hex("42020001 00000004 00000007 0000000f 05017500 00000003 08016700 01750000 0000002a");
        assert_eq!(frame_len(buf[..FIXED].try_into().unwrap()).unwrap(), buf.len());
        let m = decode(&buf).unwrap();
        assert_eq!((m.kind, m.serial, m.reply_serial, m.body.clone()), (Kind::Return, 7, Some(3), vec![Value::U32(42)]));
        buf.push(0);
        assert!(decode(&buf).is_err(), "a length mismatch");
    }

    #[test]
    fn big_endian_strings_and_arrays_are_read() {
        let buf = hex(
            "42020001 0000001b 00000007 00000011 05017500 00000003 08016700 03736173
             00000000 00000000 00000002 68690000 0000000f 00000001 61000000 00000002 626300",
        );
        let m = decode(&buf).unwrap();
        assert_eq!((m.serial, m.reply_serial), (7, Some(3)));
        assert_eq!(m.body, [Value::Str("hi".into()), strs(&["a", "bc"])]);
    }

    fn patched(m: &Message, from: &[u8], to: &[u8]) -> Vec<u8> {
        let mut buf = m.encode();
        let at = buf.windows(from.len()).position(|w| w == from).expect("the bytes to patch");
        buf[at..at + to.len()].copy_from_slice(to);
        buf
    }

    #[test]
    fn hostile_frames_fail_to_decode_without_panicking() {
        let sig1 = Message { serial: 1, ..Message::signal("/p", "i", "m", vec![Value::U32(1)]) };
        let mut hostile = vec![
            patched(&sig1, b"\x01u\x00", b"\x01\xc3\x00"),
            patched(&sig1, b"\x08\x01g\x00\x01u", b"\x08\x01s\x00\x01u"),
            patched(&sig1, b"\x08\x01g\x00\x01u", b"\x08\x01g\x00\xffu"),
            patched(&sig1, b"\x01\x01o\x00", b"\x01\x01s\x00"),
            patched(&sig1, b"\x03\x01s\x00", b"\x03\x01u\x00"),
        ];
        let arr = Message { serial: 2, ..Message::signal("/p", "i", "m", vec![strs(&["a", "b"])]) };
        hostile.push(patched(&arr, b"\x0e\x00\x00\x00", b"\xff\xff\x00\x00"));
        hostile.push(patched(&arr, b"\x0e\x00\x00\x00", b"\x0f\x00\x00\x00"));
        hostile.push(patched(&arr, b"\x02as\x00", b"\x02a(\x00"));
        hostile.push(patched(&arr, b"\x02as\x00", b"\x02aa\x00"));
        hostile.push(patched(&arr, b"\x02as\x00", b"\x02a}\x00"));
        let full = arr.encode();
        for cut in [FIXED, FIXED + 3, full.len() - 1] {
            let mut short = full[..cut].to_vec();
            let fields = (cut - FIXED) as u32;
            short[12..16].copy_from_slice(&fields.to_le_bytes());
            short[4..8].copy_from_slice(&0u32.to_le_bytes());
            hostile.push(short);
        }
        hostile.push(full[..FIXED - 1].to_vec());
        for (i, buf) in hostile.iter().enumerate() {
            let got = std::panic::catch_unwind(|| decode(buf));
            assert!(matches!(got, Ok(Err(_))), "frame {i} decoded or panicked: {:?}", got.map(|r| r.map(|m| m.body)));
        }
        for bad in ["\u{e9}", "(\u{e9})", "a{\u{e9}}"] {
            assert!(split_type(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn oversized_or_foreign_frames_are_refused_by_their_head() {
        let mut head = [0u8; FIXED];
        head[..4].copy_from_slice(b"l\x01\x00\x01");
        head[4..8].copy_from_slice(&(MAX_MESSAGE as u32).to_le_bytes());
        assert!(frame_len(&head).unwrap_err().to_string().contains("-byte message"));
        head[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(frame_len(&head).unwrap(), FIXED);
        head[0] = b'x';
        assert!(frame_len(&head).is_err());
    }

    #[test]
    fn unsupported_or_malformed_bodies_fail_to_decode() {
        let mut m = Message::signal("/p", "i", "m", vec![Value::U32(1)]).encode();
        let at = m.windows(3).position(|w| w == b"\x01u\x00").unwrap();
        m[at + 1] = b't';
        assert!(decode(&m).unwrap_err().to_string().contains("unsupported type"));
        let mut unknown = Message::signal("/p", "i", "m", vec![]).encode();
        unknown[1] = 9;
        assert!(decode(&unknown).is_err());
        assert!(split_type("(").is_err() && split_type("()").is_err() && split_type("a").is_err() && split_type("}").is_err());
        assert_eq!(split_type("a{sv}i").unwrap(), ("a{sv}", "i"));
        assert_eq!(split_type("(yv)").unwrap(), ("(yv)", ""));
    }

    #[test]
    fn values_round_trip_through_a_message() {
        let body = vec![
            Value::Bool(true),
            Value::Path("/a/b".into()),
            Value::Variant(Box::new(strs(&["x", "y"]))),
            Value::Array("(us)".into(), vec![Value::Struct(vec![Value::U32(3), Value::Str("z".into())])]),
            Value::Sig("a{sv}".into()),
            Value::Byte(7),
        ];
        let m = Message { serial: 9, sender: Some(":1.2".into()), ..Message::signal("/p", "i.f", "M", body) };
        assert_eq!(decode(&m.encode()).unwrap(), m);
        let reply = Message { serial: 10, ..Message::error(&m, "e.Failed", "why") };
        let back = decode(&reply.encode()).unwrap();
        assert_eq!((back.kind, back.reply_serial, back.destination.as_deref()), (Kind::Error, Some(9), Some(":1.2")));
        assert_eq!(back.body[0].strs(), None);
        assert_eq!(strs(&["a"]).strs(), Some(vec!["a"]));
    }
}
