//! Interactive dashboard (`devsandbox` with no subcommand on a TTY,
//! docs/architecture/dashboard/overview.md). This module owns all terminal
//! I/O: raw mode, the alternate screen, the panic hook that restores them,
//! and the crossterm event loop; the state machine ([`app::App`]) and
//! rendering ([`ui::draw`]) stay I/O-free. Unix-only (`main.rs`): the
//! dashboard is a client of devsandbox serve, which is; off unix it only
//! says so.
//!
//! [`restore`] runs on suspend, on exit and again from the panic hook, and
//! pops the kitty keyboard flags exactly once: an extra pop would clobber
//! flags the user's shell pushed on the main screen.
//!
//! Every dashboard verb is sent with `detach` (quitting cancels none) and
//! has no in-process fallback: a build in the dashboard's process would die
//! with it.

mod ansi;
mod app;
mod clipboard;
mod daemon;
mod data;
mod kitty;
mod markdown;
mod poll;
mod procs;
mod prompt;
mod qr;
mod remote;
mod select;
mod settings;
mod spec;
mod term;
mod textarea;
mod ui;

use std::collections::BTreeMap;
use std::io::{self, Stdout, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::layout::Rect;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use crossterm::execute;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::commands;
use crate::commands::vscode::Goto;
use crate::inbox;

use app::{App, ExecCli, VerbEnd};
use poll::{PollUpdate, PollWorker};
use prompt::PromptAction;

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const TERM_POLL_INTERVAL: Duration = Duration::from_millis(30);
const PROC_TICK: Duration = Duration::from_secs(5);

type Term = Terminal<CrosstermBackend<Stdout>>;

static KITTY: AtomicBool = AtomicBool::new(false);
static KITTY_PUSHED: AtomicBool = AtomicBool::new(false);

pub fn dashboard(dir: &Path, open_request: Option<String>) -> Result<()> {
    install_panic_hook();
    let mut terminal = setup().context("failed to set up terminal")?;

    let mut app = App::new(dir.to_path_buf());
    if let Some(id) = open_request {
        app.open_request(id);
    }
    let result = run(&mut terminal, app);

    restore();
    result
}

fn setup() -> Result<Term> {
    enable_raw_mode()?;
    KITTY.store(matches!(supports_keyboard_enhancement(), Ok(true)), Ordering::Relaxed);
    enter()?;
    let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    Ok(terminal)
}

fn enter() -> io::Result<()> {
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    if KITTY.load(Ordering::Relaxed) {
        execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        KITTY_PUSHED.store(true, Ordering::Relaxed);
    }
    Ok(())
}

fn restore() {
    if KITTY_PUSHED.swap(false, Ordering::Relaxed) {
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
    let _ = disable_raw_mode();
}

fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        default(info);
    }));
}

fn cell_aspect() -> Option<f32> {
    let size = crossterm::terminal::window_size().ok()?;
    if size.rows == 0 || size.columns == 0 || size.width == 0 || size.height == 0 {
        return None;
    }
    Some((size.height as f32 / size.rows as f32) / (size.width as f32 / size.columns as f32))
}

