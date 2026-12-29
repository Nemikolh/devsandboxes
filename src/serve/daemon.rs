//! The daemon side of `devsandbox serve`: start lock, accept loop, version
//! handoff and idle exit (docs/architecture/daemon/role.md).
//!
//! The calling thread runs the accept loop, waking every [`TICK`] to
//! re-check the stop request and the idle countdown; each connection gets
//! its own thread. [`Options`] holds every seam a test replaces, `None`
//! being the production default.
//!
//! Exit (idle, handoff, `shutdown`) drains in the documented order: a
//! successor takes the start lock only once this daemon holds nothing but
//! open streams, and never while a state-writing control op still runs (the
//! lock then leaks to the process's end). A drain sets `draining` first, so
//! a verb's connection ending is not a hang-up: the successor adopts it.
//!
//! Notifications are flags on each connection's [`Outbox`], set by a
//! watcher that never does I/O, so a slow client can't hold up the others
//! (docs/architecture/daemon/host-poll.md). The daemon is `member.toml`'s
//! only writer: `control_plane` is read once at start and kept by
//! [`Shared::set_control_plane`]. The machine hooks reach [`Shared`] through
//! a `Weak`, as `Shared` holds their `Ctx`: a strong one would leak it.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, TryLockError};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::api::{self, Topic};
use super::endpoint::{self, Listener, Stream};
use super::fleet::{self, lent};
use super::forwards::{self, Registry};
use super::host::{Host, Observers, Waker};
use crate::devsbd::bridge::Bridges;
use super::idle::{self, Decision, Holders};
use super::machines::{self, forward as fwd, link, service, ssh::{self, Dial}};
use super::endpoint_open;
use super::opens;
use super::proto::{self, HelloParams, HelloResult, Notification, Request, Response, Version};
use super::helper;
use super::snapshots::{self, Join, Snapshots};
use super::verbs;
use crate::inbox::ops;

const TICK: Duration = Duration::from_millis(100);
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
pub const LAME_DUCK_MAX: Duration = Duration::from_secs(10 * 60);
const SETTLE_TIMEOUT: Duration = Duration::from_secs(4);
const LOCK_WAIT: Duration = Duration::from_secs(10);
const LOCK_POLL: Duration = Duration::from_millis(50);
const WATCH: Duration = Duration::from_millis(500);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Options {
    pub version: Version,
    pub keep_alive: bool,
    pub remotes: Option<PathBuf>,
    pub idle_timeout: Duration,
    pub host: bool,
    pub inbox: Option<PathBuf>,
    pub verbs: Option<verbs::Runner>,
    pub state: Option<PathBuf>,
    pub join: Option<Join>,
    pub home: Option<PathBuf>,
    pub machines: Option<PathBuf>,
    pub probe: Option<Dial>,
    pub link_transport: Option<fleet::transport::Transport>,
    pub machine_timing: service::Timing,
    pub helper: Option<helper::HelperClient>,
    pub member: Option<PathBuf>,
    pub update_steps: Option<Arc<dyn fleet::update::Steps>>,
    pub peer_env: Option<BTreeMap<String, String>>,
    pub local_capacity: Option<LocalCapacity>,
    pub runtime_installed: Option<super::capacity::InstalledFn>,
    pub host_agent: Option<HostAgent>,
    pub agent_probe: Duration,
    pub pty_exec: Option<fleet::pty::ExecCommand>,
    pub open_here: Option<opens::OpenHere>,
    pub pin_builds: bool,
    pub packages: Option<PathBuf>,
    pub lame_duck_max: Duration,
    pub settle_timeout: Duration,
    pub watch: Duration,
    pub report_debounce: Duration,
    pub host_seam: Option<HostSeam>,
    pub broker: Option<Arc<crate::broker::serve::Service>>,
    pub web: crate::daemon_config::WebConfig,
    pub web_spawn: Option<super::web::Spawn>,
    pub web_sidecar: Option<super::web::Sidecar>,
    pub web_timing: super::web::Timing,
    pub web_inherited_auth_key: Option<crate::daemon_config::AuthKey>,
    pub daemon_config: Option<PathBuf>,
}

pub type HostSeam = Arc<Mutex<Option<Host>>>;

pub type HostAgent = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;

pub type LocalCapacity = Arc<dyn Fn() -> super::capacity::Capacity + Send + Sync>;

fn engine_info() -> super::capacity::EngineInfoFn {
    Arc::new(|| crate::runtime::backend().engine_info(crate::runtime::INFO_TIMEOUT))
}

fn gpu_support() -> super::capacity::GpuSupportFn {
    Arc::new(|| crate::runtime::backend().gpu_support(Some(crate::runtime::INFO_TIMEOUT)))
}

fn runtimes() -> super::capacity::RuntimesFn {
    Arc::new(|| super::capacity::host_runtimes(crate::runtime::default_runtime(), crate::runtime::installed::installed_on))
}

fn only_default(installed: &super::capacity::InstalledFn) -> super::capacity::RuntimesFn {
    let installed = Arc::clone(installed);
    let default = crate::runtime::default_runtime();
    Arc::new(move || super::capacity::host_runtimes(default, |rt| rt == default && installed()))
}

impl Options {
    pub fn new(keep_alive: bool) -> Self {
        Self {
            version: Version::current(),
            keep_alive,
            remotes: None,
            idle_timeout: idle::IDLE_TIMEOUT,
            host: true,
            inbox: None,
            verbs: None,
            state: None,
            join: None,
            home: None,
            machines: None,
            probe: None,
            link_transport: None,
            machine_timing: service::Timing::default(),
            helper: None,
            member: None,
            update_steps: None,
            peer_env: None,
            local_capacity: None,
            runtime_installed: None,
            host_agent: None,
            agent_probe: fleet::agent::PROBE,
            pty_exec: None,
            open_here: None,
            pin_builds: true,
            packages: None,
            lame_duck_max: LAME_DUCK_MAX,
            settle_timeout: SETTLE_TIMEOUT,
            watch: WATCH,
            report_debounce: fleet::reports::DEBOUNCE,
            host_seam: None,
            broker: None,
            web: Default::default(),
            web_spawn: None,
            web_sidecar: None,
            web_timing: Default::default(),
            web_inherited_auth_key: None,
            daemon_config: None,
        }
    }
}

fn default_join(state: PathBuf) -> Join {
    Arc::new(move |dir, view| api::InstancesList::of(crate::snapshot::collect_from(dir, view), &state))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    AlreadyRunning,
    Idle,
    Handoff,
    Shutdown,
}

pub fn serve(socket_dir: Option<PathBuf>, keep_alive: bool) -> Result<()> {
    let inherited = take_inherited_auth_key();
    let dir = match socket_dir {
        Some(dir) => dir,
        None => endpoint::socket_dir()?,
    };
    let config = crate::daemon_config::load().unwrap_or_else(|e| {
        log(&format!("warning: {e:#}; using defaults"));
        Default::default()
    });
    let opts = Options { web: config.web, web_inherited_auth_key: inherited, ..Options::new(keep_alive || config.serve.keep_alive) };
    match run(&dir, &opts)? {
        Exit::AlreadyRunning => {}
        Exit::Idle => log("idle, exiting"),
        Exit::Handoff => log("handed off to a newer (or forced) binary, exiting"),
        Exit::Shutdown => log("shutdown requested, exiting"),
    }
    Ok(())
}

fn take_inherited_auth_key() -> Option<crate::daemon_config::AuthKey> {
    let key = crate::daemon_config::inherited_auth_key(|name| std::env::var(name).ok());
    for name in crate::daemon_config::AUTH_KEY_ENV {
        unsafe { std::env::remove_var(name) };
    }
    key
}

pub fn run(dir: &Path, opts: &Options) -> Result<Exit> {
    endpoint::ensure_private_dir(dir)?;
    let Some(lock) = acquire_lock(dir)? else {
        return Ok(Exit::AlreadyRunning);
    };
    let inbox = match &opts.inbox {
        Some(path) => path.clone(),
        None => crate::inbox::store::path()?,
    };
    let state = match &opts.state {
        Some(path) => path.clone(),
        None => crate::state::State::path()?,
    };
    let listener = Listener::bind(dir)?;
    let member = member_path(opts);
    let control_plane = match &member {
        Ok(path) => fleet::member::load(path).unwrap_or_else(|e| {
            log(&format!("warning: {e:#}; in no fleet until it's fixed"));
            None
        }),
        Err(_) => None,
    };
    let control_plane = control_plane.map(|m| m.control_plane()).unwrap_or_default();
    log(&format!(
        "listening on {} (pid {}, version {} build {}{})",
        endpoint::socket_path(dir).display(),
        std::process::id(),
        opts.version.semver,
        opts.version.build,
        match (control_plane.is_this(), opts.keep_alive) {
            (true, _) => ", fleet control plane (keep-alive)",
            (false, true) => ", keep-alive",
            (false, false) => "",
        },
    ));

    let join = opts.join.clone().unwrap_or_else(|| default_join(state.clone()));
    let mut shared = Shared::new(opts.version.clone(), inbox, state, join);
    shared.home = opts.home.clone().or_else(|| std::env::var_os("HOME").map(PathBuf::from));
    shared.socket_dir = dir.to_path_buf();
    shared.desktop = opts.host;
    shared.daemon_config = opts.daemon_config.clone().or_else(|| crate::daemon_config::path().ok());
    shared.web_inherited_auth_key = opts.web_inherited_auth_key.clone();
    shared.local_capacity = opts.local_capacity.clone();
    if let Some(installed) = &opts.runtime_installed {
        shared.installed = Arc::clone(installed);
        shared.host_capacity = Arc::new(super::capacity::HostCapacity::new(engine_info(), gpu_support(), only_default(installed)));
    }
    shared.peer_env = opts.peer_env.clone().unwrap_or_else(|| super::verbs_client::caller_env(std::env::vars_os()));
    match member {
        Ok(path) => shared.member = Some(path),
        Err(e) => log(&format!("warning: no member.toml (no peer is served, `member.*` fails): {e:#}")),
    }
    shared.control_plane = Arc::new(Mutex::new(control_plane));
    shared.hostname = link::hostname();
    shared.route_budget = opts.machine_timing.handshake;
    let registry_path = match &opts.machines {
        Some(path) => path.clone(),
        None => machines::path()?,
    };
    let dial = fleet::dialer::dial(dir.to_path_buf());
    let route = fleet::dialer::routed(dir.to_path_buf());
    let probe = opts.probe.clone().unwrap_or_else(|| ssh::probe_dial(link::client_name()));
    let hooked: Arc<OnceLock<std::sync::Weak<Shared>>> = Arc::default();
    let hold = machine_dialer(dir, opts, &hooked, &shared.control_plane);
    let hooks = {
        let (a, b, c, d) = (Arc::clone(&hooked), Arc::clone(&hooked), Arc::clone(&hooked), Arc::clone(&hooked));
        service::Hooks {
            watching: Box::new(move || a.get().and_then(std::sync::Weak::upgrade).is_some_and(|s| s.watching_machines())),
            changed: Box::new(move || {
                if let Some(s) = b.get().and_then(std::sync::Weak::upgrade) {
                    s.publish_machines();
                    s.graph.poke();
                }
            }),
            control_plane: Box::new(move || c.get().and_then(std::sync::Weak::upgrade).and_then(|s| s.control_plane_of())),
            routed: Box::new(move || d.get().and_then(std::sync::Weak::upgrade).map(|s| s.routed_reach()).unwrap_or_default()),
        }
    };
    let control_plane = {
        let remotes = match &opts.remotes {
            Some(path) => path.clone(),
            None => machines::saved::path()?,
        };
        let control_plane = Arc::clone(&shared.control_plane);
        service::ControlPlane { remotes, is_control_plane: Arc::new(move || lock_control_plane(&control_plane).is_this()) }
    };
    let inbound: Arc<machines::inbound::Neighbors> = Arc::default();
    let links =
        service::Machines::spawn(registry_path.clone(), Arc::clone(&inbound), dial, route, hold, opts.machine_timing, hooks, Some(control_plane), log);
    let forwards_machines = registry_path.clone();
    if let Some(agent) = &opts.host_agent {
        shared.host_agent = Arc::clone(agent);
    }
    if let Some(exec) = opts.pty_exec {
        shared.pty_exec = exec;
    }
    shared.packages = opts.packages.clone().or_else(|| crate::daemon_config::package_store().ok());
    shared.machines = Some(machines::api::Ctx {
        registry: registry_path,
        probe,
        version: opts.version.semver.clone(),
        links: Some(links.handle()),
        inbound: Arc::clone(&inbound),
        member: shared.member.clone(),
        hostname: shared.hostname.clone(),
        home: shared.home.clone(),
        control_plane_changed: {
            let hooked = Arc::clone(&hooked);
            Box::new(move |control_plane| {
                if let Some(s) = hooked.get().and_then(std::sync::Weak::upgrade) {
                    s.set_control_plane(control_plane);
                }
            })
        },
        key_rotated: {
            let hooked = Arc::clone(&hooked);
            Box::new(move || {
                if let Some(s) = hooked.get().and_then(std::sync::Weak::upgrade) {
                    s.key_rotated();
                }
            })
        },
        end_inbound: {
            let hooked = Arc::clone(&hooked);
            Box::new(move |name: &str| {
                if let Some(s) = hooked.get().and_then(std::sync::Weak::upgrade) {
                    s.end_inbound(name);
                }
            })
        },
        notify: {
            let desktop = opts.host;
            Box::new(move |body: &str| {
                log(&format!("fleet: {body}"));
                if desktop {
                    let popup = crate::inbox::ShownPopup { key: None, level: crate::devsbd::notify::Level::Warn, body: body.to_string() };
                    crate::devsbd::desktop::notify_desktop("fleet", &popup);
                }
            })
        },
        exposed: {
            let hooked = Arc::clone(&hooked);
            Box::new(move || hooked.get().and_then(std::sync::Weak::upgrade).map(|s| s.exposed_workers(None)).unwrap_or_default())
        },
        agent_changed: {
            let hooked = Arc::clone(&hooked);
            Box::new(move || {
                if let Some(s) = hooked.get().and_then(std::sync::Weak::upgrade) {
                    s.graph.republish();
                    s.publish_machines();
                }
            })
        },
        log_from: {
            let (member, dir) = (shared.member.clone(), dir.to_path_buf());
            Box::new(move |peer: &str| follow_configs_now(member.as_deref(), &dir, peer))
        },
    });
    let shared = Arc::new(shared);
    let _ = hooked.set(Arc::downgrade(&shared));
    if let Some(broker) = &opts.broker {
        let _ = shared.broker.set(Arc::clone(broker));
    }
    publish_access(&shared);
    publish_web_pairing(&shared);
    start_web(&shared, opts);
    shared.asks.log_to(log);
    shared.asks.load();
    if opts.pin_builds {
        Shared::start_pinning(&shared);
        shared.pin_build(None);
    }
    let publisher = shared.member.clone().map(|member| {
        let (control_plane, always) = (Arc::clone(&shared.control_plane), Arc::clone(&shared.control_plane));
        let keep_alive = opts.keep_alive;
        fleet::reports::Publisher::spawn(Arc::clone(&shared.graph), fleet::reports::Io {
            member,
            hostname: shared.hostname.clone(),
            links: links.handle(),
            control_plane: Arc::new(move || lock_control_plane(&control_plane).clone()),
            always_on: Arc::new(move || keep_alive || lock_control_plane(&always).is_this()),
            log,
            debounce: opts.report_debounce,
        })
    });
    let routes = shared.member.is_some().then(|| {
        let (wanting, accepting) = (Arc::clone(&shared), Arc::clone(&shared));
        fleet::routes::Routes::spawn(fleet::routes::Io {
            dir: dir.to_path_buf(),
            wanted: Box::new(move || wanting.routed_members()),
            accept: Box::new(move |name, conn| accepting.accept_routed(name, conn)),
            log,
        })
    });
    let agent_routes = shared.member.is_some().then(|| {
        let wanting = Arc::clone(&shared);
        fleet::agent_routes::AgentRoutes::spawn(fleet::agent_routes::Io {
            dir: dir.to_path_buf(),
            wanted: Box::new(move || wanting.agent_routed_members()),
            every: opts.agent_probe,
            log,
        })
    });
    let cred_sync = shared.data_dir().filter(|_| shared.member.is_some()).map(|data| {
        fleet::cred_sync::CredSync::spawn(fleet::cred_sync::Io {
            dir: dir.to_path_buf(),
            data: data.to_path_buf(),
            state: shared.state.clone(),
            every: fleet::cred_sync::EVERY,
            write: fleet::cred_sync::write_in,
            log,
        })
    });
    if let (Some(routes), Some(agents)) = (&routes, &agent_routes) {
        let (routes, agents) = (routes.poke(), agents.poke());
        let creds = cred_sync.as_ref().map(fleet::cred_sync::CredSync::poke);
        shared.graph.on_change(Box::new(move || {
            routes.poke();
            agents.poke();
            if let Some(creds) = &creds {
                creds.poke();
            }
        }));
    }
    let _ = shared.runner.set(match &opts.verbs {
        Some(runner) => runner.clone(),
        None => verbs::Runner::new()?,
    });
    if let Some(runner) = shared.runner.get() {
        shared.verbs.adopt(&runner.spool, log);
    }
    let registry = if opts.host {
        let shared = Arc::clone(&shared);
        let store = super::forward_store::path()?;
        let on_event = Box::new(move |event| shared.publish_forwards(event));
        let routed_of = links.handle();
        let routed: super::forwards::RoutedNames = Arc::new(move || routed_of.routed().into_iter().map(|r| r.name).collect());
        Some(Registry::spawn(log, store, forwards_machines, Arc::clone(&inbound), routed, dir.to_path_buf(), on_event))
    } else {
        None
    };
    if let Some(registry) = &registry {
        let _ = shared.forwards.set(registry.handle());
    }
    let on_open_done = open_done(&shared);
    let open_here = opts.open_here.clone().unwrap_or_else(|| {
        opens::open_here(opens::forwarder(registry.as_ref().map(Registry::handle)), log, Arc::clone(&on_open_done))
    });
    let _ = shared.open_here.set(Arc::clone(&open_here));
    let seamed = opts.host_seam.as_ref().and_then(|h| h.lock().unwrap_or_else(|e| e.into_inner()).take());
    let mut host = opts.host.then(|| {
        let shared = Arc::clone(&shared);
        let asks = Arc::clone(&shared.asks);
        let sync = registry.as_ref().map(Registry::handle);
        let observers = {
            let (watching, publishing, owning) = (Arc::clone(&shared), Arc::clone(&shared), Arc::clone(&shared));
            Observers {
                watched: Box::new(move || watching.watched_roots()),
                cache: Arc::clone(&shared.snapshots),
                join: Arc::clone(&shared.join),
                on_snapshot: Box::new(move |dir, params| publishing.publish_snapshot(dir, params)),
                own: Box::new(move || owning.own()),
                capacity: Arc::clone(&shared.host_capacity),
                engines: Arc::new(crate::snapshot::HostEngines),
                stream: Arc::new(|rt| super::events::stream(crate::runtime::of(rt))),
                state: Box::new(crate::state::State::load),
            }
        };
        let attaches = shared.attaches.clone();
        let data = shared.data_dir().map(Path::to_path_buf);
        let members = links.handle();
        let logins = Arc::new(crate::broker::logins::Logins::new());
        let broker = match crate::broker::serve::Service::from_host(log, Arc::clone(&asks), Arc::clone(&logins)) {
            Ok(service) => {
                #[cfg(target_os = "linux")]
                let service = {
                    let launcher = crate::notifier::Launcher::probe(log);
                    let service = if launcher.is_some() { service.with_open_inbox() } else { service };
                    let (opening, state, home) = (Arc::clone(&asks), shared.state.clone(), shared.home.clone());
                    let open_inbox = move |id: &str| {
                        let Some(launcher) = &launcher else { return };
                        match inbox_dir(request_root(&opening, &state, id), home.as_deref(), Path::is_dir) {
                            Some(dir) => launcher.open(&dir, id),
                            None => log(&format!("broker: request {id}: no config dir nor home to open the Inbox in")),
                        }
                    };
                    let notifier = crate::notifier::Notifier::spawn(popup_action(Arc::clone(&asks), open_inbox));
                    let _ = shared.popups.set(notifier.clone());
                    service.with_notify(move |key, popup| notifier.show(key, popup))
                };
                let service = match &data {
                    Some(data) => service
                        .with_peers(fleet::packages::peers(data.clone(), dir.to_path_buf()))
                        .with_relay(fleet::cred_call::relay(data.clone(), dir.to_path_buf())),
                    None => service,
                };
                let service = Arc::new(service);
                let _ = shared.broker.set(Arc::clone(&service));
                Some(service)
            }
            Err(e) => {
                log(&format!("broker: {e:#}: no credential is brokered"));
                None
            }
        };
        let wait_on_placer = data.clone().map(|data| fleet::cred_call::waiter(data, dir.to_path_buf()));
        let on_placer = data.map(|data| fleet::cred_call::opener(data, dir.to_path_buf()));
        let preparing = Arc::clone(&logins);
        let opener = opens::opener(opens::Sender {
            prepare: Arc::new(move |instance: &str, id: &str, url: &str| {
                let on_placer = |inst: &crate::state::Instance, url: &str| match &on_placer {
                    Some(open) => open(inst, url),
                    None => Err("this daemon has no data dir to find the member that placed it in".to_string()),
                };
                crate::open::prepare(instance, id, url, &preparing, &on_placer, log)
            }),
            latest: Arc::new(move |id: &str| attaches.latest(id, Instant::now())),
            call_member: Arc::new(move |m: &str, method: &str, params: Value| {
                let r = members.call_member(m, method, params)?;
                match r.error {
                    Some(e) => Err(format!("{} ({})", e.message, e.code)),
                    None => Ok(r.result.unwrap_or(Value::Null)),
                }
            }),
            open_here,
            done: Arc::clone(&on_open_done),
            log,
        });
        let sink = crate::devsbd::bridge::SinkHooks {
            on_shown: Some(Box::new(move |instance: &str, line: String| shared.publish_shown(instance, line))),
            opener,
            on_open_done: Some(on_open_done),
            log,
            wait_on_placer,
        };
        Host::start(
            log,
            sink,
            Box::new(move |running: &crate::state::Running| {
                if let Some(sync) = &sync {
                    sync.sync(running.clone());
                }
            }),
            observers,
            asks,
            broker,
        )
    })
    .or(seamed);
    if let Some(host) = &host {
        let _ = shared.bridges.set(host.waker());
    }
    if let Some(client) = opts.helper.clone().or_else(|| host.as_ref().map(|h| helper::HelperClient::new(h.board(), log))) {
        helper::install(client.clone());
        let _ = shared.helper.set(client);
    }
    if let Some(broker) = shared.broker.get() {
        let serving = Arc::downgrade(&shared);
        let spawn = Box::new(move |serve: Box<dyn FnOnce() + Send>| {
            if let Some(shared) = serving.upgrade() {
                shared.spawn_channel("host-login", serve);
            }
        });
        let logins = super::host_logins::HostLogins::new(shared.state.clone(), Arc::clone(broker), spawn, log);
        logins.resume();
        let _ = shared.host_logins.set(logins);
    }
    let watcher = Watcher::spawn(&shared, host.as_ref().map(Host::changes), opts.watch);
    let exit = loop {
        if let Some(exit) = *shared.stop.lock().unwrap() {
            break exit;
        }
        if let Some(runner) = shared.runner.get() {
            shared.verbs.check_adopted(&runner.spool, log);
        }
        let now = Instant::now();
        let holders = shared.holders(host.as_ref(), registry.as_ref());
        if holders.any() {
            *shared.idle_since.lock().unwrap() = now;
        }
        let idle_since = *shared.idle_since.lock().unwrap();
        let keep_alive = opts.keep_alive || shared.is_control_plane();
        if idle::decide(&holders, idle_since, now, keep_alive, opts.idle_timeout) == Decision::Exit {
            break Exit::Idle;
        }
        match listener.accept_timeout(TICK) {
            Ok(Some(stream)) => shared.spawn_conn(shared.next_conn_id(), stream),
            Ok(None) => {}
            Err(e) => {
                log(&format!("accept failed: {e}"));
                std::thread::sleep(TICK);
            }
        }
    };

    listener.remove();
    shared.close();
    shared.publish_closing(match exit {
        Exit::Handoff => "handoff",
        Exit::Shutdown => "shutdown",
        _ => "idle",
    });
    shared.asks.drain();
    if let Some(logins) = shared.host_logins.get() {
        logins.close();
    }
    let mut bridges = host.as_mut().and_then(Host::quiesce);
    if let Some(web) = shared.web.get() {
        web.shutdown();
    }
    shared.drain(DRAIN_TIMEOUT);
    #[cfg(target_os = "linux")]
    if let Some(popups) = shared.popups.get() {
        popups.stop();
    }
    drop(watcher);
    drop(cred_sync);
    drop(agent_routes);
    drop(routes);
    drop(publisher);
    drop(links);
    drop(registry);
    let settle_by = Instant::now() + opts.settle_timeout;
    if !bridges.as_ref().is_none_or(|b| b.settle_writes(settle_by)) {
        let writing = bridges.as_ref().map_or(0, Bridges::writing);
        log(&format!("drain: {writing} state-writing control op(s) still running; exiting now, the start lock held until the process ends"));
        std::mem::forget(lock);
        return Ok(exit);
    }
    let kept = bridges.as_mut().map_or(0, |b| b.shed());
    drop(host);
    drop(lock);
    let open = || (bridges.as_ref().map_or(0, |b| b.open_streams()), shared.channels.load(Ordering::SeqCst));
    lame_duck(open, kept, opts.lame_duck_max);
    drop(bridges);
    Ok(exit)
}

fn lame_duck(open: impl Fn() -> (usize, usize), bridges: usize, max: Duration) {
    let (streams, channels) = open();
    if streams + channels == 0 {
        return;
    }
    log(&format!(
        "lame duck: {bridges} bridge(s) kept for {streams} open stream(s), {channels} channel(s) open; exiting when they end, at most in {}s",
        max.as_secs()
    ));
    let deadline = Instant::now() + max;
    loop {
        let (streams, channels) = open();
        if streams + channels == 0 {
            return log("lame duck: the last kept stream ended");
        }
        if Instant::now() >= deadline {
            return log(&format!("lame duck: {}s passed, cutting {streams} bridge stream(s) and {channels} channel(s)", max.as_secs()));
        }
        std::thread::sleep(TICK);
    }
}

fn lock_control_plane(control_plane: &Mutex<fleet::member::ControlPlane>) -> std::sync::MutexGuard<'_, fleet::member::ControlPlane> {
    control_plane.lock().unwrap_or_else(|e| e.into_inner())
}

fn member_path(opts: &Options) -> Result<PathBuf> {
    match &opts.member {
        Some(path) => Ok(path.clone()),
        None => fleet::member::path(),
    }
}

fn follow_pin(dir: &Path, opts: &Options, member: PathBuf) -> fleet::follow::Follow {
    let steps = opts
        .update_steps
        .clone()
        .unwrap_or_else(|| Arc::new(fleet::update::Release { socket_dir: dir.to_path_buf() }));
    let builds = fleet::update::builds_dir(member.parent().unwrap_or(Path::new(".")));
    fleet::follow::Follow {
        steps,
        dev_builds: Arc::new(move || fleet::member::load(&member).ok().flatten().is_some_and(|m| m.takes_dev_builds())),
        builds,
    }
}

fn machine_dialer(
    dir: &Path,
    opts: &Options,
    hooked: &Arc<OnceLock<std::sync::Weak<Shared>>>,
    control_plane: &Arc<Mutex<fleet::member::ControlPlane>>,
) -> service::Hold {
    let member = member_path(opts);
    let data = member.as_ref().ok().and_then(|m| m.parent()).map(Path::to_path_buf);
    let follow = follow_pin(dir, opts, member.as_ref().cloned().unwrap_or_default());
    let hostname = link::hostname();
    let member_toml = member.as_ref().ok().cloned();
    let identity: Arc<dyn Fn() -> Result<fleet::proof::Identity> + Send + Sync> = {
        let (member_toml, hostname) = (member_toml.clone(), hostname.clone());
        Arc::new(move || fleet::proof::Identity::load(member_toml.as_deref().context("this daemon has no member.toml")?, &hostname))
    };
    let linked_member = member_toml.clone();
    let adopt: Arc<dyn Fn(&fleet::membership::Stored) -> Result<(), String> + Send + Sync> = {
        let (hooked, hostname) = (Arc::clone(hooked), hostname.clone());
        Arc::new(move |newer| {
            let path = member_toml.as_deref().ok_or("this daemon has no member.toml")?;
            let taken = fleet::membership_api::adopt(path, &hostname, newer).map_err(|e| e.message)?;
            if let Some(s) = hooked.get().and_then(std::sync::Weak::upgrade) {
                s.set_control_plane(taken.control_plane);
                if taken.rotated {
                    s.key_rotated();
                }
            }
            Ok(())
        })
    };
    let member_name: Arc<dyn Fn() -> Result<String> + Send + Sync> = Arc::new(move || match &member {
        Ok(path) => fleet::dialer::member_name(path, &hostname),
        Err(e) => Err(anyhow::anyhow!("{e:#}")),
    });
    let hello = {
        let (control_plane, name, dev_builds) = (Arc::clone(control_plane), Arc::clone(&member_name), Arc::clone(&follow.dev_builds));
        Arc::new(move || {
            let control_plane = lock_control_plane(&control_plane).clone();
            fleet::update::hello_for(&control_plane, name().ok().as_deref(), dev_builds())
        })
    };
    let open: fleet::dialer::Open = {
        let hooked = Arc::clone(hooked);
        Arc::new(move |proven: &fleet::proof::Proven, channel: lent::Channel| {
            let shared = hooked.get()?.upgrade()?;
            let name = proven.name.as_str();
            let peer = shared
                .fleet_peer(data.as_deref()?, name, proven.key, proven.introduced_by.clone(), None)
                .map_err(|e| log(&format!("machine {name}: {e:#}")))
                .ok()?;
            shared.open_lent(channel, &Arc::new(peer))
        })
    };
    let dialer = fleet::dialer::Dialer {
        transport: opts.link_transport.clone().unwrap_or_else(fleet::transport::Transport::ssh),
        dir: dir.to_path_buf(),
        member: member_name,
        open,
        hello,
        follow,
        handshake: opts.machine_timing.handshake,
        log,
        identity,
        adopt,
        linked: {
            let (member, dir, hooked) = (linked_member, dir.to_path_buf(), Arc::clone(hooked));
            Arc::new(move |name: &str, hello: &str| {
                follow_configs(member.as_deref(), &dir, name);
                if fleet::update::is_control_plane(hello)
                    && let Some(s) = hooked.get().and_then(std::sync::Weak::upgrade)
                {
                    s.pin_build(Some((name.to_string(), fleet::update::platform_of(hello).to_string())));
                }
            })
        },
    };
    Arc::new(move |entry, held| dialer.hold(entry, held))
}

fn acquire_lock(dir: &Path) -> Result<Option<File>> {
    let path = endpoint::lock_path(dir);
    let file = File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e).with_context(|| format!("cannot lock {}", path.display())),
        }
        if endpoint::connect(dir).is_ok() {
            return Ok(None);
        }
        if Instant::now() >= deadline {
            bail!(
                "{} is locked but nothing answers on {}",
                path.display(),
                endpoint::socket_path(dir).display()
            );
        }
        std::thread::sleep(LOCK_POLL);
    }
}

struct Shared {
    version: Version,
    inbox: PathBuf,
    state: PathBuf,
    conns: Mutex<HashMap<u64, ConnEntry>>,
    next_conn: AtomicU64,
    inbox_generation: AtomicU64,
    idle_since: Mutex<Instant>,
    stop: Mutex<Option<Exit>>,
    closed: (Mutex<bool>, Condvar),
    bridges: OnceLock<Waker>,
    forwards: OnceLock<forwards::Handle>,
    helper: OnceLock<helper::HelperClient>,
    runner: OnceLock<verbs::Runner>,
    waking: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
    verbs: Arc<verbs::InFlight>,
    remote_verbs: AtomicUsize,
    draining: AtomicBool,
    snapshots: Arc<Snapshots>,
    join: Join,
    home: Option<PathBuf>,
    control_plane: Arc<Mutex<fleet::member::ControlPlane>>,
    machines: Option<machines::api::Ctx>,
    locals: Mutex<BTreeMap<PathBuf, Arc<Value>>>,
    publishing: Mutex<()>,
    member: Option<PathBuf>,
    hostname: String,
    socket_dir: PathBuf,
    local_capacity: Option<LocalCapacity>,
    host_agent: HostAgent,
    pty_exec: fleet::pty::ExecCommand,
    packages: Option<PathBuf>,
    host_capacity: Arc<super::capacity::HostCapacity>,
    installed: super::capacity::InstalledFn,
    peer_env: BTreeMap<String, String>,
    channels: Arc<AtomicUsize>,
    graph: Arc<fleet::reports::Published>,
    route_budget: Duration,
    attaches: super::attaches::Attaches,
    open_here: OnceLock<opens::OpenHere>,
    open_limit: Mutex<crate::devsbd::desktop::RateLimit>,
    told_not_authority: Mutex<BTreeSet<String>>,
    pin: OnceLock<Mutex<std::sync::mpsc::Sender<PinTrigger>>>,
    pin_skipped: Mutex<Option<String>>,
    asks: Arc<crate::broker::asks::Registry>,
    asks_mirror: OnceLock<std::sync::mpsc::Sender<crate::inbox::ask::Source>>,
    #[cfg(target_os = "linux")]
    popups: OnceLock<crate::notifier::Notifier>,
    credentials_stamp: Mutex<Option<CredentialStamps>>,
    broker: OnceLock<Arc<crate::broker::serve::Service>>,
    host_logins: OnceLock<Arc<super::host_logins::HostLogins>>,
    web_devices: Arc<crate::web_devices::devices::Devices>,
    pairings: Arc<crate::web_devices::pairing::Pairings>,
    web: OnceLock<super::web::Web>,
    web_switch: Mutex<()>,
    daemon_config: Option<PathBuf>,
    web_inherited_auth_key: Option<crate::daemon_config::AuthKey>,
    desktop: bool,
}

type PinTrigger = Option<(String, String)>;

type FileStamp = Option<(std::time::SystemTime, u64)>;

#[derive(Clone, Copy, PartialEq, Eq)]
struct CredentialStamps {
    credentials: FileStamp,
    answers: FileStamp,
}

impl Shared {
    fn new(version: Version, inbox: PathBuf, state: PathBuf, join: Join) -> Self {
        let data = state.parent().map(Path::to_path_buf).unwrap_or_default();
        let web_devices = Arc::new(crate::web_devices::devices::Devices::new(&data));
        Self {
            version,
            inbox,
            state,
            conns: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(0),
            inbox_generation: AtomicU64::new(0),
            idle_since: Mutex::new(Instant::now()),
            stop: Mutex::new(None),
            closed: (Mutex::new(false), Condvar::new()),
            bridges: OnceLock::new(),
            forwards: OnceLock::new(),
            helper: OnceLock::new(),
            runner: OnceLock::new(),
            waking: Mutex::default(),
            verbs: Arc::default(),
            remote_verbs: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
            snapshots: Arc::default(),
            join,
            home: None,
            control_plane: Arc::default(),
            machines: None,
            locals: Mutex::default(),
            publishing: Mutex::default(),
            member: None,
            hostname: String::new(),
            socket_dir: PathBuf::new(),
            local_capacity: None,
            host_agent: Arc::new(crate::devsbd::bridge::host_agent),
            pty_exec: fleet::pty::runtime_exec,
            packages: None,
            host_capacity: Arc::new(super::capacity::HostCapacity::new(
                engine_info(),
                gpu_support(),
                runtimes(),
            )),
            installed: Arc::new(crate::runtime::installed::installed),
            peer_env: BTreeMap::new(),
            channels: Arc::default(),
            graph: Arc::default(),
            route_budget: service::Timing::default().handshake,
            attaches: Default::default(),
            open_here: OnceLock::new(),
            open_limit: Mutex::new(crate::devsbd::desktop::RateLimit::new(crate::open::OPEN_RATE_BURST, crate::open::OPEN_RATE_REFILL)),
            told_not_authority: Mutex::default(),
            pin: OnceLock::new(),
            pin_skipped: Mutex::default(),
            asks: Arc::new(crate::broker::asks::Registry::new(data)),
            asks_mirror: OnceLock::new(),
            #[cfg(target_os = "linux")]
            popups: OnceLock::new(),
            credentials_stamp: Mutex::default(),
            broker: OnceLock::new(),
            host_logins: OnceLock::new(),
            pairings: Arc::new(crate::web_devices::pairing::Pairings::new(Arc::clone(&web_devices))),
            web_devices,
            web: OnceLock::new(),
            web_switch: Mutex::default(),
            daemon_config: None,
            web_inherited_auth_key: None,
            desktop: false,
        }
    }

    fn sync_asks(&self) {
        use crate::inbox::AskEnd;
        let Some(listing) = self.asks.listing() else { return };
        let requests: Vec<api::AccessRequest> = listing.pending.iter().map(api::AccessRequest::new).collect();
        let live: Vec<crate::inbox::AskPut> = requests.iter().map(access_ask).collect();
        let end_of = |id: &str| match listing.decided.iter().find(|(decided, _)| decided == id) {
            Some((_, answer)) => AskEnd::Answered(answer.marker().into()),
            None => AskEnd::Expired,
        };
        let current = || !self.draining.load(Ordering::SeqCst);
        if let Err(e) = ops::ask_sync(&self.inbox, crate::inbox::ask::Source::Access, &live, &end_of, &current) {
            log(&format!("broker: permission requests not mirrored in the Inbox: {e:#}"));
        }
    }

