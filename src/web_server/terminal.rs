//! Terminals in the page (docs/architecture/web/server.md, *Terminals*): a
//! WebSocket on `/api/terminal` runs `devsandbox exec` on a PTY here, as
//! the dashboard's own terminal does, in a helper session the page names,
//! so closing the tab leaves the shell (and zidane in it) running in the
//! container and the same id reattaches. The runtime's `exec` gives the
//! container `TERM=xterm` (8 colours) whatever the PTY here says, so the
//! program starts under `env` with what xterm.js renders ([`TERMINAL_ENV`]);
//! on this host it is the user's own login shell, with the PTY's env. `exec`
//! is told it is for somebody elsewhere, so it enters no more than the
//! device may whatever the name now leads to.
//!
//! The route checks the upgrade first (`app`); [`attach`] spawns
//! ([`Spawn`], a trait so tests run a script on a real PTY) and pumps both
//! ways. The page going, or a revocation, hangs up `exec`'s process group
//! through one [`ChildSlot`], which kills a hung-up child's group once its
//! PTY ended, so a process ignoring the hang-up goes too, and forgets the
//! group before the child is reaped, so no signal reaches a recycled pid.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::Value;

use crate::host_terminals::Elsewhere;
use super::ws::{INTERNAL, Message, NORMAL, Reader, Writer};

pub use crate::commands::exec::SHELL_FALLBACK_CMD as LOGIN_SHELL;

pub const TERMINAL_ENV: [&str; 2] = ["TERM=xterm-256color", "COLORTERM=truecolor"];
pub const PROGRAMS: [&str; 2] = ["shell", "zidane"];
pub const MAX_SIDE: u16 = 1000;
pub const GRACE: Duration = Duration::from_secs(5);
const MAX_REASON: usize = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalRequest {
    pub instance: String,
    pub session: String,
    pub program: &'static str,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Container,
    OnHost,
}

fn side(text: Option<&str>) -> Option<u16> {
    text.and_then(|t| t.trim().parse::<u16>().ok()).filter(|n| (1..=MAX_SIDE).contains(n))
}

pub fn parse_terminal(param: impl Fn(&str) -> Option<String>) -> Result<TerminalRequest, String> {
    let instance = param("instance").filter(|i| !i.is_empty()).ok_or("instance must be a name")?;
    let session = param("session").filter(|s| super::sessions::is_session_id(s)).ok_or("session must be <unix secs:010>-<4 hex>")?;
    let program = param("program").unwrap_or_else(|| "shell".into());
    let program = PROGRAMS.into_iter().find(|p| *p == program).ok_or_else(|| format!("program must be one of {}", PROGRAMS.join(", ")))?;
    let (Some(cols), Some(rows)) = (side(param("cols").as_deref()), side(param("rows").as_deref())) else {
        return Err(format!("cols and rows must be 1 to {MAX_SIDE}"));
    };
    Ok(TerminalRequest { instance, session, program, cols, rows })
}

pub fn exec_args(request: &TerminalRequest, place: Place) -> Vec<String> {
    let zidane = request.program == "zidane";
    let (from, command): (_, Vec<&str>) = match place {
        Place::OnHost if zidane => (Elsewhere::Sandboxed, vec!["zidane"]),
        Place::OnHost => (Elsewhere::Sandboxed, vec![]),
        Place::Container => {
            let program: &[&str] = if zidane { &["zidane"] } else { &LOGIN_SHELL };
            (Elsewhere::Containers, ["env"].iter().chain(&TERMINAL_ENV).chain(program).copied().collect())
        }
    };
    let here = format!("@/{}", request.instance);
    let head = ["exec", "--from-elsewhere", from.as_str(), "--session", &request.session, "-i", "-t", "--", &here];
    head.into_iter().chain(command).map(String::from).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Data(String),
    Resize(u16, u16),
}

pub fn parse_message(text: &str) -> Option<Input> {
    let value: Value = serde_json::from_str(text).ok()?;
    let side = |v: &Value| v.as_f64().filter(|n| n.fract() == 0.0 && (1.0..=f64::from(MAX_SIDE)).contains(n)).map(|n| n as u16);
    match value.get("type")?.as_str()? {
        "input" => Some(Input::Data(value.get("data")?.as_str()?.to_string())),
        "resize" => Some(Input::Resize(side(value.get("cols")?)?, side(value.get("rows")?)?)),
        _ => None,
    }
}

pub struct Spawned {
    pub master: Box<dyn MasterPty + Send>,
    pub child: Box<dyn Child + Send + Sync>,
    pub output: Box<dyn Read + Send>,
    pub input: Box<dyn Write + Send>,
}

pub trait Spawn: Send + Sync {
    fn spawn(&self, args: Vec<String>, cols: u16, rows: u16) -> Result<Spawned, String>;
}

pub fn open_pty(argv: Vec<String>, cols: u16, rows: u16, cwd: Option<PathBuf>) -> Result<Spawned, String> {
    let pair = native_pty_system().openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 }).map_err(|e| format!("cannot open a pty: {e}"))?;
    let cmd = pty_command(argv, cwd);
    let child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
    drop(pair.slave);
    let output = pair.master.try_clone_reader().map_err(|e| format!("cannot read the pty: {e}"))?;
    let input = pair.master.take_writer().map_err(|e| format!("cannot write the pty: {e}"))?;
    Ok(Spawned { master: pair.master, child, output, input })
}