fn run(terminal: &mut Term, mut app: App) -> Result<()> {
    let dir = app.dir.clone();
    app.utc_offset = inbox::clock::local_utc_offset();
    app.kitty = KITTY.load(Ordering::Relaxed);
    app.set_cell_aspect(cell_aspect());
    app.exec_cli = Ok(ExecCli { exe: None, root: daemon::root_dir(dir.clone()) });
    app.copy_key_intercepted = app::copy_key_intercepted(|var| std::env::var(var).ok());
    match settings::load() {
        Ok(s) => app.settings = s,
        Err(e) => app.status = Some(format!("settings not loaded, using defaults: {e:#}")),
    }
    match inbox::store::path().and_then(|p| inbox::ops::load(&p)) {
        Ok(inbox) => app.set_inbox(inbox),
        Err(e) => app.inbox_not_loaded(format!("inbox not loaded: {e:#}")),
    }
    let mut inbox_stamp = inbox::store::path().ok().and_then(|p| inbox::ops::stamp(&p));
    let mut reload_inbox = false;
    let poller = PollWorker::spawn();
    let mut codes: Vec<Receiver<OpDone>> = Vec::new();
    let mut verbs: Vec<(PromptAction, Receiver<VerbEnd>)> = Vec::new();
    let mut proc_pending = false;
    let mut procs_failing = false;
    let mut last_proc_tick = Instant::now();
    let mut procs_after_snapshot = false;
    let daemon = daemon::DaemonWorker::spawn(dir.clone());

    while !app.should_quit {
        let size = terminal.size()?;
        let area = Rect::new(0, 0, size.width, size.height);

        if !app.terms.is_empty() {
            app.redial_terminals(std::time::Instant::now());
            if let Some((rows, cols)) = ui::term_pane_size(area, app.prompt.is_some()) {
                app.terms.resize_all(rows, cols);
            }
        }

        terminal.draw(|frame| ui::draw(frame, &app))?;
        if let Some((text, note)) = app.take_copy() {
            let sent = clipboard::cap(&text);
            let mut out = io::stdout();
            out.write_all(&clipboard::osc52(sent, std::env::var_os("TMUX").is_some()))?;
            out.flush()?;
            copy_on_host(sent.as_bytes());
            let n = sent.chars().count();
            app.status = Some(match note {
                Some(note) => note,
                None if sent.len() < text.len() => format!("copied {n} chars (cut at 1 MiB)"),
                None => format!("copied {n} chars"),
            });
        }
        if let Some(hint) = app.take_selected_hint() {
            app.status = Some(hint);
        }
        if let Some((title, b64)) = app.take_terminal_clipboard() {
            let mut out = io::stdout();
            out.write_all(&clipboard::osc52_base64(&b64, std::env::var_os("TMUX").is_some()))?;
            out.flush()?;
            if let Some(text) = clipboard::decode_base64(&b64) {
                copy_on_host(&text);
            }
            app.status = Some(format!("copied from {title}"));
        }

        let poll = if app.terms.is_empty() && !app.following_build_log() {
            POLL_INTERVAL
        } else {
            TERM_POLL_INTERVAL
        };
        if event::poll(poll)? {
            match event::read()? {
                Event::Key(key) if key.kind == event::KeyEventKind::Press => app.on_key(key),
                Event::Mouse(ev) => app.on_mouse(&ev, area),
                Event::Resize(..) => app.set_cell_aspect(cell_aspect()),
                _ => {}
            }
        }
        if let Some(s) = app.take_settings_save() {
            if let Err(e) = settings::save(&s) {
                app.status = Some(format!("settings not saved: {e:#}"));
            }
        }

        if let Some(action) = app.take_pending_action() {
            match action {
                action @ (PromptAction::Run { .. }
                | PromptAction::Rebuild { .. }
                | PromptAction::Start { .. }
                | PromptAction::Stop { .. }
                | PromptAction::Rm { .. }
                | PromptAction::ServiceRebuild { .. }) => {
                    app.status = Some(match app.take_identity_note() {
                        Some(note) => format!("{note} · {}", verb_pending(&action)),
                        None => verb_pending(&action),
                    });
                    let route = app.snapshot.as_ref().map(|s| verb_route(s, &action)).unwrap_or_default();
                    verbs.push((action.clone(), spawn_verb(&dir, action, verb_tty(size.width, size.height), route)));
                    procs_after_snapshot = true;
                }
                PromptAction::Code { instance, .. } if remote::split(&instance).0.is_some() => {
                    let (machine, name) = remote::split(&instance);
                    app.status = Some(app::not_yet_code(machine.unwrap_or_default(), name));
                }
                PromptAction::Code { instance, goto, allow_credential_leak } => {
                    app.status = Some("opening VS Code…".into());
                    codes.push(spawn_code(dir.clone(), instance, goto, app.code_note.take(), allow_credential_leak));
                }
                PromptAction::Rename { instance, new_name } => daemon.rename(instance, new_name),
                PromptAction::Profile { instance, profile } => daemon.set_profile(instance, profile),
                PromptAction::DeviceRename { id, name } => daemon.device_rename(id, name),
                other => {
                    let argv = match &other {
                        PromptAction::Exec { instance, argv } => app.exec_argv(instance, argv),
                        _ => Err("not a command to suspend for".into()),
                    };
                    run_suspended(terminal, argv)?;
                    terminal.clear()?;
                    procs_after_snapshot = true;
                }
            }
        }

        if let Some((deps, action)) = app.take_pending_install() {
            let argv = app.install_argv(&deps);
            let installed = run_suspended(terminal, argv)?;
            terminal.clear()?;
            app.install_ended(action, installed);
        }
        if let Some(sig) = app.take_pending_signal() {
            daemon.signal(sig);
        }
        if let Some(rm) = app.take_pending_session_rm() {
            let route = app.snapshot.as_ref().map(|s| remote::instance_route(s, &rm.instance)).unwrap_or_default();
            daemon.session_rm(rm, route);
        }
        if let Some(req) = app.take_pending_identity() {
            daemon.identity(req);
        }
        for req in app.take_pending_done() {
            daemon.set_done(req);
        }
        if let Some((request, answer)) = app.take_pending_decide() {
            daemon.access_decide(request, answer);
        }
        if let Some((credential, version, answer)) = app.take_pending_claim() {
            daemon.claim_decide(credential, version, answer);
        }
        for fetch in app.take_pending_fetch() {
            let route = app.snapshot.as_ref().map(|s| fetch_route(s, &fetch)).unwrap_or_default();
            daemon.fetch(fetch, route);
        }
        if let Some(instance) = app.take_pending_cancel() {
            daemon.cancel(instance);
            procs_after_snapshot = true;
        }
        app.tick_build_log(Instant::now());
        if let Some(id) = app.take_build_log_read() {
            daemon.build_log(id);
        }
        if let Some(link) = app.take_pending_open() {
            if let Err(status) = open_link(&link) {
                app.status = Some(status);
            }
        }
        if let Some(url) = app.take_pending_link() {
            match link_action(std::env::consts::OS, |k| std::env::var_os(k), &url) {
                LinkAction::Open(argv) => codes.push(spawn_link(url, argv)),
                LinkAction::Copy(why) => app.copy_link(url, why),
            }
        }
        if let Some((id, answer)) = app.take_pending_guard() {
            codes.push(spawn_guard_answer(id, answer));
        }

        if let Some(req) = app.take_pending_port() {
            daemon.forward_add(req);
        }
        if let Some(id) = app.take_pending_unport() {
            daemon.forward_rm(id);
        }
        if let Some((name, agent)) = app.take_pending_machine_set() {
            daemon.machine_set(name, agent);
        }
        if let Some((id, name)) = app.take_pending_device_revoke() {
            daemon.device_revoke(id, name);
        }
        if let Some((id, name, answer)) = app.take_pending_pairing() {
            daemon.pairing_decide(id, name, answer);
        }
        if let Some(power) = app.take_pending_web() {
            daemon.web(power);
        }
        app.tick_credentials(Instant::now());
        if app.take_credentials_fetch() {
            daemon.credentials();
        }
        if let Some(request) = app.take_pending_access_revoke() {
            daemon.access_revoke(request);
        }
        while let Some(update) = daemon.try_recv() {
            match update {
                daemon::DaemonUpdate::InboxChanged => reload_inbox = true,
                daemon::DaemonUpdate::Ports(rows) => app.set_ports(rows),
                daemon::DaemonUpdate::Snapshot(list, machines) => {
                    app.snapshot_error = None;
                    app.set_machines(machines);
                    app.thread_children = list.thread_children;
                    app.set_snapshot(list.snapshot);
                    if std::mem::take(&mut procs_after_snapshot) {
                        app.needs_proc_fetch = true;
                    }
                }
                daemon::DaemonUpdate::Down(reason) => {
                    app.snapshot_error = Some(data::FetchError { unreachable: true, reason });
                    app.pairings_lost();
                    app.web_server_lost();
                }
                daemon::DaemonUpdate::InstancesChanged => procs_after_snapshot = true,
                daemon::DaemonUpdate::Shown(line) | daemon::DaemonUpdate::Status(line) => app.status = Some(line),
                daemon::DaemonUpdate::Logs { container, body } => app.set_logs(&container, body),
                daemon::DaemonUpdate::Config { kind, name, text } => app.set_config(kind, &name, text),
                daemon::DaemonUpdate::Inspect { container, body } => app.set_inspect(&container, body),
                daemon::DaemonUpdate::Sessions { instance, lines } => app.sessions_listed(&instance, lines),
                daemon::DaemonUpdate::BuildLog { instance, read } => app.set_build_log(&instance, read),
                daemon::DaemonUpdate::Signalled(line) => {
                    app.status = Some(line);
                    app.needs_proc_fetch = true;
                }
                daemon::DaemonUpdate::Renamed(line) | daemon::DaemonUpdate::ProfileSet(line) => {
                    app.status = Some(line);
                    procs_after_snapshot = true;
                }
                daemon::DaemonUpdate::Done { status, failed, report } => {
                    if report || failed {
                        app.status = Some(status);
                    }
                    procs_after_snapshot = true;
                }
                daemon::DaemonUpdate::IdentityOffer { groups, asked } => app.identity_offer(groups, asked),
                daemon::DaemonUpdate::Identity { outcome, then } => app.identity_answered(outcome, then),
                daemon::DaemonUpdate::AccessDecided { request, line } => app.access_answered(&request, line),
                daemon::DaemonUpdate::ClaimDecided { key, line } => app.claim_answered(&key, line),
                daemon::DaemonUpdate::Credentials(list) => app.set_credentials(list),
                daemon::DaemonUpdate::WebDevices(list) => app.set_web_devices(list),
                daemon::DaemonUpdate::Pairings(list) => app.set_pairings(list),
                daemon::DaemonUpdate::PairingDecided { id, outcome } => app.pairing_answered(&id, outcome),
                daemon::DaemonUpdate::WebServer { status, boot_start } => app.set_web_server(Some(status), boot_start),
            }
        }
        let ops = app.take_pending_inbox();
        let ops = if !ops.is_empty() && daemon.connected() {
            daemon.apply(ops);
            Vec::new()
        } else {
            ops
        };
        if !ops.is_empty() {
            if let Err(e) = inbox::store::path().and_then(|p| inbox::ops::apply(&p, &ops, "tui")) {
                app.status = Some(format!("inbox not saved: {e:#}"));
            }
            reload_inbox = true;
        }
        let stamp = inbox::store::path().ok().and_then(|p| inbox::ops::stamp(&p));
        if reload_inbox || stamp != inbox_stamp {
            inbox_stamp = stamp;
            reload_inbox = false;
            match inbox::store::path().and_then(|p| inbox::ops::load(&p)) {
                Ok(loaded) => app.set_inbox(loaded),
                Err(e) => app.status = Some(format!("inbox not loaded: {e:#}")),
            }
        }

        codes.retain_mut(|rx| match rx.try_recv() {
            Ok(OpDone::Status(status)) => {
                app.status = Some(status);
                false
            }
            Ok(OpDone::LeakRefused { instance, goto, note, exposed }) => {
                app.status = None;
                app.code_refused(instance, goto, note, exposed);
                false
            }
            Ok(OpDone::Guard { id, outcome }) => {
                app.guard_answered(&id, outcome);
                false
            }
            Ok(OpDone::Link { url, opened }) => {
                app.link_opened(url, opened);
                false
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => false,
        });

        verbs.retain_mut(|(action, rx)| {
            let end = match rx.try_recv() {
                Ok(end) => end,
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Disconnected) => {
                    VerbEnd::Done { status: format!("{}: no answer", verb_label(action)), failed: true }
                }
            };
            app.verb_answered(action, end);
            procs_after_snapshot = true;
            false
        });

        while let Some(update) = poller.try_recv() {
            match update {
                PollUpdate::Procs(answer) => {
                    proc_pending = false;
                    match answer {
                        Ok(procs) => {
                            procs_failing = false;
                            app.apply_proc_fetch(procs);
                        }
                        Err(e) => {
                            if !e.unreachable && !procs_failing {
                                app.status = Some(format!("processes: {}", e.reason));
                            }
                            procs_failing = !e.unreachable;
                        }
                    }
                }
            }
        }

        let want_now = app.take_needs_proc_fetch();
        let tick_due = last_proc_tick.elapsed() >= PROC_TICK;
        if (want_now || tick_due) && !proc_pending {
            last_proc_tick = Instant::now();
            let targets = app.proc_fetch_targets();
            if !targets.is_empty() {
                poller.request_procs(targets);
                proc_pending = true;
            }
        }
    }
    Ok(())
}