    fn sync_pairing_asks(&self) -> Option<Duration> {
        use crate::inbox::AskEnd;
        use crate::web_devices::pairing::Ended;
        let listing = self.pairings.listing()?;
        let now = crate::web_devices::unix_now();
        let live: Vec<crate::inbox::AskPut> = listing.pending.iter().map(|p| pairing_ask(p, now)).collect();
        let end_of = |id: &str| match listing.ended.iter().find(|(ended, _)| ended == id) {
            Some((_, Ended::Approved)) => AskEnd::Answered("approve".into()),
            Some((_, Ended::Denied)) => AskEnd::Answered("deny".into()),
            Some((_, Ended::Expired)) | None => AskEnd::Expired,
        };
        let current = || !self.draining.load(Ordering::SeqCst);
        if let Err(e) = ops::ask_sync(&self.inbox, crate::inbox::ask::Source::Pairing, &live, &end_of, &current) {
            log(&format!("web: pairing requests not mirrored in the Inbox: {e:#}"));
        }
        listing.next_expiry
    }

    fn check_credentials(&self) {
        let Some(data) = self.state.parent() else { return };
        let now = CredentialStamps {
            credentials: crate::inbox::store::stamp_at(&crate::credentials::home::path(data)),
            answers: crate::inbox::store::stamp_at(&crate::credentials::answers::path(data)),
        };
        let before = self.credentials_stamp.lock().unwrap_or_else(|e| e.into_inner()).replace(now);
        if before == Some(now) {
            return;
        }
        if before.is_some() {
            self.publish(Topic::Access, |p| p.access = true);
        }
        if before.is_none_or(|b| b.credentials != now.credentials)
            && let Some(mirror) = self.asks_mirror.get()
        {
            let _ = mirror.send(crate::inbox::ask::Source::Claim);
        }
    }

    fn sync_claim_asks(&self) {
        use crate::credentials::home;
        use crate::inbox::AskEnd;
        let Some(data) = self.state.parent() else { return };
        let creds = match home::load(&home::path(data)) {
            Ok(creds) => creds,
            Err(e) => {
                log(&format!("credentials: pending claim versions not mirrored in the Inbox: {e:#}"));
                return;
            }
        };
        let live = claim_asks(&creds);
        let end_of = |key: &str| {
            let approved = key.rsplit_once(':').and_then(|(name, version)| creds.get(name)?.approved_claim(version)).is_some();
            AskEnd::Answered(if approved { "approve" } else { "drop" }.into())
        };
        let current = || !self.draining.load(Ordering::SeqCst);
        if let Err(e) = ops::ask_sync(&self.inbox, crate::inbox::ask::Source::Claim, &live, &end_of, &current) {
            log(&format!("credentials: pending claim versions not mirrored in the Inbox: {e:#}"));
        }
    }

    fn pin_build(&self, trigger: PinTrigger) {
        if let Some(pin) = self.pin.get() {
            let _ = pin.lock().unwrap_or_else(|e| e.into_inner()).send(trigger);
        }
    }

    fn start_pinning(shared: &Arc<Shared>) {
        let (tx, rx) = std::sync::mpsc::channel::<PinTrigger>();
        let weak = Arc::downgrade(shared);
        let spawned = std::thread::Builder::new().name("serve-pin".into()).spawn(move || {
            while let Ok(trigger) = rx.recv() {
                let Some(shared) = weak.upgrade() else { return };
                shared.pin_now(trigger);
            }
        });
        match spawned {
            Ok(_) => {
                let _ = shared.pin.set(Mutex::new(tx));
            }
            Err(e) => log(&format!("fleet: cannot start the build pinning thread: {e}")),
        }
    }

    fn pin_now(&self, trigger: PinTrigger) {
        let Some(ctx) = self.machines.as_ref() else { return };
        let sha256 = match fleet::update::own_sha256() {
            Ok(sha) => sha,
            Err(e) => return log(&format!("fleet: build not pinned: {e:#}")),
        };
        let binary = match crate::commands::fleet_link::own_binary() {
            Ok(b) => b,
            Err(e) => return log(&format!("fleet: build not pinned: cannot locate this binary: {e}")),
        };
        let release = fleet::update::Release { socket_dir: self.socket_dir.clone() };
        let own = machines::changes::OwnBuild { hello: fleet::update::HELLO, binary: &binary, sha256, release: &release };
        let control_plane = trigger.as_ref().map(|(name, platform)| (name.as_str(), platform.as_str()));
        let signed = machines::changes::sign_build(ctx, control_plane, &own);
        for line in signed.iter().flat_map(|s| s.log_lines()) {
            log(&format!("fleet: {line}"));
        }
        let mut skipped = self.pin_skipped.lock().unwrap_or_else(|e| e.into_inner());
        *skipped = machines::changes::pin_skipped(skipped.take(), signed.as_ref());
    }

    fn capacity(&self) -> super::capacity::Capacity {
        let own = self.own();
        let base = match &self.local_capacity {
            Some(f) => f(),
            None => self.host_capacity.report(&own),
        };
        base.with_own(&own)
    }

    fn own(&self) -> super::capacity::Own {
        let member = self.member.as_deref().and_then(|p| fleet::member::load(p).ok().flatten());
        let lends_gpu = member.as_ref().is_some_and(fleet::member::Member::lends_gpu);
        super::capacity::Own { caps: member.map(|m| m.caps).unwrap_or_default(), lends_gpu }
    }

    fn links(&self) -> Option<&service::Handle> {
        self.machines.as_ref()?.links.as_ref()
    }

    fn is_control_plane(&self) -> bool {
        lock_control_plane(&self.control_plane).is_this()
    }

    fn control_plane_of(&self) -> Option<service::ControlPlaneOf> {
        let fleet::member::ControlPlane::Other(control_plane) = lock_control_plane(&self.control_plane).clone() else { return None };
        let me = self.member.as_deref().and_then(|p| fleet::dialer::member_name(p, &self.hostname).ok()).unwrap_or_default();
        Some(service::ControlPlaneOf { control_plane, me })
    }

    fn set_control_plane(&self, control_plane: fleet::member::ControlPlane) {
        {
            let mut cur = lock_control_plane(&self.control_plane);
            if *cur == control_plane {
                return;
            }
            *cur = control_plane.clone();
        }
        log(&format!("this host's control plane is now {}: its links end and redial", control_plane.field().as_deref().unwrap_or("none")));
        self.cycle_links();
    }

    pub(crate) fn key_rotated(&self) {
        log("this host's member key rotated: its links end and redial proving the new key");
        self.cycle_links();
    }

    fn cycle_links(&self) {
        if let Some(links) = self.links() {
            links.cycle();
        }
        for conn in self.conns.lock().unwrap().values() {
            conn.out.post(|p| {
                if p.inbound.is_some() {
                    p.cycle = Some(None);
                }
                p.inbound.is_some()
            });
        }
    }

    fn end_inbound(&self, name: &str) {
        log(&format!("{name} is out of this host's fleet: its inbound link ends"));
        let why = format!("`{name}` is out of this host's fleet: the link ends");
        for conn in self.conns.lock().unwrap().values() {
            conn.out.post(|p| {
                let hit = p.inbound.as_deref() == Some(name);
                if hit {
                    p.cycle = Some(Some(why.clone()));
                }
                hit
            });
        }
    }

    fn remotes(&self) -> Vec<snapshots::Machine> {
        self.links().map(|l| l.remotes().all()).unwrap_or_default()
    }

    fn holders(&self, host: Option<&Host>, registry: Option<&Registry>) -> Holders {
        let clients = self.conns.lock().unwrap().values().filter(|c| c.holds()).count() + self.channels.load(Ordering::SeqCst);
        let forwards = registry.map_or(0, Registry::active);
        let verbs = self.verbs.len() + self.remote_verbs.load(Ordering::SeqCst);
        let links = self.links().map_or(0, |l| l.entries().iter().filter(|e| matches!(e.kind, machines::Kind::Ssh { .. })).count());
        let web = self.web.get().map_or(0, |w| usize::from(w.wanted()));
        let host_logins = self.host_logins.get().map_or(0, |l| l.wired());
        let Some(host) = host else { return Holders { clients, forwards, verbs, links, web, host_logins, ..Default::default() } };
        Holders {
            clients,
            forwards,
            verbs,
            links,
            web,
            host_logins,
            live_instances: host.live_instances(),
            control: host.control(),
            autostart: host.autostarting(),
            updates: host.updating(),
        }
    }

    fn next_conn_id(&self) -> u64 {
        self.next_conn.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn spawn_conn(self: &Arc<Self>, id: u64, stream: Stream) {
        self.spawn_conn_as(id, stream, Table::Full);
    }

    fn reach_files(&self) -> lent::Files {
        lent::Files {
            state: self.state.clone(),
            member: self.member.clone(),
            home: self.home.clone(),
        }
    }

    fn data_dir(&self) -> Option<&Path> {
        self.member.as_deref()?.parent()
    }

    fn listed_roots(&self) -> Option<BTreeSet<PathBuf>> {
        let member = match self.member.as_deref() {
            Some(path) => fleet::member::load(path).ok()?,
            None => None,
        };
        let state = crate::state::State::load_at(&self.state).ok()?;
        let data = self.data_dir().filter(|_| (self.installed)());
        Some(lent::listed_roots(member.as_ref(), &state, self.home.as_deref(), data))
    }

    fn roots_inputs(&self) -> RootsInputs {
        let stamp = |p: &Path| crate::inbox::store::stamp_at(p);
        let home = self.home.as_ref().is_some_and(|h| h.join(".devsandboxes").is_dir());
        let installed = self.data_dir().map(|d| stamp(&fleet::mesh::installed_path(d)));
        (stamp(&self.state), self.member.as_deref().map(stamp), installed, home)
    }

    fn fleet_peer(&self, data: &Path, name: &str, key: fleet::identity::PublicKey, introduced_by: Option<String>, agent: Option<PathBuf>) -> Result<lent::Peer> {
        Ok(lent::Peer {
            name: name.to_string(),
            fleet_root: Some(lent::peer_fleet_root(data, name)?),
            env: Some(self.peer_env.clone()),
            agent,
            key: Some(key),
            introduced_by,
        })
    }

    fn open_lent(self: &Arc<Self>, channel: lent::Channel, scope: &Arc<lent::Peer>) -> Option<crate::devsbd::mux::Conn> {
        let (control_plane, ours) = Stream::pair().ok()?;
        self.serve_channel(channel, scope, ours).then(|| control_plane.into())
    }

    fn serve_channel(self: &Arc<Self>, channel: lent::Channel, peer: &Arc<lent::Peer>, stream: Stream) -> bool {
        if *self.closed.0.lock().unwrap() {
            return false;
        }
        let peer = Arc::clone(peer);
        match channel {
            lent::Channel::Api => {
                self.spawn_conn_as(self.next_conn_id(), stream, Table::Peer(peer));
                true
            }
            lent::Channel::Pty => {
                let Some(helper) = self.helper.get().cloned() else { return false };
                let (files, exec, attaches) = (self.reach_files(), self.pty_exec, self.attaches.clone());
                self.spawn_channel("serve-pty", move || {
                    fleet::pty::serve(stream, &helper, &files, &peer, &attaches, crate::commands::exec::has_host_agent, exec, log)
                })
            }
            lent::Channel::Tunnel => {
                let files = self.reach_files();
                self.spawn_channel("serve-tunnel", move || fleet::tunnel::serve(stream, &files, &peer, log))
            }
            lent::Channel::Transfer => {
                let Some(root) = peer.fleet_root.clone() else { return false };
                let bounded = [stream.set_read_timeout(Some(fleet::transfer::STREAM_WAIT)), stream.set_write_timeout(Some(fleet::transfer::STREAM_WAIT))];
                if bounded.iter().any(Result::is_err) {
                    return false;
                }
                let state = self.state.clone();
                let in_use: fleet::code::InUse =
                    Arc::new(move |at| crate::state::State::load_at(&state).map(|s| fleet::code::mounted(&s, at)).unwrap_or(true));
                let data = self.data_dir().map(Path::to_path_buf);
                let packages = self.packages.clone();
                self.spawn_channel("serve-transfer", move || {
                    let mut receivers = fleet::code::receivers(&root, fleet::transfer::Receivers::new(log), in_use);
                    if let Some(data) = &data {
                        receivers = fleet::mesh::serves(data, receivers);
                        receivers = fleet::code::folders::receivers(data, &root, &peer.name, peer.key, receivers);
                    }
                    if let Some(packages) = &packages {
                        receivers = fleet::packages::serves(packages, receivers);
                    }
                    if let Err(e) = receivers.receive(stream) {
                        log(&format!("fleet: a transfer from {} failed: {e:#}", peer.name));
                    }
                })
            }
            lent::Channel::Agent => {
                let member = self.member.clone();
                let host_agent = Arc::clone(&self.host_agent);
                self.spawn_channel("serve-agent", move || {
                    let agent = agent_for(member.as_deref(), &peer.name, peer.key.as_ref(), &host_agent);
                    fleet::agent::answer(stream, agent);
                })
            }
            lent::Channel::Route => {
                let shared = Arc::clone(self);
                self.spawn_channel("serve-route", move || shared.serve_route(&peer, stream))
            }
            lent::Channel::Endpoint => {
                if self.helper.get().is_none() {
                    return self.spawn_channel("serve-endpoint", move || fleet::endpoint::refuse(stream, &no_bridges()));
                }
                let (files, host_agent, shared) = (self.reach_files(), Arc::clone(&self.host_agent), Arc::clone(self));
                self.spawn_channel("serve-endpoint", move || {
                    let label = format!("fleet {}", peer.name);
                    let open = |target: &endpoint_open::Target, caller, gone: fleet::endpoint::Gone| {
                        let opening = format!("fleet: endpoint {} of {} for {}", target.endpoint.name, target.instance, peer.name);
                        let wakes = Wakes { id: None, label: &label, opening: &opening, hung_up: gone };
                        open_woken(&shared, target, caller, &wakes)
                    };
                    fleet::endpoint::serve(stream, &files, &peer, host_agent().is_some(), open, log);
                })
            }
            lent::Channel::Cred => {
                let (data, member, state) = (self.data_dir().map(Path::to_path_buf), self.member.clone(), self.state.clone());
                let placements = fleet::placements::path_next_to(&self.state);
                let me = self.fleet_log().map(|(_, me)| me);
                let broker = self.broker.get().cloned();
                self.spawn_channel("serve-cred", move || {
                    let handlers = fleet::cred::Handlers::default()
                        .with(fleet::cred::Op::Wire, |peer, key, request, stream| {
                            let (Some(data), Some(name)) = (&data, &me) else {
                                return fleet::cred::refused(stream, "this daemon is no fleet member");
                            };
                            let at = fleet::wiring::Placer { data, placements: &placements, state: &state, name };
                            fleet::wiring::serve(&at, member.as_deref(), peer, key, request, stream, log);
                        })
                        .with(fleet::cred::Op::State, |peer, key, request, stream| {
                            let Some(data) = &data else {
                                return fleet::cred::refused(stream, "this daemon is no fleet member");
                            };
                            let at = fleet::cred_state::Worker { data, state: &state, member: member.as_deref() };
                            fleet::cred_state::serve(&at, peer, key, request, stream, log);
                        })
                        .with(fleet::cred::Op::Call, |peer, key, request, stream| {
                            let at = fleet::cred_call::Placer { placements: &placements, member: member.as_deref() };
                            fleet::cred_call::serve_call(&at, broker.as_deref(), peer, key, request, stream, log);
                        })
                        .with(fleet::cred::Op::Lfs, |peer, key, request, stream| {
                            let at = fleet::cred_call::Placer { placements: &placements, member: member.as_deref() };
                            fleet::cred_call::serve_lfs(&at, broker.as_deref(), peer, key, request, stream, log);
                        })
                        .with(fleet::cred::Op::Wait, |peer, key, request, stream| {
                            let at = fleet::cred_call::Placer { placements: &placements, member: member.as_deref() };
                            fleet::cred_call::serve_wait(&at, broker.as_deref(), peer, key, request, stream, log);
                        })
                        .with(fleet::cred::Op::Open, |peer, key, request, stream| {
                            let at = fleet::cred_call::Placer { placements: &placements, member: member.as_deref() };
                            let logins = broker.as_deref().map(crate::broker::serve::Service::logins);
                            fleet::cred_call::serve_open(&at, logins, peer, key, request, stream, log);
                        });
                    fleet::cred::serve(&peer, stream, &handlers, log)
                })
            }
        }
    }

    fn serve_route(self: &Arc<Self>, from: &lent::Peer, stream: Stream) {
        let identity = self
            .member
            .as_deref()
            .context("this daemon has no member.toml")
            .and_then(|m| fleet::proof::Identity::load(m, &self.hostname));
        let identity = match identity {
            Ok(identity) => identity,
            Err(e) => {
                fleet::route::refuse(&mut &stream, &self.hostname, &format!("{e:#}"));
                return log(&format!("fleet: refused a routed stream from {}: {e:#}", from.name));
            }
        };
        let here = fleet::route::Here { me: &identity.name, key: identity.signer_for(&identity.stored), stored: &identity.stored };
        let (routed, keys, stream) = match fleet::route::serve(stream, &from.name, &here, |next| self.route_next(next)) {
            Ok(Some(arrived)) => arrived,
            Ok(None) => return,
            Err(e) => return log(&format!("fleet: refused a routed stream from {}: {e:#}", from.name)),
        };
        let origin = routed.origin.as_str();
        let peer = self
            .data_dir()
            .context("this daemon has no data dir for a fleet root")
            .and_then(|data| self.fleet_peer(data, origin, routed.key, routed.introduced_by.clone(), None));
        let channel = routed.channel.as_str();
        let (plain, theirs) = match Stream::pair() {
            Ok(pair) => pair,
            Err(e) => return log(&format!("fleet: a routed stream from {origin}: cannot make its socket pair: {e}")),
        };
        match peer.map(|p| self.serve_channel(routed.channel, &Arc::new(p), theirs)) {
            Ok(true) => {
                if routed.channel != lent::Channel::Agent {
                    log(&format!("fleet: a routed {channel} stream from {origin} (via {})", from.name));
                }
                if let Err(e) = fleet::session::pump(plain, stream, keys) {
                    log(&format!("fleet: a routed {channel} stream from {origin}: {e:#}"));
                }
            }
            Ok(false) => log(&format!("fleet: refused a routed {channel} stream from {origin}")),
            Err(e) => log(&format!("fleet: a routed stream from {origin}: {e:#}")),
        }
    }

    fn route_next(&self, next: &str) -> Result<Stream, String> {
        let machine = self.links().and_then(|l| l.remotes().get(next));
        match machine {
            None => return Err(format!("`{next}` has no link to this host")),
            Some(m) if m.state != snapshots::LinkState::Connected => {
                let why = m.error.map(|e| format!(": {e}")).unwrap_or_default();
                return Err(format!("its link to `{next}` is {}{why}", m.state.as_str()));
            }
            Some(_) => {}
        }
        let socket = endpoint::fleet_socket(&self.socket_dir, next);
        fleet::link::connect(&socket, crate::devsbd::proto::channel::ROUTE)
            .map_err(|e| format!("its link to `{next}` isn't up ({}: {e})", socket.display()))
    }

    fn link_up(&self, name: &str) -> bool {
        self.links().and_then(|l| l.remotes().get(name)).is_some_and(|m| m.state == snapshots::LinkState::Connected)
    }

    fn routed_members(&self) -> std::collections::BTreeSet<String> {
        match self.fleet_log() {
            Some((stored, me)) => fleet::routes::wanted(&self.graph.graph(), &stored, &me, |n| self.link_up(n)),
            None => Default::default(),
        }
    }

    fn agent_routed_members(&self) -> BTreeSet<String> {
        let Some((stored, me)) = self.fleet_log() else { return BTreeSet::new() };
        let inbound = self.machines.as_ref().map(|m| &m.inbound);
        fleet::agent_routes::wanted(&self.graph.graph(), &stored, &me, |n| inbound.is_some_and(|i| i.contains(n)))
    }

    fn fleet_log(&self) -> Option<(fleet::membership::Stored, String)> {
        let member = self.member.as_deref()?;
        let stored = fleet::membership_api::load(member).ok().flatten()?;
        let me = fleet::dialer::member_name(member, &self.hostname).ok()?;
        stored.log.membership().is_some().then_some((stored, me))
    }

    fn exposed_workers(&self, me: Option<(&str, fleet::member::Trust)>) -> BTreeMap<String, Vec<String>> {
        match self.fleet_log() {
            Some((stored, _)) => fleet::graph::exposed_workers(&self.graph.graph(), &stored, me),
            None => BTreeMap::new(),
        }
    }

    fn agent_granted(&self) -> BTreeSet<String> {
        self.member.as_deref().map(|m| fleet::grants::load_granted(m, fleet::grants::Of::Agent)).unwrap_or_default()
    }

    fn routed_reach(&self) -> Vec<(String, Result<String, String>)> {
        let Some((stored, me)) = self.fleet_log() else { return Vec::new() };
        let graph = self.graph.graph();
        fleet::routes::wanted(&graph, &stored, &me, |n| self.link_up(n))
            .into_iter()
            .filter_map(|name| {
                let paths = graph.paths(&stored, &me, &name, fleet::graph::MAX_HOPS);
                if paths.is_empty() {
                    return None;
                }
                let reach = fleet::routes::reach(&name, &paths, |hop| self.link_up(hop));
                Some((name, reach))
            })
            .collect()
    }

    fn accept_routed(self: &Arc<Self>, dest: &str, conn: Stream) {
        if *self.closed.0.lock().unwrap() {
            return;
        }
        let (shared, dest) = (Arc::clone(self), dest.to_string());
        self.spawn_channel("serve-routed", move || shared.serve_routed(&dest, conn));
    }

    fn serve_routed(&self, dest: &str, client: Stream) {
        let Some(byte) = fleet::link::read_channel(&client) else { return };
        match self.open_routed(dest, byte) {
            Ok((stream, keys)) => {
                if let Err(e) = fleet::session::pump(client, stream, keys) {
                    log(&format!("fleet: a routed stream to {dest}: {e:#}"));
                }
            }
            Err(why) => {
                if byte != crate::devsbd::proto::channel::AGENT {
                    log(&format!("fleet: a routed stream to {dest}: {why}"));
                }
                if byte == crate::devsbd::proto::channel::API {
                    fleet::routes::refuse_api(&client, &why);
                }
                if byte == crate::devsbd::proto::channel::ENDPOINT {
                    fleet::endpoint::refuse(client, &api::ApiError::failed(why));
                } else if byte == crate::devsbd::proto::channel::CRED {
                    fleet::cred::refuse(client, &why);
                }
            }
        }
    }

    fn open_routed(&self, dest: &str, byte: u8) -> Result<(Stream, fleet::session::Keys), String> {
        let channel = fleet::route::channel_of(byte).ok_or_else(|| format!("no channel {byte}"))?;
        let identity = self
            .member
            .as_deref()
            .context("this daemon has no member.toml")
            .and_then(|m| fleet::proof::Identity::load(m, &self.hostname))
            .map_err(|e| format!("{e:#}"))?;
        let me = identity.name.as_str();
        fleet::route::Header::new(me, channel, vec![dest.to_string()]).check().map_err(|e| format!("{e:#}"))?;
        let stored = &identity.stored;
        let key = identity.signer_for(stored);
        let paths = self.graph.graph().paths(stored, me, dest, fleet::graph::MAX_HOPS);
        let deadline = Instant::now() + self.route_budget;
        let open = |path: &[String]| {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                anyhow::bail!("out of the {:?} its paths share", self.route_budget);
            }
            let header = fleet::route::Header::new(me, channel, path.to_vec());
            fleet::route::open(&self.socket_dir, &header, key, stored, left.min(fleet::routes::ATTEMPT))
        };
        fleet::routes::first_open(&paths, |hop| self.link_up(hop), open).map_err(|failed| fleet::routes::failure(dest, &failed))
    }

    fn spawn_channel(&self, name: &str, serve: impl FnOnce() + Send + 'static) -> bool {
        struct Held(Arc<AtomicUsize>);
        impl Drop for Held {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.channels.fetch_add(1, Ordering::SeqCst);
        let held = Held(Arc::clone(&self.channels));
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let _held = held;
                serve();
            })
            .is_ok()
    }

    fn spawn_conn_as(self: &Arc<Self>, id: u64, stream: Stream, table: Table) {
        let (Ok(clone), Ok(writer), Ok(ctl)) = (stream.try_clone(), stream.try_clone(), stream.try_clone()) else {
            return;
        };
        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
        let out = Arc::new(Outbox::new(writer, ctl));
        if let Table::Peer(peer) = &table {
            let reach = (Arc::clone(peer), self.reach_files());
            out.post(|p| {
                p.reach = Some(reach);
                false
            });
        }
        let attach_only = Arc::new(AtomicBool::new(false));
        self.conns.lock().unwrap().insert(id, ConnEntry { stream: clone, out: Arc::clone(&out), attach_only: Arc::clone(&attach_only) });
        let shared = Arc::clone(self);
        let spawned = std::thread::Builder::new().name(format!("serve-conn-{id}")).spawn(move || {
            let handoff = serve_conn(id, stream, &shared, out, table, attach_only);
            shared.conns.lock().unwrap().remove(&id);
            *shared.idle_since.lock().unwrap() = Instant::now();
            if let Some(Handoff { to, stream }) = handoff {
                let _ = stream.set_write_timeout(None);
                match to {
                    Takeover::Channel(channel, peer) => {
                        if !shared.serve_channel(channel, &peer, stream) {
                            log(&format!("connection {id}: refused a {} stream from {}", channel.as_str(), peer.name));
                        }
                    }
                    Takeover::Endpoint(endpoint) => {
                        shared.spawn_channel("serve-endpoint", move || endpoint_open::splice(stream, endpoint));
                    }
                }
            }
        });
        if spawned.is_err() {
            self.conns.lock().unwrap().remove(&id);
        }
    }

    fn close(&self) {
        let (lock, cvar) = &self.closed;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }

    fn begin_stop(&self, exit: Exit) {
        self.stop.lock().unwrap().get_or_insert(exit);
        let (lock, cvar) = &self.closed;
        let guard = lock.lock().unwrap();
        let _ = cvar.wait_timeout_while(guard, Duration::from_secs(2), |closed| !*closed);
    }

    fn publish(&self, topic: Topic, set: impl Fn(&mut Pending)) {
        for conn in self.conns.lock().unwrap().values() {
            conn.out.post(|p| {
                let subscribed = p.topics.contains(&topic);
                if subscribed {
                    set(p);
                }
                subscribed
            });
        }
    }

    fn publish_shown(&self, instance: &str, line: String) {
        self.publish(Topic::Inbox, |p| p.shown = Some((instance.to_string(), line.clone())));
    }

    fn publish_open(&self, done: &crate::open::OpenDone) {
        let params = serde_json::to_value(opens::DoneParams::new(done)).unwrap_or_default();
        self.publish(Topic::Opens, |p| p.push_open(params.clone()));
    }

    fn publish_snapshot(&self, dir: &Path, params: Arc<Value>) {
        self.locals.lock().unwrap().insert(dir.to_path_buf(), Arc::clone(&params));
        let mut merged: BTreeMap<Option<String>, Arc<Value>> = BTreeMap::new();
        let mut remotes: Option<(Vec<snapshots::Machine>, BTreeMap<String, Vec<String>>, BTreeSet<String>)> = None;
        for conn in self.conns.lock().unwrap().values() {
            conn.out.post(|p| {
                let push = match p.watched.get(dir) {
                    None => return false,
                    Some(false) => Arc::clone(&params),
                    Some(true) => {
                        let except = p.except();
                        let push = merged.entry(except.clone()).or_insert_with(|| {
                            let (remotes, exposed, granted) =
                                remotes.get_or_insert_with(|| (self.remotes(), self.exposed_workers(None), self.agent_granted()));
                            Arc::new(snapshots::merge(&params, remotes, except.as_deref(), exposed, granted))
                        });
                        Arc::clone(push)
                    }
                };
                p.snapshots.insert(dir.to_path_buf(), push);
                true
            });
        }
    }

    fn publish_machines(&self) {
        let _one = self.publishing.lock().unwrap();
        let locals = self.locals.lock().unwrap().clone();
        let remotes = self.remotes();
        let exposed = self.exposed_workers(None);
        let granted = self.agent_granted();
        let mut merged: BTreeMap<(PathBuf, Option<String>), Arc<Value>> = BTreeMap::new();
        for conn in self.conns.lock().unwrap().values() {
            conn.out.post(|p| {
                let mut any = false;
                let except = p.except();
                for (dir, _) in p.watched.iter().filter(|(_, machines)| **machines) {
                    let Some(local) = locals.get(dir) else { continue };
                    let push = merged
                        .entry((dir.clone(), except.clone()))
                        .or_insert_with(|| Arc::new(snapshots::merge(local, &remotes, except.as_deref(), &exposed, &granted)));
                    p.snapshots.insert(dir.clone(), Arc::clone(push));
                    any = true;
                }
                any
            });
        }
    }

    fn watched_roots(&self) -> BTreeSet<PathBuf> {
        let mut locals = self.locals.lock().unwrap();
        let mut roots = BTreeSet::new();
        for conn in self.conns.lock().unwrap().values() {
            conn.out.post(|p| {
                roots.extend(p.watched.keys().cloned());
                false
            });
        }
        locals.retain(|dir, _| roots.contains(dir));
        roots
    }

    fn watching_machines(&self) -> bool {
        let mut any = false;
        for conn in self.conns.lock().unwrap().values() {
            conn.out.post(|p| {
                any |= p.watched.values().any(|m| *m);
                false
            });
        }
        any
    }

    fn publish_forwards(&self, event: forwards::Event) {
        match event {
            forwards::Event::Changed => self.publish(Topic::Forwards, |p| p.forwards = true),
            forwards::Event::Status(line) => self.publish(Topic::Forwards, |p| p.forwards_status = Some(line.clone())),
        }
    }

    fn publish_closing(&self, reason: &'static str) {
        for conn in self.conns.lock().unwrap().values() {
            conn.out.post(|p| {
                let subscribed = !p.topics.is_empty();
                if subscribed {
                    p.closing = Some(reason);
                }
                subscribed
            });
        }
    }

    fn drain(&self, timeout: Duration) {
        self.draining.store(true, Ordering::SeqCst);
        self.asks.drain();
        self.pairings.drain();
        for conn in self.conns.lock().unwrap().values() {
            let _ = conn.stream.shutdown(Shutdown::Read);
        }
        let deadline = Instant::now() + timeout;
        while self.conns.lock().unwrap().values().any(ConnEntry::holds) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

const OPENS_KEPT: usize = 8;

fn publish_access(shared: &Arc<Shared>) {
    let weak = Arc::downgrade(shared);
    let mirror = mirror_asks(shared);
    shared.asks.on_change(Box::new(move || {
        if let Some(shared) = weak.upgrade() {
            shared.publish(Topic::Access, |p| p.access = true);
            #[cfg(target_os = "linux")]
            if let Some(popups) = shared.popups.get() {
                let asks = Arc::clone(&shared.asks);
                popups.retain(move || asks.pending().into_iter().map(|r| r.id).collect());
            }
        }
        let _ = mirror.send(crate::inbox::ask::Source::Access);
    }));
}

#[cfg(target_os = "linux")]
fn popup_action(asks: Arc<crate::broker::asks::Registry>, open_inbox: impl Fn(&str) + Send + Sync + 'static) -> crate::notifier::OnAction {
    let open_inbox = Arc::new(open_inbox);
    Box::new(move |id, action| match action {
        crate::broker::asks::POPUP_OPEN => {
            let (open_inbox, id) = (Arc::clone(&open_inbox), id.to_string());
            std::thread::spawn(move || open_inbox(&id));
        }
        _ => asks.answer_from_popup(id, action),
    })
}

#[cfg(target_os = "linux")]
fn request_root(asks: &crate::broker::asks::Registry, state: &Path, id: &str) -> Option<PathBuf> {
    let instance_id = asks.pending().into_iter().find(|r| r.id == id)?.key.instance_id;
    let state = crate::state::State::load_at(state).ok()?;
    state.instances.into_values().find(|i| i.instance_id == instance_id)?.config_dir
}

#[cfg(target_os = "linux")]
fn inbox_dir(config_dir: Option<PathBuf>, home: Option<&Path>, is_dir: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let own = home.map(|h| h.join(".devsandboxes"));
    config_dir.filter(|d| is_dir(d)).or_else(|| own.filter(|d| is_dir(d))).or_else(|| home.map(Path::to_path_buf))
}

fn mirror_asks(shared: &Arc<Shared>) -> std::sync::mpsc::Sender<crate::inbox::ask::Source> {
    shared.asks_mirror.get_or_init(|| spawn_mirror(shared)).clone()
}

fn spawn_mirror(shared: &Arc<Shared>) -> std::sync::mpsc::Sender<crate::inbox::ask::Source> {
    use crate::inbox::ask::Source;
    let (tx, rx) = std::sync::mpsc::channel::<Source>();
    let weak = Arc::downgrade(shared);
    let spawned = std::thread::Builder::new().name("serve-asks".into()).spawn(move || {
        let mut recheck: Option<Instant> = None;
        while let Some(first) = next_mirror_wake(&rx, recheck) {
            let mut sources = vec![first];
            sources.extend(rx.try_iter());
            let Some(shared) = weak.upgrade() else { return };
            if sources.contains(&Source::Access) {
                shared.sync_asks();
            }
            if sources.contains(&Source::Pairing) {
                recheck = shared.sync_pairing_asks().map(|left| Instant::now() + left);
            }
            if sources.contains(&Source::Claim) {
                shared.sync_claim_asks();
            }
        }
    });
    if let Err(e) = spawned {
        log(&format!("serve: cannot start the thread mirroring host asks in the Inbox: {e}"));
    }
    tx
}

fn next_mirror_wake(
    rx: &std::sync::mpsc::Receiver<crate::inbox::ask::Source>,
    recheck: Option<Instant>,
) -> Option<crate::inbox::ask::Source> {
    use std::sync::mpsc::RecvTimeoutError;
    let Some(at) = recheck else { return rx.recv().ok() };
    match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
        Ok(source) => Some(source),
        Err(RecvTimeoutError::Timeout) => Some(crate::inbox::ask::Source::Pairing),
        Err(RecvTimeoutError::Disconnected) => None,
    }
}

fn access_ask(r: &api::AccessRequest) -> crate::inbox::AskPut {
    use crate::inbox::{AccessAnswers, Block, Field, HostAsk};
    let (title, fields) = crate::commands::access::request_text(r);
    let answers = match (&r.login, &r.presence) {
        (Some(_), _) => AccessAnswers::Login,
        (None, Some(_)) => AccessAnswers::Presence,
        (None, None) => AccessAnswers::Scope,
    };
    let items = fields.into_iter().map(|(label, value)| Field { label: label.into(), value }).collect();
    crate::inbox::AskPut {
        key: r.id.clone(),
        owner: r.instance_id.clone(),
        owner_name: r.instance.clone(),
        title,
        message: vec![Block::Fields { items }],
        ask: HostAsk::Access { answers },
    }
}

fn claim_asks(creds: &crate::credentials::home::Home) -> Vec<crate::inbox::AskPut> {
    use crate::inbox::{Block, HostAsk};
    let printable = |text: String| text.lines().map(crate::open::printable).map(|l| format!("{l}\n")).collect::<String>();
    creds
        .iter()
        .flat_map(|(name, entry)| {
            entry.pending.iter().map(move |v| {
                let text = crate::commands::access::pending_review_text(entry, v)
                    .unwrap_or_else(|e| format!("claim version {} cannot be shown: {e:#}\n", v.short()));
                crate::inbox::AskPut {
                    key: format!("{name}:{}", v.version),
                    owner: crate::inbox::HOST_OWNER.into(),
                    owner_name: "devsandbox".into(),
                    title: format!("`{name}` has a new claim version to approve ({})", entry.kind),
                    message: vec![Block::Markdown { text: crate::inbox::sanitize(&printable(text)) }],
                    ask: HostAsk::Claim { credential: name.clone(), version: v.version.clone() },
                }
            })
        })
        .collect()
}

fn publish_web_pairing(shared: &Arc<Shared>) {
    use crate::inbox::ask::Source;
    let weak = Arc::downgrade(shared);
    let mirror = mirror_asks(shared);
    let _ = mirror.send(Source::Pairing);
    shared.pairings.on_change(Box::new(move || {
        if let Some(shared) = weak.upgrade() {
            shared.publish(Topic::Web, |p| p.web_pairing = true);
        }
        let _ = mirror.send(Source::Pairing);
    }));
}

fn pairing_ask(p: &crate::web_devices::pairing::PendingView, now: u64) -> crate::inbox::AskPut {
    use crate::inbox::{Block, Field, HostAsk};
    let items = vec![
        Field { label: "address".into(), value: crate::open::printable(&p.address) },
        Field { label: "opened".into(), value: crate::inbox::rfc3339(now.saturating_sub(p.age_secs)) },
    ];
    crate::inbox::AskPut {
        key: p.id.clone(),
        owner: crate::inbox::HOST_OWNER.into(),
        owner_name: "devsandbox".into(),
        title: format!("A device wants into devsandbox web: {}", crate::open::printable(&p.name)),
        message: vec![Block::Fields { items }],
        ask: HostAsk::Pairing,
    }
}

fn start_web(shared: &Arc<Shared>, opts: &Options) {
    let weak = Arc::downgrade(shared);
    let on_change: super::web::OnChange = Box::new(move |status| {
        if let Some(shared) = weak.upgrade() {
            let params = serde_json::to_value(status).unwrap_or_default();
            shared.publish(Topic::Web, |p| p.web = Some(params.clone()));
        }
    });
    let spawn = opts.web_spawn.clone().unwrap_or_else(super::web::serve_web);
    let sidecar = opts.web_sidecar.clone().unwrap_or_else(super::web::sidecar);
    let reaches = super::web::Reaches { lan: super::web::lan(), sidecar, free: super::web::free() };
    let saved = opts.web.reach.clone().filter(|r| !r.is_empty());
    let web = super::web::Web::new(opts.web.port, saved.clone(), spawn, reaches, opts.web_timing, on_change, log);
    let web = shared.web.get_or_init(|| web);
    let tailscale = |r: &crate::daemon_config::WebReaches| r.contains(&crate::daemon_config::WebReach::Tailscale);
    if opts.web.enabled && saved.as_ref().is_some_and(tailscale) && web.node() == super::web::Node::Absent {
        log("web: [web] reach has \"tailscale\" but this build has no Tailscale sidecar: not starting");
        web.not_started(super::web::NO_SIDECAR);
    } else if opts.web.enabled {
        let reaches = saved.clone().unwrap_or_else(|| web.default_reaches());
        let names = crate::daemon_config::reach_names(&reaches);
        if saved.is_none()
            && let Some(path) = shared.daemon_config.as_deref()
        {
            let _switch = shared.web_switch.lock().unwrap_or_else(|e| e.into_inner());
            let change = crate::daemon_config::WebChange { enabled: true, port: None, reach: Some(reaches.clone()) };
            if let Err(e) = crate::daemon_config::set_web(path, change) {
                log(&format!("web: warning: cannot keep `[web] reach` ({names}): {e:#}"));
            }
        }
        log(&format!("web: [web] enabled: starting the web server, reaches {names}, port {}", opts.web.port));
        let auth_key = crate::daemon_config::auth_key(opts.web.tailscale_auth_key.clone(), shared.web_inherited_auth_key.as_ref());
        web.start(opts.web.port, reaches, auth_key);
    }
}

