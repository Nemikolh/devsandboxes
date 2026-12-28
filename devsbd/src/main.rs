//! devsbd: container-side half of devsandbox's host<->container relays.
//! argv is hand-parsed (no clap) to keep the static binary small.
//!
//! Multicall: under a browser's name (the links in `/run/devsandbox/bin`) it
//! is the browser wrapper, under an opener's (`xdg-open`, …) the opener,
//! whatever the args. `BUILD_HASH` is a slot the root crate's `build.rs`
//! finds by its marker and overwrites with the sha256 of the unpatched binary,
//! the value `devsandbox` compares on install (keep in sync with `build.rs`);
//! it is read volatile so the compiler can't fold the placeholder. `FEATURES`
//! is what `devsbd features` prints, the in-container CLI verbs a dispatcher
//! may probe (`devsbd features | grep -qx thread-send`): append-only, and
//! apart from `version` (the install check) and the frame `caps` (the host
//! link); an older helper has no such verb, which reads as "none". The `mod`s
//! under `#[path]` live in the root crate (`devsbd/` isn't packaged) so both
//! sides share one copy. `thread put|send|withdraw|rm` queue in the outbox (no
//! host needed), `thread ls` asks the host; `brokerfile::WRITE_VERB` is internal,
//! run by the daemon as a phantom file's owner.

mod boot;
mod bridge;
mod broker;
mod browser;
mod cgroup;
mod credential;
mod ctl;
mod daemon;
mod endpoint_server;
mod gitcheck;
mod handoff;
mod identity;
mod json;
mod listeners;
mod open;
mod outbox;
mod proxy;
mod rpc_runs;
mod rpc_server;
mod rpc_sessions;
mod runs;
mod sessions;
mod userns;
mod vscode;

#[path = "../../src/devsbd/bootfile.rs"]
#[allow(dead_code, reason = "host-only serializer")]
mod bootfile;
#[path = "../../src/devsbd/brokerfile.rs"]
#[allow(dead_code, reason = "host-only serializer")]
mod brokerfile;
#[path = "../../src/devsbd/control.rs"]
#[allow(dead_code, reason = "host-only decoder (`decode_request`)")]
mod control;
#[path = "../../src/devsbd/endpoint.rs"]
#[allow(dead_code, reason = "host-only half (`Request::encode`, `parse_answer`)")]
mod endpoint;
#[path = "../../src/devsbd/escape.rs"]
mod escape;
#[path = "../../src/devsbd/httpproxy.rs"]
mod httpproxy;
#[path = "../../src/devsbd/mux.rs"]
mod mux;
#[path = "../../src/devsbd/notify.rs"]
mod notify;
#[path = "../../src/devsbd/proto.rs"]
#[allow(dead_code, reason = "host-only helpers (e.g. Frame::Ping senders)")]
mod proto;
#[path = "../../src/devsbd/pty_session.rs"]
mod pty_session;
#[path = "../../src/devsbd/records.rs"]
mod records;
#[path = "../../src/devsbd/rpc.rs"]
#[allow(dead_code, reason = "caller-side records and accessors the daemon doesn't use yet")]
mod rpc;

#[used]
static BUILD_HASH: [u8; 82] = *b"DEVSBD_BUILD_HASH:unpatched-devsbd-build-hash-placeholder-------------------------";

fn build_hash() -> String {
    let slot = unsafe { std::ptr::read_volatile(&BUILD_HASH) };
    String::from_utf8_lossy(&slot[18..]).into_owned()
}

const FEATURES: &[&str] = &["thread-send", "thread-withdraw", "thread-ls-feed", "events-follow", "session", "userns", "open", "cgroup", "access-wait"];

fn main() {
    let mut argv = std::env::args_os();
    let argv0 = argv.next();
    if let Some(name) = argv0.as_deref().and_then(browser::invoked_as) {
        std::process::exit(browser::run(name, argv.collect()));
    }
    if let Some(name) = argv0.as_deref().and_then(open::invoked_as) {
        std::process::exit(open::run(name, argv.collect()));
    }
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("version") => println!("devsbd {} {}", proto::VERSION, build_hash()),
        Some("features") => FEATURES.iter().for_each(|f| println!("{f}")),
        Some("daemon") => exit_on_err(daemon::run(&build_hash())),
        Some("bridge") => exit_on_err(bridge::run(&build_hash())),
        Some("boot") => exit_on_err(boot::run()),
        Some(brokerfile::WRITE_VERB) => std::process::exit(broker::write_main(&args.collect::<Vec<_>>())),
        Some("notify") => exit_on_err(outbox::run(&args.collect::<Vec<_>>())),
        Some("open") => std::process::exit(open::run("devsbd open", std::env::args_os().skip(2).collect())),
        Some("thread") => {
            let args = args.collect::<Vec<_>>();
            match args.split_first() {
                Some((ls, rest)) if ls == "ls" => std::process::exit(ctl::run("thread-ls", rest)),
                _ => exit_on_err(outbox::thread(&args)),
            }
        }
        Some("events") => {
            let args = args.collect::<Vec<_>>();
            let code = match args.split_first() {
                Some((ack, rest)) if ack == "ack" => ctl::run("events-ack", rest),
                _ => ctl::run("events", &args),
            };
            std::process::exit(code)
        }
        Some("access") => {
            let args = args.collect::<Vec<_>>();
            let code = match args.split_first() {
                Some((wait, rest)) if wait == "wait" => ctl::run("access-wait", rest),
                _ => {
                    eprintln!("usage: devsbd access wait <request> [--timeout SECS]");
                    control::EXIT_USAGE
                }
            };
            std::process::exit(code)
        }
        Some(verb @ ("ensure" | "ls" | "branches" | "stop" | "rm" | "done" | "exec")) => {
            std::process::exit(ctl::run(verb, &args.collect::<Vec<_>>()))
        }
        Some("vscode-goto") => std::process::exit(vscode::run(&args.collect::<Vec<_>>())),
        Some("run") => {
            let args = args.collect::<Vec<_>>();
            let code = if runs::is_local(&args) { runs::run(&args) } else { ctl::run_remote(&args) };
            std::process::exit(code)
        }
        Some("session") => std::process::exit(sessions::run(&args.collect::<Vec<_>>())),
        Some("identity") => std::process::exit(identity::run(&args.collect::<Vec<_>>())),
        Some("userns") => std::process::exit(userns::run(&args.collect::<Vec<_>>())),
        Some("cgroup") => std::process::exit(cgroup::run(&args.collect::<Vec<_>>())),
        Some("credential") => std::process::exit(credential::run(&args.collect::<Vec<_>>())),
        Some("git-check") => std::process::exit(gitcheck::run(&args.collect::<Vec<_>>())),
        _ => {
            eprintln!(
                "usage: devsbd version|features|daemon|bridge|boot|notify|open|thread|events|access|ensure|ls|branches|stop|rm|done|exec|run|session|identity|userns|cgroup|credential|git-check|vscode-goto"
            );
            std::process::exit(2);
        }
    }
}

fn exit_on_err(result: std::io::Result<()>) {
    if let Err(e) = result {
        eprintln!("devsbd: {e}");
        std::process::exit(1);
    }
}