fn run_suspended(terminal: &mut Term, argv: std::result::Result<Vec<String>, String>) -> Result<bool> {
    restore();

    let result = argv.map_err(|e| anyhow::anyhow!("{e}")).and_then(|argv| {
        std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .status()
            .map(|status| status.success())
            .with_context(|| format!("failed to run {}", argv[0]))
    });
    if let Err(e) = &result {
        eprintln!("error: {e:#}");
    }

    print!("\r\n\x1b[2mpress any key to return\x1b[0m");
    let _ = io::stdout().flush();
    enable_raw_mode()?;
    wait_for_key();

    enter()?;
    terminal.hide_cursor()?;
    Ok(result.unwrap_or(false))
}

fn wait_for_key() {
    loop {
        match event::read() {
            Ok(Event::Key(key)) if key.kind == event::KeyEventKind::Press => break,
            Ok(_) => continue,
            Err(_) => break,
        }
    }
}

fn launch_code(
    dir: &Path,
    instance: &str,
    goto: Option<&Goto>,
    allow_credential_leak: bool,
) -> Result<String, commands::vscode::LeakRefused> {
    let state = match crate::state::State::load() {
        Ok(s) => s,
        Err(e) => return Ok(format!("code: {e:#}")),
    };
    let Some(info) = state.instances.get(instance) else {
        return Ok(format!("code: unknown instance `{instance}`"));
    };
    match commands::vscode::launch(dir, instance, info, goto, allow_credential_leak) {
        Ok(status) => Ok(status),
        Err(e) => match e.downcast::<commands::vscode::LeakRefused>() {
            Ok(refused) => Err(refused),
            Err(e) => Ok(format!("{e:#}")),
        },
    }
}

