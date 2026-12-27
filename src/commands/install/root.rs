//! The one way devsandbox runs something as root: a script printed whole
//! ([`root_plan`]) and agreed to before `sudo` gets it ([`run_as_root`]).
//! `sudo` asks for its password itself, on the terminal.

use std::process::Command;

use anyhow::{bail, Context, Result};

pub fn root_plan(what: &str, script: &str) -> String {
    let as_root = if is_root() { "this script" } else { "this script with sudo" };
    let shown: String = script.lines().map(|line| format!("\n  {line}")).collect();
    format!("{what}, running {as_root}:\n{shown}\n")
}

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

pub fn run_as_root(script: &str) -> Result<()> {
    let mut cmd = if is_root() { Command::new("/bin/sh") } else { Command::new("sudo") };
    if !is_root() {
        cmd.args(["--", "/bin/sh"]);
    }
    let status = cmd.args(["-c", script]).status().context("failed to run the script as root (is sudo installed?)")?;
    if !status.success() {
        bail!("the root script failed with status {}", status.code().unwrap_or(1));
    }
    Ok(())
}