impl api::WebServing for Shared {
    fn status(&self) -> api::WebStatus {
        match self.web.get() {
            Some(web) => web.status(),
            None => {
                let local = [crate::daemon_config::WebReach::Local].into();
                super::web::idle_status(crate::daemon_config::WEB_PORT, &local, super::web::lan()(), &super::web::Node::Absent)
            }
        }
    }

    fn start(&self, port: Option<u16>, reaches: Option<crate::daemon_config::WebReaches>) -> Result<api::WebStatus> {
        let web = self.web.get().context("this daemon runs no web server")?;
        let path = self.daemon_config.as_deref().context("no daemon.config.toml to keep `[web] enabled` in")?;
        let _switch = self.web_switch.lock().unwrap_or_else(|e| e.into_inner());
        let saved = crate::daemon_config::load_from(path)?.web;
        let reaches = reaches.or(saved.reach).filter(|r| !r.is_empty()).unwrap_or_else(|| web.default_reaches());
        if reaches.contains(&crate::daemon_config::WebReach::Tailscale) && web.node() == super::web::Node::Absent {
            anyhow::bail!(super::web::NO_SIDECAR);
        }
        crate::daemon_config::set_web(path, crate::daemon_config::WebChange { enabled: true, port, reach: Some(reaches.clone()) })?;
        let port = port.unwrap_or(saved.port);
        log(&format!("web: starting the web server, reaches {}, port {port}", crate::daemon_config::reach_names(&reaches)));
        let auth_key = crate::daemon_config::auth_key(saved.tailscale_auth_key, self.web_inherited_auth_key.as_ref());
        Ok(web.start(port, reaches, auth_key))
    }

    fn stop(&self) -> Result<api::WebStatus> {
        let web = self.web.get().context("this daemon runs no web server")?;
        let path = self.daemon_config.as_deref().context("no daemon.config.toml to keep `[web] enabled` in")?;
        let _switch = self.web_switch.lock().unwrap_or_else(|e| e.into_inner());
        crate::daemon_config::set_web(path, crate::daemon_config::WebChange { enabled: false, port: None, reach: None })?;
        log("web: stopping the web server");
        Ok(web.stop())
    }
}

pub(crate) fn pairing_popup(name: &str, address: &str) -> String {
    format!(
        "A device wants into devsandbox web: {name} ({}). Approve it in devsandbox's Inbox or with `devsandbox web approve` and the code it shows.",
        crate::open::printable(address)
    )
}

impl api::WebPairing for Shared {
    fn devices(&self) -> &crate::web_devices::devices::Devices {
        &self.web_devices
    }

    fn pairings(&self) -> &crate::web_devices::pairing::Pairings {
        &self.pairings
    }

    fn opened(&self, name: &str, address: &str) {
        let body = pairing_popup(name, address);
        log(&format!("web: {body}"));
        if self.desktop {
            let popup = crate::inbox::ShownPopup { key: None, level: crate::devsbd::notify::Level::Warn, body };
            crate::devsbd::desktop::notify_desktop("web", &popup);
        }
    }

    fn devices_changed(&self) {
        self.publish(Topic::Web, |p| p.web_devices = true);
    }
}

fn open_done(shared: &Arc<Shared>) -> crate::open::OnDone {
    let shared = Arc::downgrade(shared);
    Arc::new(move |done: crate::open::OpenDone| {
        if let Some(shared) = shared.upgrade() {
            shared.publish_open(&done);
        }
    })
}

struct ConnEntry {
    stream: Stream,
    out: Arc<Outbox>,
    attach_only: Arc<AtomicBool>,
}

impl ConnEntry {
    fn holds(&self) -> bool {
        !self.attach_only.load(Ordering::SeqCst)
    }
}

struct Outbox {
    writer: Mutex<Stream>,
    ctl: Stream,
    pending: Mutex<Pending>,
    wake: Condvar,
}

#[derive(Default)]
struct Pending {
    topics: BTreeSet<Topic>,
    inbox: Option<u64>,
    shown: Option<(String, String)>,
    instances: bool,
    watched: BTreeMap<PathBuf, bool>,
    snapshots: BTreeMap<PathBuf, Arc<Value>>,
    forwards: bool,
    forwards_status: Option<String>,
    opens: Vec<Value>,
    roots: bool,
    access: bool,
    web: Option<Value>,
    web_pairing: bool,
    web_devices: bool,
    closing: Option<&'static str>,
    inbound: Option<String>,
    cycle: Option<Option<String>>,
    reach: Option<(Arc<lent::Peer>, lent::Files)>,
    closed: bool,
}

impl Pending {
    fn except(&self) -> Option<String> {
        self.reach.as_ref().map(|(peer, _)| peer.name.clone())
    }

    fn push_open(&mut self, params: Value) {
        if self.opens.len() == OPENS_KEPT {
            self.opens.remove(0);
        }
        self.opens.push(params);
    }

    fn any(&self) -> bool {
        self.inbox.is_some()
            || self.shown.is_some()
            || self.instances
            || !self.snapshots.is_empty()
            || self.forwards
            || self.forwards_status.is_some()
            || !self.opens.is_empty()
            || self.roots
            || self.access
            || self.web.is_some()
            || self.web_pairing
            || self.web_devices
            || self.closing.is_some()
            || self.cycle.is_some()
    }

    fn take(&mut self) -> Vec<Notification> {
        let mut out = Vec::new();
        if let Some(generation) = self.inbox.take() {
            out.push(Notification { method: "inbox.changed".into(), params: json!({ "generation": generation }) });
        }
        if let Some((instance, line)) = self.shown.take() {
            out.push(Notification { method: "inbox.shown".into(), params: json!({ "instance": instance, "line": line }) });
        }
        if std::mem::take(&mut self.instances) {
            out.push(Notification { method: "instances.changed".into(), params: json!({}) });
        }
        for params in std::mem::take(&mut self.snapshots).into_values() {
            out.push(Notification { method: "instances.snapshot".into(), params: Arc::unwrap_or_clone(params) });
        }
        if std::mem::take(&mut self.forwards) {
            out.push(Notification { method: "forwards.changed".into(), params: json!({}) });
        }
        if let Some(line) = self.forwards_status.take() {
            out.push(Notification { method: "forwards.status".into(), params: json!({ "line": line }) });
        }
        for params in std::mem::take(&mut self.opens) {
            out.push(Notification { method: "opens.done".into(), params });
        }
        if std::mem::take(&mut self.roots) {
            out.push(Notification { method: "roots.changed".into(), params: json!({}) });
        }
        if std::mem::take(&mut self.access) {
            out.push(Notification { method: "access.changed".into(), params: json!({}) });
        }
        if let Some(params) = self.web.take() {
            out.push(Notification { method: "web.changed".into(), params });
        }
        if std::mem::take(&mut self.web_pairing) {
            out.push(Notification { method: "webPairing.changed".into(), params: json!({}) });
        }
        if std::mem::take(&mut self.web_devices) {
            out.push(Notification { method: "webDevices.changed".into(), params: json!({}) });
        }
        if let Some(why) = self.cycle.take() {
            let params = match why {
                Some(why) => json!({ "why": why }),
                None => json!({}),
            };
            out.push(Notification { method: crate::commands::fleet_link::LINKS_CYCLE.into(), params });
        }
        if let Some(reason) = self.closing.take() {
            out.push(Notification { method: "closing".into(), params: json!({ "reason": reason }) });
        }
        out
    }
}

impl Outbox {
    fn new(writer: Stream, ctl: Stream) -> Self {
        Self { writer: Mutex::new(writer), ctl, pending: Mutex::new(Pending::default()), wake: Condvar::new() }
    }

    fn send(&self, msg: &impl serde::Serialize) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(msg)?;
        line.push(b'\n');
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        writer.write_all(&line)?;
        writer.flush()
    }

    fn post(&self, f: impl FnOnce(&mut Pending) -> bool) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if f(&mut pending) {
            self.wake.notify_all();
        }
    }
}

fn notifier(out: &Outbox) {
    loop {
        let (mut notes, closed, reach) = {
            let mut p = out.pending.lock().unwrap_or_else(|e| e.into_inner());
            while !p.any() && !p.closed {
                p = out.wake.wait(p).unwrap_or_else(|e| e.into_inner());
            }
            (p.take(), p.closed, p.reach.clone())
        };
        if let Some((peer, files)) = reach
            && notes.iter().any(|n| n.method == "instances.snapshot")
        {
            let (reach, _) = lent::Reach::load(&files, peer.fleet_root.as_deref());
            for n in notes.iter_mut().filter(|n| n.method == "instances.snapshot") {
                lent::filter_snapshot(&mut n.params, &reach);
            }
        }
        for note in &notes {
            if out.send(note).is_err() {
                let _ = out.ctl.shutdown(Shutdown::Both);
                return;
            }
        }
        if closed {
            return;
        }
    }
}

struct Watcher {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    fn spawn(shared: &Arc<Shared>, instances: Option<Arc<AtomicU64>>, every: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (shared, stop) = (Arc::clone(shared), Arc::clone(&stop));
            std::thread::Builder::new().name("serve-watch".into()).spawn(move || watch(&shared, instances, every, &stop))
        };
        let thread = thread.map_err(|e| log(&format!("cannot start the notification thread: {e}"))).ok();
        Self { stop, thread }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn watch(shared: &Shared, instances: Option<Arc<AtomicU64>>, every: Duration, stop: &AtomicBool) {
    let mut seen = ops::generation();
    let mut stamp = ops::stamp(&shared.inbox);
    let mut state_stamp = crate::inbox::store::stamp_at(&shared.state);
    let mut recorded = recorded_roots(&shared.state);
    let mut configs = config_stamps(recorded.iter().chain(&shared.watched_roots()));
    let mut roots_inputs = shared.roots_inputs();
    let mut listed = shared.listed_roots().unwrap_or_default();
    let instances_now = || instances.as_ref().map_or(0, |c| c.load(Ordering::Acquire));
    let mut instances_seen = instances_now();
    while !stop.load(Ordering::SeqCst) {
        shared.check_credentials();
        let generation = ops::wait_changed(seen, every);
        let now = ops::stamp(&shared.inbox);
        if generation != seen || now != stamp {
            (seen, stamp) = (generation, now);
            let g = shared.inbox_generation.fetch_add(1, Ordering::SeqCst) + 1;
            shared.publish(Topic::Inbox, |p| p.inbox = Some(g));
        }
        let n = instances_now();
        let state_now = crate::inbox::store::stamp_at(&shared.state);
        if n != instances_seen || state_now != state_stamp {
            if state_now != state_stamp
                && let Some(poll) = shared.bridges.get()
                && !shared.watched_roots().is_empty()
            {
                poll.refresh();
            }
            if state_now != state_stamp {
                recorded = recorded_roots(&shared.state);
            }
            (instances_seen, state_stamp) = (n, state_now);
            shared.publish(Topic::Instances, |p| p.instances = true);
        }
        let configs_now = config_stamps(recorded.iter().chain(&shared.watched_roots()));
        if configs_now != configs {
            let edited = configs_now.iter().any(|(root, s)| configs.get(root).is_some_and(|old| old != s));
            if edited && let Some(poll) = shared.bridges.get() {
                poll.refresh();
            }
            configs = configs_now;
        }
        let inputs_now = shared.roots_inputs();
        if inputs_now != roots_inputs {
            roots_inputs = inputs_now;
            if let Some(now) = shared.listed_roots()
                && now != listed
            {
                listed = now;
                shared.publish(Topic::Roots, |p| p.roots = true);
            }
        }
    }
}

fn recorded_roots(state: &Path) -> BTreeSet<PathBuf> {
    crate::state::State::load_at(state).map(|s| super::host::config_roots(&s).into_iter().collect()).unwrap_or_default()
}

fn config_stamps<'a>(roots: impl Iterator<Item = &'a PathBuf>) -> ConfigStamps {
    roots
        .map(|root| {
            let stamps = crate::config::candidates(root).map(|p| crate::inbox::store::stamp_at(&p)).collect();
            (root.clone(), stamps)
        })
        .collect()
}

type ConfigStamps = BTreeMap<PathBuf, Vec<Option<(std::time::SystemTime, u64)>>>;

type RootsInputs = (Option<(std::time::SystemTime, u64)>, Option<Option<(std::time::SystemTime, u64)>>, Option<Option<(std::time::SystemTime, u64)>>, bool);

fn agent_for(member: Option<&Path>, peer: &str, key: Option<&fleet::identity::PublicKey>, host_agent: &HostAgent) -> Option<PathBuf> {
    fleet::grants::holds(member, fleet::grants::Of::Agent, peer, key).then(|| host_agent()).flatten()
}

struct Handoff {
    to: Takeover,
    stream: Stream,
}

enum Takeover {
    Channel(lent::Channel, Arc<lent::Peer>),
    Endpoint(crate::devsbd::mux::Conn),
}

enum Table {
    Full,
    Peer(Arc<lent::Peer>),
}

struct ConnState {
    id: u64,
    table: Table,
    own_user: bool,
    client: String,
    audit: String,
    out: Arc<Outbox>,
    notifier: Option<JoinHandle<()>>,
    buffered: bool,
    handoff: Option<Takeover>,
    inbound: Option<machines::inbound::Guard>,
    attaches: Vec<super::attaches::Guard>,
    attach_only: Arc<AtomicBool>,
    busy: bool,
    after: Option<machines::leave::After>,
}

impl ConnState {
    fn is_the_user_here(&self) -> bool {
        own_command_line(&self.table, self.own_user, &self.client)
    }

    fn label(&self) -> String {
        match self.client.as_str() {
            "" => format!("connection {}", self.id),
            client => format!("connection {} ({client})", self.id),
        }
    }
}

fn serve_conn(
    id: u64,
    stream: Stream,
    shared: &Shared,
    out: Arc<Outbox>,
    table: Table,
    attach_only: Arc<AtomicBool>,
) -> Option<Handoff> {
    let mut conn = ConnState {
        id,
        own_user: endpoint::peer_is_own_user(&stream),
        table,
        client: String::new(),
        audit: api::audit_client(""),
        out,
        notifier: None,
        buffered: false,
        handoff: None,
        inbound: None,
        attaches: Vec::new(),
        attach_only,
        busy: false,
        after: None,
    };
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = Vec::new();
        match (&mut reader).take(proto::MAX_LINE).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        conn.buffered = !reader.buffer().is_empty();
        let too_long = !line.ends_with(b"\n") && line.len() as u64 >= proto::MAX_LINE;
        let response = if too_long {
            Response::err(None, "invalid", "request line too long")
        } else if line.trim_ascii().is_empty() {
            continue;
        } else {
            match handle(&line, shared, &mut conn) {
                Some(response) => response,
                None => break,
            }
        };
        let sent = conn.out.send(&response);
        if let Some(after) = conn.after.take() {
            std::thread::sleep(AFTER_ANSWER);
            if let Some(ctx) = shared.machines.as_ref() {
                machines::leave::apply(after, ctx);
            }
        }
        if sent.is_err() || too_long {
            conn.handoff = None;
            break;
        }
        if conn.handoff.is_some() {
            break;
        }
    }
    conn.out.post(|p| {
        p.closed = true;
        true
    });
    if let Some(t) = conn.notifier.take() {
        let _ = t.join();
    }
    let to = conn.handoff.take()?;
    Some(Handoff { to, stream: reader.into_inner() })
}

fn handle(line: &[u8], shared: &Shared, conn: &mut ConnState) -> Option<Response> {
    let mut req: Request = match serde_json::from_slice(line) {
        Ok(req) => req,
        Err(e) => return Some(Response::err(None, "invalid", format!("not a request: {e}"))),
    };
    if !matches!(req.method.as_str(), "hello" | "instances.attach") {
        conn.busy = true;
        conn.attach_only.store(false, Ordering::SeqCst);
    }
    if req.method.starts_with("fleet.") {
        return Some(fleet_call(req, shared, conn));
    }
    let reach = match &conn.table {
        Table::Peer(peer) => {
            let (reach, warning) = lent::Reach::of_peer(&shared.reach_files(), peer);
            if let Some(w) = warning {
                log(&format!("{}: {w}", conn.label()));
            }
            let admitted = lent::admit(&req.method, std::mem::take(&mut req.params), peer, &reach, &shared.state);
            match admitted {
                Ok(params) => req.params = params,
                Err(e) => {
                    if e.code == "denied" {
                        log(&format!("{}: refused {} from {}: {}", conn.label(), req.method, peer.name, e.message));
                    }
                    return Some(Response::err(req.id, e.code, e.message));
                }
            }
            Some(reach)
        }
        Table::Full => None,
    };
    match req.method.as_str() {
        "hello" => return Some(hello(req.id, req.params, shared, conn)),
        method if verbs::is_verb(method) => return verb(req.id, method, req.params, shared, conn),
        "helper.call" => return helper_call(req.id, req.params, shared, conn),
        "link.attach" => return Some(link_attach(req.id, &req.params, shared, conn)),
        "links.inbound" => return Some(links_inbound(req.id, req.params, shared, conn)),
        "instances.attach" => return Some(instances_attach(req.id, req.params, shared, conn)),
        "logins.listen" => return Some(logins_listen(req.id, shared, conn)),
        "endpoint.open" => return endpoint_open(req.id, req.params, shared, conn),
        "open.deliver" => return Some(open_deliver(req.id, req.params, shared, conn)),
        _ => {}
    }
    match fwd::machine_of(&req.params) {
        Err(e) => return Some(Response::err(req.id, e.code, e.message)),
        Ok(Some(machine)) if req.method == "instances.done" => {
            return Some(remote_done(req.id, req.params, &machine, shared));
        }
        Ok(Some(machine)) if fwd::is_quick(&req.method) => {
            return Some(forward(req.id, &req.method, req.params, &machine, shared));
        }
        Ok(Some(_)) if fwd::is_here(&req.method) => {}
        Ok(Some(_)) => {
            return Some(Response::err(req.id, "invalid", format!("`{}` can't take a machine yet", req.method)));
        }
        Ok(None) => {}
    }
    let lists_roots = req.method == "roots.list";
    let answer = match req.method.as_str() {
        "subscribe" => subscribe(req.params, conn, true),
        "unsubscribe" => subscribe(req.params, conn, false),
        "instances.watch" => watch_root(req.params, shared, conn),
        "instances.unwatch" => unwatch_root(req.params, conn),
        "instances.resolve" if fwd::federated(&req.params) => {
            let local = local_call(&req.method, req.params.clone(), shared, conn);
            fwd::resolve_everywhere(&req.params, local, shared.links())
        }
        "sandboxes.list" if fwd::federated(&req.params) => {
            let local = local_call(&req.method, req.params, shared, conn);
            fwd::sandboxes_everywhere(local, shared.links())
        }
        "shutdown" => {
            log(&format!("{}: shutdown requested", conn.label()));
            shared.begin_stop(Exit::Shutdown);
            Ok(json!({ "ok": true }))
        }
        "capacity.get" => serde_json::to_value(shared.capacity()).map_err(|e| api::ApiError::internal(e.into())),
        "code.haves" => match &conn.table {
            Table::Peer(peer) => match peer.fleet_root.as_deref() {
                Some(root) => fleet::code::haves_call(root, &req.params),
                None => Err(api::ApiError::denied("this host keeps no fleet root for the caller")),
            },
            Table::Full => Err(api::ApiError::denied("`code.haves` answers a link peer about its fleet root here: a local client has none")),
        },
        "mesh.folders" => match shared.data_dir() {
            Some(data) => fleet::code::folders::folders_call(data, &req.params),
            None => Err(api::ApiError::failed("this daemon has no member.toml (no data dir)")),
        },
        "instances.fetch" => match &conn.table {
            Table::Peer(peer) => match peer.fleet_root.as_deref() {
                Some(root) => crate::state::State::load_at(&shared.state)
                    .map_err(api::ApiError::internal)
                    .and_then(|state| fleet::code::fetch::fetch_call(&state, root, &req.params)),
                None => Err(api::ApiError::denied("this host keeps no fleet root for the caller")),
            },
            Table::Full => Err(api::ApiError::denied(
                "`instances.fetch` answers a link peer, under its fleet root here: a local client fetches back with `placements.fetch`",
            )),
        },
        "placements.fetch" => placements_fetch(&req.params, shared),
        method if method.starts_with("member.") => match &shared.member {
            Some(path) => {
                let trust = |p: &Path| fleet::member::load(p).ok().map(Option::unwrap_or_default).map(|m| m.trust);
                let before = trust(path);
                let pin_skipped = shared.pin_skipped.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let exposure = |name: &str, trust: fleet::member::Trust| shared.exposed_workers(Some((name, trust))).remove(name);
                let answer = fleet::member::call(method, req.params, path, &shared.hostname, &exposure, pin_skipped.as_deref())
                .unwrap_or_else(|| Err(api::ApiError::unknown_method(method)));
                if answer.is_ok() && trust(path) != before {
                    shared.graph.republish();
                }
                answer
            }
            None => Err(api::ApiError::failed("this daemon has no member.toml (no data dir)")),
        },
        "graph.get" => {
            let stored = match shared.member.as_deref() {
                Some(path) => fleet::membership_api::load(path),
                None => Ok(None),
            };
            stored.and_then(|s| serde_json::to_value(shared.graph.reports(s.as_ref())).map_err(|e| api::ApiError::internal(e.into())))
        }
        "membership.pending" | "membership.approve" | "membership.deny" | "membership.rotate" | "membership.controlPlane" | "membership.propose"
            if shared.machines.is_some() =>
        {
            let ctx = shared.machines.as_ref().expect("checked");
            machines::changes::call(&req.method, req.params, ctx).expect("a membership.pending|approve|deny|rotate|control plane|propose method")
        }
        method if method.starts_with("membership.") => match &shared.member {
            Some(path) => {
                let signing = (method == "membership.sign").then(|| req.params.get("name").and_then(Value::as_str).map(str::to_string));
                match fleet::membership_api::call(method, req.params, path, &shared.hostname) {
                    Some((answer, follow)) => {
                        if let (Ok(_), Some(Some(name)), Some(ctx)) = (&answer, &signing, &shared.machines) {
                            machines::changes::push_introduction(ctx, name);
                        }
                        if let Some(follow) = follow {
                            shared.set_control_plane(follow.control_plane);
                            if follow.rotated {
                                shared.key_rotated();
                            }
                        }
                        answer
                    }
                    None => Err(api::ApiError::unknown_method(method)),
                }
            }
            None => Err(api::ApiError::failed("this daemon has no member.toml (no data dir)")),
        },
        method if method.starts_with("machines.") && shared.machines.is_some() => {
            let ctx = shared.machines.as_ref().expect("checked");
            let from = machines::api::Caller {
                a_local_client_not_a_peer: matches!(conn.table, Table::Full),
                this_hosts_command_line: host_caller(&conn.table, conn.own_user, &conn.client, None) == api::HostCaller::CommandLine,
            };
            machines::api::call(method, req.params, ctx, from).unwrap_or_else(|| Err(api::ApiError::unknown_method(method)))
        }
        method => local_call(method, req.params, shared, conn),
    };
    let answer = match &reach {
        Some(reach) if lists_roots => answer.map(|v| lent::with_fleet_root(v, reach)),
        Some(reach) => answer.and_then(|v| lent::filter_answer(&req.method, v, reach)),
        None => answer,
    };
    Some(match answer {
        Ok(result) => Response::ok(req.id, result),
        Err(e) => {
            if e.code == "internal" {
                log(&format!("{}: {}: {}", conn.label(), req.method, e.message));
            }
            Response::err(req.id, e.code, e.message)
        }
    })
}

const AFTER_ANSWER: Duration = Duration::from_millis(300);

fn fleet_call(req: Request, shared: &Shared, conn: &mut ConnState) -> Response {
    let peer = match &conn.table {
        Table::Peer(peer) => Some(Arc::clone(peer)),
        Table::Full => None,
    };
    let from = peer.as_ref().map(|p| p.name.clone());
    let ctx = shared.machines.as_ref();
    let own = shared.member.as_deref().and_then(|p| fleet::dialer::member_name(p, &shared.hostname).ok());
    let stored = match shared.member.as_deref().map(fleet::membership_api::load) {
        Some(Ok(stored)) => stored,
        Some(Err(e)) => {
            log(&format!("{}: {}: {}", conn.label(), req.method, e.message));
            None
        }
        None => None,
    };
    let key = shared.member.as_deref().and_then(|p| {
        use fleet::identity::Signer;
        let k = fleet::identity::FileKeyStore::new(fleet::member::key_path(p)).load().ok().flatten();
        k.map(|k| k.public_key())
    });
    let log_of = stored.as_ref().zip(own.as_deref()).map(|(stored, own)| lent::Log { stored, own, key });
    if let Err(e) = lent::admit_fleet(&req.method, &req.params, peer.as_deref(), log_of) {
        log(&format!("{}: refused {} from {}: {}", conn.label(), req.method, from.as_deref().unwrap_or("a local client"), e.message));
        return Response::err(req.id, e.code, e.message);
    }
    let (Some(ctx), Some(from)) = (ctx, from) else {
        return Response::err(req.id, "failed", "this daemon has no machines registry");
    };
    log(&format!("{}: {} from {from}", conn.label(), req.method));
    if matches!(req.method.as_str(), "fleet.report" | "fleet.graph") {
        let (Some(stored), Some(me)) = (stored.as_ref(), own.as_deref()) else {
            return Response::err(req.id, "failed", "this host is in no fleet's membership log");
        };
        let answer = if req.method == "fleet.report" {
            fleet::reports::report_call(req.params, &from, &shared.graph, stored, me, log)
        } else {
            fleet::reports::graph_call(req.params, &from, &shared.graph, stored, me, log)
        };
        return match answer {
            Ok(result) => Response::ok(req.id, result),
            Err(e) => Response::err(req.id, e.code, e.message),
        };
    }
    if req.method == "fleet.place" {
        return match fleet_place(req.params, &from, shared) {
            Ok(result) => Response::ok(req.id, result),
            Err(e) => Response::err(req.id, e.code, e.message),
        };
    }
    let (answer, after) = machines::leave::fleet_call(&req.method, req.params, &from, ctx);
    conn.after = after;
    match answer {
        Ok(result) => Response::ok(req.id, result),
        Err(e) => Response::err(req.id, e.code, e.message),
    }
}

fn fleet_place(params: Value, from: &str, shared: &Shared) -> Result<Value, api::ApiError> {
    use fleet::placed;
    let ask: placed::PlaceParams = api::parse(params)?;
    let control_plane = shared
        .member
        .as_deref()
        .and_then(|p| fleet::dialer::member_name(p, &shared.hostname).ok())
        .ok_or_else(|| api::ApiError::failed("this control plane has no member name"))?;
    let machines = shared.remotes();
    let routed = shared.links().map(|l| l.routed()).unwrap_or_default();
    let fresh = fresh_capacities(shared, &placed::member_workers(&ask, from, &machines, &routed));
    let local_roots: Vec<Arc<Value>> = shared.locals.lock().unwrap().values().cloned().collect();
    let answer = placed::for_member(&ask, from, &control_plane, shared.capacity(), &local_roots, &machines, &routed, &fresh)
        .map_err(|e| api::ApiError::failed(e.to_string()))?;
    log(&format!("fleet.place from {from}: {} on {}", ask.spec.sandbox, answer.machine));
    serde_json::to_value(answer).map_err(|e| api::ApiError::internal(e.into()))
}

#[derive(serde::Deserialize)]
struct InboundParams {
    peer: String,
    version: String,
    #[serde(default)]
    control_plane: bool,
    #[serde(default)]
    behind_here: Option<String>,
    #[serde(default)]
    behind: Option<String>,
}

fn links_inbound(id: Option<u64>, params: Value, shared: &Shared, conn: &mut ConnState) -> Response {
    if !matches!(conn.table, Table::Full) || !conn.own_user {
        return Response::err(id, "denied", "`links.inbound` is for this user's own `fleet-link`");
    }
    let p: InboundParams = match api::parse(params) {
        Ok(p) => p,
        Err(e) => return Response::err(id, e.code, e.message),
    };
    if let Err(e) = machines::check_name(&p.peer) {
        return Response::err(id, "invalid", format!("`peer`: {e:#}"));
    }
    let Some(m) = shared.machines.as_ref() else {
        return Response::err(id, "failed", "this daemon has no machines registry");
    };
    match machines::load(&m.registry) {
        Ok(entries) => {
            if let Some(e) = entries.iter().find(|e| e.name == p.peer) {
                let msg = format!(
                    "`{}` is already a machine here ({}): a link from a machine of the same name is refused; \
                     `devsandbox machine unlink {}` here, or another `name` in its member.toml",
                    p.peer,
                    e.label(),
                    p.peer
                );
                log(&format!("{}: links.inbound: {msg}", conn.label()));
                return Response::err(id, "denied", msg);
            }
        }
        Err(e) => return Response::err(id, "internal", format!("{e:#}")),
    }
    if let Err(e) = start_notifier(conn) {
        return Response::err(id, "internal", format!("cannot start this connection's notifier: {e}"));
    }
    let behind = fleet::update::Behind { here: p.behind_here.clone(), peer: p.behind.clone() };
    conn.inbound = Some(m.inbound.announce(&p.peer, &p.version, p.control_plane, behind));
    let name = p.peer.clone();
    conn.out.post(|p| {
        p.inbound = Some(name);
        false
    });
    log(&format!("{}: link from {} (devsandbox {}{})", conn.label(), p.peer, p.version, if p.control_plane { ", the control plane" } else { "" }));
    follow_configs(shared.member.as_deref(), &shared.socket_dir, &p.peer);
    if p.control_plane {
        shared.pin_build(Some((p.peer.clone(), fleet::update::platform_of(&p.version).to_string())));
    }
    Response::ok(id, json!({ "ok": true }))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AttachParams {
    instance: String,
    machine: Option<String>,
}

fn logins_listen(id: Option<u64>, shared: &Shared, conn: &ConnState) -> Response {
    if !matches!(conn.table, Table::Full) || !conn.own_user {
        return Response::err(id, "denied", "`logins.listen` is for this user's own local clients");
    }
    let Some(logins) = shared.host_logins.get() else {
        return Response::err(id, "internal", "this daemon brokers no credential");
    };
    match logins.listen() {
        Ok(port) => Response::ok(id, json!({ "port": port })),
        Err(e) => Response::err(id, "internal", format!("{e:#}")),
    }
}

fn instances_attach(id: Option<u64>, params: Value, shared: &Shared, conn: &mut ConnState) -> Response {
    if !matches!(conn.table, Table::Full) || !conn.own_user {
        return Response::err(id, "denied", "`instances.attach` is for this user's own local clients");
    }
    let p: AttachParams = match api::parse(params) {
        Ok(p) => p,
        Err(e) => return Response::err(id, e.code, e.message),
    };
    if p.instance.is_empty() {
        return Response::err(id, "invalid", "`instance` is empty");
    }
    let guard = match p.machine {
        Some(machine) => shared.attaches.begin_out(&machine, &p.instance, Instant::now()),
        None => {
            let state = match crate::state::State::load_at(&shared.state) {
                Ok(state) => state,
                Err(e) => return Response::err(id, "internal", format!("{e:#}")),
            };
            let found = state.instances.get(&p.instance).or_else(|| state.instances.values().find(|i| i.instance_id == p.instance));
            let Some(instance) = found else {
                return Response::err(id, "not-found", format!("no instance `{}`", p.instance));
            };
            shared.attaches.begin_in(&instance.instance_id, super::attaches::Origin::Here)
        }
    };
    conn.attaches.push(guard);
    if !conn.busy {
        conn.attach_only.store(true, Ordering::SeqCst);
    }
    Response::ok(id, json!({ "ok": true }))
}

fn open_deliver(id: Option<u64>, params: Value, shared: &Shared, conn: &mut ConnState) -> Response {
    let Table::Peer(peer) = &conn.table else {
        return Response::err(id, "denied", "`open.deliver` comes over a fleet link");
    };
    let from = peer.name.as_str();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let limit = |instance: &str| {
        let mut limit = shared.open_limit.lock().unwrap_or_else(|e| e.into_inner());
        limit.allow(&format!("{from}/{instance}"), None, Instant::now())
    };
    let attached = |instance: &str| shared.attaches.attached_out(from, instance, Instant::now(), crate::open::OPEN_ATTACH_WINDOW);
    let job = match opens::receive(params, from, now, limit, attached) {
        Ok(job) => job,
        Err(e) => {
            log(&format!("{}: refused open.deliver from {from}: {}", conn.label(), crate::open::printable(&e.message)));
            return Response::err(id, e.code, e.message);
        }
    };
    let Some(open_here) = shared.open_here.get() else {
        return Response::err(id, "failed", "this daemon opens nothing");
    };
    open_here(job);
    Response::ok(id, json!({ "ok": true }))
}

fn link_attach(id: Option<u64>, params: &Value, shared: &Shared, conn: &mut ConnState) -> Response {
    if !matches!(conn.table, Table::Full) || !conn.own_user {
        return Response::err(id, "denied", "`link.attach` is for this user's own relay connections");
    }
    let lent::Attach { name, channel, key, introduced_by } = match lent::attach_params(params) {
        Ok(parsed) => parsed,
        Err(e) => return Response::err(id, e.code, e.message),
    };
    if channel != lent::Channel::Api && conn.buffered {
        return Response::err(id, "invalid", "nothing may follow `link.attach {channel}` before its answer");
    }
    if channel != lent::Channel::Api && conn.notifier.is_some() {
        return Response::err(id, "invalid", "a subscribed connection can't become a channel stream");
    }
    let Some(data) = shared.data_dir() else {
        return Response::err(id, "failed", "this daemon has no data dir for a fleet root");
    };
    let peer = match shared.fleet_peer(data, &name, key, introduced_by, Some(endpoint::link_agent_socket(&shared.socket_dir, &name))) {
        Ok(peer) => peer,
        Err(e) => {
            log(&format!("{}: link.attach: {e:#}", conn.label()));
            return Response::err(id, "internal", format!("{e:#}"));
        }
    };
    let peer = Arc::new(peer);
    let files = shared.reach_files();
    let (reach, warning) = lent::Reach::load(&files, peer.fleet_root.as_deref());
    if let Some(w) = warning {
        log(&format!("{}: {w}", conn.label()));
    }
    let trust = serde_json::to_value(reach.trust).unwrap_or(Value::Null);
    let trust_name = trust.as_str().unwrap_or("?");
    match channel {
        lent::Channel::Api => {
            let filtered = (Arc::clone(&peer), files);
            conn.out.post(|p| {
                p.reach = Some(filtered);
                false
            });
            conn.table = Table::Peer(peer);
        }
        channel => conn.handoff = Some(Takeover::Channel(channel, peer)),
    }
    if channel != lent::Channel::Agent {
        log(&format!("{}: {} stream from {name}, trust {trust_name}", conn.label(), channel.as_str()));
    }
    Response::ok(id, json!({ "ok": true, "trust": trust }))
}

fn endpoint_open(id: Option<u64>, params: Value, shared: &Shared, conn: &mut ConnState) -> Option<Response> {
    let caller = crate::endpoints::Caller::User;
    let what = endpoint_open::describe(&params);
    match open_endpoint(id, params, shared, conn, caller, &what) {
        Ok(Some(endpoint)) => {
            log(&format!("{}: endpoint.open {what}, caller user", conn.label()));
            conn.handoff = Some(Takeover::Endpoint(endpoint));
            Some(Response::ok(id, json!({ "ok": true })))
        }
        Ok(None) => {
            log(&format!("{}: endpoint.open {what}: the client left before its answer", conn.label()));
            None
        }
        Err(e) => {
            log(&format!("{}: refused endpoint.open {what}, caller user: {}", conn.label(), e.message.escape_debug()));
            Some(Response::err(id, e.code, e.message))
        }
    }
}

fn open_endpoint(
    id: Option<u64>,
    params: Value,
    shared: &Shared,
    conn: &ConnState,
    caller: crate::endpoints::Caller,
    what: &str,
) -> Result<Option<crate::devsbd::mux::Conn>, api::ApiError> {
    if !matches!(conn.table, Table::Full) || !conn.own_user {
        return Err(api::ApiError::denied("`endpoint.open` is for this user's own local clients"));
    }
    if conn.buffered {
        return Err(api::ApiError::invalid("nothing may follow `endpoint.open` before its answer"));
    }
    if conn.notifier.is_some() {
        return Err(api::ApiError::invalid("a subscribed connection can't become an endpoint stream"));
    }
    let state = || crate::state::State::load_at(&shared.state).map_err(api::ApiError::internal);
    let target = match endpoint_open::resolve(params, state, (shared.host_agent)().is_some())? {
        endpoint_open::Open::Local(target) => target,
        endpoint_open::Open::Remote { machine, request } => return open_remote(&machine, &request, shared, conn),
    };
    let label = conn.label();
    let wake = Wakes { id, label: &label, opening: &format!("{label}: endpoint.open {what}"), hung_up: &|tick| hung_up(&conn.out.ctl, tick) };
    let Some(mut endpoint) = open_woken(shared, &target, caller, &wake)? else { return Ok(None) };
    if target.endpoint.writes_caller_line() {
        endpoint
            .write_all(caller.line().as_bytes())
            .map_err(|e| endpoint_open::refusal(&target, &helper::EndpointError::Io(e)))?;
    }
    Ok(Some(endpoint))
}

struct Wakes<'a> {
    id: Option<u64>,
    label: &'a str,
    opening: &'a str,
    hung_up: &'a dyn Fn(Duration) -> bool,
}