fn spawn_code(
    dir: PathBuf,
    instance: String,
    goto: Option<Goto>,
    note: Option<String>,
    allow_credential_leak: bool,
) -> Receiver<OpDone> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let done = match launch_code(&dir, &instance, goto.as_ref(), allow_credential_leak) {
            Ok(outcome) => OpDone::Status(match note {
                Some(note) => format!("{outcome} · {note}"),
                None => outcome,
            }),
            Err(refused) => OpDone::LeakRefused { instance, goto, note, exposed: refused.exposed },
        };
        let _ = tx.send(done);
    });
    rx
}

fn verb_label(action: &PromptAction) -> String {
    match action {
        PromptAction::Run { sandbox, name: Some(name), .. } => format!("run {sandbox} --name {name}"),
        PromptAction::Run { sandbox, .. } => format!("run {sandbox}"),
        PromptAction::Rebuild { instance, .. } => format!("rebuild {instance}"),
        PromptAction::Start { instance } => format!("start {instance}"),
        PromptAction::Stop { instance } => format!("stop {instance}"),
        PromptAction::Rm { instance, .. } => format!("rm {instance}"),
        PromptAction::ServiceRebuild { name } => format!("service rebuild {name}"),
        _ => String::new(),
    }
}

fn verb_pending(action: &PromptAction) -> String {
    match action {
        PromptAction::Stop { instance } => format!("stopping {instance}…"),
        PromptAction::Start { instance } => format!("starting {instance}…"),
        PromptAction::Rm { instance, .. } => format!("removing {instance}…"),
        _ => format!("{}…", verb_label(action)),
    }
}

fn verb_instance(action: &PromptAction) -> Option<&str> {
    match action {
        PromptAction::Run { name, .. } => name.as_deref(),
        PromptAction::Rebuild { instance, .. }
        | PromptAction::Start { instance }
        | PromptAction::Stop { instance }
        | PromptAction::Rm { instance, .. } => Some(instance),
        _ => None,
    }
}

fn verb_held(action: &PromptAction) -> bool {
    matches!(action, PromptAction::Stop { .. } | PromptAction::Rm { .. } | PromptAction::ServiceRebuild { .. })
}

const VERB_TTY_ROWS: u16 = 40;

fn verb_tty(width: u16, height: u16) -> crate::serve::verbs::TtySize {
    let inner = ratatui::widgets::Block::bordered().inner(Rect::new(0, 0, width, height));
    crate::serve::verbs::TtySize::sane(inner.width, inner.height.min(VERB_TTY_ROWS))
}

fn verb_call(
    action: &PromptAction,
    root: &Path,
    env: BTreeMap<String, String>,
    tty: crate::serve::verbs::TtySize,
) -> Option<(&'static str, serde_json::Value)> {
    use crate::serve::verbs::{RebuildParams, RmParams, RunParams, ServicesRebuildParams, StartParams, StopParams};
    let root = root.to_path_buf();
    let tty = Some(tty);
    let (method, params) = match action.clone() {
        PromptAction::Run { sandbox, name, branch, base, place } => (
            "run",
            serde_json::to_value(RunParams {
                root,
                env,
                sandbox,
                name,
                branch,
                base,
                profile: None,
                json: false,
                reprobe: false,
                detach: true,
                tty,
                place,
                placement: None,
                ask: false,
            }),
        ),
        PromptAction::Rebuild { instance, force } => (
            "rebuild",
            serde_json::to_value(RebuildParams {
                root,
                env,
                instance: Some(instance),
                all: false,
                force,
                reprobe: false,
                detach: true,
                tty,
            }),
        ),
        PromptAction::Start { instance } => (
            "start",
            serde_json::to_value(StartParams { root, env, instance: Some(instance), all: false, detach: true, tty }),
        ),
        PromptAction::Stop { instance } => {
            ("stop", serde_json::to_value(StopParams { root, env, instance: Some(instance), all: false, detach: true }))
        }
        PromptAction::Rm { instance, force, delete_branch } => (
            "rm",
            serde_json::to_value(RmParams {
                root,
                env,
                instance,
                delete_branch,
                force,
                ask: delete_branch.is_none(),
                detach: true,
            }),
        ),
        PromptAction::ServiceRebuild { name } => {
            ("services.rebuild", serde_json::to_value(ServicesRebuildParams { root, env, name, detach: true }))
        }
        _ => return None,
    };
    Some((method, params.expect("verb params serialize")))
}

fn verb_route(s: &data::Snapshot, action: &PromptAction) -> remote::Route {
    match action {
        PromptAction::Run { sandbox, .. } => remote::sandbox_route(s, sandbox),
        PromptAction::Rebuild { instance, .. }
        | PromptAction::Start { instance }
        | PromptAction::Stop { instance }
        | PromptAction::Rm { instance, .. } => remote::instance_route(s, instance),
        PromptAction::ServiceRebuild { name } => remote::service_route(s, name),
        _ => remote::Route::default(),
    }
}

fn fetch_route(s: &data::Snapshot, fetch: &app::Fetch) -> remote::Route {
    match fetch {
        app::Fetch::Config { kind: app::ConfigKind::Sandbox, name } => remote::sandbox_route(s, name),
        app::Fetch::Config { kind: app::ConfigKind::Service, name } => remote::service_route(s, name),
        app::Fetch::Sessions { instance } => remote::instance_route(s, instance),
        app::Fetch::Logs { .. } | app::Fetch::Inspect { .. } => remote::Route::default(),
    }
}

