//! devsbd: container-side half of devsandbox's host<->container relays.
//! argv is hand-parsed (no clap) to keep the static binary small.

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

// Shared with the host so the two sides can't drift; they live in the root
// crate because devsbd/ isn't packaged (see proto.rs's module doc).
#[path = "../../src/devsbd/bootfile.rs"]
#[allow(dead_code)] // host-only serializer
mod bootfile;
#[path = "../../src/devsbd/brokerfile.rs"]
#[allow(dead_code)] // host-only serializer
mod brokerfile;
#[path = "../../src/devsbd/control.rs"]
#[allow(dead_code)] // host-only decoder (`decode_request`)
mod control;
#[path = "../../src/devsbd/endpoint.rs"]
#[allow(dead_code)] // host-only half (`Request::encode`, `parse_answer`)
mod endpoint;
#[path = "../../src/devsbd/escape.rs"]
mod escape;
#[path = "../../src/devsbd/mux.rs"]
mod mux;
#[path = "../../src/devsbd/notify.rs"]
mod notify;
#[path = "../../src/devsbd/proto.rs"]
#[allow(dead_code)] // host-only helpers (e.g. Frame::Ping senders)
mod proto;
#[path = "../../src/devsbd/rpc.rs"]
#[allow(dead_code)] // caller-side records and accessors the daemon doesn't use yet
mod rpc;

/// Build hash slot. The helper can't know its own sha256 at compile time, so
/// devsandbox's build.rs finds this marker in the binary and overwrites the 64
/// bytes after it with the sha256 (hex) of the unpatched binary — the value
/// `devsandbox` compares against on install. Keep in sync with build.rs.
#[used]
static BUILD_HASH: [u8; 82] = *b"DEVSBD_BUILD_HASH:unpatched-devsbd-build-hash-placeholder-------------------------";

fn build_hash() -> String {
    // Volatile read: without it the compiler may fold the placeholder into the
    // print and the patched bytes would never be read.
    let slot = unsafe { std::ptr::read_volatile(&BUILD_HASH) };
    String::from_utf8_lossy(&slot[18..]).into_owned()
}

/// What `devsbd features` prints, one per line: the verbs a dispatcher may
/// probe for before using them (`devsbd features | grep -qx thread-send`).
/// An older helper has no `features` verb at all (usage error, exit 2),
/// which reads as "none of these". Append-only; separate from `version`,
/// whose one-line output is the host's install check, and from the frame
/// protocol's `caps`, which describe the host link, not the CLI.
const FEATURES: &[&str] = &["thread-send", "thread-withdraw", "thread-ls-feed", "events-follow", "session", "userns", "open", "cgroup", "access-wait"];

fn main() {
    // Multicall: under a browser's name (the links in /run/devsandbox/bin)
    // this is the browser wrapper, under an opener's (`xdg-open`, …) the
    // opener, whatever the args.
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
        // Internal: the daemon's phantom-file writer, run as the file's owner.
        Some(broker::WRITE_VERB) => std::process::exit(broker::write_main(&args.collect::<Vec<_>>())),
        Some("notify") => exit_on_err(outbox::run(&args.collect::<Vec<_>>())),
        Some("open") => std::process::exit(open::run("devsbd open", std::env::args_os().skip(2).collect())),
        // `put`/`send`/`withdraw`/`rm` queue in the outbox (no host needed);
        // `ls` asks the host.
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