fn open_woken(
    shared: &Shared,
    target: &endpoint_open::Target,
    caller: crate::endpoints::Caller,
    wakes: &Wakes,
) -> Result<Option<crate::devsbd::mux::Conn>, api::ApiError> {
    let Some(client) = shared.helper.get() else { return Err(no_bridges()) };
    let request = target.request(caller);
    let mut wake = OpenWake { target, request: &request, client, shared, wakes, left: Cell::new(false) };
    endpoint_open::open_waking(target, &mut wake, endpoint_open::BRIDGE_WAIT, endpoint_open::RETRY)
}

fn no_bridges() -> api::ApiError {
    api::ApiError::internal(anyhow::anyhow!("this daemon runs no bridges"))
}

const REMOTE_ANSWER_TICK: Duration = Duration::from_millis(200);

fn open_remote(
    machine: &str,
    request: &fleet::endpoint::Request,
    shared: &Shared,
    conn: &ConnState,
) -> Result<Option<crate::devsbd::mux::Conn>, api::ApiError> {
    let down = |why: String| api::ApiError::failed(format!("{machine}: unreachable: {why}"));
    let stream = fleet::route::connect(&shared.socket_dir, machine, crate::devsbd::proto::channel::ENDPOINT).map_err(|e| down(e.to_string()))?;
    (&stream).write_all(request.line().as_bytes()).map_err(|e| down(format!("cannot send the endpoint request: {e}")))?;
    stream.set_read_timeout(Some(REMOTE_ANSWER_TICK)).map_err(|e| down(e.to_string()))?;
    let peer = ConnPeer { out: &conn.out, shared };
    let answer = fleet::endpoint::read_answer(&mut &stream, || verbs::Peer::hung_up(&peer, Duration::ZERO));
    match answer.map_err(|why| fleet::endpoint::unanswered(machine, why))? {
        None => Ok(None),
        Some(Err(refused)) => Err(fleet::endpoint::relayed(machine, refused)),
        Some(Ok(())) => {
            stream.set_read_timeout(None).map_err(|e| down(e.to_string()))?;
            Ok(Some(stream.into()))
        }
    }
}

struct OpenWake<'a> {
    target: &'a endpoint_open::Target,
    request: &'a crate::devsbd::endpoint::Request,
    client: &'a helper::HelperClient,
    shared: &'a Shared,
    wakes: &'a Wakes<'a>,
    left: Cell<bool>,
}

impl endpoint_open::Wake for OpenWake<'_> {
    type Opened = crate::devsbd::mux::Conn;

    fn open(&mut self) -> Result<Self::Opened, helper::EndpointError> {
        let what = format!("{} of {}", self.target.endpoint.name.escape_debug(), self.target.instance.escape_debug());
        self.client.open_endpoint(&self.target.container, &what, self.request)
    }

    fn ensure_started(&mut self) -> Result<endpoint_open::Woke, String> {
        use endpoint_open::Woke;
        let gate = Arc::clone(self.shared.waking.lock().unwrap_or_else(|e| e.into_inner()).entry(self.target.instance.clone()).or_default());
        let _held = gate.lock().unwrap_or_else(|e| e.into_inner());
        let running = self.target.container.backend().is_running(&self.target.container.name).map_err(|e| format!("{e:#}"))?;
        if !endpoint_open::needs_start(running) {
            return Ok(Woke::Running);
        }
        let Some(root) = &self.target.root else {
            return Err("no config root is recorded for it: start it with `devsandbox start`".into());
        };
        let Some(runner) = self.shared.runner.get() else { return Err("this daemon runs no verbs".into()) };
        let params = json!({ "root": root, "env": self.shared.peer_env, "instance": self.target.instance });
        check_mesh_copy(&params, self.shared, None)?;
        let req = verbs::parse("start", params).map_err(|e| e.message)?;
        log(&format!("{}: starting `{}` for it", self.wakes.opening, self.target.instance));
        let peer = WakePeer { hung_up: self.wakes.hung_up, shared: self.shared, left: &self.left };
        match verbs::serve(&req, self.wakes.id, runner, &self.shared.verbs, &peer, self.wakes.label, log) {
            verbs::Outcome::Answer(Ok(_)) if self.left.get() => Ok(Woke::Gone),
            verbs::Outcome::Answer(Ok(_)) => Ok(Woke::Started),
            verbs::Outcome::Answer(Err(f)) => Err(f.message),
            verbs::Outcome::Gone => Ok(Woke::Gone),
        }
    }

    fn wait_bridge(&mut self, left: Duration) -> Result<(), String> {
        use api::Bridging;
        let Some(bridges) = self.shared.bridges.get() else { return Ok(()) };
        let ticket = bridges.reconcile_now(self.target.container.clone());
        let r = bridges.wait_ready(&self.target.container, ticket, left.min(api::MAX_ENSURE_WAIT));
        if r.ready { Ok(()) } else { Err(r.error.unwrap_or_else(|| "not ready".into())) }
    }

    fn gone(&mut self) -> bool {
        self.left.get() || self.shared.draining.load(Ordering::SeqCst) || (self.wakes.hung_up)(Duration::ZERO)
    }
}

struct WakePeer<'a> {
    hung_up: &'a dyn Fn(Duration) -> bool,
    shared: &'a Shared,
    left: &'a Cell<bool>,
}

impl verbs::Peer for WakePeer<'_> {
    fn notify(&self, _: &str, _: Value) -> std::io::Result<()> {
        Ok(())
    }

    fn hung_up(&self, tick: Duration) -> bool {
        if self.draining() {
            return true;
        }
        if self.left.get() {
            std::thread::sleep(tick);
            return self.draining();
        }
        if (self.hung_up)(tick) {
            if self.draining() {
                return true;
            }
            self.left.set(true);
        }
        false
    }

    fn draining(&self) -> bool {
        self.shared.draining.load(Ordering::SeqCst)
    }
}

fn local_call(method: &str, params: Value, shared: &Shared, conn: &ConnState) -> Result<Value, api::ApiError> {
    let bridges = shared.bridges.get().map(|w| w as &dyn api::Bridging);
    let forwards = shared.forwards.get().map(|h| h as &dyn api::Forwarding);
    let data = shared.data_dir().filter(|_| (shared.installed)());
    let host = Some(api::HostPaths { state: &shared.state, home: shared.home.as_deref(), data, member: shared.member.as_deref(), caller: host_caller(&conn.table, conn.own_user, &conn.client, shared.member.as_deref()) });
    let answer = api::call(method, params, &api::Ctx { inbox: &shared.inbox, client: &conn.audit, bridges, forwards, access: Some(&shared.asks), web: Some(shared), web_server: Some(shared), host });
    if matches!(method, "access.claimDecide" | "access.revoke") {
        shared.check_credentials();
    }
    answer
}

fn forward(id: Option<u64>, method: &str, params: Value, machine: &str, shared: &Shared) -> Response {
    let answer = match shared.links() {
        Some(links) => links.forward(machine, method, fwd::strip(params)),
        None => Err(api::ApiError::not_found(format!("no machine named `{machine}`"))),
    };
    match answer {
        Ok(r) => Response { id, ..r },
        Err(e) => Response::err(id, e.code, e.message),
    }
}

fn verb(id: Option<u64>, method: &str, params: Value, shared: &Shared, conn: &ConnState) -> Option<Response> {
    if let Err(why) = placement_from(method, &params, &conn.table) {
        log(&format!("{}: refused {method}: {why}", conn.label()));
        return Some(Response::err(id, "denied", why));
    }
    let signs = matches!(method, "run" | "rebuild" | "start") && matches!(conn.table, Table::Full);
    match fwd::machine_of(&params) {
        Err(e) => return Some(Response::err(id, e.code, e.message)),
        Ok(Some(machine)) if method == "rm" => return remote_rm(id, params, &machine, shared, conn),
        Ok(Some(machine)) => {
            if signs {
                sign_remote_config(id, &params, shared, conn);
            }
            if brings_folders(method, &conn.table)
                && let Some(failed) = bring_folders(id, &params, &machine, shared, conn)
            {
                return Some(failed);
            }
            let peer = ConnPeer { out: &conn.out, shared };
            return remote_verb(id, method, params, &machine, shared, conn, &peer);
        }
        Ok(None) => {}
    }
    if signs && let Some(root) = params["root"].as_str().map(Path::new).filter(|r| r.is_absolute()) {
        sign_config(id, root, shared, conn);
    }
    if matches!(method, "run" | "rebuild" | "start" | "services.rebuild")
        && let Err(why) = check_mesh_copy(&params, shared, match &conn.table {
            Table::Peer(peer) => Some(peer),
            Table::Full => None,
        })
    {
        log(&format!("{}: refused {method}: {why}", conn.label()));
        return Some(Response::err(id, "denied", why));
    }
    if method == "run"
        && let Some(answer) = placed_run(id, &params, shared, conn)
    {
        return answer;
    }
    let Some(runner) = shared.runner.get() else {
        return Some(Response::err(id, "internal", "this daemon runs no verbs"));
    };
    let host_allowed = conn.is_the_user_here() && !fleet::placed::asked(&params);
    let req = match verbs::parse(method, params) {
        Ok(req) => verbs::VerbRequest { host_allowed, ..req },
        Err(e) => return Some(Response::err(id, e.code, e.message)),
    };
    let peer = ConnPeer { out: &conn.out, shared };
    match verbs::serve(&req, id, runner, &shared.verbs, &peer, &conn.label(), log) {
        verbs::Outcome::Answer(Ok(result)) => Some(Response::ok(id, result)),
        verbs::Outcome::Answer(Err(f)) => {
            if f.code == "internal" {
                log(&format!("{}: {method}: {}", conn.label(), f.message));
            }
            Some(Response::err_with(id, f.code, f.message, f.data))
        }
        verbs::Outcome::Gone => None,
    }
}

fn sign_config(id: Option<u64>, root: &Path, shared: &Shared, conn: &ConnState) {
    let Some(ctx) = shared.machines.as_ref() else { return };
    if let Some(signed) = machines::changes::sign_config(ctx, root) {
        say_signed(id, &signed, &root.display().to_string(), shared, conn);
    }
}

fn say_signed(id: Option<u64>, signed: &machines::changes::ConfigSigned, key: &str, shared: &Shared, conn: &ConnState) {
    for line in signed.log_lines() {
        log(&format!("{}: {line}", conn.label()));
    }
    let lines = config_notes(signed, key, &mut shared.told_not_authority.lock().unwrap_or_else(|e| e.into_inner()));
    let peer = ConnPeer { out: &conn.out, shared };
    for line in lines {
        let _ = verbs::Peer::notify(&peer, "output", verbs::output_params(id, "stderr", &format!("{line}\n")));
    }
}

fn config_notes(signed: &machines::changes::ConfigSigned, key: &str, told: &mut BTreeSet<String>) -> Vec<String> {
    if matches!(signed, machines::changes::ConfigSigned::NotAuthority { .. }) && !told.insert(key.to_string()) {
        return Vec::new();
    }
    signed.notes()
}

fn check_mesh_copy(params: &Value, shared: &Shared, peer: Option<&lent::Peer>) -> Result<(), String> {
    let (Some(member), Some(data)) = (shared.member.as_deref(), shared.data_dir()) else { return Ok(()) };
    let Some(root) = params["root"].as_str().map(Path::new).filter(|r| r.is_absolute()) else { return Ok(()) };
    let checked = match peer {
        Some(peer) => fleet::mesh::check_peer_root_in(data, member, root, peer.fleet_root.as_deref()),
        None => fleet::mesh::check_root_in(data, member, root),
    };
    checked.map_err(|e| {
        if let Some((name, true)) = fleet::mesh::copy_of(data, root) {
            repair_config(member, &name);
        }
        format!("{e:#}")
    })
}

struct NoPeer;

impl fleet::code::Transfer for NoPeer {
    fn send(&self, _: &fleet::transfer::Header, _: &mut dyn std::io::Read) -> Result<()> {
        bail!("no peer to send to")
    }
    fn pull(&self, _: &str, name: &str, _: u64, _: &Path) -> Result<u64> {
        bail!("{name} isn't stored here and no peer was asked: the next link-up or sync pulls it")
    }
}

fn repair_config(member: &Path, name: &str) {
    let (member, name) = (member.to_path_buf(), name.to_string());
    let spawned = std::thread::Builder::new().name("serve-mesh".into()).spawn(move || {
        let Some(data) = member.parent() else { return };
        let heads = || -> Result<BTreeMap<String, (u64, [u8; 32])>> {
            let mut heads = config_heads(&member)?;
            heads.retain(|n, _| *n == name);
            Ok(heads)
        };
        let _ = follow_logged(data, heads, &NoPeer, "no peer");
    });
    if let Err(e) = spawned {
        log(&format!("fleet: cannot repair the signed configs: {e}"));
    }
}

fn config_heads(member: &Path) -> Result<BTreeMap<String, (u64, [u8; 32])>> {
    let stored = fleet::membership_api::load(member).map_err(|e| anyhow::anyhow!("{}", e.message))?;
    Ok(stored.and_then(|s| s.log.membership().map(|m| m.config.clone())).unwrap_or_default())
}

fn follow_configs(member: Option<&Path>, socket_dir: &Path, peer: &str) {
    let (member, dir, from) = (member.map(Path::to_path_buf), socket_dir.to_path_buf(), peer.to_string());
    let spawned = std::thread::Builder::new().name("serve-mesh".into()).spawn(move || {
        let _ = follow_configs_now(member.as_deref(), &dir, &from);
    });
    if let Err(e) = spawned {
        log(&format!("fleet: cannot follow the signed configs (after {peer}): {e}"));
    }
}

fn follow_configs_now(member: Option<&Path>, socket_dir: &Path, peer: &str) -> Result<(), String> {
    let Some((member, data)) = member.and_then(|m| Some((m, m.parent()?))) else { return Ok(()) };
    let t = fleet::code::LinkTransfer::for_worker(socket_dir, peer);
    follow_logged(data, || config_heads(member), &t, peer)
}

fn follow_logged(
    data: &Path,
    heads: impl FnOnce() -> Result<BTreeMap<String, (u64, [u8; 32])>>,
    t: &dyn fleet::code::Transfer,
    peer: &str,
) -> Result<(), String> {
    match fleet::mesh::follow(data, heads, t) {
        Ok(done) => {
            let mut failed = Vec::new();
            for (due, r) in done {
                let (name, v) = (&due.name, due.version);
                if let Some(why) = &due.changed {
                    log(&format!("fleet: config `{name}` v{v} is installed but its copy isn't the signed one, reinstalling: {why}"));
                }
                if let Some(why) = &due.dropped {
                    log(&format!("fleet: dropped the stored bundle of config `{name}` v{v}, pulling it: {why}"));
                }
                let from = if due.stored { "its stored bundle" } else { peer };
                match r {
                    Ok(_) => log(&format!("fleet: installed config `{name}` v{v} from {from}")),
                    Err(e) => {
                        log(&format!("fleet: config `{name}` v{v} not installed (from {from}): {e:#}"));
                        failed.push(format!("config `{name}` v{v} not installed (from {from}): {e:#}"));
                    }
                }
            }
            if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
        }
        Err(e) => {
            log(&format!("fleet: cannot follow the signed configs (after {peer}): {e:#}"));
            Err(format!("cannot follow the signed configs: {e:#}"))
        }
    }
}

fn sign_remote_config(id: Option<u64>, params: &Value, shared: &Shared, conn: &ConnState) {
    use machines::changes::{self, ConfigSigned};
    let Some(ctx) = shared.machines.as_ref() else { return };
    let Some(name) = params["root"].as_str().and_then(|r| Path::new(r).file_name()).and_then(|n| n.to_str()) else { return };
    if let Some(authority) = changes::authority_elsewhere(ctx, name) {
        let signed = ConfigSigned::NotAuthority { root: name.into(), authority };
        return say_signed(id, &signed, name, shared, conn);
    }
    if let Some(root) = machines::changes::bound_root(ctx, name) {
        sign_config(id, &root, shared, conn);
    }
}

fn brings_folders(method: &str, table: &Table) -> bool {
    method == "run" && matches!(table, Table::Full)
}

fn bring_folders(id: Option<u64>, params: &Value, machine: &str, shared: &Shared, conn: &ConnState) -> Option<Response> {
    use fleet::code::folders::{self, Brought};
    let ctx = shared.machines.as_ref()?;
    let remote_root = params["root"].as_str().map(Path::new).filter(|r| r.is_absolute())?;
    let name = remote_root.file_name().and_then(|n| n.to_str())?;
    let sandbox = params["sandbox"].as_str()?;
    let bound = machines::changes::authority_root(ctx, name)?;
    let t = fleet::code::LinkTransfer::for_worker(&shared.socket_dir, machine);
    let peer = ConnPeer { out: &conn.out, shared };
    match folders::bring(&t, remote_root, sandbox, &bound, params["branch"].as_str()) {
        Ok(Brought::Nothing(why)) => {
            log(&format!("{}: run on {machine}: no folders brought: {why}", conn.label()));
            None
        }
        Ok(Brought::Notes(lines)) => {
            for line in lines {
                log(&format!("{}: run on {machine}: {line}", conn.label()));
                let _ = verbs::Peer::notify(&peer, "output", verbs::output_params(id, "stderr", &format!("{line}\n")));
            }
            None
        }
        Err(why) => {
            log(&format!("{}: run on {machine}: {why}", conn.label()));
            Some(Response::err_with(id, "failed", why, Some(json!({ "exit": null, "instance": null }))))
        }
    }
}

fn helper_call(id: Option<u64>, params: Value, shared: &Shared, conn: &ConnState) -> Option<Response> {
    match fwd::machine_of(&params) {
        Err(e) => return Some(Response::err(id, e.code, e.message)),
        Ok(Some(_)) => return Some(Response::err(id, "invalid", "`helper.call` can't take a machine")),
        Ok(None) => {}
    }
    let Some(client) = shared.helper.get() else {
        return Some(Response::err(id, "internal", "this daemon runs no bridges"));
    };
    let p = match helper::parse(params) {
        Ok(p) => p,
        Err(e) => return Some(Response::err(id, e.code, e.message)),
    };
    let container = match crate::state::State::load_at(&shared.state) {
        Ok(state) => state.instances.get(&p.instance).map(|i| i.contained(&p.instance, "it has no helper")),
        Err(e) => {
            log(&format!("{}: helper.call: {e:#}", conn.label()));
            return Some(Response::err(id, "internal", format!("{e:#}")));
        }
    };
    let Some(container) = container else {
        return Some(Response::err(id, "not-found", format!("no instance `{}`", p.instance)));
    };
    let container = match container {
        Ok(container) => container,
        Err(e) => return Some(Response::err(id, "unsupported", e.to_string())),
    };
    let peer = ConnPeer { out: &conn.out, shared };
    match helper::serve(client, &container, p, id, &conn.audit, &peer) {
        verbs::Outcome::Answer(Ok(result)) => Some(Response::ok(id, result)),
        verbs::Outcome::Answer(Err(f)) => Some(Response::err_with(id, f.code, f.message, f.data)),
        verbs::Outcome::Gone => None,
    }
}

fn remote_verb(
    id: Option<u64>,
    method: &str,
    params: Value,
    machine: &str,
    shared: &Shared,
    conn: &ConnState,
    peer: &dyn verbs::Peer,
) -> Option<Response> {
    remote_verb_forwarded(id, method, params, machine, shared, conn, peer).response()
}

fn remote_verb_forwarded(
    id: Option<u64>,
    method: &str,
    params: Value,
    machine: &str,
    shared: &Shared,
    conn: &ConnState,
    peer: &dyn verbs::Peer,
) -> fwd::Forwarded {
    let Some(links) = shared.links() else {
        return fwd::Forwarded::NotSent(Response::err(id, "not-found", format!("no machine named `{machine}`")));
    };
    let label = conn.label();
    let vctx = fwd::VerbCtx { links, held: &shared.remote_verbs, who: &label, log };
    fwd::verb(id, method, params, machine, &vctx, peer)
}

fn remote_rm(id: Option<u64>, params: Value, machine: &str, shared: &Shared, conn: &ConnState) -> Option<Response> {
    use fleet::code::fetch::{self, Before};
    use fleet::placements;
    let peer = ConnPeer { out: &conn.out, shared };
    let say = |line: &str| {
        let _ = verbs::Peer::notify(&peer, "output", verbs::output_params(id, "stderr", &format!("{line}\n")));
    };
    let instance = params.get("instance").and_then(Value::as_str).unwrap_or_default().to_string();
    let name = format!("{machine}/{instance}");
    let (placement, unread) = placement_of(shared, machine, &instance);
    if let Some(why) = &unread {
        log(&format!("{}: rm {name}: {why}", conn.label()));
        say(&format!("warning: {why}"));
    }
    let refuse = |why: &str| {
        log(&format!("{}: rm {name}: refused: {why}", conn.label()));
        let message = format!(
            "cannot fetch {name} back, so it isn't removed: {why} (`devsandbox fetch {name}` retries; `rm --force` removes it without)"
        );
        Some(Some(Response::err_with(id, "failed", message, Some(json!({ "exit": null, "instance": null })))))
    };
    let refused = match (fetch::before("rm", &params, moved_code(&placement)), &placement) {
        (Before::Required, Ok(Some(entry))) => match fetch_placement(shared, entry) {
            Ok(got) => {
                crate::commands::fetch::lines(crate::style::Style::plain(), &got).iter().for_each(|l| say(l));
                None
            }
            Err(e) => refuse(&format!("{e:#}")),
        },
        (Before::Required, Err(why)) => refuse(why),
        (Before::Skipped, _) => {
            say(&format!("not fetching {name} back (--force)"));
            None
        }
        _ => None,
    };
    if let Some(answer) = refused {
        return answer;
    }
    let answer = remote_verb(id, "rm", params, machine, shared, conn, &peer);
    if let (Some(r), Ok(Some(_))) = (&answer, &placement)
        && r.error.is_none()
    {
        let path = placements::path_next_to(&shared.state);
        match placements::update(&path, |all| placements::remove(all, machine, &instance)) {
            Ok(dropped) => forget_placements(shared, &dropped, "rm"),
            Err(e) => log(&format!("rm: cannot drop the placement of {name} from {}: {e:#}", path.display())),
        }
    }
    answer
}

fn remote_done(id: Option<u64>, params: Value, machine: &str, shared: &Shared) -> Response {
    use fleet::code::fetch::{self, Before};
    let instance = params.get("instance").and_then(Value::as_str).unwrap_or_default().to_string();
    let (placement, unread) = placement_of(shared, machine, &instance);
    let before = fetch::before("instances.done", &params, moved_code(&placement));
    let warning = match (before, placement) {
        (Before::BestEffort, Ok(Some(entry))) => fetch_placement(shared, &entry).err().map(|e| format!("{e:#}")),
        (Before::BestEffort, Err(why)) => Some(why),
        _ => unread.filter(|_| fetch::before("instances.done", &params, true) == Before::BestEffort),
    };
    let mut r = forward(id, "instances.done", params, machine, shared);
    if let (Some(why), Some(Value::Object(result))) = (warning, r.result.as_mut()) {
        result.insert("warning".into(), json!(format!("cannot fetch {machine}/{instance} back: {why}")));
    }
    r
}

fn moved_code(placement: &Placement) -> bool {
    match placement {
        Ok(Some(entry)) => entry.moved.is_some(),
        Ok(None) => false,
        Err(_) => true,
    }
}

type Placement = std::result::Result<Option<fleet::placements::Entry>, String>;

fn placement_of(shared: &Shared, machine: &str, instance: &str) -> (Placement, Option<String>) {
    use fleet::placements;
    match placements::load_for_removal(&placements::path_next_to(&shared.state)) {
        Ok((entries, unread)) => (Ok(placements::find(&entries, Some(machine), instance).ok().cloned()), unread),
        Err(e) => (Err(format!("{e:#}")), None),
    }
}

fn fetch_placement(shared: &Shared, entry: &fleet::placements::Entry) -> anyhow::Result<fleet::code::fetch::FetchedBack> {
    use fleet::code::{LinkTransfer, fetch};
    let t = LinkTransfer::for_worker(&shared.socket_dir, &entry.machine);
    let got = fetch::fetch_back(entry, |haves| t.fetch_instance(&entry.instance, haves), &t);
    match &got {
        Ok(got) => log(&format!("fetch {}/{}: {} bytes into {}", entry.machine, entry.instance, got.fetched, got.folder.display())),
        Err(e) => log(&format!("fetch {}/{}: {e:#}", entry.machine, entry.instance)),
    }
    got
}

fn own_command_line(table: &Table, own_user: bool, client: &str) -> bool {
    matches!(table, Table::Full) && own_user && matches!(client, "cli" | "tui")
}

fn host_caller<'a>(table: &'a Table, own_user: bool, client: &str, member: Option<&Path>) -> api::HostCaller<'a> {
    use api::HostCaller;
    match table {
        Table::Peer(peer) => HostCaller::Machine {
            name: &peer.name,
            allowed: fleet::grants::holds(member, fleet::grants::Of::HostTerminals, &peer.name, peer.key.as_ref()),
        },
        Table::Full if !own_command_line(table, own_user, client) => HostCaller::Other,
        Table::Full if client == "cli" => HostCaller::CommandLine,
        Table::Full => HostCaller::Dashboard,
    }
}

fn placement_from(method: &str, params: &Value, table: &Table) -> std::result::Result<(), String> {
    let set = |k: &str| params.get(k).is_some_and(|v| !v.is_null() && v != &Value::Bool(false));
    match table {
        Table::Full if method == "run" && set("placement") => {
            Err("`placement` comes only with a run a placing member's daemon forwards over its link".into())
        }
        Table::Peer(peer) if method == "run" && set("place") => {
            Err(format!("`run` from `{}` with `place`: a run is placed only by this member's own user", peer.name))
        }
        _ => Ok(()),
    }
}

fn placed_run(id: Option<u64>, params: &Value, shared: &Shared, conn: &ConnState) -> Option<Option<Response>> {
    use fleet::member::ControlPlane;
    use fleet::placed::{self, Placed};
    let str_of = |k: &str| params.get(k).and_then(Value::as_str);
    if !placed::asked(params) {
        return None;
    }
    if !matches!(conn.table, Table::Full) {
        return Some(Some(Response::err(id, "denied", "a run is placed only by this member's own user")));
    }
    if let Some(Err(why)) = str_of("name").map(crate::commands::check_instance_name) {
        return Some(Some(Response::err(id, "invalid", &why)));
    }
    let control_plane = lock_control_plane(&shared.control_plane).clone();
    if control_plane == ControlPlane::None {
        return None;
    }
    let sandbox = str_of("sandbox")?;
    let machines = shared.remotes();
    let routed = shared.links().map(|l| l.routed()).unwrap_or_default();
    if control_plane.is_this() && !placed::worth_placing(&machines, &routed) {
        return None;
    }
    let root = PathBuf::from(str_of("root")?);
    if !root.is_absolute() {
        return None;
    }
    let peer = ConnPeer { out: &conn.out, shared };
    let say = |line: &str| {
        let _ = verbs::Peer::notify(&peer, "output", verbs::output_params(id, "stderr", &format!("{line}\n")));
    };
    let (ties, gpu, runtime) = fleet::code::ties_of(&root, sandbox).unwrap_or_default();
    if let Some(Placed::LocalWithNote(note)) = placed::tied(&ties) {
        log(&format!("{}: run: {note}", conn.label()));
        say(&note);
        return None;
    }
    let requested = str_of("profile");
    let locals: Vec<(PathBuf, Arc<Value>)> = shared.locals.lock().unwrap().iter().map(|(d, v)| (d.clone(), Arc::clone(v))).collect();
    let row = locals.iter().find(|(d, _)| *d == root).map(|(_, v)| v.as_ref());
    let spec = fleet::place::Spec { runtime, ..placed::spec(sandbox, gpu, row) };
    let local_roots: Vec<Arc<Value>> = locals.into_iter().map(|(_, v)| v).collect();
    let ask = placed::Ask { branch: str_of("branch"), base: str_of("base") };
    let prepare = |worker: &str| {
        let chosen = crate::commands::run::profile::choose_at(&shared.state, &root, sandbox, requested).map_err(fleet::code::Unprepared::Failed)?;
        Ok((move_code(shared, worker, &root, sandbox, ask.branch)?, chosen))
    };
    let decided = match &control_plane {
        ControlPlane::Other(k) => {
            let reachable = placed::reachable_workers(&machines, &routed);
            let answer = ask_control_plane(shared, k, &placed::PlaceParams::of(&spec, shared.capacity(), reachable.clone()));
            placed::by_control_plane(&ask, k, answer, &reachable, prepare)
        }
        _ => {
            let fresh = fresh_capacities(shared, &placed::reachable_workers(&machines, &routed));
            let candidates = placed::candidates(&spec, Some(shared.capacity()), &local_roots, &machines, &routed, &fresh);
            placed::decide(&ask, &spec, &candidates, prepare)
        }
    };
    match decided {
        Placed::Local => None,
        Placed::LocalWithNote(note) => {
            log(&format!("{}: run: {note}", conn.label()));
            say(&note);
            None
        }
        Placed::Here(lines) => {
            log(&format!("{}: run placed here by the control plane", conn.label()));
            for line in &lines {
                say(line);
            }
            None
        }
        Placed::Failed(why) => {
            log(&format!("{}: run: {why}", conn.label()));
            Some(Some(Response::err_with(id, "failed", why, Some(json!({ "exit": null, "instance": null })))))
        }
        Placed::Worker { name, root: remote_root, base, lines, folder, hosts, with: chosen } => {
            log(&format!("{}: run placed on {name} ({})", conn.label(), remote_root.display()));
            for line in &lines {
                say(line);
            }
            let placing = Placing { machine: &name, sandbox, root: &root, chosen: &chosen, requested: requested.is_some() };
            let (entry, notes) = match record_placement(shared, &placing, folder, &hosts) {
                Ok(recorded) => recorded,
                Err(e) => {
                    log(&format!("{}: run: cannot record its placement on {name}: {e:#}", conn.label()));
                    let why = format!("cannot place on {name}: {e:#}");
                    return Some(Some(Response::err_with(id, "failed", why, Some(json!({ "exit": null, "instance": null })))));
                }
            };
            for line in notes.iter().chain(&chosen.note) {
                say(line);
            }
            let to = placed::Forward {
                worker: &name,
                root: &remote_root,
                base: base.as_deref(),
                placement: &entry.id,
                profile: chosen.profile.as_deref(),
            };
            let params = placed::forwarded(params.clone(), &to);
            let tagged = placed::Tagged { inner: &peer, machine: &name };
            let forwarded = remote_verb_forwarded(id, "run", params, &name, shared, conn, &tagged);
            settle_placement(shared, placed::ended(&forwarded), &entry);
            Some(forwarded.response().map(|r| placed::tag_answer(r, &name)))
        }
    }
}

fn move_code(
    shared: &Shared,
    worker: &str,
    root: &Path,
    sandbox: &str,
    branch: Option<&str>,
) -> std::result::Result<fleet::code::Prepared, fleet::code::Unprepared> {
    use fleet::code::{self, LinkTransfer, Unprepared};
    use fleet::member::ControlPlane;
    let worker_root = fleet_root_on(shared, worker).map_err(Unprepared::NotMovable)?;
    let t = LinkTransfer::for_worker(&shared.socket_dir, worker);
    let mut prepared = code::prepare(&t, &worker_root, root, sandbox, branch)?;
    let control_plane = lock_control_plane(&shared.control_plane).clone();
    if let ControlPlane::Other(k) = control_plane
        && k != worker
    {
        for (folder, why) in code::mirror(&prepared.sent, &LinkTransfer::for_worker(&shared.socket_dir, &k)) {
            let note = format!("note: the control plane `{k}` has no copy of {}: {why}", folder.display());
            log(&format!("run: {note}"));
            prepared.notes.push(note);
        }
    }
    Ok(prepared)
}

struct Placing<'a> {
    machine: &'a str,
    sandbox: &'a str,
    root: &'a Path,
    chosen: &'a crate::commands::run::profile::Chosen,
    requested: bool,
}

fn record_placement(
    shared: &Shared,
    p: &Placing,
    moved: Option<fleet::placed::MovedFolder>,
    hosts: &[PathBuf],
) -> anyhow::Result<(fleet::placements::Entry, Vec<String>)> {
    use crate::commands::run::{profile, remotes};
    use fleet::placements::{self, Entry};
    let folders: Vec<&Path> = hosts.iter().map(PathBuf::as_path).collect();
    let recorded = remotes::record_at(&shared.state, &folders, crate::state::Instance::now(), &mut crate::credentials::fence::ssh_hostname)
        .context("cannot record the folders' remotes")?;
    let entry = Entry {
        id: placements::fresh_id()?,
        machine: p.machine.to_string(),
        instance: String::new(),
        sandbox: p.sandbox.to_string(),
        root: p.root.to_path_buf(),
        profile: p.chosen.profile.clone(),
        moved,
        remotes: recorded.records,
        github: recorded.fence,
        claims: Vec::new(),
        lfs: None,
        sent: None,
    };
    let path = placements::path_next_to(&shared.state);
    placements::update(&path, |all| placements::record(all, entry.clone())).with_context(|| format!("cannot write {}", path.display()))?;
    if let Some(chosen) = p.chosen.profile.as_deref().filter(|_| p.requested)
        && let Err(e) = crate::state::State::update_at(&shared.state, |s| {
            profile::remember(s, &p.chosen.project, p.sandbox, chosen);
            Ok(())
        })
    {
        log(&format!("run: cannot remember profile `{chosen}` for `{}`: {e:#}", p.sandbox));
    }
    Ok((entry, recorded.lines))
}

fn settle_placement(shared: &Shared, ended: fleet::placements::Ended, entry: &fleet::placements::Entry) {
    use fleet::placements;
    if ended == placements::Ended::Unsettled {
        log(&format!("run: placement {} on {} stays pending: the run may still be going on there", entry.id, entry.machine));
    }
    let path = placements::path_next_to(&shared.state);
    match placements::update(&path, |all| placements::settle(all, &entry.id, ended)) {
        Ok(dropped) => forget_placements(shared, &dropped, "run"),
        Err(e) => log(&format!("run: cannot settle placement {} on {} in {}: {e:#}", entry.id, entry.machine, path.display())),
    }
}

fn forget_placements(shared: &Shared, dropped: &[String], verb: &str) {
    let Some(data) = shared.state.parent() else { return };
    for id in dropped {
        if let Err(e) = crate::credentials::answers::forget_instance(data, id) {
            log(&format!("{verb}: cannot forget the kept answers of placement {id}: {e:#}"));
        }
    }
}

fn placements_fetch(params: &Value, shared: &Shared) -> std::result::Result<Value, api::ApiError> {
    use fleet::code::fetch;
    use fleet::placements;
    let instance = params
        .get("instance")
        .and_then(Value::as_str)
        .ok_or_else(|| api::ApiError::invalid(format!("`{}` needs `instance`", fetch::PLACEMENTS_FETCH)))?;
    let machine = fwd::machine_of(params)?;
    let entries = placements::load(&placements::path_next_to(&shared.state)).map_err(api::ApiError::internal)?;
    let entry = placements::find(&entries, machine.as_deref(), instance).map_err(api::ApiError::not_found)?.clone();
    let got = fetch_placement(shared, &entry)
        .map_err(|e| api::ApiError::failed(format!("cannot fetch {}/{} back: {e:#}", entry.machine, entry.instance)))?;
    serde_json::to_value(got).map_err(|e| api::ApiError::internal(e.into()))
}

fn ask_control_plane(
    shared: &Shared,
    control_plane: &str,
    ask: &fleet::placed::PlaceParams,
) -> std::result::Result<fleet::placed::PlaceAnswer, fleet::placed::Unplaced> {
    use fleet::placed::{CAPACITY_WAIT, PLACE_WAIT, Unplaced};
    let down = |why: String| Unplaced::Unreachable(why);
    let links = shared.links().ok_or_else(|| down("this daemon has no machines".into()))?;
    let duplex = links.open_member(control_plane).map_err(down)?;
    let mut link = link::handshake(control_plane, duplex, CAPACITY_WAIT, link::Over::Link).map_err(|e| down(e.to_string()))?;
    let params = serde_json::to_value(ask).map_err(|e| Unplaced::Refused(e.to_string()))?;
    let r = link.conn.call_within("fleet.place", params, PLACE_WAIT).map_err(|e| down(format!("{e:#}")))?;
    let r = r.ok_or_else(|| down(format!("no `fleet.place` answer within {}s", PLACE_WAIT.as_secs())))?;
    if let Some(e) = r.error {
        return Err(Unplaced::Refused(format!("fleet.place: {}", e.message)));
    }
    serde_json::from_value(r.result.unwrap_or(Value::Null)).map_err(|e| Unplaced::Refused(format!("bad fleet.place answer: {e}")))
}

fn fleet_root_on(shared: &Shared, worker: &str) -> std::result::Result<PathBuf, String> {
    use fleet::placed::CAPACITY_WAIT;
    let links = shared.links().ok_or("this daemon has no machines")?;
    let unknown = |why: String| format!("its fleet root for this host isn't known ({why})");
    let duplex = links.open_member(worker).map_err(unknown)?;
    let mut link = link::handshake(worker, duplex, CAPACITY_WAIT, link::Over::Link).map_err(|e| unknown(e.to_string()))?;
    let r = link.conn.call_within("roots.list", json!({}), CAPACITY_WAIT).map_err(|e| unknown(format!("{e:#}")))?;
    let r = r.ok_or_else(|| unknown("`roots.list` timed out".into()))?;
    if let Some(e) = r.error {
        return Err(unknown(format!("roots.list: {}", e.message)));
    }
    let rows: Vec<api::RootCandidate> =
        serde_json::from_value(r.result.unwrap_or(Value::Null)).map_err(|e| unknown(format!("bad roots.list answer: {e}")))?;
    fleet::placed::fleet_root(&rows).ok_or_else(|| unknown("none listed".into()))
}