fn unqualified(action: &PromptAction) -> PromptAction {
    let bare = |key: &str| remote::split(key).1.to_string();
    match action.clone() {
        PromptAction::Run { sandbox, name, branch, base, place } => {
            PromptAction::Run { sandbox: bare(&sandbox), name, branch, base, place }
        }
        PromptAction::Rebuild { instance, force } => PromptAction::Rebuild { instance: bare(&instance), force },
        PromptAction::Start { instance } => PromptAction::Start { instance: bare(&instance) },
        PromptAction::Stop { instance } => PromptAction::Stop { instance: bare(&instance) },
        PromptAction::Rm { instance, force, delete_branch } => {
            PromptAction::Rm { instance: bare(&instance), force, delete_branch }
        }
        PromptAction::ServiceRebuild { name } => PromptAction::ServiceRebuild { name: bare(&name) },
        other => other,
    }
}

fn routed_verb_call(
    action: &PromptAction,
    root: &Path,
    route: &remote::Route,
    env: BTreeMap<String, String>,
    tty: crate::serve::verbs::TtySize,
) -> Result<(&'static str, serde_json::Value)> {
    let Some(machine) = &route.machine else {
        return verb_call(action, root, env, tty).context("not a verb");
    };
    if let PromptAction::Run { sandbox, place: true, .. } = action {
        anyhow::bail!("--place asks the control plane where to run this host's sandbox; `{sandbox}` is on machine `{machine}`");
    }
    let Some(remote_root) = &route.root else {
        anyhow::bail!("no config root known on machine `{machine}`");
    };
    let (method, mut params) = verb_call(&unqualified(action), Path::new(remote_root), env, tty).context("not a verb")?;
    params["machine"] = machine.as_str().into();
    Ok((method, params))
}

fn verb_end(action: &PromptAction, machine: Option<&str>, sent: Result<crate::serve::client::Streamed>) -> VerbEnd {
    use crate::serve::client::Streamed;
    if let (PromptAction::Rm { delete_branch: None, .. }, Ok(Streamed::Answer(r))) = (action, &sent)
        && let Some(e) = &r.error
        && e.code == "confirm"
    {
        return VerbEnd::Confirm(e.message.clone());
    }
    let missing = match &sent {
        Ok(Streamed::Answer(r)) => r.error.as_ref().and_then(crate::serve::verbs_client::missing_deps),
        _ => None,
    };
    let (status, failed) = verb_status(action, sent);
    let placed = matches!(action, PromptAction::Run { place: true, .. });
    match missing {
        Some(deps) if machine.is_none() && !placed => VerbEnd::MissingDeps { status, deps },
        Some(_) => VerbEnd::Done { status: format!("{} · {status}", crate::serve::verbs_client::install_elsewhere(machine, None)), failed },
        None => VerbEnd::Done { status, failed },
    }
}

fn verb_status(action: &PromptAction, sent: Result<crate::serve::client::Streamed>) -> (String, bool) {
    use crate::serve::client::Streamed;
    let label = verb_label(action);
    let r = match sent {
        Ok(Streamed::Answer(r)) => r,
        Ok(Streamed::Lost) => return (format!("{label}: devsandbox serve went away; it keeps running"), false),
        Ok(Streamed::HungUp) => return (format!("{label}: cancelled"), true),
        Err(e) => return (format!("{label}: needs devsandbox serve ({e:#})"), true),
    };
    let named = verb_instance(action);
    match r.error {
        Some(e) if e.code == "failed" && !verb_held(action) => {
            let instance = e.data.as_ref().and_then(|d| d["instance"].as_str()).or(named);
            let hint = match instance {
                Some(instance) => format!("b on {instance} opens its build log"),
                None => "b on its row opens the build log".to_string(),
            };
            (format!("{label} failed: {} ({hint})", e.message), true)
        }
        Some(e) => (format!("{label} failed: {}", e.message), true),
        None => {
            let result = r.result.unwrap_or_default();
            if result["detached"] != true {
                let done = match action {
                    PromptAction::Stop { instance } => format!("stopped {instance}"),
                    PromptAction::Rm { instance, .. } => format!("removed {instance}"),
                    PromptAction::ServiceRebuild { name } => format!("rebuilt service {name}"),
                    _ => format!("{label}: done"),
                };
                return (done, false);
            }
            let status = match (result["instance"].as_str(), result["machine"].as_str()) {
                (Some(instance), Some(m)) => format!("{label}: {m}/{instance} started"),
                (Some(instance), None) if Some(instance) != named => format!("{label}: {instance} started"),
                _ => format!("{label}: started"),
            };
            (format!("{status} (b opens its build log)"), false)
        }
    }
}

fn spawn_verb(
    dir: &Path,
    action: PromptAction,
    tty: crate::serve::verbs::TtySize,
    route: remote::Route,
) -> Receiver<VerbEnd> {
    let (tx, rx) = mpsc::channel();
    let root = daemon::root_dir(dir.to_path_buf());
    std::thread::spawn(move || {
        use crate::serve::{client, endpoint, verbs_client};
        let env = verbs_client::caller_env(std::env::vars_os());
        let sent = routed_verb_call(&action, &root, &route, env, tty).and_then(|(method, params)| {
            let mut conn = endpoint::socket_dir().and_then(|socket| client::connect(&socket, "tui"))?;
            conn.call_streaming(method, params, Duration::from_secs(1), &mut |_| true)
        });
        let _ = tx.send(verb_end(&action, route.machine.as_deref(), sent));
    });
    rx
}

fn open_link(link: &str) -> std::result::Result<(), String> {
    use std::process::{Command, Stdio};
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let mut child = Command::new(opener)
        .arg(link)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("open: {opener}: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum LinkAction {
    Open(Vec<String>),
    Copy(String),
}

fn link_action(os: &str, env: impl Fn(&str) -> Option<std::ffi::OsString>, url: &str) -> LinkAction {
    match crate::open::opener_argv(os, url) {
        None => LinkAction::Copy(format!("no opener on {os}")),
        Some(_) if !crate::open::has_display(os, env) => LinkAction::Copy("no display here to open it".into()),
        Some(argv) => LinkAction::Open(argv),
    }
}

fn spawn_link(url: String, argv: Vec<String>) -> Receiver<OpDone> {
    use std::process::{Command, Stdio};
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let spawned = Command::new(&argv[0]).args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        let opened = spawned.as_ref().map(|_| ()).map_err(|e| format!("cannot run `{}`: {e}", argv[0]));
        let _ = tx.send(OpDone::Link { url, opened });
        if let Ok(mut child) = spawned {
            let _ = child.wait();
        }
    });
    rx
}

