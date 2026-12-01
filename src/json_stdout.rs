//! Clean stdout for `--json` verbs that run child processes (`run`: image
//! builds, `docker run -d` printing the container id, lifecycle hooks, git,
//! autostart). Threading a "stdout goes to stderr" flag through every spawn
//! site would miss the next one added; instead the process's own stdout is
//! pointed at stderr up front, so every child inheriting stdio (and every
//! stray `println!`) lands on stderr, and the one JSON document is written to
//! a saved handle on the original stdout. A programmatic caller can then parse
//! stdout whole and still show progress from stderr.
//!
//! `capture` must run before any child is spawned: children inherit whatever
//! stdout is at spawn time. The original stdout is never restored: the verb
//! emits and the process exits. On Windows std resolves `STD_OUTPUT_HANDLE`
//! on every write and at every spawn, so swapping it covers `println!` and
//! inherited child stdio alike.

use std::fs::File;
use std::io::Write;

use anyhow::{Context, Result};

pub struct JsonStdout {
    out: File,
}

impl JsonStdout {
    pub fn capture() -> Result<Self> {
        std::io::stdout().flush()?;
        let out = redirect().context("redirect stdout to stderr for --json")?;
        Ok(JsonStdout { out })
    }

    pub fn emit(mut self, doc: &str) -> Result<()> {
        writeln!(self.out, "{doc}")?;
        self.out.flush()?;
        Ok(())
    }
}

#[cfg(unix)]
fn redirect() -> std::io::Result<File> {
    use std::os::fd::AsFd;
    let saved = std::io::stdout().as_fd().try_clone_to_owned()?;
    unsafe extern "C" {
        fn dup2(old: i32, new: i32) -> i32;
    }
    if unsafe { dup2(2, 1) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(File::from(saved))
}

#[cfg(windows)]
fn redirect() -> std::io::Result<File> {
    use std::os::windows::io::{AsHandle, AsRawHandle};
    let saved = std::io::stdout().as_handle().try_clone_to_owned()?;
    unsafe extern "system" {
        fn SetStdHandle(std_handle: u32, handle: *mut std::ffi::c_void) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    let stderr = std::io::stderr().as_raw_handle();
    if unsafe { SetStdHandle(STD_OUTPUT_HANDLE, stderr) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(File::from(saved))
}

#[cfg(not(any(unix, windows)))]
fn redirect() -> std::io::Result<File> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "not supported on this platform"))
}