fn fresh_capacities(shared: &Shared, workers: &[String]) -> BTreeMap<String, super::capacity::Capacity> {
    use fleet::placed::CAPACITY_WAIT;
    let Some(links) = shared.links() else { return BTreeMap::new() };
    std::thread::scope(|s| {
        let asks: Vec<_> = workers
            .iter()
            .map(|worker| {
                let links = &links;
                s.spawn(move || {
                    let duplex = links.open_member(worker).ok()?;
                    let mut link = link::handshake(worker, duplex, CAPACITY_WAIT, link::Over::Link).ok()?;
                    let r = link.conn.call_within("capacity.get", json!({}), CAPACITY_WAIT).ok()??;
                    let capacity = serde_json::from_value(r.result?).ok()?;
                    Some((worker.clone(), capacity))
                })
            })
            .collect();
        asks.into_iter().filter_map(|a| a.join().ok().flatten()).collect()
    })
}

struct ConnPeer<'a> {
    out: &'a Outbox,
    shared: &'a Shared,
}

impl verbs::Peer for ConnPeer<'_> {
    fn notify(&self, method: &str, params: Value) -> std::io::Result<()> {
        self.out.send(&Notification { method: method.into(), params })
    }

    fn hung_up(&self, tick: Duration) -> bool {
        hung_up(&self.out.ctl, tick)
    }

    fn draining(&self) -> bool {
        self.shared.draining.load(Ordering::SeqCst)
    }
}