fn copy_on_host(text: &[u8]) {
    use std::process::{Command, Stdio};
    let Some((cmd, args)) = clipboard::host_helper(std::env::consts::OS, |k| std::env::var(k).ok()) else {
        return;
    };
    let Ok(mut child) = Command::new(cmd).args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    else {
        return;
    };
    let text = text.to_vec();
    std::thread::spawn(move || {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&text);
        }
        let _ = child.wait();
    });
}

enum OpDone {
    Status(String),
    LeakRefused { instance: String, goto: Option<Goto>, note: Option<String>, exposed: bool },
    Guard { id: String, outcome: std::result::Result<String, app::GuardRefusal> },
    Link { url: String, opened: std::result::Result<(), String> },
}

fn spawn_guard_answer(id: String, answer: inbox::GuardAnswer) -> Receiver<OpDone> {
    use crate::commands::guard::{dismissed_line, kept_line};
    use crate::git_guard::keep;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let answered = match answer {
            inbox::GuardAnswer::Keep => keep::keep(&id).map(|k| (kept_line(&k), k.inbox)),
            inbox::GuardAnswer::Dismiss => keep::dismiss(&id).map(|d| (dismissed_line(&d.manifest), d.inbox)),
        };
        let line = |text: &str| crate::git_guard::one_line(text);
        let outcome = match answered {
            Ok((done, None)) => Ok(line(&done)),
            Ok((done, Some(warning))) => Ok(line(&format!("{done} · {warning}"))),
            Err(e) => Err(app::GuardRefusal { why: line(&format!("{e:#}")), set_aside: keep::still_set_aside(&id) }),
        };
        let _ = tx.send(OpDone::Guard { id, outcome });
    });
    rx
}


#[cfg(test)]
mod tests {
    use super::*;

    fn run_action(name: Option<&str>, branch: Option<&str>, base: Option<&str>) -> PromptAction {
        PromptAction::Run {
            sandbox: "web".into(),
            name: name.map(String::from),
            branch: branch.map(String::from),
            base: base.map(String::from),
            place: false,
        }
    }