fn pty_command(argv: Vec<String>, cwd: Option<PathBuf>) -> CommandBuilder {
    let mut cmd = CommandBuilder::from_argv(argv.into_iter().map(Into::into).collect());
    TERMINAL_ENV.iter().filter_map(|set| set.split_once('=')).for_each(|(name, value)| cmd.env(name, value));
    without_auth_key(&mut cmd);
    if let Some(cwd) = cwd {
        cmd.cwd(cwd);
    }
    cmd
}

fn without_auth_key(cmd: &mut CommandBuilder) {
    for name in crate::daemon_config::AUTH_KEY_ENV {
        cmd.env_remove(name);
    }
}

pub struct Exec {
    pub binary: PathBuf,
}

impl Spawn for Exec {
    fn spawn(&self, args: Vec<String>, cols: u16, rows: u16) -> Result<Spawned, String> {
        let mut argv = vec![self.binary.to_string_lossy().into_owned()];
        argv.extend(args);
        open_pty(argv, cols, rows, std::env::var_os("HOME").map(PathBuf::from))
    }
}

#[derive(Default)]
struct Slot {
    group: Option<u32>,
    reaped: bool,
    asked: Option<libc::c_int>,
}

#[derive(Clone, Default)]
pub struct ChildSlot(Arc<Mutex<Slot>>);

fn kill_group(group: u32, signal: libc::c_int) {
    unsafe {
        libc::kill(-(group as libc::pid_t), signal);
    }
}

impl ChildSlot {
    fn lock(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn spawned(&self, pid: Option<u32>) {
        let mut slot = self.lock();
        slot.group = pid;
        if let (Some(group), Some(signal)) = (pid, slot.asked) {
            kill_group(group, signal);
        }
    }

    fn reaping(&self) {
        let mut slot = self.lock();
        if let (Some(group), Some(_)) = (slot.group, slot.asked) {
            kill_group(group, libc::SIGKILL);
        }
        slot.group = None;
        slot.reaped = true;
    }

    pub fn signal(&self, signal: libc::c_int) {
        let mut slot = self.lock();
        if slot.reaped {
            return;
        }
        slot.asked = Some(signal);
        if let Some(group) = slot.group {
            kill_group(group, signal);
        }
    }
}

pub fn attach(mut reader: Reader, writer: Writer, spawner: &dyn Spawn, request: &TerminalRequest, place: Place, slot: ChildSlot, grace: Duration) {
    if writer.is_closed() {
        while let Ok(Some(_)) = reader.recv() {}
        return;
    }
    let Spawned { master, mut child, output, mut input } = match spawner.spawn(exec_args(request, place), request.cols, request.rows) {
        Ok(spawned) => spawned,
        Err(why) => {
            let reason: String = format!("can't start devsandbox exec: {why}").chars().take(MAX_REASON).collect();
            let _ = writer.close(INTERNAL, &reason);
            while let Ok(Some(_)) = reader.recv() {}
            return;
        }
    };
    slot.spawned(child.process_id());
    let (done, ended) = mpsc::channel();
    let pump = {
        let (writer, slot) = (writer.clone(), slot.clone());
        thread::spawn(move || {
            pump(output, &writer);
            slot.reaping();
            let code = child.wait().map_or(-1, |status| i64::from(status.exit_code()));
            let _ = writer.close(NORMAL, &format!("exit {code}"));
            let _ = done.send(());
        })
    };
    while let Ok(Some(message)) = reader.recv() {
        if writer.is_closed() {
            continue;
        }
        let text = match message {
            Message::Text(text) => text,
            Message::Binary(data) => String::from_utf8_lossy(&data).into_owned(),
        };
        match parse_message(&text) {
            Some(Input::Data(data)) => {
                let _ = input.write_all(data.as_bytes()).and_then(|()| input.flush());
            }
            Some(Input::Resize(cols, rows)) => {
                let _ = master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
            }
            None => {}
        }
    }
    slot.signal(libc::SIGHUP);
    if ended.recv_timeout(grace).is_err() {
        slot.signal(libc::SIGKILL);
        if ended.recv_timeout(grace).is_err() {
            return;
        }
    }
    let _ = pump.join();
}

fn pump(mut output: Box<dyn Read + Send>, writer: &Writer) {
    let mut held: Vec<u8> = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match output.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        held.extend_from_slice(&buf[..n]);
        let text = whole_text(&mut held);
        if !text.is_empty() {
            let _ = writer.send_text(&text);
        }
    }
    if !held.is_empty() {
        let _ = writer.send_text(&String::from_utf8_lossy(&held));
    }
}

pub fn whole_text(held: &mut Vec<u8>) -> String {
    let mut text = String::new();
    loop {
        match std::str::from_utf8(held) {
            Ok(all) => {
                text.push_str(all);
                held.clear();
                return text;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                text.push_str(std::str::from_utf8(&held[..valid]).unwrap_or_default());
                match e.error_len() {
                    None => {
                        held.drain(..valid);
                        return text;
                    }
                    Some(bad) => {
                        text.push('\u{FFFD}');
                        held.drain(..valid + bad);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