pub(crate) fn hung_up(stream: &Stream, tick: Duration) -> bool {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let ms = libc::c_int::try_from(tick.as_millis()).unwrap_or(libc::c_int::MAX);
    if unsafe { libc::poll(&mut pfd, 1, ms) } <= 0 {
        return false;
    }
    let mut byte = 0u8;
    let n = unsafe { libc::recv(fd, (&raw mut byte).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
    match n {
        0 => true,
        1.. => {
            std::thread::sleep(tick);
            false
        }
        _ => {
            let e = std::io::Error::last_os_error();
            !matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted)
        }
    }
}

fn start_notifier(conn: &mut ConnState) -> std::io::Result<()> {
    if conn.notifier.is_none() {
        let out = Arc::clone(&conn.out);
        let spawned = std::thread::Builder::new().name(format!("serve-notify-{}", conn.id)).spawn(move || notifier(&out));
        conn.notifier = Some(spawned?);
    }
    Ok(())
}

fn subscribe(params: Value, conn: &mut ConnState, on: bool) -> Result<Value, api::ApiError> {
    let topics = api::topics(params)?;
    if on {
        start_notifier(conn).map_err(|e| api::ApiError::internal(e.into()))?;
    }
    conn.out.post(|p| {
        for topic in topics {
            if on {
                p.topics.insert(topic);
            } else {
                p.topics.remove(&topic);
                match topic {
                    Topic::Inbox => {
                        p.inbox = None;
                        p.shown = None;
                    }
                    Topic::Instances => {
                        p.instances = false;
                        p.watched.clear();
                        p.snapshots.clear();
                    }
                    Topic::Forwards => {
                        p.forwards = false;
                        p.forwards_status = None;
                    }
                    Topic::Opens => p.opens.clear(),
                    Topic::Roots => p.roots = false,
                    Topic::Access => p.access = false,
                    Topic::Web => {
                        p.web = None;
                        p.web_pairing = false;
                        p.web_devices = false;
                    }
                }
            }
        }
        false
    });
    Ok(json!({ "ok": true }))
}

fn watch_root(params: Value, shared: &Shared, conn: &ConnState) -> Result<Value, api::ApiError> {
    let machines = api::watch_machines(&params)?;
    let dir = api::watch_dir(params, true)?;
    let except = match &conn.table {
        Table::Peer(peer) if machines => {
            if !shared.is_control_plane() {
                return Err(api::ApiError::denied("only the fleet's control plane serves a federated watch to a link peer"));
            }
            Some(peer.name.clone())
        }
        _ => None,
    };
    let mut subscribed = false;
    conn.out.post(|p| {
        subscribed = p.topics.contains(&Topic::Instances);
        false
    });
    if !subscribed {
        return Err(api::ApiError::invalid(
            "subscribe to `instances` before `instances.watch`: snapshots are notifications",
        ));
    }
    let cached = shared.snapshots.cached(&dir);
    let first = match &cached {
        Some(params) => Some(Arc::clone(params)),
        None => {
            let view = match (shared.installed)() {
                true => crate::snapshot::RuntimeView::disk(),
                false => {
                    let state = crate::state::State::load_at(&shared.state).unwrap_or_default();
                    let default = crate::runtime::default_runtime();
                    let in_use = crate::snapshot::runtimes_in_use(default, &state);
                    crate::snapshot::RuntimeView::unasked(&in_use, |rt| rt != default && crate::runtime::installed::installed_on(rt))
                }
            };
            snapshots::params(&dir, &(shared.join)(&dir, &view))
        }
    };
    let mut locals = shared.locals.lock().unwrap();
    if cached.is_none()
        && let Some(first) = &first
    {
        locals.insert(dir.clone(), Arc::clone(first));
    }
    conn.out.post(|p| {
        let switched = p.watched.insert(dir.clone(), machines).is_some_and(|was| was != machines);
        match first {
            Some(first) if switched || !p.snapshots.contains_key(&dir) => {
                let first = if machines {
                    let merged = snapshots::merge(&first, &shared.remotes(), except.as_deref(), &shared.exposed_workers(None), &shared.agent_granted());
                    Arc::new(merged)
                } else {
                    first
                };
                p.snapshots.insert(dir, first);
                true
            }
            _ => false,
        }
    });
    drop(locals);
    if cached.is_none()
        && let Some(poll) = shared.bridges.get()
    {
        poll.refresh();
    }
    if machines && let Some(links) = shared.links() {
        links.wake();
    }
    Ok(json!({ "ok": true }))
}

fn unwatch_root(params: Value, conn: &ConnState) -> Result<Value, api::ApiError> {
    let dir = api::watch_dir(params, false)?;
    conn.out.post(|p| {
        p.watched.remove(&dir);
        p.snapshots.remove(&dir);
        false
    });
    Ok(json!({ "ok": true }))
}

fn hello(id: Option<u64>, params: Value, shared: &Shared, conn: &mut ConnState) -> Response {
    let params: HelloParams = match serde_json::from_value(params) {
        Ok(p) => p,
        Err(e) => return Response::err(id, "invalid", format!("bad hello params: {e}")),
    };
    conn.client.clone_from(&params.client);
    conn.audit = api::audit_client(&params.client);
    let client = Version { semver: params.version, build: params.build };
    let local = matches!(conn.table, Table::Full);
    let forced = params.force && local && conn.own_user;
    if params.force && !forced {
        log(&format!("{}: refused a forced handoff (not a local client of this user)", conn.label()));
    }
    let handoff = local && (forced || client.is_newer_than(&shared.version));
    if handoff {
        log(&format!(
            "client `{}` has version {} build {}: handing off{}",
            params.client,
            client.semver,
            client.build,
            if forced { " (forced)" } else { "" }
        ));
        shared.begin_stop(Exit::Handoff);
    }
    let result = HelloResult {
        version: shared.version.semver.clone(),
        build: shared.version.build,
        protocol: proto::PROTOCOL,
        handoff,
    };
    Response::ok(id, serde_json::to_value(result).unwrap_or(Value::Null))
}

pub(super) fn log(msg: &str) {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    eprintln!("[{secs}] devsandbox serve: {msg}");
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::serve::client::{self, Hello};

    pub(crate) fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dsv-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn not_the_authority_is_said_once_per_root() {
        use machines::changes::ConfigSigned;
        let mut told = BTreeSet::new();
        let other = |root: &str| ConfigSigned::NotAuthority { root: root.into(), authority: "lap".into() };
        assert_eq!(config_notes(&other("a"), "/r/a", &mut told), other("a").notes());
        assert_eq!(config_notes(&other("a"), "/r/a", &mut told), Vec::<String>::new());
        assert_eq!(config_notes(&other("b"), "/r/b", &mut told).len(), 1, "another root");
        assert_eq!(config_notes(&other("a"), "a", &mut told).len(), 1, "a machine's root, by name");
        assert_eq!(config_notes(&other("a"), "a", &mut told), Vec::<String>::new());
        let signed = ConfigSigned::Signed { root: "a".into(), version: 1, unpushed: vec![] };
        let failed = ConfigSigned::Failed { root: "a".into(), error: "x".into() };
        for _ in 0..2 {
            assert_eq!(config_notes(&signed, "/r/a", &mut told), signed.notes());
            assert_eq!(config_notes(&failed, "/r/a", &mut told), failed.notes());
        }
    }

    #[test]
    fn only_a_local_run_brings_folders() {
        let p = lent::Peer { name: "lap".into(), fleet_root: None, env: None, agent: None, key: None, introduced_by: None };
        let peer = Table::Peer(Arc::new(p));
        assert!(brings_folders("run", &Table::Full));
        for method in ["start", "rebuild", "stop", "rm", "services.rebuild"] {
            assert!(!brings_folders(method, &Table::Full), "{method}");
        }
        assert!(!brings_folders("run", &peer));
    }

    #[test]
    fn host_terminals_are_given_by_this_users_command_line_and_no_other_connection() {
        use api::HostCaller;
        let peer = Table::Peer(Arc::new(lent::Peer { name: "lap".into(), fleet_root: None, env: None, agent: None, key: None, introduced_by: None }));
        for (table, own_user, client, caller) in [
            (&Table::Full, true, "cli", HostCaller::CommandLine),
            (&Table::Full, true, "tui", HostCaller::Dashboard),
            (&Table::Full, true, "web", HostCaller::Other),
            (&Table::Full, true, "api:mine", HostCaller::Other),
            (&Table::Full, true, "", HostCaller::Other),
            (&Table::Full, false, "cli", HostCaller::Other),
            (&peer, true, "cli", HostCaller::Machine { name: "lap", allowed: false }),
        ] {
            assert_eq!(host_caller(table, own_user, client, None), caller, "`{client}`, own user {own_user}");
        }
    }

    #[test]
    fn only_this_users_command_line_and_dashboard_here_run_on_the_host() {
        let p = lent::Peer { name: "lap".into(), fleet_root: None, env: None, agent: None, key: None, introduced_by: None };
        let peer = Table::Peer(Arc::new(p));
        for client in ["cli", "tui"] {
            assert!(own_command_line(&Table::Full, true, client));
            assert!(!own_command_line(&Table::Full, false, client), "another user's `{client}`");
            assert!(!own_command_line(&peer, true, client), "a machine's `{client}`");
        }
        for client in ["", "web", "api", "npm:app", "fleet-link", "CLI"] {
            assert!(!own_command_line(&Table::Full, true, client), "`{client}`");
        }
    }

    #[test]
    fn config_stamps_move_on_edit_create_and_rename() {
        let root = scratch("cfg-stamps");
        std::fs::create_dir_all(&root).unwrap();
        let roots = [root.clone()];
        let at = || config_stamps(roots.iter());
        let empty = at();
        assert_eq!(empty[&root].len(), 4, "three names plus the legacy one");
        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.a]\n").unwrap();
        let created = at();
        assert_ne!(created, empty);
        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.a]\ninbox = true\n").unwrap();
        let edited = at();
        assert_ne!(edited, created, "the length moved");
        std::fs::rename(root.join("devsandboxes.toml"), root.join("devsandboxes.yaml")).unwrap();
        assert_ne!(at(), edited);
        assert_eq!(at(), at(), "no change, no difference");
        let _ = std::fs::remove_dir_all(&root);
    }

    pub(crate) fn opts(build: u64, idle_ms: u64) -> Options {
        Options {
            version: Version { semver: "0.6.0".into(), build },
            keep_alive: false,
            remotes: Some(std::env::temp_dir().join(format!("dsv-remotes-{}", std::process::id())).join("remotes.json")),
            idle_timeout: Duration::from_millis(idle_ms),
            host: false,
            inbox: Some(std::env::temp_dir().join(format!("dsv-inbox-{}", std::process::id())).join("inbox.json")),
            verbs: Some(verbs::Runner {
                program: vec!["false".into()],
                spool: std::env::temp_dir().join(format!("dsv-verbs-{}", std::process::id())),
                state: std::env::temp_dir().join(format!("dsv-verbs-{}", std::process::id())).join("state.toml"),
            }),
            state: Some(std::env::temp_dir().join(format!("dsv-state-{}", std::process::id())).join("state.toml")),
            join: Some(fake_join()),
            home: Some(std::env::temp_dir().join(format!("dsv-home-{}", std::process::id()))),
            machines: Some(std::env::temp_dir().join(format!("dsv-machines-{}", std::process::id())).join("machines.toml")),
            probe: Some(Arc::new(|e: &machines::Entry| {
                anyhow::bail!("a test daemon has no add-time dial (machine {}): set Options.probe", e.name)
            })),
            link_transport: Some(crate::serve::fleet::transport::Transport::new(|target, _| {
                anyhow::bail!("a test daemon has no transport (to {target}): set Options.link_transport")
            })),
            machine_timing: service::Timing {
                backoff: Duration::from_millis(50),
                backoff_cap: Duration::from_millis(200),
                call: Duration::from_secs(15),
                handshake: Duration::from_secs(5),
                tick: Duration::from_millis(20),
            },
            helper: None,
            member: Some(std::env::temp_dir().join(format!("dsv-member-{}", std::process::id())).join("member.toml")),
            update_steps: Some(Arc::new(crate::serve::fleet::update::tests::Fake::default())),
            peer_env: None,
            local_capacity: Some(Arc::new(crate::serve::capacity::Capacity::default)),
            runtime_installed: Some(Arc::new(|| true)),
            host_agent: Some(Arc::new(|| None)),
            agent_probe: Duration::from_millis(200),
            pty_exec: None,
            open_here: Some(Arc::new(|_| {})),
            pin_builds: false,
            packages: Some(std::env::temp_dir().join(format!("dsv-packages-{}", std::process::id()))),
            lame_duck_max: LAME_DUCK_MAX,
            settle_timeout: SETTLE_TIMEOUT,
            watch: Duration::from_millis(50),
            report_debounce: fleet::reports::DEBOUNCE,
            host_seam: None,
            broker: None,
            web: Default::default(),
            web_spawn: Some(Arc::new(|_, _, _| Err(std::io::Error::other("a test daemon runs no web server: set Options.web_spawn")))),
            web_sidecar: Some(crate::serve::web::Sidecar { built: false, logged_in: Arc::new(|| false) }),
            web_timing: crate::serve::web::Timing { tick: Duration::from_millis(10), grace: Duration::from_millis(300), ..Default::default() },
            web_inherited_auth_key: None,
            daemon_config: Some(std::env::temp_dir().join(format!("dsv-daemon-config-{}", std::process::id())).join("daemon.config.toml")),
        }
    }

    pub(crate) fn fake_join() -> Join {
        Arc::new(|_, view| api::InstancesList {
            snapshot: {
                let mut s = crate::serve::snapshots::tests::snapshot(Vec::new(), view.depth == crate::snapshot::Depth::Full);
                s.depth = view.depth;
                s
            },
            thread_children: Default::default(),
        })
    }

    pub(crate) fn spawn_daemon(dir: &Path, opts: Options) -> std::thread::JoinHandle<Result<Exit>> {
        let dir = dir.to_owned();
        std::thread::spawn(move || run(&dir, &opts))
    }

    pub(crate) fn v(build: u64) -> Version {
        Version { semver: "0.6.0".into(), build }
    }

    pub(crate) fn hello_at(dir: &Path, version: &Version) -> (Stream, Hello) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(stream) = endpoint::connect(dir) {
                let mut stream = stream;
                let hello = client::hello(&mut stream, version, "test").unwrap();
                return (stream, hello);
            }
            assert!(Instant::now() < deadline, "daemon never listened");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn concurrent_starts_have_one_winner_and_all_clients_reach_it() {
        let dir = scratch("race");
        let daemons: Vec<_> = (0..8).map(|_| spawn_daemon(&dir, opts(1, 300))).collect();
        let clients: Vec<_> = (0..8)
            .map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || hello_at(&dir, &v(1)).1)
            })
            .collect();
        for c in clients {
            match c.join().unwrap() {
                Hello::Ready(result) => assert_eq!(result.build, 1),
                other => panic!("{other:?}"),
            }
        }
        let mut exits: Vec<_> = daemons.into_iter().map(|d| d.join().unwrap().unwrap()).collect();
        exits.sort_by_key(|e| *e != Exit::Idle);
        assert_eq!(exits[0], Exit::Idle);
        assert!(exits[1..].iter().all(|e| *e == Exit::AlreadyRunning), "{exits:?}");
        assert!(!endpoint::socket_path(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn newer_hello_hands_off_drains_and_exits() {
        let dir = scratch("handoff");
        let daemon = spawn_daemon(&dir, opts(1, 60_000));

        let (mut idle_client, equal) = hello_at(&dir, &v(1));
        assert!(matches!(equal, Hello::Ready(_)), "{equal:?}");
        let (_older_conn, older) = hello_at(&dir, &Version { semver: "0.5.9".into(), build: 9 });
        assert!(matches!(older, Hello::Ready(_)), "{older:?}");

        let started = Instant::now();
        let (_newer_conn, newer) = hello_at(&dir, &v(2));
        assert!(matches!(newer, Hello::Handoff), "{newer:?}");
        assert!(endpoint::connect(&dir).is_err(), "nothing answers once the handoff reply is out");
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Handoff);
        assert!(started.elapsed() < DRAIN_TIMEOUT, "idle connections are closed, not waited out");
        let mut buf = [0u8; 1];
        assert_eq!(idle_client.read(&mut buf).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    pub(crate) fn hosting(bridges: Vec<(String, crate::devsbd::bridge::Bridge)>) -> Option<HostSeam> {
        let on_default = |(name, b): (String, _)| (crate::runtime::ContainerRef::new(crate::runtime::default_runtime(), name), b);
        let bridges = bridges.into_iter().map(on_default).collect();
        Some(Arc::new(Mutex::new(Some(Host::holding(Bridges::holding(bridges, None))))))
    }

    fn settle(what: &str, cond: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_lame_duck_keeps_the_bridge_carrying_a_broker_stream_and_exits_after_it() {
        use crate::devsbd::bridge::tests::{open_proxied, proxied_bridge};
        let dir = scratch("lame-bridge");
        let (busy, busy_end) = proxied_bridge();
        let (idle, idle_end) = proxied_bridge();
        let mut stream = open_proxied(&busy_end, 1);
        stream.write_all(b"first ").unwrap();
        settle("the proxied stream never counted", || busy.open_streams() == 1);
        let old = spawn_daemon(&dir, Options { host_seam: hosting(vec![("busy".into(), busy), ("idle".into(), idle)]), ..opts(1, 60_000) });
        let (_newer, newer) = hello_at(&dir, &v(2));
        assert!(matches!(newer, Hello::Handoff), "{newer:?}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while busy_end.caps.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("no Caps(0) at the drain") != 0 {}
        idle_end.ended.recv_timeout(Duration::from_secs(10)).expect("the bridge with no open stream is dropped");

        let successor = spawn_daemon(&dir, opts(2, 300));
        let (conn, hello) = hello_at(&dir, &v(2));
        assert!(matches!(&hello, Hello::Ready(r) if r.build == 2), "{hello:?}");
        assert!(!old.is_finished(), "the lame duck waits for the broker stream");
        stream.write_all(b"still").unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).unwrap();
        assert_eq!(reply, b"FIRST STILL");
        assert_eq!(old.join().unwrap().unwrap(), Exit::Handoff);
        busy_end.ended.recv_timeout(Duration::from_secs(5)).expect("dropped once the lame duck exits");
        drop(conn);
        assert_eq!(successor.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_state_writing_control_op_keeps_the_start_lock_until_its_reply_is_out() {
        use crate::devsbd::bridge::tests::{controlled_bridge, send_control};
        use crate::devsbd::control::{Op, Request, Response, Status};
        let dir = scratch("lame-control");
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let control: crate::devsbd::bridge::ControlHandler = Arc::new(move |_: &str, _: &Request| {
            let _ = released.lock().unwrap().recv_timeout(Duration::from_secs(10));
            Response::new(Status::Ok, "ensured")
        });
        let (bridge, end) = controlled_bridge(control);
        let mut ensure = send_control(&end, 1, &Request { key: Some("pr-1".into()), ..Request::new(Op::Ensure) });
        settle("the ensure never counted", || bridge.writing() == 1);
        let old = spawn_daemon(&dir, Options { host_seam: hosting(vec![("c".into(), bridge)]), ..opts(1, 60_000) });
        let (_newer, newer) = hello_at(&dir, &v(2));
        assert!(matches!(newer, Hello::Handoff), "{newer:?}");
        std::thread::sleep(Duration::from_millis(300));
        let locked = || File::open(endpoint::lock_path(&dir)).unwrap().try_lock().is_err();
        assert!(locked(), "the start lock is held while the ensure runs");
        release.send(()).unwrap();
        let mut reply = Vec::new();
        ensure.read_to_end(&mut reply).unwrap();
        assert_eq!(reply, b"status ok\nbody ensured\n");
        assert_eq!(old.join().unwrap().unwrap(), Exit::Handoff);
        assert!(!locked());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lame_duck_cuts_its_streams_at_its_bound() {
        use crate::devsbd::bridge::tests::{open_proxied, proxied_bridge};
        let dir = scratch("lame-bound");
        let max = Duration::from_millis(300);
        let (busy, busy_end) = proxied_bridge();
        let _stream = open_proxied(&busy_end, 1);
        settle("the proxied stream never counted", || busy.open_streams() == 1);
        let old = spawn_daemon(&dir, Options { host_seam: hosting(vec![("busy".into(), busy)]), lame_duck_max: max, ..opts(1, 60_000) });
        drop(hello_at(&dir, &v(1)));
        let started = Instant::now();
        let (_newer_conn, newer) = hello_at(&dir, &v(2));
        assert!(matches!(newer, Hello::Handoff), "{newer:?}");
        assert_eq!(old.join().unwrap().unwrap(), Exit::Handoff);
        assert!(started.elapsed() >= max, "lingered for the bound");
        busy_end.ended.recv_timeout(Duration::from_secs(5)).expect("its stream cut at the bound");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_control_op_outlasting_the_settle_exits_at_once_and_keeps_the_start_lock() {
        use crate::devsbd::bridge::tests::{controlled_bridge, open_proxied, proxied_bridge, send_control};
        use crate::devsbd::control::{Op, Request, Response, Status};
        let dir = scratch("lame-forget");
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let control: crate::devsbd::bridge::ControlHandler = Arc::new(move |_: &str, _: &Request| {
            let _ = released.lock().unwrap().recv_timeout(Duration::from_secs(30));
            Response::new(Status::Ok, "late")
        });
        let (writer, end) = controlled_bridge(control);
        let _ensure = send_control(&end, 1, &Request { key: Some("pr-1".into()), ..Request::new(Op::Ensure) });
        settle("the ensure never counted", || writer.writing() == 1);
        let (busy, busy_end) = proxied_bridge();
        let _stream = open_proxied(&busy_end, 1);
        settle("the proxied stream never counted", || busy.open_streams() == 1);
        let settle_timeout = Duration::from_millis(200);
        let host_seam = hosting(vec![("c".into(), writer), ("busy".into(), busy)]);
        let old = spawn_daemon(&dir, Options { host_seam, settle_timeout, ..opts(1, 60_000) });
        let (_newer, newer) = hello_at(&dir, &v(2));
        assert!(matches!(newer, Hello::Handoff), "{newer:?}");
        let started = Instant::now();
        assert_eq!(old.join().unwrap().unwrap(), Exit::Handoff);
        assert!(started.elapsed() < Duration::from_secs(3), "no lame duck for the open broker stream");
        busy_end.ended.recv_timeout(Duration::from_secs(5)).expect("its stream is cut");
        assert!(File::open(endpoint::lock_path(&dir)).unwrap().try_lock().is_err(), "the start lock stays with the process");
        release.send(()).unwrap();
    }

    #[test]
    fn a_forced_hello_hands_off_to_an_older_binary() {
        let dir = scratch("forced");
        let daemon = spawn_daemon(&dir, opts(5, 60_000));
        drop(hello_at(&dir, &v(5)));
        let mut stream = endpoint::connect(&dir).unwrap();
        let older = Version { semver: "0.5.0".into(), build: 1 };
        let answer = client::hello_with(&mut stream, &older, "fleet-update", true).unwrap();
        assert!(matches!(answer, Hello::Handoff), "{answer:?}");
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Handoff);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_methods_and_garbage_get_errors_with_ids() {
        let dir = scratch("unknown");
        let daemon = spawn_daemon(&dir, opts(1, 200));
        let (stream, _) = hello_at(&dir, &v(1));
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let mut ask = |line: &str| {
            writer.write_all(format!("{line}\n").as_bytes()).unwrap();
            let mut out = String::new();
            reader.read_line(&mut out).unwrap();
            serde_json::from_str::<Value>(&out).unwrap()
        };
        let r = ask(r#"{"id":7,"method":"inbox.poll.vote"}"#);
        assert_eq!(r["id"], 7);
        assert_eq!(r["error"]["code"], "unknown-method");
        let r = ask("not json");
        assert_eq!(r["error"]["code"], "invalid");
        let r = ask(r#"{"id":8,"method":"hello","params":{"nope":1}}"#);
        assert_eq!((r["id"].as_u64(), r["error"]["code"].as_str()), (Some(8), Some("invalid")));
        drop(ask);
        drop(writer);
        drop(reader);
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn connect(dir: &Path) -> client::Conn {
        client::connect_with(dir, "test", &v(1), client::START_TIMEOUT, &|_, _| Ok(())).unwrap()
    }

    fn note(path: &Path, msg: &str) {
        use crate::devsbd::notify::{Level, Record};
        let record = Record { level: Level::Info, key: None, link: None, msg: msg.into(), at: 1 };
        crate::inbox::store::update_at(path, |i| i.push("w-id".into(), "w".into(), record, true)).unwrap();
    }

    fn drain_notes(conn: &mut client::Conn, wait: Duration) {
        while conn.next_notification(wait).unwrap().is_some() {}
    }

    #[test]
    fn subscribers_hear_inbox_changes_between_responses() {
        let dir = scratch("notify");
        let store = scratch("notify-store").join("inbox.json");
        let daemon = spawn_daemon(&dir, Options { inbox: Some(store.clone()), ..opts(1, 200) });
        let mut conn = connect(&dir);
        assert_eq!(conn.daemon.protocol, proto::PROTOCOL);

        let r = conn.call("subscribe", json!({"topics": ["nope"]})).unwrap();
        assert_eq!(r.error.unwrap().code, "invalid");
        let r = conn.call("subscribe", json!({"topics": ["inbox"]})).unwrap();
        assert_eq!(r.result, Some(json!({"ok": true})));
        drain_notes(&mut conn, Duration::from_millis(200));

        note(&store, "one");
        let n = conn.next_notification(Duration::from_secs(3)).unwrap().expect("no inbox.changed");
        assert_eq!(n.method, "inbox.changed");
        assert!(n.params["generation"].as_u64().unwrap() >= 1, "{n:?}");

        drain_notes(&mut conn, Duration::from_millis(100));
        note(&store, "two");
        std::thread::sleep(Duration::from_millis(300));
        let r = conn.call("inbox.threads.list", json!({"view": "all"})).unwrap();
        assert_eq!(r.result.unwrap().as_array().unwrap().len(), 2);
        let n = conn.next_notification(Duration::ZERO).unwrap().expect("not set aside by call");
        assert_eq!(n.method, "inbox.changed");

        let r = conn.call("inbox.thread.get", json!({"thread": 999})).unwrap();
        assert_eq!(r.error.unwrap().code, "not-found");

        let r = conn.call("unsubscribe", json!({"topics": ["inbox"]})).unwrap();
        assert!(r.error.is_none());
        drain_notes(&mut conn, Duration::ZERO);
        note(&store, "three");
        assert!(conn.next_notification(Duration::from_millis(300)).unwrap().is_none());

        drop(conn);
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(store.parent().unwrap());
    }

    #[test]
    fn subscribers_hear_state_changes() {
        let dir = scratch("state-watch");
        let state = scratch("state-watch-file").join("state.toml");
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        let daemon = spawn_daemon(&dir, Options { state: Some(state.clone()), ..opts(1, 200) });
        let mut conn = connect(&dir);
        let r = conn.call("subscribe", json!({"topics": ["instances"]})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        assert!(conn.next_notification(Duration::from_millis(300)).unwrap().is_none(), "nothing moved yet");

        std::fs::write(&state, "[instance.a]\n").unwrap();
        wait_for(&mut conn, "instances.changed");
        std::fs::write(&state, "[instance.a]\n[instance.b]\n").unwrap();
        wait_for(&mut conn, "instances.changed");

        drop(conn);
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(state.parent().unwrap());
    }

    #[test]
    fn subscribers_hear_roots_changes() {
        let dir = scratch("roots-watch");
        let data = scratch("roots-watch-data");
        let root = data.join("cfg");
        std::fs::create_dir_all(&root).unwrap();
        let state = data.join("state.toml");
        let instance = |name: &str| {
            format!(
                "[instance.{name}]\ninstance_id = \"id-{name}\"\nsandbox = \"web\"\ncontainer = \"devsandbox-{name}\"\n\
                 folder = \"/w\"\nworkspace = \"/w\"\ncreated_unix = 1\nconfig_dir = {:?}\n",
                root.to_str().unwrap()
            )
        };
        let daemon = spawn_daemon(&dir, Options { state: Some(state.clone()), ..opts(1, 200) });
        let mut conn = connect(&dir);
        let r = conn.call("subscribe", json!({"topics": ["roots"]})).unwrap();
        assert!(r.error.is_none(), "{r:?}");

        let put = |toml: String| {
            std::fs::write(state.with_extension("tmp"), toml).unwrap();
            std::fs::rename(state.with_extension("tmp"), &state).unwrap();
        };
        put(instance("a"));
        wait_for(&mut conn, "roots.changed");
        put(format!("{}{}", instance("a"), instance("b")));
        assert!(conn.next_notification(Duration::from_millis(300)).unwrap().is_none(), "same roots");
        put(String::new());
        wait_for(&mut conn, "roots.changed");

        drop(conn);
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&data);
    }

    fn wait_for(conn: &mut client::Conn, method: &str) -> Notification {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let n = conn.next_notification(left).unwrap().unwrap_or_else(|| panic!("no {method}"));
            if n.method == method {
                return n;
            }
        }
    }

    #[test]
    fn two_dashboards_hear_one_write() {
        let dir = scratch("two");
        let store = scratch("two-store").join("inbox.json");
        let daemon = spawn_daemon(&dir, Options { inbox: Some(store.clone()), ..opts(1, 200) });
        let (mut a, mut b) = (connect(&dir), connect(&dir));
        for conn in [&mut a, &mut b] {
            conn.call("subscribe", json!({"topics": ["inbox"]})).unwrap();
        }
        note(&store, "one");
        let id = ops::load(&store).unwrap().threads[0].id;
        drain_notes(&mut a, Duration::from_millis(300));
        drain_notes(&mut b, Duration::ZERO);
        let r = a.call("inbox.thread.markRead", json!({ "thread": id })).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        wait_for(&mut a, "inbox.changed");
        wait_for(&mut b, "inbox.changed");
        drop((a, b));
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(store.parent().unwrap());
    }

    #[test]
    fn shown_lines_reach_inbox_subscribers_latest_first() {
        use std::os::unix::net::UnixStream;
        let shared = Arc::new(Shared::new(v(1), scratch("shown-store").join("inbox.json"), scratch("shown-store").join("state.toml"), fake_join()));
        let mut clients = Vec::new();
        for (id, topics) in [(1, json!(["inbox"])), (2, json!(["inbox"])), (3, json!(["instances"]))] {
            let (server, client) = UnixStream::pair().unwrap();
            shared.spawn_conn(id, server);
            let mut reader = BufReader::new(client.try_clone().unwrap());
            let mut writer = client;
            writeln!(writer, "{}", json!({"id": 1, "method": "subscribe", "params": {"topics": topics}})).unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["result"], json!({"ok": true}));
            reader.get_ref().set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            clients.push((reader, writer));
        }
        shared.publish_shown("disp", "disp: first".into());
        shared.publish_shown("disp", "disp: second".into());
        for (reader, _) in &mut clients[..2] {
            let last = loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let n: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(n["method"], "inbox.shown", "{n}");
                assert_eq!(n["params"]["instance"], "disp");
                if n["params"]["line"] == "disp: second" {
                    break n;
                }
                assert_eq!(n["params"]["line"], "disp: first");
            };
            assert!(last.get("id").is_none());
        }
        let (reader, _) = &mut clients[2];
        reader.get_ref().set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut line = String::new();
        assert!(reader.read_line(&mut line).is_err() || line.is_empty(), "{line}");
    }

    fn subscribed(shared: &Arc<Shared>, id: u64, topics: Value) -> BufReader<std::os::unix::net::UnixStream> {
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        shared.spawn_conn(id, server);
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let mut writer = client;
        writeln!(writer, "{}", json!({"id": 1, "method": "subscribe", "params": {"topics": topics}})).unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["result"], json!({"ok": true}));
        reader.get_ref().set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        reader
    }

    fn ask(reader: &mut BufReader<std::os::unix::net::UnixStream>, method: &str, params: Value) -> (Value, Vec<Value>) {
        writeln!(reader.get_ref(), "{}", json!({"id": 9, "method": method, "params": params})).unwrap();
        let mut notes = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("id").is_some() {
                return (msg, notes);
            }
            notes.push(msg);
        }
    }

    fn next_snapshot(reader: &mut BufReader<std::os::unix::net::UnixStream>, notes: &mut Vec<Value>, wait: Duration) -> Option<Value> {
        if let Some(i) = notes.iter().position(|n| n["method"] == "instances.snapshot") {
            return Some(notes.remove(i)["params"].clone());
        }
        reader.get_ref().set_read_timeout(Some(wait)).unwrap();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() || line.is_empty() {
                return None;
            }
            let n: Value = serde_json::from_str(&line).unwrap();
            if n["method"] == "instances.snapshot" {
                return Some(n["params"].clone());
            }
        }
    }

    fn bare_shared(tag: &str) -> Arc<Shared> {
        let store = scratch(tag);
        Arc::new(Shared::new(v(1), store.join("inbox.json"), store.join("state.toml"), fake_join()))
    }

    #[test]
    fn a_drain_ends_a_wake_whatever_its_probe_says() {
        let shared = bare_shared("wake-drain");
        let never = |_: Duration| false;
        let left = Cell::new(false);
        let peer = WakePeer { hung_up: &never, shared: &shared, left: &left };
        assert!(!verbs::Peer::hung_up(&peer, Duration::ZERO), "no drain, no hang-up");
        let target = endpoint_open::Target {
            instance: "web".into(),
            container: crate::runtime::ContainerRef::new(crate::runtime::default_runtime(), "devsandbox-web"),
            endpoint: crate::endpoints::Endpoint {
                name: "echo".into(),
                via: crate::endpoints::Via::Socket("/run/echo.sock".into()),
                caller: crate::endpoints::CallerLine::Line,
            },
            workspace: "/w".into(),
            user: None,
            env: Vec::new(),
            root: None,
            start: true,
        };
        let request = target.request(crate::endpoints::Caller::User);
        let client = helper::HelperClient::new(crate::serve::helper::tests::Fake::default(), crate::serve::helper::tests::log);
        let wakes = Wakes { id: None, label: "fleet p", opening: "fleet: endpoint echo of web for p", hung_up: &never };
        let mut wake = OpenWake { target: &target, request: &request, client: &client, shared: &shared, wakes: &wakes, left: Cell::new(false) };
        assert!(!endpoint_open::Wake::gone(&mut wake));

        shared.draining.store(true, Ordering::SeqCst);
        assert!(verbs::Peer::hung_up(&peer, Duration::ZERO), "a fleet stream isn't the drain's: the drain itself ends the wait");
        assert!(!left.get(), "not taken for the opener leaving");
        assert!(endpoint_open::Wake::gone(&mut wake));
    }

    #[test]
    fn a_dropped_placements_kept_answers_are_forgotten_with_it() {
        use crate::credentials::answers;
        use fleet::placements::{self, Ended, Entry};
        let store = scratch("placement-answers");
        let s = Shared::new(v(1), store.join("inbox.json"), store.join("state.toml"), fake_join());
        let entry = |id: &str| Entry {
            id: id.into(),
            machine: "box".into(),
            instance: String::new(),
            sandbox: "web".into(),
            root: store.join("cfg"),
            profile: None,
            moved: None,
            remotes: Default::default(),
            github: Vec::new(),
            claims: Vec::new(),
            lfs: None,
            sent: None,
        };
        let (failed, kept) = (entry("P-000000000001"), entry("P-000000000002"));
        placements::update(&placements::path_next_to(&s.state), |all| {
            placements::record(all, failed.clone());
            placements::record(all, kept.clone());
        })
        .unwrap();
        let remembered = |n: u8, instance_id: &str| answers::Remembered {
            id: format!("R-00000000000{n}"),
            instance_id: instance_id.into(),
            instance: format!("box/{instance_id}"),
            credential: "gh".into(),
            scope: "pr.write".into(),
            repo: None,
            presence: None,
            answer: answers::Kind::Instance,
            at: "2026-01-01T00:00:00Z".into(),
        };
        answers::update(&answers::path(&store), |a| {
            answers::record(a, remembered(1, &failed.id));
            answers::record(a, remembered(2, &kept.id));
        })
        .unwrap();
        settle_placement(&s, Ended::NoInstance, &failed);
        let left: Vec<String> = answers::load(&answers::path(&store)).unwrap().answers.into_iter().map(|a| a.instance_id).collect();
        assert_eq!(left, [kept.id.as_str()], "the failed run's entry dropped, its answers with it");
        settle_placement(&s, Ended::Unsettled, &kept);
        assert_eq!(answers::load(&answers::path(&store)).unwrap().answers.len(), 1, "a pending entry keeps its answers");
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn a_peer_cant_build_a_non_copy_named_like_a_signed_config() {
        use crate::serve::fleet::identity::{Signer, SigningKey};
        use crate::serve::fleet::{membership, mesh};
        let store = scratch("peer-named-root");
        let own = store.join("home/.devsandboxes");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(own.join("devsandboxes.toml"), "[sandbox.a]\n").unwrap();
        let b = mesh::collect(&own).unwrap();
        mesh::install(&store, ".devsandboxes", &b.tar().unwrap(), &b.hash()).unwrap();
        let key = SigningKey::from_seed([1; 32]);
        let mut log = membership::Log::default();
        log.append(membership::Op::genesis_with_id([1; 16], "lap", key.public_key(), "lap"), "lap", &key).unwrap();
        log.append(membership::Op::Config { root: ".devsandboxes".into(), version: 1, hash: b.hash() }, "lap", &key).unwrap();
        let member = store.join("member.toml");
        let text = membership::serialize(&membership::Stored { log, introductions: vec![] }).unwrap();
        std::fs::write(membership::path(&member), text).unwrap();
        let mut s = Shared::new(v(1), store.join("inbox.json"), store.join("state.toml"), fake_join());
        s.member = Some(member);

        let peer = lent::Peer {
            name: "lap".into(),
            fleet_root: Some(store.join("fleet/lap")),
            env: None,
            agent: None,
            key: None,
            introduced_by: None,
        };
        let params = json!({"root": own.display().to_string()});
        let why = check_mesh_copy(&params, &s, Some(&peer)).unwrap_err();
        assert!(why.contains("has the name of the signed config `.devsandboxes` but isn't its copy here"), "{why}");
        check_mesh_copy(&params, &s, None).unwrap();
        let copy = json!({"root": mesh::tree_path(&store, ".devsandboxes").display().to_string()});
        check_mesh_copy(&copy, &s, Some(&peer)).unwrap();
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn a_driver_lists_no_signed_copies_and_reports_no_runtime() {
        use crate::serve::fleet::mesh;
        let store = scratch("driver-roots");
        let src = store.join("src/cfg");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("devsandboxes.toml"), "[sandbox.a]\n").unwrap();
        let b = mesh::collect(&src).unwrap();
        mesh::install(&store, "cfg", &b.tar().unwrap(), &b.hash()).unwrap();
        let copy = std::fs::canonicalize(mesh::tree_path(&store, "cfg")).unwrap();
        let installed = Arc::new(AtomicBool::new(false));
        let mut s = Shared::new(v(1), store.join("inbox.json"), store.join("state.toml"), fake_join());
        s.member = Some(store.join("member.toml"));
        let flag = Arc::clone(&installed);
        s.installed = Arc::new(move || flag.load(Ordering::SeqCst));
        let flag = Arc::clone(&installed);
        s.host_capacity = Arc::new(super::super::capacity::HostCapacity::new(
            Arc::new(|| anyhow::bail!("no info in a test")),
            Arc::new(|| anyhow::bail!("no info in a test")),
            only_default(&(Arc::new(move || flag.load(Ordering::SeqCst)) as super::super::capacity::InstalledFn)),
        ));
        let shared = Arc::new(s);
        let mut c = subscribed(&shared, 1, json!(["instances"]));
        let roots = |c: &mut BufReader<std::os::unix::net::UnixStream>| -> Vec<PathBuf> {
            let r = ask(c, "roots.list", json!({})).0;
            r["result"].as_array().unwrap().iter().map(|row| PathBuf::from(row["root"].as_str().unwrap())).collect()
        };
        assert_eq!(roots(&mut c), Vec::<PathBuf>::new(), "the copy isn't offered");
        assert!(copy.is_dir(), "still installed");
        assert_eq!(ask(&mut c, "capacity.get", json!({})).0["result"]["runtimes"], json!([]));
        installed.store(true, Ordering::SeqCst);
        assert_eq!(roots(&mut c), [copy]);
        assert_eq!(ask(&mut c, "capacity.get", json!({})).0["result"]["runtimes"][0]["default"], json!(true));
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn an_attach_records_while_its_connection_holds() {
        use crate::serve::attaches::Origin;
        use crate::serve::fleet::member::{self, Member};
        let store = scratch("attach-rec");
        std::fs::create_dir_all(&store).unwrap();
        let instance = "[instance.w]\ninstance_id = \"id-w\"\nsandbox = \"web\"\ncontainer = \"devsandbox-w\"\n\
                        folder = \"/w\"\nworkspace = \"/w\"\ncreated_unix = 1\n";
        std::fs::write(store.join("state.toml"), instance).unwrap();
        let mut s = Shared::new(v(1), store.join("inbox.json"), store.join("state.toml"), fake_join());
        s.member = Some(store.join("member.toml"));
        let shared = Arc::new(s);
        let window = crate::open::OPEN_ATTACH_WINDOW;

        let mut c = subscribed(&shared, 1, json!(["instances"]));
        let mut attach = |params: Value| ask(&mut c, "instances.attach", params).0;
        assert_eq!(attach(json!({"instance": "w"}))["result"], json!({"ok": true}));
        assert_eq!(attach(json!({"instance": "id-w"}))["result"], json!({"ok": true}), "by id");
        assert_eq!(
            attach(json!({"instance": "w-1", "machine": "box"}))["result"],
            json!({"ok": true}),
            "on a machine: recorded here before `machine` routing, never forwarded to the unregistered `box`"
        );
        assert_eq!(attach(json!({"instance": "nope"}))["error"]["code"], "not-found");
        assert_eq!(attach(json!({"instance": "w", "root": "/x"}))["error"]["code"], "invalid", "strict params");
        assert_eq!(attach(json!({}))["error"]["code"], "invalid");
        assert_eq!(attach(json!({"instance": ""}))["error"]["code"], "invalid");
        assert_eq!((shared.attaches.latest("id-w", Instant::now()), shared.attaches.live_in("id-w")), (Some(Origin::Here), true));
        assert!(shared.attaches.attached_out("box", "w-1", Instant::now() + 2 * window, window), "live");
        drop(c);
        let deadline = Instant::now() + Duration::from_secs(3);
        while shared.attaches.live_in("id-w") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!shared.attaches.live_in("id-w"), "the hang-up ended it");
        assert_eq!(shared.attaches.latest("id-w", Instant::now()), Some(Origin::Here), "ended, still the latest");
        assert!(shared.attaches.attached_out("box", "w-1", Instant::now(), window), "ended just now");
        assert!(!shared.attaches.attached_out("box", "w-1", Instant::now() + window, window), "ended");

        let peer = |shared: &Arc<Shared>| {
            let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
            let p = lent::Peer { name: "lap".into(), fleet_root: None, env: None, agent: None, key: None, introduced_by: None };
            shared.spawn_conn_as(9, server, Table::Peer(Arc::new(p)));
            let reader = BufReader::new(client);
            reader.get_ref().set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            reader
        };
        let mut worker = peer(&shared);
        assert_eq!(ask(&mut worker, "instances.attach", json!({"instance": "w"})).0["error"]["code"], "denied");
        assert_eq!(ask(&mut worker, "instances.attach", json!({"instance": "w", "machine": "box"})).0["error"]["code"], "denied");
        member::write_for_test(&store.join("member.toml"), &Member { trust: crate::worker_policy::Trust::Full, ..Default::default() });
        let mut full = peer(&shared);
        assert_eq!(ask(&mut full, "instances.attach", json!({"instance": "id-w"})).0["error"]["code"], "denied");
        drop((worker, full));
        assert!(!shared.attaches.live_in("id-w"));
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn the_login_listener_is_for_this_users_own_clients() {
        use crate::serve::fleet::member::{self, Member};
        let store = scratch("logins-listen");
        std::fs::create_dir_all(&store).unwrap();
        let mut s = Shared::new(v(1), store.join("inbox.json"), store.join("state.toml"), fake_join());
        s.member = Some(store.join("member.toml"));
        let shared = Arc::new(s);
        let mut own = subscribed(&shared, 1, json!(["instances"]));
        assert_eq!(ask(&mut own, "logins.listen", json!({})).0["error"]["code"], "internal", "no broker");
        let upstream = crate::broker::upstream::Upstream::new(rustls::RootCertStore::empty(), None, Default::default()).unwrap();
        let service = Arc::new(crate::broker::serve::Service::new(store.join("state.toml"), Ok(upstream)).unwrap());
        let spawn = Box::new(|serve: Box<dyn FnOnce() + Send>| serve());
        let logins = crate::serve::host_logins::HostLogins::new(store.join("state.toml"), service, spawn, |_| {});
        assert!(shared.host_logins.set(logins).is_ok());
        let port = ask(&mut own, "logins.listen", json!({})).0["result"]["port"].as_u64().unwrap();
        assert_eq!(ask(&mut own, "logins.listen", json!({})).0["result"], json!({ "port": port }));
        assert_eq!(crate::state::State::load_at(&store.join("state.toml")).unwrap().login_port.map(u64::from), Some(port));

        member::write_for_test(&store.join("member.toml"), &Member { trust: crate::worker_policy::Trust::Full, ..Default::default() });
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let peer = lent::Peer { name: "lap".into(), fleet_root: None, env: None, agent: None, key: None, introduced_by: None };
        shared.spawn_conn_as(9, server, Table::Peer(Arc::new(peer)));
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut peer = BufReader::new(client);
        assert_eq!(ask(&mut peer, "logins.listen", json!({})).0["error"]["code"], "denied");
        shared.host_logins.get().unwrap().close();
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn an_attach_only_connection_holds_nothing() {
        let store = scratch("attach-only");
        std::fs::create_dir_all(&store).unwrap();
        let instance = "[instance.w]\ninstance_id = \"id-w\"\nsandbox = \"web\"\ncontainer = \"devsandbox-w\"\n\
                        folder = \"/w\"\nworkspace = \"/w\"\ncreated_unix = 1\n";
        std::fs::write(store.join("state.toml"), instance).unwrap();
        let shared = Arc::new(Shared::new(v(1), store.join("inbox.json"), store.join("state.toml"), fake_join()));
        let open = |id: u64| {
            let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
            shared.spawn_conn(id, server);
            let reader = BufReader::new(client);
            reader.get_ref().set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            reader
        };
        let clients = || shared.holders(None, None).clients;

        let mut attach_only = open(1);
        assert_eq!(clients(), 1, "not attached yet: a client");
        assert!(ask(&mut attach_only, "hello", json!({"version": "0.0.0", "build": 0, "client": "cli"})).0.get("error").is_none());
        assert_eq!(ask(&mut attach_only, "instances.attach", json!({"instance": "w"})).0["result"], json!({"ok": true}));
        assert_eq!(ask(&mut attach_only, "instances.attach", json!({"instance": "w-1", "machine": "box"})).0["result"], json!({"ok": true}));
        assert_eq!(clients(), 0, "attach-only");
        assert!(shared.attaches.live_in("id-w"));

        let mut busy_first = open(2);
        ask(&mut busy_first, "subscribe", json!({"topics": ["instances"]}));
        ask(&mut busy_first, "instances.attach", json!({"instance": "w"}));
        assert_eq!(clients(), 1, "it subscribed first");
        let mut busy_after = open(3);
        ask(&mut busy_after, "instances.attach", json!({"instance": "w"}));
        assert_eq!(clients(), 1);
        ask(&mut busy_after, "inbox.list", json!({}));
        assert_eq!(clients(), 2, "a call after the attach: a client again");
        drop((busy_first, busy_after));
        let deadline = Instant::now() + Duration::from_secs(3);
        while clients() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(clients(), 0);

        let started = Instant::now();
        shared.drain(DRAIN_TIMEOUT);
        assert!(started.elapsed() < DRAIN_TIMEOUT / 2, "the drain cuts an attach-only connection and doesn't wait on it: {:?}", started.elapsed());
        let mut line = String::new();
        assert_eq!(attach_only.read_line(&mut line).unwrap(), 0, "cut");
        let _ = std::fs::remove_dir_all(&store);
    }

    fn root(tag: &str) -> PathBuf {
        let dir = scratch(tag);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_new_watch_gets_a_disk_snapshot_then_only_its_roots() {
        let shared = bare_shared("snap-store");
        let (a, b) = (root("snap-a"), root("snap-b"));
        let mut on_a = subscribed(&shared, 1, json!(["instances"]));
        let mut on_b = subscribed(&shared, 2, json!(["instances"]));
        let mut idle = subscribed(&shared, 3, json!(["instances"]));

        let (r, mut notes) = ask(&mut on_a, "instances.watch", json!({"dir": a}));
        assert_eq!(r["result"], json!({"ok": true}), "{r}");
        let first = next_snapshot(&mut on_a, &mut notes, Duration::from_secs(3)).expect("no first snapshot");
        assert_eq!(first["dir"], a.to_str().unwrap());
        assert_eq!(first["depth"], "disk", "nothing cached: from disk");
        let (_, mut notes_b) = ask(&mut on_b, "instances.watch", json!({"dir": b}));
        next_snapshot(&mut on_b, &mut notes_b, Duration::from_secs(3)).expect("no first snapshot");
        assert_eq!(shared.watched_roots(), [a.clone(), b.clone()].into());

        let push = |dir: &Path, n: u64| {
            let mut p = (*snapshots::params(dir, &fake_join()(dir, &crate::snapshot::RuntimeView::disk())).unwrap()).clone();
            p["sandbox_count"] = json!(n);
            shared.publish_snapshot(dir, Arc::new(p));
        };
        push(&a, 1);
        push(&a, 2);
        let mut none = Vec::new();
        let last = loop {
            let s = next_snapshot(&mut on_a, &mut none, Duration::from_secs(3)).expect("no push");
            if s["sandbox_count"] == 2 {
                break s;
            }
            assert_eq!(s["sandbox_count"], 1);
        };
        assert_eq!(last["dir"], a.to_str().unwrap());
        assert!(next_snapshot(&mut on_b, &mut none, Duration::from_millis(300)).is_none(), "b doesn't watch a");
        assert!(next_snapshot(&mut idle, &mut none, Duration::from_millis(100)).is_none(), "watches nothing");

        let (r, _) = ask(&mut on_a, "instances.unwatch", json!({"dir": a}));
        assert_eq!(r["result"], json!({"ok": true}));
        push(&a, 3);
        assert!(next_snapshot(&mut on_a, &mut none, Duration::from_millis(300)).is_none());
        assert_eq!(shared.watched_roots(), [b.clone()].into());

        let (r, _) = ask(&mut on_b, "unsubscribe", json!({"topics": ["instances"]}));
        assert!(r.get("error").is_none(), "{r}");
        assert!(shared.watched_roots().is_empty());
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn a_watch_of_a_cached_root_gets_the_cached_snapshot() {
        let shared = bare_shared("snap-cache-store");
        let a = root("snap-cache");
        let view = |depth| crate::snapshot::RuntimeView { depth, ..crate::snapshot::RuntimeView::disk() };
        shared.snapshots.collect(&view(crate::snapshot::Depth::Full), &[a.clone()].into(), &*fake_join());
        let mut conn = subscribed(&shared, 1, json!(["instances"]));
        let (_, mut notes) = ask(&mut conn, "instances.watch", json!({"dir": a}));
        let first = next_snapshot(&mut conn, &mut notes, Duration::from_secs(3)).expect("no cached snapshot");
        assert_eq!(first["depth"], "full");
        let _ = std::fs::remove_dir_all(&a);
    }

    #[test]
    fn watches_need_instances_and_end_with_the_connection() {
        let dir = scratch("watch");
        let a = root("watch-root");
        let daemon = spawn_daemon(&dir, opts(1, 200));
        let mut conn = connect(&dir);
        let code = |r: proto::Response| r.error.map(|e| e.code);
        let r = conn.call("instances.watch", json!({"dir": a})).unwrap();
        let e = r.error.clone().unwrap();
        assert_eq!(e.code, "invalid");
        assert!(e.message.contains("subscribe to `instances`"), "{}", e.message);
        conn.call("subscribe", json!({"topics": ["instances"]})).unwrap();
        assert_eq!(code(conn.call("instances.watch", json!({"dir": "rel"})).unwrap()).as_deref(), Some("invalid"));
        let gone = a.join("gone");
        assert_eq!(code(conn.call("instances.watch", json!({"dir": gone})).unwrap()).as_deref(), Some("not-found"));
        assert_eq!(code(conn.call("instances.unwatch", json!({"dir": gone})).unwrap()), None);

        assert_eq!(conn.call("instances.watch", json!({"dir": a})).unwrap().result, Some(json!({"ok": true})));
        let n = wait_for(&mut conn, "instances.snapshot");
        assert_eq!(n.params["dir"], a.to_str().unwrap());
        dts_check(&n);

        drop(conn);
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&a);
    }

    fn dts_check(n: &Notification) {
        let ty = crate::serve::dts::prop_type("ApiEvents", &n.method).unwrap();
        crate::serve::dts::assert_matches(&ty, &n.params);
    }

    #[test]
    fn a_hang_up_releases_the_watch() {
        let shared = bare_shared("watch-hangup-store");
        let a = root("watch-hangup");
        let mut conn = subscribed(&shared, 1, json!(["instances"]));
        ask(&mut conn, "instances.watch", json!({"dir": a}));
        assert_eq!(shared.watched_roots(), [a.clone()].into());
        drop(conn);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !shared.watched_roots().is_empty() {
            assert!(Instant::now() < deadline, "still watched after the hang-up");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&a);
    }

    #[test]
    fn forwards_subscribers_hear_changes_and_status_lines() {
        let shared = Arc::new(Shared::new(v(1), scratch("fwd-store").join("inbox.json"), scratch("fwd-store").join("state.toml"), fake_join()));
        let mut fwd = subscribed(&shared, 1, json!(["forwards"]));
        let mut other = subscribed(&shared, 2, json!(["inbox", "instances"]));
        shared.publish_forwards(forwards::Event::Changed);
        let mut line = String::new();
        fwd.read_line(&mut line).unwrap();
        let n: Value = serde_json::from_str(&line).unwrap();
        assert_eq!((n["method"].as_str(), &n["params"]), (Some("forwards.changed"), &json!({})));
        shared.publish_forwards(forwards::Event::Status("3000: connection refused".into()));
        line.clear();
        fwd.read_line(&mut line).unwrap();
        let n: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(n["method"], "forwards.status");
        assert_eq!(n["params"]["line"], "3000: connection refused");
        other.get_ref().set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        line.clear();
        assert!(other.read_line(&mut line).is_err() || line.is_empty(), "{line}");
    }

    #[test]
    fn access_subscribers_hear_requests_open_and_close() {
        use crate::broker::asks::{Answer, Ask, AskKey};
        let shared = bare_shared("access-store");
        publish_access(&shared);
        let mut access = subscribed(&shared, 1, json!(["access"]));
        let mut other = subscribed(&shared, 2, json!(["inbox", "instances", "forwards"]));
        let read = |reader: &mut BufReader<std::os::unix::net::UnixStream>| {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let n: Value = serde_json::from_str(&line).unwrap();
            assert_eq!((n["method"].as_str(), &n["params"]), (Some("access.changed"), &json!({})));
        };
        assert_eq!(crate::serve::dts::prop_type("ApiEvents", "access.changed").as_deref(), Some("{}"));
        let raised = Ask {
            key: AskKey { instance_id: "w-id".into(), credential: "gh".into(), scope: "pr.write".into(), repo: None, presence: None },
            instance: "w".into(),
            sandbox: "w".into(),
            kind: "github".into(),
            method: "POST".into(),
            route: "/x".into(),
            hold: Duration::from_secs(30),
            login: None,
        };
        let id = shared.asks.ask(&raised).unwrap().id().to_string();
        read(&mut access);
        let (r, _) = ask(&mut access, "access.pending", json!({}));
        assert_eq!(r["result"]["requests"][0]["id"], id.as_str());
        shared.asks.answer(&id, Answer::Once).unwrap().unwrap();
        read(&mut access);
        other.get_ref().set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut line = String::new();
        assert!(other.read_line(&mut line).is_err() || line.is_empty(), "{line}");
    }

    fn access_ask_of(id: &str, instance: &str, scope: &str) -> crate::broker::asks::Ask {
        use crate::broker::asks::{Ask, AskKey};
        Ask {
            key: AskKey { instance_id: format!("{instance}-id"), credential: "gh".into(), scope: scope.into(), repo: Some("o/r".into()), presence: None },
            instance: instance.into(),
            sandbox: "w".into(),
            kind: "github".into(),
            method: "POST".into(),
            route: format!("/repos/o/r/{id}"),
            hold: Duration::from_secs(30),
            login: None,
        }
    }

    fn ask_threads(shared: &Shared) -> Vec<crate::inbox::Thread> {
        ops::load(&shared.inbox).unwrap().threads.into_iter().filter(|t| t.kind == crate::inbox::Kind::Ask).collect()
    }

    #[test]
    fn permission_requests_are_mirrored_into_ask_threads() {
        use crate::broker::asks::Answer;
        use crate::inbox::{AccessAnswers, Block, HostAsk, ItemKind, Marker, State};
        let shared = bare_shared("access-mirror");
        let id = shared.asks.ask(&access_ask_of("a", "w", "pr.write")).unwrap().id().to_string();
        shared.sync_asks();
        let threads = ask_threads(&shared);
        assert_eq!(threads.len(), 1);
        let t = &threads[0];
        assert_eq!((t.key.as_deref(), t.owner.as_str(), t.owner_name.as_str()), (Some(id.as_str()), "w-id", "w"));
        assert_eq!(t.title, "`w` (sandbox w) asks for credential `gh` (github)", "the modal's wording");
        assert_eq!((t.state, t.unread, t.ask.clone()), (Some(State::NeedsYou), true, Some(HostAsk::Access { answers: AccessAnswers::Scope })));
        let ItemKind::Message { blocks, .. } = &t.feed[0].kind else { panic!("{:?}", t.feed) };
        let Block::Fields { items } = &blocks[0] else { panic!("{blocks:?}") };
        let rows: Vec<String> = items.iter().map(|f| format!("{}: {}", f.label, f.value)).collect();
        assert_eq!(rows, ["scope: pr.write on o/r", "call: POST /repos/o/r/a", &format!("request: {id}")], "no held line: it changes as calls come and go");

        let stamp = ops::stamp(&shared.inbox);
        shared.asks.ask(&access_ask_of("a", "w", "pr.write")).unwrap();
        shared.sync_asks();
        assert_eq!(ops::stamp(&shared.inbox), stamp, "a joined call writes nothing");

        shared.asks.answer(&id, Answer::Instance).unwrap().unwrap();
        let kept = shared.asks.ask(&access_ask_of("b", "w", "issues.write")).unwrap().id().to_string();
        let login = crate::broker::asks::LoginAsk { account: None, new: true, profile: None, note: None, replaces: None };
        let mut login_ask = access_ask_of("c", "w", "login");
        login_ask.login = Some(login);
        let login_id = shared.asks.ask(&login_ask).unwrap().id().to_string();
        shared.sync_asks();
        let threads = ask_threads(&shared);
        let answered = threads.iter().find(|t| t.key.as_deref() == Some(id.as_str())).unwrap();
        assert_eq!(answered.state, Some(State::Done));
        assert!(matches!(&answered.feed[1].kind, ItemKind::Action { action, label, client } if action == "instance" && label == "This instance" && client == "host"), "{:?}", answered.feed);
        for open in [&kept, &login_id] {
            assert!(threads.iter().any(|t| t.key.as_deref() == Some(open.as_str()) && t.state == Some(State::NeedsYou)), "{open}");
        }

        let state = shared.inbox.with_file_name("state.toml");
        let restarted = Shared::new(v(1), shared.inbox.clone(), state, fake_join());
        restarted.asks.load();
        restarted.sync_asks();
        let threads = ask_threads(&restarted);
        let of = |key: &str| threads.iter().find(|t| t.key.as_deref() == Some(key)).unwrap();
        assert_eq!(of(&kept).state, Some(State::NeedsYou), "a saved request outlives its daemon");
        let t = of(&login_id);
        assert_eq!((t.state, t.feed.last().map(|i| i.kind.clone())), (Some(State::Done), Some(ItemKind::Marker(Marker::Expired))), "a login request is memory only");
    }

    #[test]
    fn the_mirror_wakes_for_a_pairing_expiry_with_nothing_else_happening() {
        use crate::inbox::ask::Source;
        let (tx, rx) = std::sync::mpsc::channel::<Source>();
        let past = Instant::now() - Duration::from_millis(1);
        assert_eq!(next_mirror_wake(&rx, Some(past)), Some(Source::Pairing), "a due recheck");
        assert_eq!(next_mirror_wake(&rx, Some(Instant::now() + Duration::from_millis(20))), Some(Source::Pairing), "a recheck coming due");
        tx.send(Source::Access).unwrap();
        assert_eq!(next_mirror_wake(&rx, Some(Instant::now() + Duration::from_secs(60))), Some(Source::Access), "a wake before it");
        tx.send(Source::Access).unwrap();
        assert_eq!(next_mirror_wake(&rx, None), Some(Source::Access));
        drop(tx);
        assert_eq!(next_mirror_wake(&rx, Some(Instant::now() + Duration::from_secs(60))), None, "the daemon is gone");
        assert_eq!(next_mirror_wake(&rx, None), None);
    }

    #[test]
    fn a_draining_registry_leaves_the_inbox_alone() {
        let shared = bare_shared("access-mirror-drain");
        shared.asks.ask(&access_ask_of("a", "w", "pr.write")).unwrap();
        shared.draining.store(true, Ordering::SeqCst);
        shared.sync_asks();
        assert_eq!(ops::stamp(&shared.inbox), None, "a daemon draining, its registry not yet: not written");
        shared.asks.drain();
        shared.sync_asks();
        assert!(ask_threads(&shared).is_empty());
        assert_eq!(ops::stamp(&shared.inbox), None, "not even written");
    }

    #[test]
    fn a_registry_change_syncs_the_inbox_on_its_own_thread() {
        let shared = bare_shared("access-mirror-hook");
        publish_access(&shared);
        let id = shared.asks.ask(&access_ask_of("a", "w", "pr.write")).unwrap().id().to_string();
        let deadline = Instant::now() + Duration::from_secs(5);
        while ask_threads(&shared).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(ask_threads(&shared).first().and_then(|t| t.key.clone()), Some(id));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_popup_closes_once_its_request_is_answered_anywhere_and_its_buttons_answer_it() {
        use crate::broker::asks::Answer;
        use crate::dbus::wire::Value;
        use crate::notifier::{Notifier, Popup};
        let shared = bare_shared("access-popups");
        let (client, bus) = crate::dbus::fake::Bus::start(":1.2", &[]);
        let answering = Arc::clone(&shared.asks);
        let popups = Notifier::over(client, Box::new(move |id, action| answering.answer_from_popup(id, action)));
        assert!(shared.popups.set(popups.clone()).is_ok());
        publish_access(&shared);
        let first = shared.asks.ask(&access_ask_of("a", "w", "pr.write")).unwrap().id().to_string();
        let second = shared.asks.ask(&access_ask_of("b", "w", "issues.write")).unwrap().id().to_string();
        let buttons = Popup { actions: crate::broker::asks::popup_actions(true, false), ..Popup::new("w asks", "on o/r") };
        popups.show(Some(&first), buttons.clone());
        popups.show(Some(&second), buttons);
        bus.next("Notify");
        bus.next("Notify");
        shared.asks.answer(&first, Answer::Instance).unwrap().unwrap();
        assert_eq!(bus.next("CloseNotification").body, [Value::U32(1)], "answered from the API");
        bus.signal(":1.2", "org.freedesktop.Notifications", "ActionInvoked", vec![Value::U32(2), Value::Str("deny".into())]);
        assert_eq!(bus.next("CloseNotification").body, [Value::U32(2)], "answered from its own button");
        let decided = shared.asks.listing().unwrap().decided;
        assert!(decided.contains(&(second.clone(), Answer::DenyOnce)), "{decided:?}");
        assert!(shared.asks.pending().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_popup_closes_once_its_request_expires_unanswered() {
        use crate::broker::asks::{LATE_GRANT, Registry};
        use crate::dbus::wire::Value;
        use crate::notifier::{Notifier, Popup};
        use std::sync::atomic::AtomicU64;
        let store = scratch("access-popups-expire");
        let (base, offset) = (Instant::now(), Arc::new(AtomicU64::new(0)));
        let read = Arc::clone(&offset);
        let clock = Box::new(move || base + Duration::from_millis(read.load(Ordering::SeqCst)));
        let shared = Arc::new(Shared {
            asks: Arc::new(Registry::with_clock(store.clone(), clock)),
            ..Shared::new(v(1), store.join("inbox.json"), store.join("state.toml"), fake_join())
        });
        let advance = |by: Duration| offset.fetch_add(by.as_millis() as u64, Ordering::SeqCst);
        let (client, bus) = crate::dbus::fake::Bus::start(":1.2", &[]);
        let popups = Notifier::over(client, Box::new(|_, _| {}));
        assert!(shared.popups.set(popups.clone()).is_ok());
        publish_access(&shared);
        let ticket = shared.asks.ask(&access_ask_of("a", "w", "pr.write")).unwrap();
        let id = ticket.id().to_string();
        popups.show(Some(&id), Popup::new("w asks", "on o/r"));
        bus.next("Notify");
        advance(Duration::from_secs(30));
        assert_eq!(shared.asks.wait(ticket), None);
        assert!(bus.idle().is_empty(), "past its hold, still answerable late: kept");
        advance(LATE_GRANT);
        shared.asks.prune();
        assert_eq!(bus.next("CloseNotification").body, [Value::U32(1)], "dropped unanswered");
        assert!(shared.asks.pending().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_popups_click_opens_the_inbox_on_its_request_and_answers_nothing() {
        use crate::dbus::wire::Value;
        use crate::notifier::{Notifier, Popup};
        let shared = bare_shared("access-popups-open");
        let (client, bus) = crate::dbus::fake::Bus::start(":1.2", &[]);
        let (opened_tx, opened) = std::sync::mpsc::channel();
        let (release_tx, release) = std::sync::mpsc::channel::<()>();
        let (entered_tx, entered) = std::sync::mpsc::channel::<()>();
        let (opened_tx, release, entered_tx) = (Mutex::new(opened_tx), Mutex::new(release), Mutex::new(entered_tx));
        let open_inbox = move |id: &str| {
            entered_tx.lock().unwrap().send(()).unwrap();
            let _ = release.lock().unwrap().recv_timeout(Duration::from_secs(10));
            opened_tx.lock().unwrap().send(id.to_string()).unwrap();
        };
        let popups = Notifier::over(client, popup_action(Arc::clone(&shared.asks), open_inbox));
        assert!(shared.popups.set(popups.clone()).is_ok());
        publish_access(&shared);
        let id = shared.asks.ask(&access_ask_of("a", "w", "pr.write")).unwrap().id().to_string();
        popups.show(Some(&id), Popup { actions: crate::broker::asks::popup_actions(true, true), ..Popup::new("w asks", "on o/r") });
        bus.next("Notify");
        bus.signal(":1.2", "org.freedesktop.Notifications", "ActionInvoked", vec![Value::U32(1), Value::Str("default".into())]);
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        popups.show(None, Popup::new("credentials", "a notice"));
        assert_eq!(bus.next("Notify").body[3], Value::Str("credentials".into()), "shown while the open still blocks");
        assert!(opened.try_recv().is_err());
        release_tx.send(()).unwrap();
        assert_eq!(opened.recv_timeout(Duration::from_secs(5)).unwrap(), id);
        assert!(bus.idle().is_empty(), "neither answered nor closed by the daemon");
        assert_eq!(shared.asks.pending().into_iter().map(|r| r.id).collect::<Vec<_>>(), [id], "still pending");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_inbox_opens_in_the_asking_instances_config_dir() {
        let shared = bare_shared("access-popups-root");
        let config = scratch("access-popups-root-config");
        std::fs::create_dir_all(&config).unwrap();
        let toml = |dir: &Path| {
            format!(
                "[instance.w]\nsandbox = \"w\"\ninstance_id = \"w-id\"\ncontainer = \"devsandbox-w\"\nfolder = \"/src/w\"\n\
                 workspace = \"/workspaces/w\"\ncreated_unix = 1\nconfig_dir = \"{}\"\n",
                dir.display()
            )
        };
        std::fs::create_dir_all(shared.state.parent().unwrap()).unwrap();
        std::fs::write(&shared.state, toml(&config)).unwrap();
        let id = shared.asks.ask(&access_ask_of("a", "w", "pr.write")).unwrap().id().to_string();
        let other = shared.asks.ask(&access_ask_of("b", "v", "pr.write")).unwrap().id().to_string();
        assert_eq!(request_root(&shared.asks, &shared.state, &id), Some(config.clone()));
        assert_eq!(request_root(&shared.asks, &shared.state, &other), None, "an instance not in state.toml");
        assert_eq!(request_root(&shared.asks, &shared.state, "R-NONE"), None, "no longer pending");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_inbox_opens_in_the_config_dir_else_the_home_config_root_else_home() {
        let home = Path::new("/home/u");
        let dot = home.join(".devsandboxes");
        let cfg = PathBuf::from("/src/cfg");
        let exists = |dirs: &'static [&'static str]| move |d: &Path| dirs.iter().any(|x| Path::new(x) == d);
        let both = exists(&["/src/cfg", "/home/u/.devsandboxes"]);
        assert_eq!(inbox_dir(Some(cfg.clone()), Some(home), both), Some(cfg.clone()));
        assert_eq!(inbox_dir(Some(cfg.clone()), Some(home), exists(&["/home/u/.devsandboxes"])), Some(dot.clone()), "a config dir that's gone");
        assert_eq!(inbox_dir(None, Some(home), both), Some(dot), "an instance not in state.toml");
        assert_eq!(inbox_dir(None, Some(home), exists(&[])), Some(home.to_path_buf()), "no ~/.devsandboxes");
        assert_eq!(inbox_dir(Some(cfg), None, exists(&[])), None);
    }

    fn settle_claims(shared: &Shared, done: &dyn Fn(&Shared) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            shared.check_credentials();
            if done(shared) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn pending_claim_versions_are_mirrored_into_ask_threads_when_credentials_toml_changes() {
        use crate::credentials::home::{self, tests::sentry, Entry, Origin, Version};
        use crate::inbox::{Block, HostAsk, ItemKind, State, HOST_OWNER};
        let shared = bare_shared("claim-mirror");
        mirror_asks(&shared);
        let path = home::path(shared.state.parent().unwrap());
        shared.check_credentials();
        let origin = Origin { member: "box".into(), placement: "P-0123456789AB".into(), instance: "web-2\u{1b}[2J".into() };
        let mut newer = sentry();
        newer.pinned.never.pop();
        home::update(&path, |h| {
            let mut e = Entry::new("sentry", None);
            e.approve(Version::of(&sentry()));
            h.insert("a".into(), e);
            h.insert("b".into(), Entry::new("sentry", None));
            h.insert("c".into(), Entry::new("sentry", None));
            home::record_pending_from(h, "a", &newer.canonical(), Some(&origin))?;
            home::record_pending(h, "b", &newer.canonical())?;
            home::record_pending(h, "c", &newer.canonical())
        })
        .unwrap();
        let key = |name: &str| format!("{name}:{}", newer.version());
        let thread = |shared: &Shared, name: &str| ask_threads(shared).into_iter().find(|t| t.key.as_deref() == Some(key(name).as_str()));
        assert!(settle_claims(&shared, &|s| ["a", "b", "c"].iter().all(|n| thread(s, n).is_some())), "a stamp change syncs");
        let t = thread(&shared, "a").unwrap();
        assert_eq!((t.owner.as_str(), t.owner_name.as_str(), t.state, t.unread), (HOST_OWNER, "devsandbox", Some(State::NeedsYou), true));
        assert_eq!(t.title, "`a` has a new claim version to approve (sentry)");
        assert_eq!(t.ask, Some(HostAsk::Claim { credential: "a".into(), version: newer.version() }));
        let ItemKind::Message { blocks, .. } = &t.feed[0].kind else { panic!("{:?}", t.feed) };
        let Block::Markdown { text } = &blocks[0] else { panic!("{blocks:?}") };
        let creds = home::load(&path).unwrap();
        let cli = crate::commands::access::pending_review_text(&creds["a"], &creds["a"].pending[0]).unwrap();
        assert_eq!(text, &cli.replace('\u{1b}', "\\u{1b}"), "the CLI's text, its control characters escaped");
        assert!(text.contains("was asked by `web-2\\u{1b}[2J` on `box`") && text.contains("against approved "), "{text}");

        let stamp = ops::stamp(&shared.inbox);
        shared.sync_claim_asks();
        assert_eq!(ops::stamp(&shared.inbox), stamp, "nothing changed: nothing written");

        home::update(&path, |h| {
            let a = h.get_mut("a").unwrap();
            let pending = a.pending[0].clone();
            a.approve(pending);
            h.get_mut("b").unwrap().pending.clear();
            h.remove("c");
            Ok(())
        })
        .unwrap();
        let closed = |s: &Shared| ["a", "b", "c"].iter().all(|n| thread(s, n).is_some_and(|t| t.state == Some(State::Done)));
        assert!(settle_claims(&shared, &closed));
        let answer = |name: &str| match thread(&shared, name).unwrap().feed.get(1).map(|i| i.kind.clone()) {
            Some(ItemKind::Action { action, .. }) => action,
            other => panic!("{other:?}"),
        };
        assert_eq!(answer("a"), "approve");
        assert_eq!(answer("b"), "drop", "dropped");
        assert_eq!(answer("c"), "drop", "the credential is gone");
    }

    #[test]
    fn an_unreadable_credentials_toml_or_a_draining_daemon_leaves_the_claim_threads_alone() {
        use crate::credentials::home::{self, tests::sentry, Entry};
        let shared = bare_shared("claim-mirror-broken");
        let path = home::path(shared.state.parent().unwrap());
        shared.draining.store(true, Ordering::SeqCst);
        home::update(&path, |h| {
            h.insert("a".into(), Entry::new("sentry", None));
            home::record_pending(h, "a", &sentry().canonical())
        })
        .unwrap();
        shared.sync_claim_asks();
        assert_eq!(ops::stamp(&shared.inbox), None, "a daemon draining: not written");
        shared.draining.store(false, Ordering::SeqCst);
        shared.sync_claim_asks();
        assert_eq!(ask_threads(&shared).len(), 1);
        std::fs::write(&path, "not = [toml").unwrap();
        let stamp = ops::stamp(&shared.inbox);
        shared.sync_claim_asks();
        assert_eq!(ops::stamp(&shared.inbox), stamp, "unreadable: the threads stay as they are");
        assert!(ask_threads(&shared)[0].awaits_answer());
    }

    #[test]
    fn a_credentials_change_is_told_once_and_wakes_the_claim_mirror() {
        use crate::inbox::ask::Source;
        let shared = bare_shared("claim-stamp");
        let (tx, rx) = std::sync::mpsc::channel::<Source>();
        shared.asks_mirror.set(tx).unwrap();
        shared.check_credentials();
        assert_eq!(rx.try_recv(), Ok(Source::Claim), "once at start, the file absent");
        shared.check_credentials();
        assert!(rx.try_recv().is_err(), "unchanged: no wake");
        let path = crate::credentials::home::path(shared.state.parent().unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut access = subscribed(&shared, 1, json!(["access"]));
        std::fs::write(&path, "").unwrap();
        shared.check_credentials();
        assert_eq!(rx.try_recv(), Ok(Source::Claim));
        let mut line = String::new();
        access.read_line(&mut line).unwrap();
        let n: Value = serde_json::from_str(&line).unwrap();
        assert_eq!((n["method"].as_str(), &n["params"]), (Some("access.changed"), &json!({})), "a change is told to access subscribers");
        shared.check_credentials();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_kept_answer_change_is_told_and_leaves_the_claim_mirror_asleep() {
        use crate::inbox::ask::Source;
        let shared = bare_shared("answers-stamp");
        let (tx, rx) = std::sync::mpsc::channel::<Source>();
        shared.asks_mirror.set(tx).unwrap();
        shared.check_credentials();
        assert_eq!(rx.try_recv(), Ok(Source::Claim));
        let path = crate::credentials::answers::path(shared.state.parent().unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut access = subscribed(&shared, 1, json!(["access"]));
        std::fs::write(&path, "").unwrap();
        shared.check_credentials();
        let mut line = String::new();
        access.read_line(&mut line).unwrap();
        let n: Value = serde_json::from_str(&line).unwrap();
        assert_eq!((n["method"].as_str(), &n["params"]), (Some("access.changed"), &json!({})), "access.json is told to access subscribers");
        assert!(rx.try_recv().is_err(), "only credentials.toml wakes the claim mirror");
    }

    fn pairing_thread(shared: &Shared, id: &str) -> Option<crate::inbox::Thread> {
        ask_threads(shared).into_iter().find(|t| t.key.as_deref() == Some(id))
    }

    #[test]
    fn pairing_requests_are_mirrored_into_ask_threads() {
        use crate::inbox::{Block, HostAsk, ItemKind, Marker, State, HOST_OWNER};
        use crate::web_devices::pairing::{Decision, TTL};
        let shared = bare_shared("pairing-mirror");
        let approved = shared.pairings.open("iPhone · Safari", "10.0.0.1\t\u{1b}[31m").unwrap();
        let left = shared.sync_pairing_asks().expect("one pending: a recheck when it expires");
        assert!(left <= TTL && left > TTL - Duration::from_secs(5), "{left:?}");
        let t = pairing_thread(&shared, &approved.id).unwrap();
        assert_eq!((t.owner.as_str(), t.owner_name.as_str()), (HOST_OWNER, "devsandbox"));
        assert_eq!(t.title, "A device wants into devsandbox web: iPhone · Safari");
        assert_eq!((t.state, t.unread, t.ask.clone()), (Some(State::NeedsYou), true, Some(HostAsk::Pairing)));
        let ItemKind::Message { blocks, .. } = &t.feed[0].kind else { panic!("{:?}", t.feed) };
        let Block::Fields { items } = &blocks[0] else { panic!("{blocks:?}") };
        let labels: Vec<&str> = items.iter().map(|f| f.label.as_str()).collect();
        assert_eq!(labels, ["address", "opened"]);
        assert!(!items[0].value.contains('\u{1b}') && !items[0].value.contains('\t') && items[0].value.starts_with("10.0.0.1"), "{:?}", items[0]);
        assert!(items[1].value.ends_with('Z'), "{:?}", items[1]);
        assert!(!format!("{t:?}").contains(&approved.code), "never the code");

        let stamp = ops::stamp(&shared.inbox);
        shared.sync_pairing_asks();
        assert_eq!(ops::stamp(&shared.inbox), stamp, "nothing changed: nothing written");

        let denied = shared.pairings.open("iPad", "10.0.0.2").unwrap();
        let kept = shared.pairings.open("Mac", "10.0.0.3").unwrap();
        shared.sync_pairing_asks();
        shared.pairings.decide(&approved.id, Decision::Approve { code: approved.code.clone() }).unwrap();
        shared.pairings.decide(&denied.id, Decision::Deny).unwrap();
        let taken = shared.pairings.wait(&approved.id, &approved.secret, Duration::ZERO);
        assert!(matches!(taken, crate::web_devices::pairing::WaitOutcome::Approved { .. }), "{taken:?}");
        shared.sync_pairing_asks();
        let answer = |id: &str| match pairing_thread(&shared, id).unwrap().feed.get(1).map(|i| i.kind.clone()) {
            Some(ItemKind::Action { action, .. }) => action,
            other => panic!("{other:?}"),
        };
        assert_eq!(answer(&approved.id), "approve", "approved, though the browser took its outcome already");
        assert_eq!(answer(&denied.id), "deny");
        assert_eq!(pairing_thread(&shared, &kept.id).unwrap().state, Some(State::NeedsYou));

        let state = shared.inbox.with_file_name("state.toml");
        let restarted = Shared::new(v(1), shared.inbox.clone(), state, fake_join());
        assert_eq!(restarted.sync_pairing_asks(), None, "no pending request: nothing to recheck");
        let t = pairing_thread(&restarted, &kept.id).unwrap();
        assert_eq!((t.state, t.feed.last().map(|i| i.kind.clone())), (Some(State::Done), Some(ItemKind::Marker(Marker::Expired))), "pairing requests are memory only");
    }

    #[test]
    fn a_draining_daemon_leaves_the_pairing_threads_alone() {
        let shared = bare_shared("pairing-mirror-drain");
        shared.pairings.open("d", "10.0.0.1").unwrap();
        shared.draining.store(true, Ordering::SeqCst);
        shared.sync_pairing_asks();
        assert_eq!(ops::stamp(&shared.inbox), None, "a daemon draining, its registry not yet: not written");
        shared.pairings.drain();
        assert_eq!(shared.sync_pairing_asks(), None);
        assert_eq!(ops::stamp(&shared.inbox), None, "not even written");
    }

    #[test]
    fn a_pairing_change_syncs_the_inbox_on_its_own_thread_and_the_first_sync_runs_at_start() {
        let stale = bare_shared("pairing-mirror-hook");
        let gone = stale.pairings.open("d", "10.0.0.1").unwrap();
        stale.sync_pairing_asks();
        let shared = Arc::new(Shared::new(v(1), stale.inbox.clone(), stale.inbox.with_file_name("state.toml"), fake_join()));
        publish_web_pairing(&shared);
        let deadline = Instant::now() + Duration::from_secs(5);
        let closed = |shared: &Shared| pairing_thread(shared, &gone.id).is_some_and(|t| !t.awaits_answer());
        while !closed(&shared) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(closed(&shared), "a restarted daemon's first sync closes what it no longer holds");

        let opened = shared.pairings.open("d", "10.0.0.2").unwrap();
        while pairing_thread(&shared, &opened.id).is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(pairing_thread(&shared, &opened.id).is_some_and(|t| t.awaits_answer()));
    }

    #[test]
    fn web_subscribers_hear_pairings_and_devices_change() {
        let shared = bare_shared("web-store");
        publish_web_pairing(&shared);
        let mut web = subscribed(&shared, 1, json!(["web"]));
        let mut other = subscribed(&shared, 2, json!(["inbox", "instances", "forwards", "access"]));
        for event in ["webPairing.changed", "webDevices.changed"] {
            assert_eq!(crate::serve::dts::prop_type("ApiEvents", event).as_deref(), Some("{}"), "{event}");
        }
        let until = |reader: &mut BufReader<std::os::unix::net::UnixStream>, notes: &mut Vec<Value>, method: &str| {
            loop {
                if let Some(i) = notes.iter().position(|n| n["method"] == method) {
                    assert_eq!(notes.remove(i)["params"], json!({}));
                    return;
                }
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                notes.push(serde_json::from_str(&line).unwrap());
            }
        };
        let (r, mut notes) = ask(&mut web, "webPairing.open", json!({"name": "iPhone", "address": "10.0.0.1"}));
        let (id, code) = (r["result"]["id"].clone(), r["result"]["code"].clone());
        until(&mut web, &mut notes, "webPairing.changed");
        let (r, more) = ask(&mut web, "webPairing.decide", json!({"id": id, "code": code}));
        assert_eq!(r["result"]["approved"], true, "{r}");
        notes.extend(more);
        until(&mut web, &mut notes, "webPairing.changed");
        until(&mut web, &mut notes, "webDevices.changed");
        let device = r["result"]["device"]["id"].clone();
        let (r, more) = ask(&mut web, "webDevices.revoke", json!({"id": device}));
        assert_eq!(r["result"], json!({"ok": true}));
        notes.extend(more);
        until(&mut web, &mut notes, "webDevices.changed");
        other.get_ref().set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut line = String::new();
        assert!(other.read_line(&mut line).is_err() || line.is_empty(), "{line}");
    }

    #[test]
    fn a_drain_ends_a_pairing_wait_and_refuses_opens() {
        let shared = bare_shared("web-drain");
        let mut conn = subscribed(&shared, 1, json!([]));
        let (r, _) = ask(&mut conn, "webPairing.open", json!({"name": "d", "address": "10.0.0.1"}));
        let (id, secret) = (r["result"]["id"].clone(), r["result"]["secret"].clone());
        let waiter = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                let mut conn = subscribed(&shared, 2, json!([]));
                let started = Instant::now();
                let (r, _) = ask(&mut conn, "webPairing.wait", json!({"id": id, "secret": secret, "timeoutMs": 20_000}));
                (r, started.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        shared.drain(DRAIN_TIMEOUT);
        assert!(started.elapsed() < Duration::from_secs(2), "the wait held the drain: {:?}", started.elapsed());
        let (r, took) = waiter.join().unwrap();
        assert_eq!(r["result"], json!({"state": "pending"}));
        assert!(took < Duration::from_secs(3), "{took:?}");
        assert_eq!(shared.pairings.open("d", "10.0.0.2"), Err(crate::web_devices::pairing::Refused::Draining));
    }

    #[test]
    fn a_web_method_takes_no_machine() {
        let shared = bare_shared("web-machine");
        let mut conn = subscribed(&shared, 1, json!([]));
        for method in ["webPairing.open", "webPairing.pending", "webDevices.list", "webDevices.verify"] {
            let (r, _) = ask(&mut conn, method, json!({"machine": "m", "name": "d", "address": "a", "token": "t"}));
            assert_eq!(r["error"]["code"], "invalid", "{method}: {r}");
            assert!(r["error"]["message"].as_str().unwrap().contains("can't take a machine yet"), "{r}");
        }
        assert_eq!(shared.pairings.pending(), [], "nothing opened here either");
    }

    #[test]
    fn a_drain_drains_the_permission_requests() {
        let shared = bare_shared("access-drain");
        assert!(!shared.asks.draining());
        shared.drain(DRAIN_TIMEOUT);
        assert!(shared.asks.draining());
    }

    #[test]
    fn opens_subscribers_hear_every_outcome() {
        use crate::open::{Loopback, OpenDone, Outcome};
        let shared = Arc::new(Shared::new(v(1), scratch("opens-store").join("inbox.json"), scratch("opens-store").join("state.toml"), fake_join()));
        let mut opens = subscribed(&shared, 1, json!(["opens"]));
        let mut other = subscribed(&shared, 2, json!(["inbox", "instances", "forwards"]));
        let done = open_done(&shared);
        let at = |outcome| OpenDone { instance: "web".into(), url: "https://x.example/".into(), profile: Some("work".into()), outcome };
        done(at(Outcome::Opened { unforwarded: vec![Loopback { port: 8085, callback: true }] }));
        done(OpenDone { profile: None, ..at(Outcome::Refused("rate limit (5 per 10s)".into())) });
        let mut seen = Vec::new();
        while seen.len() < 2 {
            let mut line = String::new();
            opens.read_line(&mut line).unwrap();
            let n: Notification = serde_json::from_str(&line).unwrap();
            assert_eq!(n.method, "opens.done");
            dts_check(&n);
            crate::serve::dts::assert_matches("OpensDone", &n.params);
            seen.push(n.params);
        }
        assert_eq!(
            seen[0],
            json!({"instance": "web", "url": "https://x.example/", "profile": "work", "outcome": "opened",
                "why": "cannot forward callback port 8085",
                "line": "web: opened https://x.example/ (work); cannot forward callback port 8085"})
        );
        assert_eq!(
            seen[1],
            json!({"instance": "web", "url": "https://x.example/", "profile": null, "outcome": "refused",
                "why": "rate limit (5 per 10s)", "line": "web: open refused: rate limit (5 per 10s)"})
        );
        other.get_ref().set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut line = String::new();
        assert!(other.read_line(&mut line).is_err() || line.is_empty(), "{line}");
        drop(shared);
        done(at(Outcome::Failed("x".into())));
    }

    #[test]
    fn pending_opens_keep_the_last_few_in_order() {
        let mut p = Pending::default();
        assert!(!p.any());
        for n in 0..OPENS_KEPT + 3 {
            p.push_open(json!({"n": n}));
        }
        assert!(p.any());
        let out = p.take();
        let ns: Vec<u64> = out.iter().map(|n| n.params["n"].as_u64().unwrap()).collect();
        assert_eq!(ns, (3..OPENS_KEPT as u64 + 3).collect::<Vec<_>>());
        assert!(out.iter().all(|n| n.method == "opens.done"));
        assert!(!p.any() && p.take().is_empty());
    }

    #[test]
    fn active_forwards_are_holders() {
        let shared = Shared::new(v(1), scratch("fwd-hold").join("inbox.json"), scratch("fwd-hold").join("state.toml"), fake_join());
        let registry = Registry::spawn(
            |_| {},
            scratch("fwd-hold-store").join("forwards.toml"),
            scratch("fwd-hold-store").join("machines.toml"),
            Arc::default(),
            Arc::new(Vec::new),
            scratch("fwd-hold-store"),
            Box::new(|_| {}),
        );
        assert_eq!(shared.holders(None, Some(&registry)), Holders::default());
        let dir = scratch("fwd-hold-root");
        std::fs::create_dir_all(&dir).unwrap();
        let req = forwards::AddRequest {
            dir: dir.clone(),
            instance: None,
            service: Some("db".into()),
            bind: std::net::Ipv4Addr::LOCALHOST.into(),
            host_port: crate::devsbd::forward::HostPort::Prefer(0),
            container_port: 5432,
            machine: None,
        };
        let h = registry.handle();
        let added = api::Forwarding::add(&h, req).unwrap();
        api::Forwarding::list(&h, None, false).unwrap();
        let holders = shared.holders(None, Some(&registry));
        assert_eq!(holders, Holders { forwards: 1, ..Default::default() });
        assert!(holders.any());
        api::Forwarding::rm(&h, added.id).unwrap();
        api::Forwarding::list(&h, None, false).unwrap();
        assert!(!shared.holders(None, Some(&registry)).any());
        drop(registry);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subscribers_get_a_closing_hint_on_handoff() {
        let dir = scratch("closing");
        let daemon = spawn_daemon(&dir, opts(1, 60_000));
        let mut conn = connect(&dir);
        conn.call("subscribe", json!({"topics": ["inbox", "instances"]})).unwrap();
        let (_newer, h) = hello_at(&dir, &v(2));
        assert!(matches!(h, Hello::Handoff));
        let closing = loop {
            let n = conn.next_notification(Duration::from_secs(3)).unwrap().expect("no closing hint");
            if n.method == "closing" {
                break n;
            }
        };
        assert_eq!(closing.params["reason"], "handoff");
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Handoff);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_daemon_runs_the_web_server_while_enabled_holding_it_and_stops_it_on_exit() {
        let dir = scratch("web-server");
        let config = scratch("web-server-config").join("daemon.config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "# mine\n[web]\nenabled = true\nport = 7699\nreach = [\"local\"]\n").unwrap();
        let spawned: Arc<Mutex<Vec<u16>>> = Arc::default();
        let seen = Arc::clone(&spawned);
        let local = crate::daemon_config::WebReaches::from([crate::daemon_config::WebReach::Local]);
        let web_opts = |spawned: Arc<Mutex<Vec<u16>>>| Options {
            web: crate::daemon_config::WebConfig { enabled: true, port: 7699, reach: Some(local.clone()), ..Default::default() },
            web_spawn: Some(Arc::new(move |port, _, _| {
                spawned.lock().unwrap().push(port);
                let mut cmd = std::process::Command::new("sh");
                cmd.args(["-c", "echo up; exec cat >/dev/null"]);
                Ok(cmd)
            })),
            daemon_config: Some(config.clone()),
            ..opts(1, 50)
        };
        let daemon = spawn_daemon(&dir, web_opts(seen));
        let mut conn = connect(&dir);
        let status = |conn: &mut client::Conn| conn.call("web.status", json!({})).unwrap().result.unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while status(&mut conn)["running"] != true {
            assert!(Instant::now() < deadline, "never ran: {}", status(&mut conn));
            std::thread::sleep(Duration::from_millis(10));
        }
        let up = status(&mut conn);
        crate::serve::dts::assert_matches("WebStatus", &up);
        assert_eq!((&up["enabled"], &up["port"], &up["urls"]), (&json!(true), &json!(7699), &json!(["http://127.0.0.1:7699/"])));
        assert_eq!(up["reaches"], json!(["local"]));
        let pid = up["pid"].as_u64().unwrap() as libc::pid_t;
        drop(conn);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!daemon.is_finished(), "the web server holds the daemon past its idle timeout");

        let mut conn = connect(&dir);
        conn.call("subscribe", json!({"topics": ["web"]})).unwrap();
        let r = conn.call("web.stop", json!({})).unwrap();
        assert_eq!(r.result.as_ref().unwrap()["enabled"], false, "{r:?}");
        let changed = wait_for(&mut conn, "web.changed");
        crate::serve::dts::assert_matches("WebStatus", &changed.params);
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "stopped and reaped");
        let kept = std::fs::read_to_string(&config).unwrap();
        assert_eq!(kept, "# mine\n[web]\nenabled = false\nport = 7699\nreach = [\"local\"]\n");
        let r = conn.call("web.start", json!({"port": 7700})).unwrap();
        assert_eq!((&r.result.as_ref().unwrap()["port"], &r.result.as_ref().unwrap()["reaches"]), (&json!(7700), &json!(["local"])), "{r:?}");
        web_status_until(&mut conn, "running on 7700", |s| s["running"] == true);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "# mine\n[web]\nenabled = true\nport = 7700\nreach = [\"local\"]\n", "the saved reaches");
        conn.call("web.stop", json!({})).unwrap();
        let before = std::fs::read_to_string(&config).unwrap();
        let r = conn.call("web.start", json!({"reaches": ["local", "tailscale"]})).unwrap();
        let refused = r.error.expect("tailscale is refused without the sidecar").message;
        assert_eq!(refused, "the Tailscale sidecar isn't in this build");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), before, "refused before the config is written");
        std::fs::write(&config, "[web]\n").unwrap();
        let r = conn.call("web.start", json!({})).unwrap();
        assert_eq!(r.result.as_ref().unwrap()["reaches"], json!(["local"]), "{r:?}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "[web]\nenabled = true\nreach = [\"local\"]\n", "a start keeps the default it used");
        web_status_until(&mut conn, "running on the default port", |s| s["running"] == true);
        let r = conn.call("web.stop", json!({})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        drop(conn);
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle, "nothing holds it once stopped");
        assert_eq!(*spawned.lock().unwrap(), [7699, 7700, 7690]);

        std::fs::write(&config, "[web]\nenabled = true\n").unwrap();
        let unset = crate::daemon_config::WebConfig { enabled: true, ..Default::default() };
        let daemon = spawn_daemon(&dir, Options { keep_alive: true, web: unset, ..web_opts(Arc::default()) });
        let mut conn = connect(&dir);
        let deadline = Instant::now() + Duration::from_secs(5);
        while status(&mut conn)["running"] != true {
            assert!(Instant::now() < deadline, "never ran");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(status(&mut conn)["reaches"], json!(["local"]), "unset: the default");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "[web]\nenabled = true\nreach = [\"local\"]\n", "the boot start keeps the reaches it used");
        let pid = status(&mut conn)["pid"].as_u64().unwrap() as libc::pid_t;
        conn.call("shutdown", json!({})).unwrap();
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "the daemon's exit stops it");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(config.parent().unwrap());
    }

    #[allow(clippy::type_complexity, reason = "a test's recorded spawns")]
    fn recording_spawn(script: &'static str) -> (crate::serve::web::Spawn, Arc<Mutex<Vec<(u16, String)>>>) {
        let spawned: Arc<Mutex<Vec<(u16, String)>>> = Arc::default();
        let seen = Arc::clone(&spawned);
        let spawn: crate::serve::web::Spawn = Arc::new(move |port, reaches, _| {
            seen.lock().unwrap().push((port, crate::daemon_config::reach_names(reaches)));
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", script]);
            Ok(cmd)
        });
        (spawn, spawned)
    }

    fn sidecar(logged_in: bool, asked: Arc<AtomicUsize>) -> crate::serve::web::Sidecar {
        let logged_in = move || {
            asked.fetch_add(1, Ordering::SeqCst);
            logged_in
        };
        crate::serve::web::Sidecar { built: true, logged_in: Arc::new(logged_in) }
    }

    fn web_status_until(conn: &mut client::Conn, what: &str, cond: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let status = conn.call("web.status", json!({})).unwrap().result.unwrap();
            if cond(&status) {
                return status;
            }
            assert!(Instant::now() < deadline, "never {what}: {status}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_node_logged_in_before_makes_tailscale_the_default_and_its_ready_line_the_address() {
        let dir = scratch("web-tailscale-ready");
        let config = scratch("web-tailscale-ready-config").join("daemon.config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "[web]\n").unwrap();
        let (spawn, spawned) = recording_spawn("echo up; echo connecting; echo 'ready DevSandbox-Mac.tail1.ts.net 100.101.0.7'; exec cat >/dev/null");
        let daemon = spawn_daemon(&dir, Options {
            keep_alive: true,
            web_spawn: Some(spawn),
            web_sidecar: Some(sidecar(true, Arc::default())),
            daemon_config: Some(config.clone()),
            ..opts(1, 50)
        });
        let mut conn = connect(&dir);
        let idle = conn.call("web.status", json!({})).unwrap().result.unwrap();
        assert_eq!(idle["reaches"], json!(["tailscale"]), "logged in before: the default {idle}");
        assert_eq!(idle["choices"][2], json!({"reach": "tailscale", "on": true, "available": true, "why": null, "address": null}));
        assert_eq!(idle["choices"][0]["on"], false, "no localhost unless asked");
        let r = conn.call("web.start", json!({})).unwrap();
        assert_eq!(r.result.as_ref().unwrap()["reaches"], json!(["tailscale"]), "{r:?}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "[web]\nenabled = true\nreach = [\"tailscale\"]\n");
        let up = web_status_until(&mut conn, "ready", |s| s["choices"][2]["address"] != Value::Null);
        crate::serve::dts::assert_matches("WebStatus", &up);
        assert_eq!(*spawned.lock().unwrap(), [(7690, "tailscale".into())]);
        assert_eq!(up["choices"][2], json!({"reach": "tailscale", "on": true, "available": true, "why": null, "address": "https://devsandbox-mac.tail1.ts.net/"}));
        assert_eq!(up["urls"], json!(["https://devsandbox-mac.tail1.ts.net/"]));
        let stopped = conn.call("web.stop", json!({})).unwrap().result.unwrap();
        assert_eq!((&stopped["choices"][2]["address"], &stopped["urls"]), (&Value::Null, &json!([])), "idle once the run ends");
        conn.call("shutdown", json!({})).unwrap();
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(config.parent().unwrap());
    }

    fn boot_keys(tag: &str, file: &str, inherited: Option<&str>) -> Vec<Option<String>> {
        let dir = scratch(&format!("web-boot-key-{tag}"));
        let config = scratch(&format!("web-boot-key-{tag}-config")).join("daemon.config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, file).unwrap();
        let keys: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
        let seen = Arc::clone(&keys);
        let spawn: crate::serve::web::Spawn = Arc::new(move |_, _, auth_key| {
            seen.lock().unwrap().push(auth_key.map(|k| k.0.clone()));
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", "echo up; exec cat >/dev/null"]);
            Ok(cmd)
        });
        let daemon = spawn_daemon(&dir, Options {
            keep_alive: true,
            web: crate::daemon_config::load_from(&config).unwrap().web,
            web_spawn: Some(spawn),
            web_sidecar: Some(sidecar(true, Arc::default())),
            web_inherited_auth_key: inherited.map(|k| crate::daemon_config::AuthKey(k.into())),
            daemon_config: Some(config.clone()),
            ..opts(1, 50)
        });
        let mut conn = connect(&dir);
        web_status_until(&mut conn, "running", |s| s["running"] == true);
        conn.call("web.stop", json!({})).unwrap();
        conn.call("shutdown", json!({})).unwrap();
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(config.parent().unwrap());
        keys.lock().unwrap().clone()
    }

    #[test]
    fn the_boot_start_passes_the_configs_auth_key_else_the_inherited_one() {
        let on = "[web]\nenabled = true\nreach = [\"tailscale\"]\n";
        let with_key = format!("{on}tailscale-auth-key = \"tskey-file\"\n");
        assert_eq!(boot_keys("file", &with_key, Some("tskey-env")), [Some("tskey-file".to_string())]);
        assert_eq!(boot_keys("env", on, Some("tskey-env")), [Some("tskey-env".to_string())]);
        assert_eq!(boot_keys("none", on, None), [None]);
    }

    #[test]
    fn a_web_start_passes_the_auth_key_the_file_has_now() {
        let dir = scratch("web-auth-key");
        let config = scratch("web-auth-key-config").join("daemon.config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "[web]\n").unwrap();
        let keys: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
        let seen = Arc::clone(&keys);
        let spawn: crate::serve::web::Spawn = Arc::new(move |_, _, auth_key| {
            seen.lock().unwrap().push(auth_key.map(|k| k.0.clone()));
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", "echo up; exec cat >/dev/null"]);
            Ok(cmd)
        });
        let daemon = spawn_daemon(&dir, Options {
            keep_alive: true,
            web_spawn: Some(spawn),
            web_sidecar: Some(sidecar(true, Arc::default())),
            daemon_config: Some(config.clone()),
            ..opts(1, 50)
        });
        let mut conn = connect(&dir);
        std::fs::write(&config, "[web]\ntailscale-auth-key = \"tskey-auth-now\"\n").unwrap();
        let r = conn.call("web.start", json!({"reaches": ["tailscale"]})).unwrap().result.unwrap();
        assert!(!r.to_string().contains("tskey-"), "{r}");
        web_status_until(&mut conn, "running", |s| s["running"] == true);
        assert_eq!(*keys.lock().unwrap(), [Some("tskey-auth-now".to_string())]);
        assert!(std::fs::read_to_string(&config).unwrap().starts_with("[web]\ntailscale-auth-key = \"tskey-auth-now\"\n"));
        conn.call("web.stop", json!({})).unwrap();
        conn.call("shutdown", json!({})).unwrap();
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(config.parent().unwrap());
    }

    #[test]
    fn a_boot_on_a_saved_reach_never_reads_the_nodes_state() {
        let dir = scratch("web-tailscale-quiet");
        let config = scratch("web-tailscale-quiet-config").join("daemon.config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "[web]\nenabled = true\nreach = [\"local\", \"network\"]\n").unwrap();
        let (spawn, spawned) = recording_spawn("echo up; exec cat >/dev/null");
        let asked: Arc<AtomicUsize> = Arc::default();
        let web = crate::daemon_config::load_from(&config).unwrap().web;
        let daemon = spawn_daemon(&dir, Options {
            keep_alive: true,
            web,
            web_spawn: Some(spawn),
            web_sidecar: Some(sidecar(true, asked.clone())),
            daemon_config: Some(config.clone()),
            ..opts(1, 50)
        });
        let mut conn = connect(&dir);
        web_status_until(&mut conn, "running", |s| s["running"] == true);
        assert_eq!(*spawned.lock().unwrap(), [(7690, "local, network".into())]);
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        conn.call("shutdown", json!({})).unwrap();
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(config.parent().unwrap());
    }

    #[test]
    fn a_boot_on_a_saved_tailscale_without_the_sidecar_starts_nothing_and_says_why() {
        let dir = scratch("web-tailscale-absent");
        let config = scratch("web-tailscale-absent-config").join("daemon.config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let saved = "[web]\nenabled = true\nreach = [\"local\", \"tailscale\"]\n";
        std::fs::write(&config, saved).unwrap();
        let (spawn, spawned) = recording_spawn("echo up; exec cat >/dev/null");
        let web = crate::daemon_config::load_from(&config).unwrap().web;
        let daemon = spawn_daemon(&dir, Options {
            keep_alive: true,
            web,
            web_spawn: Some(spawn),
            web_sidecar: Some(crate::serve::web::Sidecar { built: false, logged_in: Arc::new(|| false) }),
            daemon_config: Some(config.clone()),
            ..opts(1, 50)
        });
        let mut conn = connect(&dir);
        let status = conn.call("web.status", json!({})).unwrap().result.unwrap();
        assert_eq!(
            (&status["enabled"], &status["running"], &status["reaches"], &status["error"]),
            (&json!(false), &json!(false), &json!(["local", "tailscale"]), &json!(crate::serve::web::NO_SIDECAR))
        );
        assert_eq!(status["choices"].as_array().unwrap().len(), 2, "{status}");
        std::thread::sleep(Duration::from_millis(100));
        assert!(spawned.lock().unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), saved, "the config untouched");
        conn.call("shutdown", json!({})).unwrap();
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(config.parent().unwrap());
    }

    #[test]
    fn tailscale_starts_before_its_node_has_logged_in_and_shows_where_to_log_it_in() {
        let dir = scratch("web-tailscale");
        let config = scratch("web-tailscale-config").join("daemon.config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "[web]\n").unwrap();
        let (spawn, spawned) = recording_spawn("echo up; echo 'needs-login https://login.tailscale.com/a/1f2e3d'; exec cat >/dev/null");
        let daemon = spawn_daemon(&dir, Options {
            keep_alive: true,
            web_spawn: Some(spawn),
            web_sidecar: Some(sidecar(false, Arc::default())),
            daemon_config: Some(config.clone()),
            ..opts(1, 50)
        });
        let mut conn = connect(&dir);
        let idle = conn.call("web.status", json!({})).unwrap().result.unwrap();
        assert_eq!(idle["reaches"], json!(["local"]), "never logged in: this machine {idle}");
        let r = conn.call("web.start", json!({"reaches": ["tailscale", "local"]})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let up = web_status_until(&mut conn, "asking for a login", |s| s["choices"][2]["why"] != Value::Null);
        assert_eq!(
            up["choices"][2],
            json!({"reach": "tailscale", "on": true, "available": true, "why": "log in at https://login.tailscale.com/a/1f2e3d", "address": null})
        );
        assert_eq!((&up["running"], &up["error"], &up["urls"]), (&json!(true), &Value::Null, &json!(["http://127.0.0.1:7690/"])));
        assert_eq!(*spawned.lock().unwrap(), [(7690, "local, tailscale".into())]);
        conn.call("web.stop", json!({})).unwrap();
        conn.call("shutdown", json!({})).unwrap();
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(config.parent().unwrap());
    }

    #[test]
    fn concurrent_web_starts_and_stops_leave_the_config_and_the_server_agreeing() {
        let store = scratch("web-switch");
        let mut shared = Shared::new(v(1), store.join("inbox.json"), store.join("state.toml"), fake_join());
        let config = store.join("daemon.config.toml");
        shared.daemon_config = Some(config.clone());
        let shared = Arc::new(shared);
        let spawn: crate::serve::web::Spawn = Arc::new(|_, _, _| {
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", "echo up; exec cat >/dev/null"]);
            Ok(cmd)
        });
        start_web(&shared, &Options { web_spawn: Some(spawn), ..opts(1, 50) });
        for round in 0..5 {
            let callers: Vec<_> = (0..6)
                .map(|i| {
                    let shared = Arc::clone(&shared);
                    std::thread::spawn(move || {
                        let server: &dyn api::WebServing = &*shared;
                        if (i + round) % 2 == 0 { server.start(Some(7690 + i as u16 % 2), None) } else { server.stop() }.unwrap();
                    })
                })
                .collect();
            for c in callers {
                c.join().unwrap();
            }
            let enabled = crate::daemon_config::load_from(&config).unwrap().web.enabled;
            assert_eq!(enabled, shared.web.get().unwrap().wanted(), "round {round}");
        }
        shared.web.get().unwrap().stop();
        let _ = std::fs::remove_dir_all(&store);
    }

    #[test]
    fn shutdown_answers_drains_and_exits() {
        let dir = scratch("shutdown");
        let daemon = spawn_daemon(&dir, Options { keep_alive: true, ..opts(1, 50) });
        let mut sub = connect(&dir);
        sub.call("subscribe", json!({"topics": ["instances"]})).unwrap();
        let (mut idle_client, _) = hello_at(&dir, &v(1));

        let started = Instant::now();
        let mut conn = connect(&dir);
        let r = conn.call("shutdown", json!({})).unwrap();
        assert_eq!(r.result, Some(json!({"ok": true})), "{r:?}");
        assert!(endpoint::connect(&dir).is_err(), "the answer goes out once nothing answers on the socket any more");
        let closing = wait_for(&mut sub, "closing");
        assert_eq!(closing.params, json!({"reason": "shutdown"}));
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        assert!(started.elapsed() < DRAIN_TIMEOUT, "idle connections are closed, not waited out");
        let mut buf = [0u8; 1];
        assert_eq!(idle_client.read(&mut buf).unwrap(), 0);
        assert!(!endpoint::socket_path(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn npm_typings_match_every_notification() {
        use crate::serve::dts;
        let mut p = Pending {
            inbox: Some(1),
            shown: Some(("disp".into(), "disp: hi".into())),
            instances: true,
            forwards: true,
            forwards_status: Some("forwarding".into()),
            closing: Some("idle"),
            web: Some(serde_json::to_value(api::WebServing::status(&*bare_shared("web-typings"))).unwrap()),
            ..Pending::default()
        };
        let dir = PathBuf::from("/cfg");
        let list = fake_join()(&dir, &crate::snapshot::RuntimeView::disk());
        p.snapshots.insert(dir.clone(), snapshots::params(&dir, &list).unwrap());
        let notes = p.take();
        assert_eq!(notes.len(), 8, "a Pending flag isn't covered here");
        for n in notes {
            let ty = dts::prop_type("ApiEvents", &n.method)
                .unwrap_or_else(|| panic!("index.d.ts `ApiEvents` lacks `'{}'`", n.method));
            if ty == "{}" {
                assert_eq!(n.params, json!({}), "{}", n.method);
            } else {
                dts::assert_matches(&ty, &n.params);
            }
        }
        let machine = snapshots::Machine { name: "m".into(), target: Some("me@m".into()), ..Default::default() };
        let merged = snapshots::merge(&snapshots::params(&dir, &list).unwrap(), &[machine], None, &Default::default(), &Default::default());
        dts::assert_matches(&dts::prop_type("ApiEvents", "instances.snapshot").unwrap(), &merged);
        dts::assert_matches("SnapshotMachine", &merged["machines"][0]);
    }

    fn verb_daemon(tag: &str, idle_ms: u64, script: &str) -> (PathBuf, PathBuf, JoinHandle<Result<Exit>>) {
        let dir = scratch(tag);
        let (runner, root) = verbs::tests::script_runner(tag, script);
        let daemon = spawn_daemon(&dir, Options { verbs: Some(runner), ..opts(1, idle_ms) });
        (dir, root, daemon)
    }

    fn verb_line(id: u64, method: &str, root: &Path, extra: Value) -> String {
        let mut params = json!({"root": root, "env": {"PATH": std::env::var("PATH").unwrap_or_default()}});
        params.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        format!("{}\n", json!({"id": id, "method": method, "params": params}))
    }

    fn wait_file(path: &Path, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while !path.exists() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    const VERB_SCRIPT: &str = r#"go() { i=0; while [ ! -e "$DIR/go" ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done; }
    case "$*" in
        *slow*) trap 'echo int > "$DIR/int"; exit 130' INT; echo ready; go; touch "$DIR/done" ;;
        *start*) go; touch "$DIR/started" ;;
        *) echo "hi $*"; echo 'Error: nope' >&2; exit 2 ;;
    esac"#;

    #[test]
    fn verbs_stream_over_the_socket_and_a_hang_up_cancels() {
        let (dir, root, daemon) = verb_daemon("verb-sock", 200, VERB_SCRIPT);
        let (stream, _) = hello_at(&dir, &v(1));
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let lines = verb_line(1, "stop", &root, json!({"instance": "fast"})) + r#"{"id":2,"method":"nope"}"# + "\n";
        writer.write_all(lines.as_bytes()).unwrap();
        let mut seen = Vec::new();
        let answer = loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("id").is_some() {
                break msg;
            }
            seen.push(msg);
        };
        assert_eq!(answer["id"], 1);
        assert_eq!(answer["error"], json!({"code": "failed", "message": "nope", "data": {"exit": 2, "instance": null}}));
        let out: String = seen
            .iter()
            .filter(|n| n["method"] == "output" && n["params"]["stream"] == "stdout")
            .map(|n| n["params"]["data"].as_str().unwrap())
            .collect();
        assert!(out.starts_with("hi --in-process -C "), "{out}");
        assert!(seen.iter().all(|n| n["params"]["request"] == 1), "{seen:?}");
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["error"]["code"], "unknown-method");

        writer.write_all(verb_line(3, "stop", &root, json!({"instance": "slow"})).as_bytes()).unwrap();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line.contains("ready") {
                break;
            }
        }
        drop((reader, writer));
        assert!(wait_file(&root.join("int"), Duration::from_secs(3)), "no SIGINT");
        assert!(!root.join("done").exists());
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn helper_call_streams_records_and_a_hang_up_cancels() {
        use crate::devsbd::proto::caps;
        use crate::serve::helper::tests::{Fake, logged, respond};
        let dir = scratch("helper-call");
        let state_dir = scratch("helper-call-state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let state = state_dir.join("state.toml");
        std::fs::write(
            &state,
            "[instance.web]\nsandbox = \"web\"\ncontainer = \"devsandbox-hc-web\"\nfolder = \"/w\"\nworkspace = \"/w\"\ncreated_unix = 1\n",
        )
        .unwrap();
        let fake = Fake::default();
        fake.add("devsandbox-hc-web", caps::RPC, 1, respond);
        let client = helper::HelperClient::new(fake, crate::serve::helper::tests::log);
        let daemon = spawn_daemon(&dir, Options { helper: Some(client), state: Some(state), ..opts(1, 200) });
        let (stream, _) = hello_at(&dir, &v(1));
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let line = |id: u64, params: Value| format!("{}\n", json!({"id": id, "method": "helper.call", "params": params}));
        let lines = line(1, json!({"instance": "web", "method": "chatty"}))
            + &line(2, json!({"instance": "nope", "method": "chatty"}))
            + &line(3, json!({"instance": "web", "method": "x", "machine": "box"}));
        writer.write_all(lines.as_bytes()).unwrap();
        let mut next = || {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        };
        let mut notes = Vec::new();
        let answer = loop {
            let msg = next();
            if msg.get("id").is_some() {
                break msg;
            }
            notes.push(msg);
        };
        assert_eq!(answer, json!({"id": 1, "result": {"exit": 3}}));
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(notes[0], json!({"method": "helper.record", "params": {"request": 1, "record": "stdout", "data": "hi\n"}}));
        assert_eq!(next()["error"]["code"], "not-found");
        assert_eq!(next()["error"]["code"], "invalid");
        assert!(logged("helper devsandbox-hc-web: chatty from api:test: exit 3"), "caller is the connection's client");

        writer.write_all(line(4, json!({"instance": "web", "method": "hang"})).as_bytes()).unwrap();
        assert_eq!(next()["params"]["data"], "working");
        drop((reader, writer));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !logged("helper devsandbox-hc-web: hang from api:test: cancelled") {
            assert!(Instant::now() < deadline, "not cancelled");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn endpoint_open_refuses_or_hands_the_connection_to_the_endpoint() {
        use crate::devsbd::proto::caps;
        use crate::serve::helper::tests::{Fake, respond};
        let dir = scratch("endpoint-open");
        let state_dir = scratch("endpoint-open-state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let state = state_dir.join("state.toml");
        let instance = |name: &str| {
            format!(
                "[instance.{name}]\nsandbox = \"web\"\ncontainer = \"devsandbox-eo-{name}\"\nfolder = \"/w\"\nworkspace = \"/w\"\ncreated_unix = 1\n\
                 [[instance.{name}.endpoints]]\nname = \"echo\"\nsocket = \"/run/echo.sock\"\n\
                 [[instance.{name}.endpoints]]\nname = \"gone\"\nsocket = \"/run/gone.sock\"\n\
                 [[instance.{name}.endpoints]]\nname = \"bare\"\nsocket = \"/run/echo.sock\"\ncaller = \"none\"\n\
                 [[instance.{name}.endpoints]]\nname = \"agent\"\ncommand = [\"/bin/cat\"]\n"
            )
        };
        std::fs::write(&state, instance("web") + &instance("old") + &instance("down") + &instance("socky")).unwrap();
        let fake = Fake::default();
        fake.add("devsandbox-eo-web", caps::RPC | caps::ENDPOINT | caps::ENDPOINT_COMMAND, 1, respond);
        fake.add("devsandbox-eo-old", caps::RPC, 1, respond);
        fake.add("devsandbox-eo-socky", caps::RPC | caps::ENDPOINT, 1, respond);
        let client = helper::HelperClient::new(fake, crate::serve::helper::tests::log);
        let daemon = spawn_daemon(&dir, Options { helper: Some(client), state: Some(state), ..opts(1, 200) });

        let (stream, _) = hello_at(&dir, &v(1));
        let mut c = BufReader::new(stream);
        let code = |c: &mut BufReader<Stream>, params: Value| ask(c, "endpoint.open", params).0["error"]["code"].clone();
        let mut code_of = |params: Value| code(&mut c, params);
        assert_eq!(code_of(json!({"instance": "nope", "name": "echo"})), "not-found");
        assert_eq!(code_of(json!({"instance": "web", "name": "nope"})), "no-endpoint");
        assert_eq!(code_of(json!({"instance": "web", "name": "echo", "machine": "box"})), "failed", "no link to `box`");
        assert_eq!(code_of(json!({"instance": "down", "name": "echo", "start": false})), "not-running");
        assert_eq!(code_of(json!({"instance": "old", "name": "echo"})), "unsupported");
        assert_eq!(code_of(json!({"instance": "web", "name": "gone"})), "failed");
        assert_eq!(code_of(json!({"instance": "socky", "name": "agent"})), "unsupported", "no ENDPOINT_COMMAND");
        assert_eq!(ask(&mut c, "subscribe", json!({"topics": ["instances"]})).0["result"], json!({"ok": true}));
        assert_eq!(code(&mut c, json!({"instance": "web", "name": "echo"})), "invalid", "subscribed");
        drop(c);

        let (stream, _) = hello_at(&dir, &v(1));
        let mut c = BufReader::new(stream);
        let open = json!({"id": 1, "method": "endpoint.open", "params": {"instance": "web", "name": "echo"}});
        let lines = format!("{open}\n{}\n", json!({"id": 2, "method": "nope"}));
        c.get_ref().write_all(lines.as_bytes()).unwrap();
        let mut line = String::new();
        c.read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["error"]["code"], "invalid", "{line}");
        drop(c);

        let (stream, _) = hello_at(&dir, &v(1));
        let mut c = BufReader::new(stream);
        assert_eq!(ask(&mut c, "endpoint.open", json!({"instance": "web", "name": "echo"})).0["result"], json!({"ok": true}));
        writeln!(c.get_ref(), "{{\"caller\":\"instance:spoof\"}}").unwrap();
        c.get_ref().shutdown(Shutdown::Write).unwrap();
        let mut echoed = String::new();
        c.read_to_string(&mut echoed).unwrap();
        assert_eq!(echoed, "{\"caller\":\"user\"}\n{\"caller\":\"instance:spoof\"}\n", "ours first, theirs only after");
        drop(c);

        let (stream, _) = hello_at(&dir, &v(1));
        let mut c = BufReader::new(stream);
        assert_eq!(ask(&mut c, "endpoint.open", json!({"instance": "web", "name": "bare"})).0["result"], json!({"ok": true}));
        c.get_ref().write_all(b"GET / HTTP/1.1\r\n").unwrap();
        c.get_ref().shutdown(Shutdown::Write).unwrap();
        let mut echoed = String::new();
        c.read_to_string(&mut echoed).unwrap();
        assert_eq!(echoed, "GET / HTTP/1.1\r\n", "a `caller = none` endpoint reads the client's bytes first");
        drop(c);

        let (stream, _) = hello_at(&dir, &v(1));
        let mut c = BufReader::new(stream);
        assert_eq!(ask(&mut c, "endpoint.open", json!({"instance": "web", "name": "agent"})).0["result"], json!({"ok": true}));
        c.get_ref().write_all(b"ping\n").unwrap();
        c.get_ref().shutdown(Shutdown::Write).unwrap();
        let mut echoed = String::new();
        c.read_to_string(&mut echoed).unwrap();
        assert_eq!(echoed, "/w - [] user\nping\n", "a command endpoint gets its caller in the request, no caller line");
        drop(c);

        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn endpoint_open_on_a_machine_opens_its_fleet_stream() {
        use crate::serve::fleet::endpoint::{Request, answer_line, read_request};
        let dir = scratch("endpoint-remote");
        std::fs::create_dir_all(&dir).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(endpoint::fleet_socket(&dir, "box")).unwrap();
        let (seen, saw) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for member in listener.incoming().flatten() {
                let mut channel = [0u8; 1];
                (&member).read_exact(&mut channel).unwrap();
                let request = read_request(&mut &member).unwrap();
                std::thread::sleep(Duration::from_millis(50));
                member.set_nonblocking(true).unwrap();
                let early = (&member).read(&mut [0u8; 1]).map_err(|e| e.kind());
                member.set_nonblocking(false).unwrap();
                let instance = request.instance.clone();
                seen.send((channel[0], request, early)).unwrap();
                match instance.as_str() {
                    "far" => {
                        (&member).write_all((answer_line(&Ok(())) + "hello\n").as_bytes()).unwrap();
                        std::thread::sleep(REMOTE_ANSWER_TICK + Duration::from_millis(300));
                        (&member).write_all(b"late\n").unwrap();
                        let _ = std::io::copy(&mut &member, &mut &member);
                        let _ = member.shutdown(Shutdown::Write);
                    }
                    "old" => {}
                    "hang" => {
                        let mut rest = Vec::new();
                        let _ = (&member).read_to_end(&mut rest);
                        seen.send((0, Request { instance: "closed".into(), name: String::new(), start: false }, Ok(rest.len()))).unwrap();
                    }
                    _ => {
                        let refused = api::ApiError::not_found(format!("no instance `{instance}`"));
                        (&member).write_all(answer_line(&Err(refused)).as_bytes()).unwrap();
                    }
                }
            }
        });
        let daemon = spawn_daemon(&dir, opts(1, 200));
        let open = |instance: &str, machine: &str| json!({"instance": instance, "name": "zidane", "machine": machine});

        let (stream, _) = hello_at(&dir, &v(1));
        let mut c = BufReader::new(stream);
        assert_eq!(ask(&mut c, "endpoint.open", open("far", "box")).0["result"], json!({"ok": true}));
        let (channel, request, early) = saw.recv().unwrap();
        assert_eq!(channel, crate::devsbd::proto::channel::ENDPOINT);
        assert_eq!(request, Request { instance: "far".into(), name: "zidane".into(), start: true });
        assert_eq!(early, Err(std::io::ErrorKind::WouldBlock), "nothing sent past the request before the answer");
        c.get_ref().write_all(b"ping\n").unwrap();
        c.get_ref().shutdown(Shutdown::Write).unwrap();
        let mut echoed = String::new();
        c.read_to_string(&mut echoed).unwrap();
        assert_eq!(
            echoed, "hello\nlate\nping\n",
            "the member's bytes sent with its answer (none read with it), one past the answer's read tick, then ours both ways"
        );
        drop(c);

        let (stream, _) = hello_at(&dir, &v(1));
        let mut c = BufReader::new(stream);
        let (refused, _) = ask(&mut c, "endpoint.open", open("nope", "box"));
        assert_eq!(refused["error"], json!({"code": "not-found", "message": "box: no instance `nope`"}), "relayed with its code");
        let _ = saw.recv().unwrap();
        let (old, _) = ask(&mut c, "endpoint.open", open("old", "box"));
        assert_eq!(old["error"]["code"], "failed", "closed unanswered: an older member, or a link or daemon gone");
        assert!(old["error"]["message"].as_str().unwrap().contains("closed the endpoint stream unanswered"), "{old}");
        let _ = saw.recv().unwrap();
        let (down, _) = ask(&mut c, "endpoint.open", open("far", "gone"));
        assert_eq!(down["error"]["code"], "failed");
        assert!(down["error"]["message"].as_str().unwrap().starts_with("gone: unreachable: "), "{down}");
        assert_eq!(ask(&mut c, "endpoint.open", open("far", "a/b")).0["error"]["code"], "invalid");
        drop(c);

        let (stream, _) = hello_at(&dir, &v(1));
        writeln!(&stream, "{}", json!({"id": 1, "method": "endpoint.open", "params": open("hang", "box")})).unwrap();
        assert_eq!(saw.recv().unwrap().1.instance, "hang");
        drop(stream);
        let (_, closed, sent) = saw.recv_timeout(Duration::from_secs(5)).expect("the member's stream stayed open");
        assert_eq!((closed.instance.as_str(), sent), ("closed", Ok(0)), "the client's hang-up drops the open");

        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_detached_held_verb_survives_a_hang_up() {
        let (dir, root, daemon) = verb_daemon("verb-held-detach", 150, VERB_SCRIPT);
        let (stream, _) = hello_at(&dir, &v(1));
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        writer.write_all(verb_line(1, "stop", &root, json!({"instance": "slow", "detach": true})).as_bytes()).unwrap();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(!line.contains(r#""id":1"#), "answered early: {line}");
            if line.contains("ready") {
                break;
            }
        }
        drop((reader, writer));
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(root.join("go"), "").unwrap();
        assert!(wait_file(&root.join("done"), Duration::from_secs(5)), "the verb didn't finish");
        assert!(!root.join("int").exists(), "SIGINTed");
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_detached_verb_holds_the_daemon_until_reaped() {
        let (dir, root, daemon) = verb_daemon("verb-hold", 150, VERB_SCRIPT);
        let mut conn = connect(&dir);
        let env = json!({"PATH": std::env::var("PATH").unwrap_or_default()});
        let r = conn.call("start", json!({"root": root, "env": env, "all": true, "detach": true})).unwrap();
        assert_eq!(r.result, Some(json!({"instance": null, "detached": true})), "{r:?}");
        drop(conn);
        std::thread::sleep(Duration::from_millis(600));
        assert!(!daemon.is_finished(), "idled out with a verb in flight");
        assert!(!root.join("started").exists());
        std::fs::write(root.join("go"), "").unwrap();
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        assert!(root.join("started").exists(), "exited before the verb did");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_drain_leaves_a_verb_running() {
        let (dir, root, daemon) = verb_daemon("verb-drain", 60_000, VERB_SCRIPT);
        let (stream, _) = hello_at(&dir, &v(1));
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        writer.write_all(verb_line(1, "stop", &root, json!({"instance": "slow"})).as_bytes()).unwrap();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line.contains("ready") {
                break;
            }
        }
        let started = Instant::now();
        let r = connect(&dir).call("shutdown", json!({})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        assert!(started.elapsed() < Duration::from_millis(1500), "the drain neither waits the verb out nor cancels it: {:?}", started.elapsed());
        let mut rest = String::new();
        let _ = reader.read_to_string(&mut rest);
        assert!(!rest.contains("\"id\":1"), "answered: {rest}");
        std::fs::write(root.join("go"), "").unwrap();
        assert!(wait_file(&root.join("done"), Duration::from_secs(4)), "the verb didn't finish");
        assert!(!root.join("int").exists(), "the drain cancelled it");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_predecessors_live_verb_is_adopted_and_holds_until_it_exits() {
        let tag = "verb-adopt";
        let dir = scratch(tag);
        let (runner, root) = verbs::tests::script_runner(tag, "exit 0");
        let spool = runner.spool.clone();
        std::fs::create_dir_all(&spool).unwrap();
        let mut live = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let mut dead = std::process::Command::new("true").spawn().unwrap();
        dead.wait().unwrap();
        let files = |pid: u32| [spool.join(format!("{pid}.out")), spool.join(format!("{pid}.err"))];
        for path in files(live.id()).iter().chain(&files(dead.id())) {
            std::fs::write(path, "x").unwrap();
        }
        let daemon = spawn_daemon(&dir, Options { verbs: Some(runner), ..opts(1, 150) });
        let _ = hello_at(&dir, &v(1));
        assert!(files(dead.id()).iter().all(|p| !p.exists()), "a dead verb's files were kept");
        std::thread::sleep(Duration::from_millis(500));
        assert!(!daemon.is_finished(), "idled out with an adopted verb running");
        assert!(files(live.id()).iter().all(|p| p.exists()));
        live.kill().unwrap();
        live.wait().unwrap();
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        assert!(files(live.id()).iter().all(|p| !p.exists()), "an adopted verb's files were kept");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_connected_client_holds_and_keep_alive_never_idles() {
        let dir = scratch("hold");
        let daemon = spawn_daemon(&dir, opts(1, 150));
        let (conn, _) = hello_at(&dir, &v(1));
        std::thread::sleep(Duration::from_millis(500));
        assert!(!daemon.is_finished(), "exited while a client was connected");
        drop(conn);
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);

        let keep = Options { keep_alive: true, ..opts(1, 50) };
        let daemon = spawn_daemon(&dir, keep);
        let _ = hello_at(&dir, &v(1));
        std::thread::sleep(Duration::from_millis(400));
        assert!(!daemon.is_finished(), "keep-alive daemon idled out");
        let (_c, h) = hello_at(&dir, &v(2));
        assert!(matches!(h, Hello::Handoff));
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Handoff);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_attached_connection_gets_the_trust_table() {
        use crate::serve::fleet::member::{self, Member};
        let dir = scratch("attach");
        let data = scratch("attach-data");
        let (own, other) = (data.join("own"), data.join("other"));
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let (own, other) = (std::fs::canonicalize(own).unwrap(), std::fs::canonicalize(other).unwrap());
        let state = data.join("state.toml");
        let instance = "[instance.w]\ninstance_id = \"id-w\"\nsandbox = \"web\"\ncontainer = \"devsandbox-w\"\n\
                        folder = \"/w\"\nworkspace = \"/w\"\ncreated_unix = 1\n";
        std::fs::write(&state, format!("{instance}config_dir = {:?}\n", own.to_str().unwrap())).unwrap();
        let options = Options { state: Some(state), member: Some(data.join("member.toml")), ..opts(1, 150) };
        let daemon = spawn_daemon(&dir, options);
        let (hold, _) = hello_at(&dir, &v(1));

        let (mut stream, answer) = attach_raw(&dir, json!({"peer": "lap.local", "channel": "api", "key": attach_key()}), b"");
        assert_eq!(answer["result"]["trust"], "worker", "{answer}");
        let Hello::Ready(hello) = client::hello(&mut stream, &v(1), "machine-link").unwrap() else { panic!("no hello") };
        let mut conn = client::Conn::new(stream, hello).unwrap();
        let code = |conn: &mut client::Conn, method: &str, params: Value| conn.call(method, params).unwrap().error.map(|e| e.code);

        assert_eq!(code(&mut conn, "member.get", json!({})), Some("denied".into()));
        let allow = json!({"allow": {"gpus": true, "privileged": true, "binds_add": ["/"]}});
        assert_eq!(code(&mut conn, "member.set", allow.clone()), Some("denied".into()));
        let lent = || member::load(&data.join("member.toml")).unwrap().unwrap_or_default().allow;
        assert_eq!(lent(), Default::default(), "nothing written");
        assert_eq!(code(&mut conn, "instances.list", json!({"dir": own, "depth": "disk"})), None, "an own root");
        assert_eq!(code(&mut conn, "instances.list", json!({"dir": other, "depth": "disk"})), Some("denied".into()));
        assert_eq!(code(&mut conn, "machines.list", json!({})), Some("denied".into()));
        assert_eq!(code(&mut conn, "link.attach", json!({"peer": "again", "channel": "api", "key": attach_key()})), Some("denied".into()), "one-way");
        for (peer, hash) in [("lap.local", "0123456789abcdef"), ("other", "fedcba9876543210")] {
            std::fs::create_dir_all(data.join("fleet").join(peer).join("roots").join(hash)).unwrap();
        }
        let r = conn.call("code.haves", json!({"repos": ["00000000000000aa"]})).unwrap();
        assert_eq!(r.result, Some(json!({"roots": ["0123456789abcdef"], "tips": {}})), "{r:?}");
        assert_eq!(code(&mut conn, "code.haves", json!({"repos": ["../x"]})), Some("invalid".into()));

        member::write_for_test(&data.join("member.toml"), &Member { trust: crate::worker_policy::Trust::Full, ..Default::default() });
        assert_eq!(code(&mut conn, "machines.list", json!({})), None);
        assert_eq!(code(&mut conn, "instances.list", json!({"dir": other, "depth": "disk"})), None);
        assert_eq!(code(&mut conn, "member.get", json!({})), Some("denied".into()));
        assert_eq!(code(&mut conn, "member.set", allow.clone()), Some("denied".into()), "not under `full` either");
        assert_eq!(lent(), Default::default(), "nothing written");
        assert_eq!(code(&mut conn, "membership.get", json!({})), Some("denied".into()));
        assert_eq!(code(&mut conn, "link.attach", json!({"peer": "again", "channel": "api", "key": attach_key()})), Some("denied".into()));
        let r = conn.call("code.haves", json!({"repos": []})).unwrap();
        assert_eq!(r.result, Some(json!({"roots": ["0123456789abcdef"], "tips": {}})), "full: still its own fleet root: {r:?}");
        drop(conn);

        let mut plain = connect(&dir);
        assert_eq!(code(&mut plain, "link.attach", json!({"peer": "", "channel": "api", "key": attach_key()})), Some("invalid".into()));
        assert_eq!(code(&mut plain, "link.attach", json!({"peer": "lap"})), Some("invalid".into()));
        assert_eq!(code(&mut plain, "link.attach", json!({"peer": "lap", "channel": "api"})), Some("invalid".into()));
        assert_eq!(code(&mut plain, "member.get", json!({})), None, "still a local client");
        assert_eq!(code(&mut plain, "member.set", allow), None, "a local client sets them");
        assert!(lent().gpus && lent().privileged);
        assert_eq!(code(&mut plain, "code.haves", json!({"repos": []})), Some("denied".into()), "a local client has no fleet root");
        drop((plain, hold));
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&data);
    }

    fn attach_key() -> String {
        use crate::serve::fleet::identity::{Signer, SigningKey};
        SigningKey::from_seed([7; 32]).public_key().to_string()
    }

    fn attach_raw(dir: &Path, params: Value, extra: &[u8]) -> (Stream, Value) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            if let Ok(s) = endpoint::connect(dir) {
                break s;
            }
            assert!(Instant::now() < deadline, "daemon never listened");
            std::thread::sleep(Duration::from_millis(20));
        };
        let line = format!("{}\n", json!({"id": 0, "method": "link.attach", "params": params}));
        stream.write_all(&[line.as_bytes(), extra].concat()).unwrap();
        let mut answer = Vec::new();
        let mut byte = [0u8; 1];
        while stream.read(&mut byte).unwrap() == 1 && byte[0] != b'\n' {
            answer.push(byte[0]);
        }
        (stream, serde_json::from_slice(&answer).unwrap())
    }

    fn attach_fixture(data: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let (own, other) = (data.join("own"), data.join("other"));
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let (own, other) = (std::fs::canonicalize(own).unwrap(), std::fs::canonicalize(other).unwrap());
        let state = data.join("state.toml");
        let instance = "[instance.w]\ninstance_id = \"id-w\"\nsandbox = \"web\"\ncontainer = \"devsandbox-w\"\n\
                        folder = \"/w\"\nworkspace = \"/w\"\ncreated_unix = 1\n";
        let endpoint = "[[instance.w.endpoints]]\nname = \"echo\"\nsocket = \"/run/echo.sock\"\n";
        std::fs::write(&state, format!("{instance}config_dir = {:?}\n{endpoint}", own.to_str().unwrap())).unwrap();
        (state, own, other)
    }

    #[test]
    fn a_channel_attach_is_the_peers_with_its_fleet_root() {
        let dir = scratch("attach-ch");
        let data = scratch("attach-ch-data");
        std::fs::create_dir_all(&data).unwrap();
        let (state, own, other) = attach_fixture(&data);
        let options = Options { state: Some(state), member: Some(data.join("member.toml")), ..opts(1, 150) };
        let daemon = spawn_daemon(&dir, options);
        let (hold, _) = hello_at(&dir, &v(1));
        let fleet = data.join("fleet/control_plane");

        let (mut stream, answer) = attach_raw(&dir, json!({"peer": "control_plane", "channel": "api", "key": attach_key()}), b"");
        assert_eq!(answer, json!({"id": 0, "result": {"ok": true, "trust": "worker"}}));
        assert!(fleet.is_dir(), "the fleet root is created");
        let cfg = fleet.join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let Hello::Ready(hello) = client::hello(&mut stream, &v(1), "fleet-link").unwrap() else { panic!("no hello") };
        let mut conn = client::Conn::new(stream, hello).unwrap();
        let code = |conn: &mut client::Conn, method: &str, params: Value| conn.call(method, params).unwrap().error.map(|e| e.code);
        assert_eq!(code(&mut conn, "instances.list", json!({"dir": cfg, "depth": "disk"})), None, "under the fleet root");
        assert_eq!(code(&mut conn, "instances.list", json!({"dir": own, "depth": "disk"})), None, "an own root");
        assert_eq!(code(&mut conn, "instances.list", json!({"dir": other, "depth": "disk"})), Some("denied".into()));
        assert_eq!(code(&mut conn, "member.get", json!({})), Some("denied".into()));
        drop(conn);

        use crate::serve::fleet::{code as fcode, transfer};
        let src = data.join("src/cfg");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("devsandboxes.toml"), "[sandbox.web]\nimage = \"img\"\n").unwrap();
        let tar = fcode::pack_root(&src, Path::new("cfg")).unwrap();
        let (size, sha256) = transfer::digest(&tar[..]).unwrap();
        let header = transfer::Header {
            kind: fcode::ROOT_TAR_KIND.into(),
            name: format!("root-{}.tar", fcode::short_hash(&tar)),
            size,
            sha256,
            to: None,
            repo: None,
            refs: None,
        };
        let (stream, answer) = attach_raw(&dir, json!({"peer": "control_plane", "channel": "transfer", "key": attach_key()}), b"");
        assert_eq!(answer["result"]["ok"], true, "{answer}");
        transfer::send(stream, &header, &tar[..]).unwrap();
        let landed = fleet.join("roots").join(fcode::short_hash(&tar)).join("cfg/devsandboxes.toml");
        assert_eq!(std::fs::read_to_string(landed).unwrap(), "[sandbox.web]\nimage = \"img\"\n");

        let refused = |params: Value, extra: &[u8]| {
            let (stream, answer) = attach_raw(&dir, params, extra);
            drop(stream);
            answer["error"]["code"].as_str().map(str::to_string)
        };
        assert_eq!(refused(json!({"peer": "a/b", "channel": "api", "key": attach_key()}), b""), Some("invalid".into()), "not a machine name");
        assert_eq!(refused(json!({"peer": "control_plane", "channel": "rpc", "key": attach_key()}), b""), Some("invalid".into()));
        assert!(!data.join("fleet/a").exists());
        assert_eq!(
            refused(json!({"peer": "control_plane", "channel": "tunnel", "key": attach_key()}), b"{\"root\":\"/\"}\n"),
            Some("invalid".into()),
            "bytes past the attach line"
        );
        let mut subscribed = connect(&dir);
        assert!(subscribed.call("subscribe", json!({"topics": ["inbox"]})).unwrap().error.is_none());
        let r = subscribed.call("link.attach", json!({"peer": "control_plane", "channel": "pty", "key": attach_key()})).unwrap();
        assert_eq!(r.error.map(|e| e.code), Some("invalid".into()), "a subscribed connection");
        assert_eq!(subscribed.call("member.get", json!({})).unwrap().error, None, "still a local client");
        drop(subscribed);

        let (stream, answer) = attach_raw(&dir, json!({"peer": "control_plane", "channel": "endpoint", "key": attach_key()}), b"");
        assert_eq!(answer["result"]["ok"], true, "{answer}");
        (&stream).write_all(format!("{}\n", json!({"instance": "w", "name": "zidane"})).as_bytes()).unwrap();
        let mut rest = String::new();
        (&stream).read_to_string(&mut rest).unwrap();
        let refused = crate::serve::fleet::endpoint::parse_answer(rest.as_bytes()).unwrap().unwrap_err();
        assert_eq!((refused.code.as_str(), refused.message.as_str()), ("internal", "this daemon runs no bridges"), "no helper client: {rest:?}");
        drop((stream, hold));

        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn pty_tunnel_and_endpoint_channels_are_confined_to_the_peers_reach() {
        use crate::devsbd::rpc::{self, Call, Obj, Record};
        let dir = scratch("attach-pty");
        let data = scratch("attach-pty-data");
        std::fs::create_dir_all(&data).unwrap();
        let (state, _own, other) = attach_fixture(&data);
        let helper = helper::HelperClient::new(crate::serve::helper::tests::Fake::default(), crate::serve::helper::tests::log);
        let options = Options { state: Some(state), member: Some(data.join("member.toml")), helper: Some(helper), ..opts(1, 150) };
        let daemon = spawn_daemon(&dir, options);
        let (hold, _) = hello_at(&dir, &v(1));
        let other = other.to_str().unwrap();

        let (stream, answer) = attach_raw(&dir, json!({"peer": "control_plane", "channel": "pty", "key": attach_key()}), b"");
        assert_eq!(answer["result"]["trust"], "worker", "{answer}");
        let params = Obj::new().with("root", other).with("instance", "w").with("session", "1700000000-ab12");
        let header = Record::Call(Call { method: crate::serve::fleet::pty::METHOD.into(), params, meta: Obj::new() });
        rpc::write_record(&mut &stream, &header).unwrap();
        match rpc::read_record(&mut &stream).unwrap() {
            Some(Record::Error { code, .. }) => assert_eq!(code, "denied"),
            other => panic!("{other:?}"),
        }
        drop(stream);

        let (mut stream, answer) = attach_raw(&dir, json!({"peer": "control_plane", "channel": "tunnel", "key": attach_key()}), b"");
        assert_eq!(answer["result"]["ok"], true, "{answer}");
        stream.write_all(format!("{}\n", json!({"root": other, "instance": "w", "port": 80})).as_bytes()).unwrap();
        let mut reply = String::new();
        BufReader::new(&stream).read_line(&mut reply).unwrap();
        assert!(reply.contains("error") && reply.contains(other), "{reply}");
        drop(stream);

        let (stream, answer) = attach_raw(&dir, json!({"peer": "control_plane", "channel": "endpoint", "key": attach_key()}), b"");
        assert_eq!(answer["result"]["ok"], true, "{answer}");
        (&stream).write_all(format!("{}\n", json!({"instance": "w", "name": "zidane"})).as_bytes()).unwrap();
        let mut reply = String::new();
        BufReader::new(&stream).read_line(&mut reply).unwrap();
        let refused = crate::serve::fleet::endpoint::parse_answer(reply.as_bytes()).unwrap().unwrap_err();
        assert_eq!(refused.code, "no-endpoint", "lent (an own root), resolved, no such endpoint: {reply}");
        drop(stream);

        let endpoint_answer = |start: bool| {
            let (stream, _) = attach_raw(&dir, json!({"peer": "control_plane", "channel": "endpoint", "key": attach_key()}), b"");
            (&stream).write_all(format!("{}\n", json!({"instance": "w", "name": "echo", "start": start})).as_bytes()).unwrap();
            let mut reply = String::new();
            BufReader::new(&stream).read_line(&mut reply).unwrap();
            crate::serve::fleet::endpoint::parse_answer(reply.as_bytes()).unwrap().unwrap_err()
        };
        assert_eq!(endpoint_answer(false).code, "not-running", "stopped, `start: false`: no wake");
        drop(hold);

        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn an_agent_channel_follows_the_grant_of_the_peers_key() {
        use crate::serve::fleet::agent::{NOT_SERVING, SERVING};
        let dir = scratch("attach-agent");
        let data = scratch("attach-agent-data");
        std::fs::create_dir_all(&data).unwrap();
        let agent = data.join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&agent).unwrap();
        std::thread::spawn(move || {
            for c in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut &c, &mut &c);
                });
            }
        });
        let host_agent: HostAgent = {
            let agent = agent.clone();
            Arc::new(move || Some(agent.clone()))
        };
        let options = Options {
            machines: Some(data.join("machines.toml")),
            member: Some(data.join("member.toml")),
            host_agent: Some(host_agent),
            ..opts(1, 150)
        };
        let daemon = spawn_daemon(&dir, options);
        let (hold, _) = hello_at(&dir, &v(1));
        let status = |stream: &mut Stream| {
            let mut b = [0u8; 1];
            stream.read_exact(&mut b).unwrap();
            b[0]
        };
        let closed = |stream: &mut Stream| stream.read(&mut [0u8; 1]).unwrap() == 0;

        use crate::serve::fleet::grants;
        use crate::serve::fleet::identity::{Signer, SigningKey};
        use crate::serve::fleet::membership_api::test_support;
        let member = data.join("member.toml");
        let pk = |n: u8| SigningKey::from_seed([n; 32]).public_key();
        let attached = || {
            let (mut stream, answer) = attach_raw(&dir, json!({"peer": "control_plane", "channel": "agent", "key": attach_key()}), b"");
            assert_eq!(answer["result"]["ok"], true, "{answer}");
            let got = status(&mut stream);
            (stream, got)
        };
        let (mut stream, got) = attached();
        assert_eq!(got, NOT_SERVING, "nothing");
        assert!(closed(&mut stream));
        grants::grant(&member, grants::Of::Agent, "control_plane", pk(7)).unwrap();
        let (mut stream, got) = attached();
        assert_eq!(got, NOT_SERVING, "a grant but no log");
        assert!(closed(&mut stream));
        grants::withdraw(&member, grants::Of::Agent, "control_plane").unwrap();
        test_support::write(&member, &test_support::fleet("me", &SigningKey::from_seed([9; 32]), "me", &[("control_plane", pk(7)), ("other", pk(8))]));
        for (name, key) in [(None, 0), (Some("other"), 8), (Some("control_plane"), 8)] {
            if let Some(name) = name {
                grants::grant(&member, grants::Of::Agent, name, pk(key)).unwrap();
            }
            let (mut stream, got) = attached();
            assert_eq!(got, NOT_SERVING, "{name:?} {key}");
            assert!(closed(&mut stream));
        }

        grants::grant(&member, grants::Of::Agent, "control_plane", pk(7)).unwrap();
        let (mut stream, _) = attach_raw(&dir, json!({"peer": "control_plane", "channel": "agent", "key": attach_key()}), b"");
        assert_eq!(status(&mut stream), SERVING);
        stream.write_all(b"ping").unwrap();
        let mut back = [0u8; 4];
        stream.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"ping", "relayed to the agent");
        drop((stream, hold));

        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_control_plane_never_idles() {
        use crate::serve::fleet::member::{self, Member};
        let dir = scratch("cp-idle");
        let data = scratch("cp-idle-data");
        member::write_for_test(&data.join("member.toml"), &Member { control_plane: "self".into(), ..Default::default() });
        let control_plane = Options { remotes: Some(data.join("remotes.json")), member: Some(data.join("member.toml")), ..opts(1, 50) };
        let daemon = spawn_daemon(&dir, control_plane);
        let _ = hello_at(&dir, &v(1));
        std::thread::sleep(Duration::from_millis(400));
        assert!(!daemon.is_finished(), "a control plane idled out");
        assert!(connect(&dir).call("shutdown", json!({})).unwrap().error.is_none());
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_control_plane_change_cycles_the_inbound_links_and_the_keep_alive_follows() {
        use crate::serve::fleet::identity::{Signer, SigningKey};
        use crate::serve::fleet::member::{self, Member};
        use crate::serve::fleet::membership::Op;
        use crate::serve::fleet::membership_api::test_support;
        let dir = scratch("cp-flip");
        let data = scratch("cp-flip-data");
        let member_toml = data.join("member.toml");
        member::write_for_test(&member_toml, &Member { name: "lap".into(), control_plane: "self".into(), ..Default::default() });
        let lap = test_support::key_of(&member_toml);
        let box_key = SigningKey::from_seed([2; 32]).public_key();
        let first = test_support::fleet("lap", &lap, "lap", &[]);
        let mut second = first.clone();
        second.log.append(Op::Add { name: "box".into(), key: box_key }, "lap", &lap).unwrap();
        second.log.append(Op::ControlPlane { name: "box".into() }, "lap", &lap).unwrap();
        assert_ne!(lap.public_key(), box_key);
        let options = Options {
            remotes: Some(data.join("remotes.json")),
            member: Some(data.join("member.toml")),
            machines: Some(data.join("machines.toml")),
            ..opts(1, 300)
        };
        let daemon = spawn_daemon(&dir, options);
        let mut inbound = connect(&dir);
        let r = inbound.call("links.inbound", json!({"peer": "lap", "version": "0.6.0 a dev x/y member box"})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let mut local = connect(&dir);
        let r = local.call("membership.adopt", serde_json::to_value(first.to_wire()).unwrap()).unwrap();
        assert_eq!(r.result.unwrap()["summary"]["control_plane"], "lap");
        assert_eq!(member::load(&member_toml).unwrap().unwrap().control_plane(), member::ControlPlane::This);
        assert!(inbound.next_notification(Duration::from_millis(300)).unwrap().is_none(), "no change, no cycle");
        let r = local.call("membership.adopt", serde_json::to_value(second.to_wire()).unwrap()).unwrap();
        assert_eq!(r.result.unwrap()["summary"]["control_plane"], "box");
        let n = inbound.next_notification(Duration::from_secs(5)).unwrap().expect("no links.cycle");
        assert_eq!(n.method, crate::commands::fleet_link::LINKS_CYCLE);
        assert_eq!(member::load(&member_toml).unwrap().unwrap().control_plane(), member::ControlPlane::Other("box".into()));
        drop((inbound, local));
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_starting_daemon_waits_out_a_draining_one() {
        assert!(LOCK_WAIT > DRAIN_TIMEOUT);
        assert!(LOCK_WAIT > DRAIN_TIMEOUT + SETTLE_TIMEOUT, "a successor outwaits the drain and the control ops' settle");
    }

    #[test]
    fn pending_data_is_not_a_hang_up_and_is_left_for_the_reader() {
        let (ours, mut theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let tick = Duration::from_millis(100);
        theirs.write_all(b"x").unwrap();
        let started = Instant::now();
        assert!(!hung_up(&ours, tick));
        assert!(started.elapsed() >= tick, "readable data must be slept out, not polled again at once");
        let mut byte = [0u8; 1];
        (&ours).read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"x", "the peek must leave the byte queued");
        assert!(!hung_up(&ours, Duration::ZERO), "nothing pending, peer still open");
        drop(theirs);
        assert!(hung_up(&ours, tick));
    }
}