    #[test]
    fn a_link_opens_where_there_is_a_desktop_and_is_copied_elsewhere() {
        use std::ffi::OsString;
        let url = "http://192.168.1.23:7690/";
        let with = |vars: &'static [(&'static str, &'static str)]| {
            move |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| OsString::from(v))
        };
        let open = |cmd: &str| LinkAction::Open(vec![cmd.into(), url.into()]);
        assert_eq!(link_action("macos", with(&[]), url), open("open"));
        assert_eq!(link_action("linux", with(&[("DISPLAY", ":0")]), url), open("xdg-open"));
        assert_eq!(link_action("linux", with(&[("WAYLAND_DISPLAY", "wayland-0")]), url), open("xdg-open"));
        let no_display = LinkAction::Copy("no display here to open it".into());
        assert_eq!(link_action("linux", with(&[]), url), no_display);
        assert_eq!(link_action("linux", with(&[("DISPLAY", ""), ("XAUTHORITY", "/x")]), url), no_display);
        assert_eq!(link_action("freebsd", with(&[("DISPLAY", ":0")]), url), LinkAction::Copy("no opener on freebsd".into()));
    }

    #[test]
    fn verbs_on_a_machines_rows_carry_machine_and_root() {
        use crate::serve::snapshots::tests::{row, snapshot};
        let mut remote = row("web-2", true, None);
        remote.machine = Some("box".into());
        remote.root = Some("/r/two".into());
        let mut orphan = row("old", true, None);
        orphan.machine = Some("far".into());
        let mut s = snapshot(vec![row("web-2", true, None), remote, orphan], false);
        s.sandboxes = vec![serde_json::from_value(serde_json::json!({
            "name": "web", "source": "image x", "folder": null, "services": [], "extends": [],
            "config_hash": "", "build_hash": "", "issues": [], "dispatcher": false,
            "worktree_branch": null, "root": "/r/one", "machine": "box",
        }))
        .unwrap()];
        let root = Path::new("/here");
        let env = BTreeMap::new();
        let tty = verb_tty(100, 40);
        let call = |action: &PromptAction| {
            let route = verb_route(&s, action);
            routed_verb_call(action, root, &route, env.clone(), tty).map(|(m, p)| (m, p["root"].clone(), p["machine"].clone(), p))
        };
        let (method, root_param, machine, params) = call(&PromptAction::Stop { instance: "box/web-2".into() }).unwrap();
        assert_eq!((method, root_param, machine), ("stop", "/r/two".into(), "box".into()));
        assert_eq!(params["instance"], "web-2");
        let (_, root_param, machine, params) = call(&PromptAction::Stop { instance: "web-2".into() }).unwrap();
        assert_eq!((root_param, machine, &params["instance"]), ("/here".into(), serde_json::Value::Null, &"web-2".into()));
        let (method, root_param, machine, params) = call(&run_action(None, None, None)).unwrap();
        assert_eq!((method, root_param, machine, &params["sandbox"]), ("run", "/here".into(), serde_json::Value::Null, &"web".into()));
        assert_eq!(params["place"], false, "a typed run carries no `place`: the daemon runs it here");
        let placed = PromptAction::Run { sandbox: "web".into(), name: None, branch: None, base: None, place: true };
        assert_eq!(call(&placed).unwrap().3["place"], true);
        let remote_run = PromptAction::Run { sandbox: "box/web".into(), name: None, branch: None, base: None, place: false };
        let e = call(&PromptAction::Run { sandbox: "box/web".into(), name: None, branch: None, base: None, place: true }).unwrap_err();
        assert_eq!(
            e.to_string(),
            "--place asks the control plane where to run this host's sandbox; `box/web` is on machine `box`",
            "`--place` starts from this host's config"
        );
        let (_, root_param, machine, params) = call(&remote_run).unwrap();
        assert_eq!((root_param, machine, &params["sandbox"]), ("/r/one".into(), "box".into(), &"web".into()));
        let (method, mut params) = routed_verb_call(&remote_run, root, &verb_route(&s, &remote_run), env.clone(), tty).unwrap();
        params.as_object_mut().unwrap().remove("machine");
        assert_eq!(
            (method, params),
            verb_call(&run_action(None, None, None), Path::new("/r/one"), env.clone(), tty).unwrap(),
            "minus `machine`, the request the machine's own dashboard would send"
        );
        let err = call(&PromptAction::Rm { instance: "far/old".into(), force: false, delete_branch: None }).unwrap_err();
        assert_eq!(err.to_string(), "no config root known on machine `far`");
        assert_eq!(verb_pending(&PromptAction::Stop { instance: "box/web-2".into() }), "stopping box/web-2…", "status lines keep the qualified name");

        let config = app::Fetch::Config { kind: app::ConfigKind::Sandbox, name: "box/web".into() };
        assert_eq!(fetch_route(&s, &config), remote::Route { machine: Some("box".into()), root: Some("/r/one".into()) });
        let logs = app::Fetch::Logs { container: "box/devsandbox-web-2".into() };
        assert_eq!(fetch_route(&s, &logs), remote::Route::default());
        let sessions = app::Fetch::Sessions { instance: "box/web-2".into() };
        assert_eq!(fetch_route(&s, &sessions), remote::Route { machine: Some("box".into()), root: Some("/r/two".into()) });
        assert_eq!(fetch_route(&s, &app::Fetch::Sessions { instance: "web-2".into() }), remote::Route::default());
    }

    #[test]
    fn verb_calls_are_requests_the_daemon_accepts() {
        use crate::serve::verbs::{self, Target, Verb};
        let root = std::env::temp_dir().canonicalize().unwrap();
        let env: BTreeMap<String, String> = [("HOME".to_string(), "/home/me".to_string())].into();
        let tty = verb_tty(100, 300);
        assert_eq!(tty, verbs::TtySize { cols: 98, rows: VERB_TTY_ROWS }, "inside the border, rows capped");
        assert_eq!(verb_tty(160, 30), verbs::TtySize { cols: 158, rows: 28 }, "the modal's inside");
        let parse = |action: &PromptAction, detach: bool| {
            let (method, params) = verb_call(action, &root, env.clone(), tty).unwrap();
            let req = verbs::parse(method, params).unwrap();
            assert_eq!(req.detach, detach, "{action:?}");
            assert_eq!((req.root.as_path(), &req.env), (root.as_path(), &env));
            let builds = matches!(action, PromptAction::Run { .. } | PromptAction::Rebuild { .. } | PromptAction::Start { .. });
            assert_eq!(req.tty, builds.then_some(tty), "a pty for the build verbs only: {action:?}");
            req.verb
        };
        assert_eq!(
            parse(&run_action(Some("w2"), Some("feat/x"), Some("-odd")), true),
            Verb::Run {
                sandbox: "web".into(),
                name: Some("w2".into()),
                branch: Some("feat/x".into()),
                base: Some("-odd".into()),
                profile: None,
                placement: None,
                json: false,
                reprobe: false,
                ask: false
            }
        );
        assert_eq!(
            parse(&PromptAction::Rebuild { instance: "web-2".into(), force: true }, true),
            Verb::Rebuild { target: Target::One("web-2".into()), force: true, reprobe: false }
        );
        assert_eq!(parse(&PromptAction::Start { instance: "web-2".into() }, true), Verb::Start { target: Target::One("web-2".into()) });
        assert_eq!(parse(&PromptAction::Stop { instance: "web-2".into() }, true), Verb::Stop { target: Target::One("web-2".into()) });
        let rm = |force, delete_branch| PromptAction::Rm { instance: "web-2".into(), force, delete_branch };
        assert_eq!(
            parse(&rm(true, None), true),
            Verb::Rm { instance: "web-2".into(), delete_branch: None, force: true, ask: true }
        );
        assert_eq!(
            parse(&rm(true, Some(false)), true),
            Verb::Rm { instance: "web-2".into(), delete_branch: Some(false), force: true, ask: false }
        );
        assert_eq!(
            parse(&rm(false, Some(true)), true),
            Verb::Rm { instance: "web-2".into(), delete_branch: Some(true), force: false, ask: false }
        );
        assert_eq!(parse(&PromptAction::ServiceRebuild { name: "cache".into() }, true), Verb::ServicesRebuild { name: "cache".into() });
        assert_eq!(verb_call(&PromptAction::Exec { instance: "web-2".into(), argv: Vec::new() }, &root, env, tty), None);
    }

    #[test]
    fn verb_status_reads_each_answer() {
        use crate::serve::client::Streamed;
        use crate::serve::proto::{ErrorBody, Response};
        use serde_json::{Value, json};
        let ok = |v: Value| Ok(Streamed::Answer(Response { id: Some(1), result: Some(v), error: None }));
        let err = |code: &str, message: &str, data: Option<Value>| {
            let error = ErrorBody { code: code.into(), message: message.into(), data };
            Ok(Streamed::Answer(Response { id: Some(1), result: None, error: Some(error) }))
        };
        let rebuild = PromptAction::Rebuild { instance: "web-2".into(), force: false };
        let status = |action: &PromptAction, sent| verb_status(action, sent).0;

        assert_eq!(
            status(&run_action(None, None, None), ok(json!({"instance": "web-2", "detached": true}))),
            "run web: web-2 started (b opens its build log)"
        );
        assert_eq!(
            status(&run_action(Some("w2"), None, None), ok(json!({"instance": "w2", "detached": true}))),
            "run web --name w2: started (b opens its build log)"
        );
        assert_eq!(
            status(&run_action(Some("w2"), None, None), ok(json!({"instance": "w2", "detached": true, "machine": "lap"}))),
            "run web --name w2: lap/w2 started (b opens its build log)",
            "placed on a fleet worker: named there"
        );
        assert_eq!(
            status(&rebuild, ok(json!({"instance": "web-2", "detached": true}))),
            "rebuild web-2: started (b opens its build log)"
        );
        let start = PromptAction::Start { instance: "web-2".into() };
        assert_eq!(verb_status(&start, ok(json!({"instance": "web-2", "exit": 0}))), ("start web-2: done".into(), false), "ended before it was registered");

        assert_eq!(
            verb_status(&rebuild, err("failed", "boom", Some(json!({"exit": 1, "instance": null})))),
            ("rebuild web-2 failed: boom (b on web-2 opens its build log)".into(), true)
        );
        assert_eq!(
            status(&run_action(None, None, None), err("failed", "no sandbox `web`", Some(json!({"exit": 1, "instance": null})))),
            "run web failed: no sandbox `web` (b on its row opens the build log)"
        );
        assert_eq!(
            status(&run_action(None, None, None), err("failed", "boom", Some(json!({"exit": 1, "instance": "web-3"})))),
            "run web failed: boom (b on web-3 opens its build log)"
        );
        assert_eq!(
            status(&rebuild, err("not-found", "no instance `web-2`", None)),
            "rebuild web-2 failed: no instance `web-2`",
            "other errors ran nothing: no build log to point at"
        );

        assert_eq!(
            verb_status(&run_action(None, None, None), Err(anyhow::anyhow!("cannot start devsandbox serve"))),
            ("run web: needs devsandbox serve (cannot start devsandbox serve)".into(), true)
        );
        assert_eq!(status(&rebuild, Ok(Streamed::Lost)), "rebuild web-2: devsandbox serve went away; it keeps running");

        let stop = PromptAction::Stop { instance: "web-2".into() };
        let rm = PromptAction::Rm { instance: "web-2".into(), force: false, delete_branch: None };
        let service = PromptAction::ServiceRebuild { name: "cache".into() };
        let done = json!({"instance": null, "exit": 0});
        assert_eq!(verb_status(&stop, ok(json!({"instance": "web-2", "exit": 0}))), ("stopped web-2".into(), false));
        assert_eq!(verb_status(&rm, ok(json!({"instance": "web-2", "exit": 0}))), ("removed web-2".into(), false));
        assert_eq!(verb_status(&service, ok(done.clone())), ("rebuilt service cache".into(), false));
        let refused = "`web-2` has uncommitted changes; use --force";
        assert_eq!(
            verb_status(&rm, err("failed", refused, Some(json!({"exit": 1, "instance": "web-2"})))),
            (format!("rm web-2 failed: {refused}"), true)
        );
        assert_eq!(
            status(&service, err("failed", "no service `cache`", Some(json!({"exit": 1, "instance": null})))),
            "service rebuild cache failed: no service `cache`"
        );
        assert_eq!(status(&stop, err("failed", "boom", None)), "stop web-2 failed: boom");
    }

    #[test]
    fn verb_end_turns_rms_confirm_into_its_question() {
        use crate::serve::client::Streamed;
        use crate::serve::proto::{ErrorBody, Response};
        use serde_json::json;
        let answer = |code: &str, message: &str| {
            let error = ErrorBody { code: code.into(), message: message.into(), data: None };
            Ok(Streamed::Answer(Response { id: Some(1), result: None, error: Some(error) }))
        };
        let q = "delete branch `b`? it has commits not on its remote";
        let rm = |delete_branch| PromptAction::Rm { instance: "web-2".into(), force: false, delete_branch };
        assert_eq!(verb_end(&rm(None), None, answer("confirm", q)), VerbEnd::Confirm(q.into()));
        assert_eq!(
            verb_end(&rm(Some(true)), None, answer("confirm", q)),
            VerbEnd::Done { status: format!("rm web-2 failed: {q}"), failed: true },
            "asked again after an answer: a failure, never a second modal"
        );
        let ok = Ok(Streamed::Answer(Response { id: Some(1), result: Some(json!({"instance": "web-2", "exit": 0})), error: None }));
        assert_eq!(verb_end(&rm(None), None, ok), VerbEnd::Done { status: "removed web-2".into(), failed: false });
    }

    #[test]
    fn missing_deps_are_offered_for_this_host_and_only_named_for_another() {
        use crate::deps::Dep;
        use crate::serve::client::Streamed;
        use crate::serve::proto::{ErrorBody, Response};
        use serde_json::json;
        let start = PromptAction::Start { instance: "web-2".into() };
        let end = |action: &PromptAction, machine: Option<&str>, deps: serde_json::Value| {
            let data = Some(json!({"exit": 1, "instance": "web-2", "deps": deps}));
            let error = Some(ErrorBody { code: "missing-deps".into(), message: "no bwrap".into(), data });
            verb_end(action, machine, Ok(Streamed::Answer(Response { id: Some(1), result: None, error })))
        };
        let status = "start web-2 failed: no bwrap".to_string();
        assert_eq!(
            end(&start, None, json!(["bubblewrap"])),
            VerbEnd::MissingDeps { status: status.clone(), deps: vec![Dep::Bubblewrap] }
        );
        assert_eq!(end(&start, None, json!(["curl"])), VerbEnd::Done { status, failed: true });
        let placed = PromptAction::Run { sandbox: "web".into(), name: None, branch: None, base: None, place: true };
        for (action, machine, named) in [(&start, Some("box"), "on `box`"), (&placed, None, "placed on")] {
            match end(action, machine, json!(["bubblewrap"])) {
                VerbEnd::Done { status, failed: true } => {
                    assert!(status.contains(named) && status.contains("`devsandbox install deps`") && status.contains("no bwrap"), "{status}");
                }
                other => panic!("{other:?}"),
            }
        }
    }
}
