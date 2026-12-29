//! The daemon's API methods (docs/reference/api.md): [`call`] maps a method,
//! its params and a [`Ctx`] to an answer, with no sockets, so every handler is
//! tested against a temp store. Connection-level methods (`hello`,
//! `subscribe`, `unsubscribe`, `instances.watch`, `instances.unwatch`) live in
//! `daemon.rs`, which owns the connection; [`topics`] and [`watch_dir`] parse
//! theirs.
//!
//! Answers are explicit wire views ([`ThreadSummary`], [`ThreadDetail`]),
//! never the store model: its JSON is internal and carries what the wire must
//! not, e.g. the client behind each user item. Params ignore unknown fields,
//! so a newer client's additions don't break an older daemon.
//!
//! Mutations check and apply in one locked write (`ops::apply_if`), so a
//! thread removed between the check and the write can't turn `not-found`
//! into a silent no-op.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::devsbd::bridge::Readiness;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::forwards::{AddRequest, Added, ForwardRow, Removed};
use crate::broker::asks::{self, Registry};
use crate::commands::container_backend;
use crate::devsbd::rpc::Obj;
use crate::config_identity::ops as identity_ops;
use crate::inbox::wire::{self, ThreadAddress, resolve};
use crate::on_host::Kept;
use crate::runtime::ContainerRef;
use crate::inbox::{Inbox, Kind, Op, View, ops};
use crate::web_devices::devices::{Device, Devices, InvalidName};
use crate::web_devices::pairing::{DecideError, DecideOutcome, Decision, Pairings, Refused, WaitOutcome};
pub use crate::inbox::wire::{ApiError, ThreadDetail};

pub struct Ctx<'a> {
    pub inbox: &'a Path,
    pub client: &'a str,
    pub bridges: Option<&'a dyn Bridging>,
    pub forwards: Option<&'a dyn Forwarding>,
    pub access: Option<&'a Registry>,
    pub web: Option<&'a dyn WebPairing>,
    pub web_server: Option<&'a dyn WebServing>,
    pub host: Option<HostPaths<'a>>,
}

#[derive(Clone, Copy)]
pub struct HostPaths<'a> {
    pub state: &'a Path,
    pub home: Option<&'a Path>,
    pub data: Option<&'a Path>,
    pub member: Option<&'a Path>,
    pub caller: HostCaller<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostCaller<'a> {
    CommandLine,
    Dashboard,
    Machine { name: &'a str, allowed: bool },
    Other,
}

impl HostCaller<'_> {
    fn user_here(self) -> bool {
        matches!(self, HostCaller::CommandLine | HostCaller::Dashboard)
    }
}

pub fn host_terminals_only_here(verb: &str) -> String {
    format!("host terminals are given on this host's own command line only: `devsandbox {verb} --host-terminals on|off`")
}

pub trait Forwarding {
    fn list(&self, dir: Option<PathBuf>, machines: bool) -> Result<Vec<ForwardRow>, ApiError>;
    fn add(&self, req: AddRequest) -> Result<Added, ApiError>;
    fn rm(&self, id: u64) -> Result<Removed, ApiError>;
}

pub trait Bridging {
    fn container(&self, instance: &str) -> anyhow::Result<Option<ContainerRef>>;
    fn report_agent(&self, path: PathBuf);
    fn reconcile_now(&self, container: ContainerRef) -> u64;
    fn wait_ready(&self, container: &ContainerRef, ticket: u64, timeout: Duration) -> Readiness;
}

pub trait WebPairing {
    fn devices(&self) -> &Devices;
    fn pairings(&self) -> &Pairings;
    fn opened(&self, name: &str, address: &str);
    fn devices_changed(&self);
}

pub trait WebServing {
    fn status(&self) -> WebStatus;
    fn start(&self, port: Option<u16>, reaches: Option<crate::daemon_config::WebReaches>) -> anyhow::Result<WebStatus>;
    fn stop(&self) -> anyhow::Result<WebStatus>;
}

pub const MAX_ENSURE_WAIT: Duration = Duration::from_secs(15);

pub const MAX_PAIRING_WAIT: Duration = Duration::from_secs(25);


type Answer = Result<Value, ApiError>;

pub fn call(method: &str, params: Value, ctx: &Ctx) -> Answer {
    match method {
        "inbox.threads.list" => threads_list(parse(params)?, ctx),
        "inbox.thread.get" => thread_get(parse(params)?, ctx),
        "inbox.thread.markRead" => {
            let addr: ThreadAddress = parse(params)?;
            mutate(ctx, |inbox| Ok(vec![Op::MarkRead(resolve(inbox, &addr)?.id)]))
        }
        "inbox.thread.act" => act(parse(params)?, ctx),
        "inbox.thread.reply" => reply(parse(params)?, ctx),
        "inbox.thread.done" => {
            let addr: ThreadAddress = parse(params)?;
            mutate(ctx, |inbox| wire::decide_done(inbox, &addr))
        }
        "inbox.thread.reopen" => {
            let addr: ThreadAddress = parse(params)?;
            mutate(ctx, |inbox| wire::decide_reopen(inbox, &addr))
        }
        "inbox.form.saveDraft" => form_save_draft(parse(params)?, ctx),
        "inbox.form.submit" => form_submit(parse(params)?, ctx),
        "inbox.notify.dismiss" => dismiss(parse(params)?, ctx),
        "inbox.notify.markRead" => notify_mark_read(parse(params)?, ctx),
        "instances.list" => instances_list(parse(params)?, &host_state(ctx)?),
        "instances.resolve" => instances_resolve(parse(params)?, &host_state(ctx)?),
        "instances.cancel" => {
            instances_cancel(parse(params)?, &host_state(ctx)?, crate::commands::run::cancel::interrupt)
        }
        "instances.procs" => instances_procs(parse(params)?, &host_state(ctx)?, |i| fetch_procs(i, on_host(i, ctx))),
        "instances.signal" => instances_signal(parse(params)?, &host_state(ctx)?, |i, pid, n| {
            if let Some(kept) = on_host(i, ctx) {
                return kept.signal(pid.parse()?, n);
            }
            let container = i.contained(&i.instance_id, NO_PROCS)?;
            container.backend().signal_proc(&container.name, pid, n)
        }),
        "instances.rename" => instances_rename(parse(params)?, &host_state(ctx)?),
        "instances.setProfile" => instances_set_profile(parse(params)?, &host_state(ctx)?),
        "instances.done" => instances_done(parse(params)?, &host_state(ctx)?),
        "instances.buildLog" => instances_build_log(parse(params)?, &host_state(ctx)?),
        "sessions.list" => sessions_list(parse(params)?, &host_state(ctx)?, |key, i, device| host_sessions(key, i, device, ctx), |c, m, p| helper_rpc(c, m, p, ctx.client)),
        "sessions.rm" => sessions_rm(parse(params)?, &host_state(ctx)?, |key, i, device| host_sessions(key, i, device, ctx), |c, m, p| helper_rpc(c, m, p, ctx.client)),
        "containers.logs" => {
            let state = host_state(ctx).and_then(|path| load_state(&path)).unwrap_or_default();
            containers_logs(parse(params)?, |c, n| container_backend(&state, c).logs_tail(c, n).map_err(ApiError::internal))
        }
        "containers.inspect" => {
            let state = host_state(ctx).and_then(|path| load_state(&path)).unwrap_or_default();
            containers_inspect(parse(params)?, |c| container_backend(&state, c).inspect_json(c).map_err(ApiError::internal))
        }
        "sandboxes.list" => sandboxes_list(parse(params)?),
        "roots.list" => {
            let (state, home, data, member) = match ctx.host {
                Some(host) => (
                    host.state.to_path_buf(),
                    host.home.map(Path::to_path_buf),
                    host.data.map(Path::to_path_buf),
                    host.member.map(Path::to_path_buf),
                ),
                None => {
                    let state = state_path()?;
                    let data = state.parent().map(Path::to_path_buf);
                    (state, std::env::var_os("HOME").map(PathBuf::from), data, crate::serve::fleet::member::path().ok())
                }
            };
            roots_list(&state, home.as_deref(), data.as_deref(), member.as_deref())
        }
        "sandboxes.get" => sandboxes_get(parse(params)?),
        "services.get" => services_get(parse(params)?),
        "config.findings" => {
            let p: FindingsParams = parse(params)?;
            to_value(identity_ops::findings(&p.root, &host_state(ctx)?, p.sandbox.as_deref())?)
        }
        "config.migrate" => {
            let p: MigrateParams = parse(params)?;
            to_value(identity_ops::migrate(&p.root, &host_state(ctx)?, p.ids.as_deref(), &p.keep, &p.file_hash)?)
        }
        "config.ack" => {
            let p: AckParams = parse(params)?;
            to_value(identity_ops::ack(&p.root, &host_state(ctx)?, &p.ids)?)
        }
        "bridges.ensure" => bridges_ensure(parse(params)?, ctx),
        "forwards.list" => forwards_list(parse(params)?, ctx),
        "forwards.add" => forwards_add(parse(params)?, ctx),
        "forwards.rm" => forwards_rm(parse(params)?, ctx),
        "access.pending" => access_pending(ctx),
        "access.decide" => access_decide(parse(params)?, ctx),
        "access.claimDecide" => access_claim_decide(parse(params)?, ctx),
        "access.ls" => access_ls(parse(params)?, ctx),
        "access.revoke" => access_revoke(parse(params)?, ctx),
        "web.status" => to_value(web_server(ctx)?.status()),
        "web.start" => web_start(parse(params)?, ctx),
        "web.stop" => to_value(web_server(ctx)?.stop().map_err(ApiError::internal)?),
        "webPairing.open" => web_pairing_open(parse(params)?, ctx),
        "webPairing.wait" => web_pairing_wait(parse(params)?, ctx),
        "webPairing.pending" => web_pairing_pending(ctx),
        "webPairing.decide" => web_pairing_decide(parse(params)?, ctx),
        "webDevices.list" => web_devices_list(ctx),
        "webDevices.rename" => web_devices_rename(parse(params)?, ctx),
        "webDevices.set" => web_devices_set(parse(params)?, ctx),
        "webDevices.revoke" => web_devices_revoke(parse(params)?, ctx),
        "webDevices.verify" => web_devices_verify(parse(params)?, ctx),
        other => Err(ApiError::unknown_method(other)),
    }
}

pub(crate) fn parse<T: DeserializeOwned>(params: Value) -> Result<T, ApiError> {
    let params = if params.is_null() { Value::Object(Default::default()) } else { params };
    serde_json::from_value(params).map_err(|e| ApiError::invalid(format!("bad params: {e}")))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Topic {
    Inbox,
    Instances,
    Forwards,
    Opens,
    Roots,
    Access,
    Web,
}

impl Topic {
    pub fn parse(s: &str) -> Option<Topic> {
        match s {
            "inbox" => Some(Topic::Inbox),
            "instances" => Some(Topic::Instances),
            "forwards" => Some(Topic::Forwards),
            "opens" => Some(Topic::Opens),
            "roots" => Some(Topic::Roots),
            "access" => Some(Topic::Access),
            "web" => Some(Topic::Web),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct TopicsParams {
    topics: Vec<String>,
}

pub fn topics(params: Value) -> Result<Vec<Topic>, ApiError> {
    let p: TopicsParams = parse(params)?;
    p.topics
        .iter()
        .map(|t| Topic::parse(t).ok_or_else(|| ApiError::invalid(format!("unknown topic `{t}` (inbox, instances, forwards, opens, roots, access, web)"))))
        .collect()
}

#[derive(Deserialize)]
struct WatchParams {
    dir: PathBuf,
}

pub fn watch_dir(params: Value, exists: bool) -> Result<PathBuf, ApiError> {
    let p: WatchParams = parse(params)?;
    if !p.dir.is_absolute() {
        return Err(ApiError::invalid(format!("`dir` must be absolute, got `{}`", p.dir.display())));
    }
    if exists && !p.dir.is_dir() {
        return Err(ApiError::not_found(format!("no directory {}", p.dir.display())));
    }
    Ok(p.dir)
}

#[derive(Deserialize)]
struct WatchFlags {
    #[serde(default)]
    machines: bool,
}

pub fn watch_machines(params: &Value) -> Result<bool, ApiError> {
    Ok(parse::<WatchFlags>(params.clone())?.machines)
}

pub fn audit_client(hello: &str) -> String {
    match hello {
        "tui" | "cli" => hello.to_string(),
        "" => "api".to_string(),
        name if name.starts_with("api:") => name.to_string(),
        name => format!("api:{name}"),
    }
}

/// `forwards.rm`'s answer.
#[derive(Debug, Serialize)]
pub struct ForwardRemoved {
    pub ok: bool,
    /// The host address it was bound to.
    pub local: String,
    /// It was a configured forward: stopped until its owner runs again.
    pub configured: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Resolved {
    pub matches: Vec<String>,
    #[serde(default)]
    pub found: Vec<Found>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    pub name: String,
    #[serde(default)]
    pub machine: Option<String>,
    #[serde(default)]
    pub root: Option<PathBuf>,
    #[serde(default)]
    pub sandbox: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Cancelled {
    pub ok: bool,
    pub pid: u32,
}

/// One `sandboxes.list` entry. An object, not a name, so fields can be added.
/// `roots.list` uses it bare (its candidate already says the root).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxEntry {
    pub name: String,
    /// The machine it's defined on, in a federated `sandboxes.list`; absent
    /// for this host's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// The config root defining it: always set by `sandboxes.list` (the
    /// canonical root), absent in `roots.list`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
    /// It says `isolation = "none"`: a host without a container runtime runs
    /// it too, for its own user. Absent when it doesn't, and in `roots.list`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub on_host: bool,
}

impl SandboxEntry {
    pub(crate) fn named(name: String) -> Self {
        Self { name, machine: None, root: None, on_host: false }
    }
}

/// One `roots.list` entry: a config root this host knows of, with its
/// sandboxes, or why they can't be read (then `sandboxes` is empty).
#[derive(Debug, Serialize, Deserialize)]
pub struct RootCandidate {
    pub root: PathBuf,
    pub sandboxes: Vec<SandboxEntry>,
    pub error: Option<String>,
    /// The asking link peer's fleet root on this host (`fleet::lent::with_fleet_root`):
    /// where code placed by that peer goes. Only written when set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fleet: bool,
    /// The name of the signed config whose copy this root is, exactly
    /// (`fleet::mesh::copy_of`): one of the roots a command on this host
    /// with no root given defaults to (`machines::default_root`). Only
    /// written when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<String>,
    /// This root is this host's `~/.devsandboxes`. Only written when set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub home: bool,
}

fn ok() -> Answer {
    Ok(json!({ "ok": true }))
}

fn mutate(ctx: &Ctx, decide: impl FnOnce(&Inbox) -> Result<Vec<Op>, ApiError>) -> Answer {
    ops::apply_if(ctx.inbox, ctx.client, decide).map_err(ApiError::internal)??;
    ok()
}

fn load(ctx: &Ctx) -> Result<Inbox, ApiError> {
    ops::load(ctx.inbox).map_err(ApiError::internal)
}

#[derive(Deserialize)]
struct ListParams {
    #[serde(default)]
    view: Option<String>,
}

fn threads_list(p: ListParams, ctx: &Ctx) -> Answer {
    let view = match p.view.as_deref() {
        None => View::All,
        Some(name) => View::parse(name).ok_or_else(|| {
            let names: Vec<&str> = View::ALL.iter().map(|v| v.as_str()).collect();
            ApiError::invalid(format!("unknown view `{name}` ({})", names.join(", ")))
        })?,
    };
    let inbox = load(ctx)?;
    serde_json::to_value(wire::summaries(&inbox, view)).map_err(|e| ApiError::internal(e.into()))
}

fn thread_get(addr: ThreadAddress, ctx: &Ctx) -> Answer {
    let inbox = load(ctx)?;
    let t = resolve(&inbox, &addr)?;
    serde_json::to_value(ThreadDetail::of(t)).map_err(|e| ApiError::internal(e.into()))
}

#[derive(Deserialize)]
struct ActParams {
    #[serde(flatten)]
    addr: ThreadAddress,
    action: String,
}

fn act(p: ActParams, ctx: &Ctx) -> Answer {
    mutate(ctx, |inbox| wire::decide_act(inbox, &p.addr, &p.action))
}

#[derive(Deserialize)]
struct ReplyParams {
    #[serde(flatten)]
    addr: ThreadAddress,
    text: String,
}

fn reply(p: ReplyParams, ctx: &Ctx) -> Answer {
    mutate(ctx, |inbox| wire::decide_reply(inbox, &p.addr, &p.text))
}

#[derive(Deserialize)]
struct FormParams {
    #[serde(flatten)]
    addr: ThreadAddress,
    /// The message holding the form (the owner's id for it).
    message: String,
    /// Answers by question id: a subset for a draft, any subset for a
    /// submission (the draft and the defaults fill in the rest).
    #[serde(default)]
    answers: serde_json::Map<String, Value>,
}

fn form_save_draft(p: FormParams, ctx: &Ctx) -> Answer {
    mutate(ctx, |inbox| wire::decide_save_draft(inbox, &p.addr, &p.message, &p.answers))
}

fn form_submit(p: FormParams, ctx: &Ctx) -> Answer {
    mutate(ctx, |inbox| wire::decide_submit(inbox, &p.addr, &p.message, &p.answers))
}

#[derive(Deserialize)]
struct DismissParams {
    #[serde(default)]
    all: bool,
    #[serde(flatten)]
    addr: ThreadAddress,
}

fn dismiss(p: DismissParams, ctx: &Ctx) -> Answer {
    match (p.all, p.addr.is_empty()) {
        (true, true) => return mutate(ctx, |_| Ok(vec![Op::ClearNotify])),
        (true, false) => return Err(ApiError::invalid("`all` takes no thread")),
        (false, _) => {}
    }
    mutate(ctx, |inbox| {
        let t = resolve(inbox, &p.addr)?;
        match t.kind {
            Kind::Notify => Ok(vec![Op::RemoveThread(t.id)]),
            Kind::Thread => Err(ApiError::invalid(format!("thread {} is an owner thread; only notifications are dismissed", t.id))),
            Kind::Guard => Err(ApiError::invalid(format!("only notifications are dismissed; {}", crate::inbox::guard::refusal(t)))),
            Kind::Ask => Err(ApiError::invalid(format!("only notifications are dismissed; {}", crate::inbox::ask::refusal(t)))),
        }
    })
}

fn notify_mark_read(p: DismissParams, ctx: &Ctx) -> Answer {
    match (p.all, p.addr.is_empty()) {
        (true, true) => return mutate(ctx, |_| Ok(vec![Op::MarkNotifyRead])),
        (true, false) => return Err(ApiError::invalid("`all` takes no thread")),
        (false, _) => {}
    }
    mutate(ctx, |inbox| {
        let t = resolve(inbox, &p.addr)?;
        match t.kind {
            Kind::Notify => Ok(vec![Op::MarkRead(t.id)]),
            Kind::Thread => Err(ApiError::invalid(format!("thread {} is an owner thread, not a notification", t.id))),
            Kind::Guard => Err(ApiError::invalid(format!("not a notification; {}", crate::inbox::guard::refusal(t)))),
            Kind::Ask => Err(ApiError::invalid(format!("not a notification; {}", crate::inbox::ask::refusal(t)))),
        }
    })
}

#[derive(Deserialize)]
struct InstancesParams {
    dir: PathBuf,
    #[serde(default)]
    depth: Option<String>,
}

fn depth(name: Option<&str>) -> Result<crate::snapshot::Depth, ApiError> {
    use crate::snapshot::Depth;
    match name {
        None | Some("full") => Ok(Depth::Full),
        Some("listing") => Ok(Depth::Listing),
        Some("disk") => Ok(Depth::Disk),
        Some(other) => Err(ApiError::invalid(format!("unknown depth `{other}` (disk, listing, full)"))),
    }
}

/// `instances.list`'s answer: the snapshot's fields at top level, plus the
/// dispatcher children the Inbox thread pane links to (owner `instance_id`
/// → key → child instance name, `dispatch::thread_children`). Not part of
/// `ps --json`. Also an `instances.snapshot`'s params (plus `dir`),
/// read back by the dashboard (`tui::daemon`).
#[derive(Debug, Serialize, Deserialize)]
pub struct InstancesList {
    #[serde(flatten)]
    pub snapshot: crate::snapshot::Snapshot,
    #[serde(default)]
    pub thread_children: std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
}

fn instances_list(p: InstancesParams, state: &Path) -> Answer {
    instances_list_with(p, state, crate::snapshot::collect_with)
}

fn instances_list_with(
    p: InstancesParams,
    state: &Path,
    collect: impl FnOnce(&Path, crate::snapshot::Depth) -> crate::snapshot::Snapshot,
) -> Answer {
    if !p.dir.is_absolute() {
        return Err(ApiError::invalid(format!("`dir` must be absolute, got `{}`", p.dir.display())));
    }
    let depth = depth(p.depth.as_deref())?;
    if !p.dir.is_dir() {
        return Err(ApiError::not_found(format!("no directory {}", p.dir.display())));
    }
    let list = InstancesList::of(collect(&p.dir, depth), state);
    serde_json::to_value(list).map_err(|e| ApiError::internal(e.into()))
}

impl InstancesList {
    pub(crate) fn of(mut snapshot: crate::snapshot::Snapshot, state: &Path) -> Self {
        let thread_children = crate::state::State::load_at(state)
            .map(|s| crate::commands::dispatch::thread_children(&s))
            .unwrap_or_default();
        let data = state.parent().unwrap_or(Path::new("."));
        let bindings = crate::serve::fleet::mesh::load_roots(&crate::serve::fleet::mesh::roots_path(data)).unwrap_or_default();
        tag_mesh_roots(&mut snapshot, &bindings, data);
        InstancesList { snapshot, thread_children }
    }
}

fn tag_mesh_roots(snapshot: &mut crate::snapshot::Snapshot, bindings: &std::collections::BTreeMap<String, PathBuf>, data: &Path) {
    let id = |root: &Option<String>| root.as_deref().and_then(|r| crate::serve::fleet::mesh::root_id(bindings, data, Path::new(r)));
    for row in &mut snapshot.instances {
        row.mesh_root = id(&row.root);
    }
    for row in &mut snapshot.sandboxes {
        row.mesh_root = id(&row.root);
    }
    for row in &mut snapshot.services {
        row.mesh_root = id(&row.root);
    }
}

fn state_path() -> Result<PathBuf, ApiError> {
    crate::state::State::path().map_err(ApiError::internal)
}

fn host_state(ctx: &Ctx) -> Result<PathBuf, ApiError> {
    match ctx.host {
        Some(host) => Ok(host.state.to_path_buf()),
        None => state_path(),
    }
}

fn load_state(path: &Path) -> Result<crate::state::State, ApiError> {
    crate::state::State::load_at(path).map_err(ApiError::internal)
}

#[derive(Deserialize)]
struct NameParams {
    name: String,
}

fn instances_resolve(p: NameParams, state: &Path) -> Answer {
    let state = load_state(state)?;
    let matches = crate::commands::instance_matches(&state, &p.name);
    if matches.is_empty() {
        return Err(ApiError::not_found(crate::commands::no_instance_matches(&p.name)));
    }
    let found = matches
        .iter()
        .map(|name| {
            let instance = state.instances.get(name);
            Found {
                name: name.clone(),
                machine: None,
                root: instance.and_then(|i| i.config_dir.clone()),
                sandbox: instance.map(|i| i.sandbox.clone()),
            }
        })
        .collect();
    serde_json::to_value(Resolved { matches, found }).map_err(|e| ApiError::internal(e.into()))
}

#[derive(Deserialize)]
pub(crate) struct CancelParams {
    pub(crate) instance: String,
}

fn instances_cancel(p: CancelParams, state: &Path, signal: fn(u32) -> Result<(), String>) -> Answer {
    use crate::commands::run::cancel::{NotCancelled, cancel_instance};
    let pid = cancel_instance(&load_state(state)?, &p.instance, signal).map_err(|e| match e {
        NotCancelled::Unknown => ApiError::not_found(format!("no instance `{}`", p.instance)),
        NotCancelled::Done => ApiError::invalid(format!("`{}` is not building any more", p.instance)),
        NotCancelled::Signal(e) => ApiError::internal(anyhow::anyhow!(e)),
    })?;
    serde_json::to_value(Cancelled { ok: true, pid }).map_err(|e| ApiError::internal(e.into()))
}

#[derive(Deserialize)]
struct SignalParams {
    instance: String,
    pid: String,
    signal: String,
}

fn signal_number(name: &str) -> Option<i32> {
    match name {
        "TERM" => Some(15),
        "KILL" => Some(9),
        _ => None,
    }
}

fn instances_signal(
    p: SignalParams,
    state: &Path,
    send: impl FnOnce(&crate::state::Instance, &str, i32) -> anyhow::Result<()>,
) -> Answer {
    let num = signal_number(&p.signal)
        .ok_or_else(|| ApiError::invalid(format!("unknown signal `{}` (TERM, KILL)", p.signal)))?;
    if p.pid.is_empty() || !p.pid.bytes().all(|b| b.is_ascii_digit()) || p.pid.bytes().all(|b| b == b'0') {
        return Err(ApiError::invalid(format!("`pid` must be a process id, got `{}`", p.pid)));
    }
    let s = load_state(state)?;
    let instance =
        s.instances.get(&p.instance).ok_or_else(|| ApiError::not_found(format!("no instance `{}`", p.instance)))?;
    send(instance, &p.pid, num).map_err(ApiError::internal)?;
    ok()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RenameParams {
    instance: String,
    new_name: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Renamed {
    pub instance: String,
}

fn instances_rename(p: RenameParams, state: &Path) -> Answer {
    use crate::commands::rename::{Refused, rename_exact_at};
    let instance = rename_exact_at(state, &p.instance, &p.new_name).map_err(|e| match e.downcast::<Refused>() {
        Ok(Refused::Unknown(m)) => ApiError::not_found(m),
        Ok(Refused::Invalid(m)) => ApiError::invalid(m),
        Err(e) => ApiError::internal(e),
    })?;
    serde_json::to_value(Renamed { instance }).map_err(|e| ApiError::internal(e.into()))
}

#[derive(Deserialize)]
struct SetProfileParams {
    instance: String,
    profile: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProfileSet {
    pub instance: String,
    pub profile: String,
}

fn instances_set_profile(p: SetProfileParams, state: &Path) -> Answer {
    use crate::commands::profile::{Refused, set_profile_at};
    let profile = set_profile_at(state, &p.instance, &p.profile).map_err(|e| match e.downcast::<Refused>() {
        Ok(Refused::Unknown(m)) => ApiError::not_found(m),
        Ok(Refused::Invalid(m)) => ApiError::invalid(m),
        Err(e) => ApiError::internal(e),
    })?;
    serde_json::to_value(ProfileSet { instance: p.instance, profile }).map_err(|e| ApiError::internal(e.into()))
}

#[derive(Deserialize)]
struct DoneParams {
    instance: String,
    done: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DoneSet {
    pub instance: String,
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

fn instances_done(p: DoneParams, state: &Path) -> Answer {
    use crate::commands::done::{UnknownInstance, set_saved_at};
    set_saved_at(state, &p.instance, p.done).map_err(|e| match e.downcast::<UnknownInstance>() {
        Ok(unknown) => ApiError::not_found(unknown.to_string()),
        Err(e) => ApiError::internal(e),
    })?;
    serde_json::to_value(DoneSet { instance: p.instance, done: p.done, warning: None }).map_err(|e| ApiError::internal(e.into()))
}

#[derive(Deserialize)]
struct SessionsParams {
    root: PathBuf,
    instance: String,
    #[serde(default)]
    device: Option<String>,
}

#[derive(Deserialize)]
struct SessionRmParams {
    root: PathBuf,
    instance: String,
    id: String,
    #[serde(default)]
    device: Option<String>,
}

/// `sessions.list`'s answer: the helper's `session ls` lines, `<id>
/// <state> <attached|detached|-> <started> <argv…>`, oldest first.
#[derive(Debug, Serialize, Deserialize)]
pub struct SessionsList {
    pub sessions: Vec<String>,
}

fn on_host(instance: &crate::state::Instance, ctx: &Ctx) -> Option<Kept> {
    let host = ctx.host.filter(|host| host.caller.user_here() && instance.on_host())?;
    Some(Kept::at(host.state.parent()?, &instance.instance_id))
}

fn host_sessions(key: &str, instance: &crate::state::Instance, device: Option<&str>, ctx: &Ctx) -> Result<Kept, ApiError> {
    use crate::host_terminals::{self, Caller};
    let host = ctx.host.ok_or_else(|| ApiError::internal(anyhow::anyhow!("no state in this context")))?;
    let checked = |allowed: bool, caller: Caller| host_terminals::check(key, instance, allowed, &caller).map_err(ApiError::denied);
    match (host.caller, device) {
        (HostCaller::CommandLine | HostCaller::Dashboard, _) => {}
        (HostCaller::Machine { name, allowed }, _) => checked(allowed, Caller::Machine(name))?,
        (HostCaller::Other, Some(token)) => match pairing(ctx)?.devices().verify(token, crate::web_devices::unix_now()).map_err(ApiError::internal)? {
            Some(device) => checked(device.host_terminals, Caller::Device(&device.id))?,
            None => checked(false, Caller::Unnamed)?,
        },
        (HostCaller::Other, None) => checked(false, Caller::Unnamed)?,
    }
    let data = host.state.parent().ok_or_else(|| ApiError::internal(anyhow::anyhow!("no data dir")))?;
    Ok(Kept::at(data, &instance.instance_id))
}

enum Sessions {
    Helper(ContainerRef),
    OnHost(Kept),
}

fn sessions_of(state: &Path, root: &Path, name: &str, on_host: impl FnOnce(&str, &crate::state::Instance) -> Result<Kept, ApiError>) -> Result<Sessions, ApiError> {
    if !root.is_absolute() {
        return Err(ApiError::invalid(format!("`root` must be absolute, got `{}`", root.display())));
    }
    let root = std::fs::canonicalize(root).map_err(|_| ApiError::not_found(format!("no directory {}", root.display())))?;
    let s = load_state(state)?;
    let found = s
        .instances
        .get_key_value(name)
        .or_else(|| s.instances.iter().find(|(_, i)| i.instance_id == name))
        .filter(|(_, i)| i.config_dir.as_deref().is_some_and(|d| crate::serve::fleet::lent::root_under(d, &root)));
    let Some((key, instance)) = found else {
        return Err(ApiError::not_found(format!("no instance `{name}` in {}", root.display())));
    };
    let Some(container) = instance.container_ref() else {
        return on_host(key, instance).map(Sessions::OnHost);
    };
    if instance.devsbd_arch.is_none() {
        return Err(ApiError::unsupported(format!("`{key}` has no devsbd helper, so no sessions")));
    }
    Ok(Sessions::Helper(container))
}

fn sessions_list(p: SessionsParams, state: &Path, on_host: impl FnOnce(&str, &crate::state::Instance, Option<&str>) -> Result<Kept, ApiError>, rpc: impl FnOnce(&ContainerRef, &str, Obj) -> Result<Obj, ApiError>) -> Answer {
    let container = match sessions_of(state, &p.root, &p.instance, |key, i| on_host(key, i, p.device.as_deref()))? {
        Sessions::Helper(container) => container,
        Sessions::OnHost(kept) => {
            let listing = kept.sessions_listed().map_err(ApiError::internal)?;
            return to_value(SessionsList { sessions: listing.lines().map(String::from).collect() });
        }
    };
    let result = rpc(&container, "session.ls", Obj::new())?;
    let sessions = result.strs("sessions").ok_or_else(|| ApiError::failed("session.ls answered no `sessions`"))?.to_vec();
    to_value(SessionsList { sessions })
}

fn sessions_rm(p: SessionRmParams, state: &Path, on_host: impl FnOnce(&str, &crate::state::Instance, Option<&str>) -> Result<Kept, ApiError>, rpc: impl FnOnce(&ContainerRef, &str, Obj) -> Result<Obj, ApiError>) -> Answer {
    if !crate::devsbd::control::valid_run_id(&p.id) {
        return Err(ApiError::invalid(format!("bad session id `{}`", p.id)));
    }
    let container = match sessions_of(state, &p.root, &p.instance, |key, i| on_host(key, i, p.device.as_deref()))? {
        Sessions::Helper(container) => container,
        Sessions::OnHost(kept) => {
            return match kept.end_session(&p.id).map_err(ApiError::internal)? {
                true => ok(),
                false => Err(ApiError::failed(format!("session.rm: no session `{}`", p.id))),
            };
        }
    };
    rpc(&container, "session.rm", Obj::new().with("id", p.id.as_str()))?;
    ok()
}

fn helper_rpc(container: &ContainerRef, method: &str, params: Obj, caller: &str) -> Result<Obj, ApiError> {
    use super::helper::CallError;
    use crate::devsbd::rpc::{Record, code};
    let client = super::helper::shared().ok_or_else(|| ApiError::failed("this daemon runs no bridges"))?;
    let mut call = client.call(container, method, params, Obj::new(), caller, &|| false).map_err(|e| match e {
        CallError::NoBridge(_) => ApiError::not_found(e.to_string()),
        CallError::Unsupported(_) => ApiError::unsupported(e.to_string()),
        CallError::Abandoned | CallError::Io(_) => ApiError::failed(e.to_string()),
    })?;
    match call.next() {
        Ok(Some(Record::Result(o))) => Ok(o),
        Ok(Some(Record::Error { code: c, message })) if c == code::UNKNOWN_METHOD => Err(ApiError::unsupported(format!(
            "the helper in {container} doesn't offer `{method}` (its daemon isn't root, or it's older): {message}"
        ))),
        Ok(Some(Record::Error { code: c, message })) => Err(ApiError::failed(format!("{method}: {c}: {message}"))),
        Ok(Some(other)) => Err(ApiError::failed(format!("{method}: unexpected {other:?}"))),
        Ok(None) => Err(ApiError::failed(format!("{method}: no reply"))),
        Err(e) => Err(ApiError::failed(format!("{method}: {e}"))),
    }
}

#[derive(Deserialize)]
struct SandboxesParams {
    root: PathBuf,
}

fn sandboxes_list(p: SandboxesParams) -> Answer {
    let config = config_at(&p.root)?;
    let root = std::fs::canonicalize(&p.root).unwrap_or(p.root);
    let rows: Vec<SandboxEntry> = match config {
        None => Vec::new(),
        Some(config) => config
            .sandboxes
            .into_iter()
            .map(|(name, table)| SandboxEntry {
                root: Some(root.clone()),
                on_host: crate::config::says_on_host(&table),
                ..SandboxEntry::named(name)
            })
            .collect(),
    };
    serde_json::to_value(rows).map_err(|e| ApiError::internal(e.into()))
}

fn roots_list(state: &Path, home: Option<&Path>, data: Option<&Path>, member: Option<&Path>) -> Answer {
    let member = member.and_then(|m| crate::serve::fleet::member::load(m).ok().flatten());
    let roots = crate::serve::fleet::lent::listed_roots(member.as_ref(), &load_state(state)?, home, data);
    let home_root = home.map(|h| h.join(".devsandboxes")).map(|d| std::fs::canonicalize(&d).unwrap_or(d));
    let rows: Vec<RootCandidate> = roots
        .into_iter()
        .map(|root| {
            let copy = data.and_then(|d| crate::serve::fleet::mesh::copy_of(d, &root)).filter(|(_, exact)| *exact).map(|(name, _)| name);
            let home = home_root.as_ref() == Some(&root);
            match config_at(&root) {
                Ok(config) => {
                    let names = config.map(|c| c.sandboxes.into_keys().collect()).unwrap_or_else(Vec::new);
                    let sandboxes = names.into_iter().map(SandboxEntry::named).collect();
                    RootCandidate { root, sandboxes, error: None, fleet: false, copy, home }
                }
                Err(e) => RootCandidate { root, sandboxes: Vec::new(), error: Some(e.message), fleet: false, copy, home },
            }
        })
        .collect();
    serde_json::to_value(rows).map_err(|e| ApiError::internal(e.into()))
}

fn config_at(root: &Path) -> Result<Option<crate::config::Config>, ApiError> {
    if !root.is_absolute() {
        return Err(ApiError::invalid(format!("`root` must be absolute, got `{}`", root.display())));
    }
    if !root.is_dir() {
        return Err(ApiError::not_found(format!("no directory {}", root.display())));
    }
    match crate::config::find(root) {
        Ok(None) => Ok(None),
        Ok(Some(_)) => crate::config::Config::load(root).map(Some).map_err(|e| ApiError::invalid(format!("{e:#}"))),
        Err(e) => Err(ApiError::invalid(format!("{e:#}"))),
    }
}

#[derive(Deserialize)]
struct ConfigEntryParams {
    root: PathBuf,
    name: String,
}

fn sandboxes_get(p: ConfigEntryParams) -> Answer {
    let config = config_at(&p.root)?.unwrap_or_default();
    if !config.sandboxes.contains_key(&p.name) {
        return Err(ApiError::not_found(format!("no sandbox `{}` in {}", p.name, p.root.display())));
    }
    serde_json::to_value(config.sandbox_text(&p.name)).map_err(|e| ApiError::internal(e.into()))
}

#[derive(Deserialize)]
struct FindingsParams {
    root: PathBuf,
    #[serde(default)]
    sandbox: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MigrateParams {
    root: PathBuf,
    #[serde(default)]
    ids: Option<Vec<String>>,
    #[serde(default)]
    keep: Vec<String>,
    file_hash: String,
}

#[derive(Deserialize)]
struct AckParams {
    root: PathBuf,
    ids: Vec<String>,
}

fn to_value(x: impl Serialize) -> Answer {
    serde_json::to_value(x).map_err(|e| ApiError::internal(e.into()))
}

/// `services.get`'s answer. Services don't `extends`: as written is resolved.
#[derive(Debug, Serialize, Deserialize)]
pub struct ServiceConfig {
    pub original: String,
}

fn services_get(p: ConfigEntryParams) -> Answer {
    let config = config_at(&p.root)?.unwrap_or_default();
    let original = config
        .service_text(&p.name)
        .ok_or_else(|| ApiError::not_found(format!("no service `{}` in {}", p.name, p.root.display())))?;
    serde_json::to_value(ServiceConfig { original }).map_err(|e| ApiError::internal(e.into()))
}

pub const MAX_LINES: usize = 10_000;

const DEFAULT_LOG_LINES: usize = 50;
const DEFAULT_BUILD_LOG_LINES: usize = 500;

#[derive(Deserialize)]
struct ProcsParams {
    instances: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Process {
    pub pid: String,
    pub ppid: String,
    pub args: String,
}

/// A running instance's processes and its helper's runs and sessions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcsListing {
    pub processes: Vec<Process>,
    /// The pids are container-namespace (`exec ps`), so `instances.signal`
    /// can target them; false for the runtime's host-side `top` fallback.
    pub signalable: bool,
    /// Oldest first; none when the helper is missing or predates runs.
    pub runs: Vec<crate::runtime::procs::Run>,
    /// The helper's sessions, oldest first; absent when it's missing or
    /// predates them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Vec<crate::runtime::procs::Session>>,
}

/// One instance's entry in `instances.procs`: its listing, or why there's
/// none (no such instance, not running, the listing failed).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InstanceProcs {
    Listed(ProcsListing),
    Failed { error: String },
}

pub type ProcsAnswer = std::collections::BTreeMap<String, InstanceProcs>;

fn instances_procs(
    p: ProcsParams,
    state: &Path,
    fetch: impl Fn(&crate::state::Instance) -> Result<ProcsListing, String>,
) -> Answer {
    let state = load_state(state)?;
    let answer: ProcsAnswer = p
        .instances
        .into_iter()
        .map(|name| {
            let entry = match state.instances.get(&name) {
                None => Err(format!("no instance `{name}`")),
                Some(instance) => fetch(instance),
            };
            let entry = entry.map_or_else(|error| InstanceProcs::Failed { error }, InstanceProcs::Listed);
            (name, entry)
        })
        .collect();
    serde_json::to_value(answer).map_err(|e| ApiError::internal(e.into()))
}

const NO_PROCS: &str = "only its own user sees and ends what runs in it, from this host's command line or dashboard";

fn fetch_procs(instance: &crate::state::Instance, on_host: Option<Kept>) -> Result<ProcsListing, String> {
    if let Some(kept) = on_host {
        return kept.listing().map_err(|e| format!("{e:#}"));
    }
    let container = instance.contained(&instance.instance_id, NO_PROCS).map_err(|e| e.to_string())?;
    procs_in(container.backend(), &container.name)
}

fn procs_in(rt: &dyn crate::runtime::Backend, container: &str) -> Result<ProcsListing, String> {
    use crate::runtime::procs::{parse_runs, parse_sessions, parse_top, run_ls, session_ls};
    if let Ok(Some(false)) = rt.is_running(container) {
        return Err("not running".to_string());
    }
    let list = rt.proc_list(container).map_err(|e| format!("{e:#}"))?;
    let processes =
        parse_top(&list.text).into_iter().map(|(pid, ppid, args)| Process { pid, ppid, args }).collect();
    let runs = run_ls(rt, container).map(|text| parse_runs(&text)).unwrap_or_default();
    let sessions = session_ls(rt, container).map(|text| parse_sessions(&text));
    Ok(ProcsListing { processes, signalable: list.container_pids, runs, sessions })
}

#[derive(Deserialize)]
struct BuildLogParams {
    instance: String,
    #[serde(default)]
    lines: Option<usize>,
    #[serde(default)]
    ansi: bool,
    #[serde(default)]
    offset: Option<u64>,
}

fn instances_build_log(p: BuildLogParams, state: &Path) -> Answer {
    let s = load_state(state)?;
    let instance = match s.instances.get(&p.instance) {
        Some(instance) => instance,
        None => s
            .instances
            .values()
            .find(|i| i.instance_id == p.instance)
            .ok_or_else(|| ApiError::not_found(format!("no instance `{}`", p.instance)))?,
    };
    let id = &instance.instance_id;
    let data = state.parent().unwrap_or(Path::new("."));
    if let Some(offset) = p.offset {
        let in_flight = crate::commands::logs::in_flight(Some(&instance.phase_view()));
        let page = crate::build_log::page_in(data, id, offset, in_flight).map_err(ApiError::internal)?;
        return serde_json::to_value(page).map_err(|e| ApiError::internal(e.into()));
    }
    let lines = p.lines.unwrap_or(DEFAULT_BUILD_LOG_LINES).min(MAX_LINES);
    let tail = crate::build_log::tail_in(data, id, lines, p.ansi).map_err(ApiError::internal)?;
    serde_json::to_value(tail).map_err(|e| ApiError::internal(e.into()))
}

#[derive(Deserialize)]
struct ContainerParams {
    container: String,
    #[serde(default)]
    lines: Option<usize>,
}

fn own_container(container: &str) -> Result<(), ApiError> {
    if container.starts_with(crate::runtime::NAME_PREFIX) {
        Ok(())
    } else {
        let prefix = crate::runtime::NAME_PREFIX;
        Err(ApiError::invalid(format!("`{container}` is not a devsandbox container (`{prefix}…`)")))
    }
}

/// `containers.logs`'s answer.
#[derive(Debug, Serialize, Deserialize)]
pub struct ContainerLogs {
    pub text: String,
}

fn containers_logs(p: ContainerParams, logs: impl FnOnce(&str, usize) -> Result<String, ApiError>) -> Answer {
    own_container(&p.container)?;
    let lines = p.lines.unwrap_or(DEFAULT_LOG_LINES).min(MAX_LINES);
    let text = logs(&p.container, lines)?;
    serde_json::to_value(ContainerLogs { text }).map_err(|e| ApiError::internal(e.into()))
}

fn containers_inspect(p: ContainerParams, inspect: impl FnOnce(&str) -> Result<String, ApiError>) -> Answer {
    own_container(&p.container)?;
    let raw = inspect(&p.container)?;
    serde_json::from_str(&raw)
        .map_err(|e| ApiError::internal(anyhow::anyhow!("`{}`'s inspect output isn't JSON: {e}", p.container)))
}

#[derive(Deserialize)]
struct EnsureParams {
    instance: String,
    #[serde(default)]
    agent: Option<PathBuf>,
    #[serde(default)]
    wait: Option<f64>,
}

fn bridges_ensure(p: EnsureParams, ctx: &Ctx) -> Answer {
    let Some(bridges) = ctx.bridges else {
        return Err(ApiError::internal(anyhow::anyhow!("this daemon runs no bridges")));
    };
    if let Some(agent) = &p.agent {
        if !agent.is_absolute() {
            return Err(ApiError::invalid(format!("`agent` must be an absolute path, got `{}`", agent.display())));
        }
    }
    let wait = match p.wait {
        None => None,
        Some(secs) if secs.is_finite() && secs >= 0.0 => {
            Some(Duration::from_secs_f64(secs.min(MAX_ENSURE_WAIT.as_secs_f64())))
        }
        Some(secs) => return Err(ApiError::invalid(format!("`wait` must be seconds >= 0, got {secs}"))),
    };
    let container = bridges
        .container(&p.instance)
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::not_found(format!("no instance `{}`", p.instance)))?;
    if let Some(agent) = p.agent {
        bridges.report_agent(agent);
    }
    let ticket = bridges.reconcile_now(container.clone());
    let Some(wait) = wait else { return ok() };
    let r = bridges.wait_ready(&container, ticket, wait);
    Ok(json!({ "ok": true, "ready": r.ready, "error": r.error }))
}

fn forwarding<'a>(ctx: &Ctx<'a>) -> Result<&'a dyn Forwarding, ApiError> {
    ctx.forwards.ok_or_else(|| ApiError::internal(anyhow::anyhow!("this daemon runs no forwards")))
}

fn absolute_dir(dir: &Path) -> Result<(), ApiError> {
    if dir.is_absolute() {
        Ok(())
    } else {
        Err(ApiError::invalid(format!("`dir` must be absolute, got `{}`", dir.display())))
    }
}

#[derive(Deserialize)]
struct ForwardsListParams {
    #[serde(default)]
    dir: Option<PathBuf>,
    #[serde(default)]
    machines: bool,
}

fn forwards_list(p: ForwardsListParams, ctx: &Ctx) -> Answer {
    let forwards = forwarding(ctx)?;
    if let Some(dir) = &p.dir {
        absolute_dir(dir)?;
    }
    serde_json::to_value(forwards.list(p.dir, p.machines)?).map_err(|e| ApiError::internal(e.into()))
}

#[derive(Deserialize)]
struct ForwardsAddParams {
    dir: PathBuf,
    #[serde(default)]
    instance: Option<String>,
    #[serde(default)]
    service: Option<String>,
    #[serde(default)]
    address: Option<String>,
    spec: String,
    #[serde(default)]
    machine: Option<String>,
}

fn add_request(p: ForwardsAddParams) -> Result<AddRequest, ApiError> {
    absolute_dir(&p.dir)?;
    let instance = p.instance.filter(|s| !s.is_empty());
    let service = p.service.filter(|s| !s.is_empty());
    if instance.is_none() && service.is_none() {
        return Err(ApiError::invalid("name an `instance`, a `service`, or both"));
    }
    let (host_port, container_port) = crate::commands::port::parse_port_spec(&p.spec).map_err(ApiError::invalid)?;
    let bind = match &p.address {
        Some(a) => a.parse().map_err(|_| ApiError::invalid(format!("bad address `{a}`")))?,
        None => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
    };
    let machine = p.machine.filter(|s| !s.is_empty());
    Ok(AddRequest { dir: p.dir, instance, service, bind, host_port, container_port, machine })
}

fn forwards_add(p: ForwardsAddParams, ctx: &Ctx) -> Answer {
    let forwards = forwarding(ctx)?;
    let added = forwards.add(add_request(p)?)?;
    serde_json::to_value(added).map_err(|e| ApiError::internal(e.into()))
}

#[derive(Deserialize)]
struct ForwardsRmParams {
    id: u64,
}

fn forwards_rm(p: ForwardsRmParams, ctx: &Ctx) -> Answer {
    let removed = forwarding(ctx)?.rm(p.id)?;
    let view = ForwardRemoved { ok: true, local: removed.local, configured: removed.configured };
    serde_json::to_value(view).map_err(|e| ApiError::internal(e.into()))
}

/// A permission request as `access.*` show it. What the sandbox's call
/// chose (method, route, repo, a presence target) has its control
/// characters escaped, so no client prints a container's terminal escapes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccessRequest {
    pub id: String,
    pub instance: String,
    pub instance_id: String,
    pub sandbox: String,
    pub credential: String,
    pub kind: String,
    pub scope: String,
    pub repo: Option<String>,
    pub method: String,
    pub route: String,
    /// A presence request's target (the ref or tag it acts on): answered
    /// once or for this instance only, never always.
    pub presence: Option<String>,
    /// A login request's tokens: answered once or deny only.
    pub login: Option<AccessLogin>,
    /// Unix seconds.
    pub opened_at: u64,
    /// A call waits on it now; else only a late answer is left.
    pub held: bool,
    pub waiting: usize,
}

/// What a login request would store under its credential, the account,
/// note and what it replaces with control characters escaped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccessLogin {
    /// Whose tokens they are, as the provider's token response names them;
    /// none when the claim names no account field (an MCP server's login).
    pub account: Option<String>,
    /// No credential by that name yet: `once` may name the one to create.
    /// False for a secret added to an existing credential, which takes no
    /// name.
    pub new: bool,
    /// The profile whose secret the login writes (`credential` is then
    /// `<name>@<profile>`); null for the credential's shared secret.
    pub profile: Option<String>,
    /// The claim's terms note.
    pub note: Option<String>,
    /// An existing credential's stored secret the login overwrites, as the
    /// home's store and `credentials.toml` describe it (`<at>` RFC 3339
    /// UTC): `a pasted token`, `a pasted token, expires|expired <at>`,
    /// `a login, renewable`, `a login, renewable until <at>`, `a login,
    /// its refresh token expired <at>`, `a login, expires|expired <at>`,
    /// `a login, no expiry`, `nothing stored`, or `unknown (cannot read
    /// the store: <why>)`. A confirmed login is refused, nothing stored,
    /// when the credential reads otherwise by then. None for a new
    /// credential and for a profile's secret added to an existing one
    /// (`new` false), whose other secrets stay.
    pub replaces: Option<String>,
}

impl AccessRequest {
    pub fn new(r: &asks::Request) -> AccessRequest {
        let printable = crate::open::printable;
        AccessRequest {
            id: r.id.clone(),
            instance: r.instance.clone(),
            instance_id: r.key.instance_id.clone(),
            sandbox: r.sandbox.clone(),
            credential: r.key.credential.clone(),
            kind: r.kind.clone(),
            scope: r.key.scope.clone(),
            repo: r.key.repo.as_deref().map(printable),
            method: printable(&r.method),
            route: printable(&r.route),
            presence: r.key.presence.as_ref().map(|p| printable(&p.target)),
            login: r.login.as_ref().map(|l| AccessLogin {
                account: l.account.as_deref().map(printable),
                new: l.new,
                profile: l.profile.clone(),
                note: l.note.as_deref().map(printable),
                replaces: l.replaces.as_deref().map(printable),
            }),
            opened_at: r.opened_unix,
            held: r.waiting > 0,
            waiting: r.waiting,
        }
    }
}

fn asking<'a>(ctx: &Ctx<'a>) -> Result<&'a Registry, ApiError> {
    ctx.access.ok_or_else(|| ApiError::internal(anyhow::anyhow!("this daemon brokers no credentials")))
}

fn access_pending(ctx: &Ctx) -> Answer {
    let requests: Vec<AccessRequest> = asking(ctx)?.pending().iter().map(AccessRequest::new).collect();
    Ok(json!({ "requests": requests }))
}

#[derive(Deserialize)]
struct DecideParams {
    request: String,
    answer: String,
    #[serde(default)]
    name: Option<String>,
}

fn access_decide(p: DecideParams, ctx: &Ctx) -> Answer {
    let registry = asking(ctx)?;
    let answer = asks::Answer::parse(&p.answer)
        .ok_or_else(|| ApiError::invalid(format!("unknown answer `{}` (once, instance, always, deny)", p.answer)))?;
    let request = registry
        .decide(&p.request, answer, p.name.as_deref())
        .map_err(|e| match e.downcast_ref::<asks::BadAnswer>() {
            Some(bad) => ApiError::invalid(bad.to_string()),
            None => ApiError::internal(e),
        })?
        .ok_or_else(|| ApiError::not_found(format!("no pending request `{}`", crate::open::printable(&p.request))))?;
    Ok(json!({ "request": AccessRequest::new(&request) }))
}

#[derive(Deserialize)]
struct ClaimDecideParams {
    credential: String,
    version: String,
    answer: String,
}

/// `access.claimDecide`'s answer: what was done, as `devsandbox access
/// approve` says it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimDecided {
    /// `approved claim version <short> for …` or `dropped pending claim
    /// version <short> of …`, naming the credential.
    pub line: String,
    /// An approved version fencing org routes on a credential naming no
    /// orgs: the broker refuses those routes until `orgs` is set.
    pub note: Option<String>,
}

fn access_claim_decide(p: ClaimDecideParams, ctx: &Ctx) -> Answer {
    use crate::commands::access::{self, ClaimAnswer, ClaimApproved, ClaimNotPending};
    let data = asking(ctx)?.data();
    let answer = ClaimAnswer::parse(&p.answer)
        .ok_or_else(|| ApiError::invalid(format!("unknown answer `{}` (approve, drop)", crate::open::printable(&p.answer))))?;
    let (line, note) = access::claim_decide(data, &p.credential, &p.version, answer).map_err(|e| {
        if e.downcast_ref::<ClaimNotPending>().is_some() {
            ApiError::not_found(crate::open::printable(&e.to_string()))
        } else if e.downcast_ref::<ClaimApproved>().is_some() {
            ApiError::conflict(e.to_string())
        } else {
            ApiError::internal(e)
        }
    })?;
    to_value(ClaimDecided { line, note })
}

#[derive(Deserialize)]
struct AccessLsParams {
    #[serde(default)]
    credential: Option<String>,
}

/// `access.ls`'s answer: this host's credentials as `devsandbox access ls
/// --json` lists them, without its folders' GitHub fences and the fields
/// it keeps on each credential for the shared secret. Rule repos, instance
/// names and presence targets come from configs and sandboxes as they
/// are: a client prints them as plain text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccessListing {
    pub credentials: Vec<crate::commands::access::Credential>,
}

fn access_ls(p: AccessLsParams, ctx: &Ctx) -> Answer {
    use crate::commands::access::{self, NoCredential};
    let data = asking(ctx)?.data();
    let state = load_state(&host_state(ctx)?)?;
    let credentials = access::list_at(data, &state, p.credential.as_deref(), &mut access::config_access, access::now())
        .map_err(|e| match e.downcast_ref::<NoCredential>() {
            Some(_) => ApiError::not_found(crate::open::printable(&e.to_string())),
            None => ApiError::internal(e),
        })?;
    to_value(AccessListing { credentials })
}

#[derive(Deserialize)]
struct AccessRevokeParams {
    request: String,
}

/// `access.revoke`'s answer: what was dropped, as `devsandbox access revoke
/// <request>` says it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessRevoked {
    /// `dropped the rule of request <id> on …` or `dropped the <answer>
    /// answer of request <id> (…)`, ending `its calls are asked again`.
    /// Control characters escaped.
    pub line: String,
}

fn access_revoke(p: AccessRevokeParams, ctx: &Ctx) -> Answer {
    use crate::commands::access::{self, NoAnswer};
    let data = asking(ctx)?.data();
    if !asks::is_request_id(&p.request) {
        return Err(ApiError::invalid(format!(
            "`{}` is no request id (R-…): revoking a credential, a secret or an approved claim version is `devsandbox access revoke`'s",
            crate::open::printable(&p.request)
        )));
    }
    let line = access::revoke_answer_at(data, &p.request).map_err(|e| match e.downcast_ref::<NoAnswer>() {
        Some(_) => ApiError::not_found(e.to_string()),
        None => ApiError::internal(e),
    })?;
    to_value(AccessRevoked { line: crate::open::printable(&line) })
}

/// The web dashboard's server, as `web.*` answer and `web.changed` carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebStatus {
    /// The daemon wants it running (`[web] enabled`), restarting it when
    /// it dies.
    pub enabled: bool,
    /// Listening, its address line printed.
    pub running: bool,
    /// The server's process while there is one.
    pub pid: Option<u32>,
    pub port: u16,
    /// The reaches that are on (`local`, `network`, `tailscale`, in that
    /// order): the wanted run's, or, stopped, those a start without
    /// reaches would use (the saved ones, else the default: `tailscale`
    /// when this build has the Tailscale sidecar and its node has logged
    /// in before, else `local`).
    pub reaches: Vec<String>,
    /// Every reach a start can turn on, with its address: `tailscale`
    /// only when this build has the Tailscale sidecar, showing the last
    /// state its node reported (`web.changed` follows each).
    pub choices: Vec<WebReachChoice>,
    /// The address of each reach that is on and has one now: `local`'s,
    /// the network's, then the node's once it is ready.
    pub urls: Vec<String>,
    /// Why the last run ended or couldn't start (the port in use, the
    /// Tailscale sidecar exiting, …).
    pub error: Option<String>,
    /// Runs started again after one ended, since the last `web.start`.
    pub restarts: u32,
}

/// One reach `web.start` can turn on, as `web.status` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebReachChoice {
    /// `local`, `network` or `tailscale`.
    pub reach: String,
    /// In `reaches`.
    pub on: bool,
    /// A start with it can succeed now: for `tailscale`, false only while
    /// its running node reports HTTPS certificates off in the tailnet.
    pub available: bool,
    /// For `tailscale`, its node's state when not ready:
    /// `log in at <url>` (once, to add it to the tailnet), connecting, or
    /// HTTPS certificates off; else why it isn't available.
    pub why: Option<String>,
    /// The address a device opens with it; none when it has none now (no
    /// LAN address, for `network`; the node not ready, for `tailscale`:
    /// `https://<its DNS name>/` once it is).
    pub address: Option<String>,
}

fn web_server<'a>(ctx: &Ctx<'a>) -> Result<&'a dyn WebServing, ApiError> {
    ctx.web_server.ok_or_else(|| ApiError::internal(anyhow::anyhow!("this daemon runs no web server")))
}

#[derive(Deserialize)]
struct WebStartParams {
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    reaches: Option<Vec<String>>,
}

fn web_start(p: WebStartParams, ctx: &Ctx) -> Answer {
    let web = web_server(ctx)?;
    if p.port == Some(0) {
        return Err(ApiError::invalid("`port` must be 1 to 65535"));
    }
    let reaches = p.reaches.map(|r| web_reaches(&r)).transpose()?;
    to_value(web.start(p.port, reaches).map_err(ApiError::internal)?)
}

fn web_reaches(names: &[String]) -> Result<crate::daemon_config::WebReaches, ApiError> {
    let reaches = names.iter().map(|r| r.parse()).collect::<Result<crate::daemon_config::WebReaches, String>>().map_err(ApiError::invalid)?;
    if reaches.is_empty() {
        return Err(ApiError::invalid("`reaches` must name at least one of `local`, `network` or `tailscale`"));
    }
    Ok(reaches)
}

/// A paired web device, as `webDevices.*` show it: never its token or the
/// token's hash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebDevice {
    /// `D-` and 12 Crockford base32 characters.
    pub id: String,
    pub name: String,
    /// Unix seconds.
    pub paired: u64,
    /// Unix seconds, written at most hourly.
    pub last_seen: u64,
    /// It may open terminals in this host's instances with no container
    /// (`webDevices.set`); off at pairing.
    pub host_terminals: bool,
}

impl WebDevice {
    fn new(d: Device) -> WebDevice {
        WebDevice { id: d.id, name: d.name, paired: d.paired, last_seen: d.last_seen, host_terminals: d.host_terminals }
    }
}

/// `webPairing.open`'s answer. The secret is the requesting browser's
/// alone: `webPairing.wait` takes it; the code is what the device shows.
#[derive(Serialize, Deserialize)]
pub struct PairingOpened {
    /// `P-` and 12 Crockford base32 characters.
    pub id: String,
    /// 6 digits.
    pub code: String,
    pub secret: String,
}

/// `webPairing.wait`'s answer.
#[derive(Serialize, Deserialize)]
pub struct PairingWaited {
    /// `approved`, `denied`, `expired`, `pending` (not decided yet: call
    /// again) or `unknown` (no such request for this secret, or its outcome
    /// already answered).
    pub state: String,
    /// The device's token, its cookie: `approved` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// The device's id: `approved` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

/// A pending pairing request as `webPairing.pending` lists it: never its
/// code or secret.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairingRequest {
    pub id: String,
    /// The device's name, from its User-Agent.
    pub name: String,
    /// Where it connected from.
    pub address: String,
    /// Seconds since it opened.
    pub age: u64,
}

/// `webPairing.decide`'s answer.
#[derive(Debug, Serialize, Deserialize)]
pub struct PairingDecided {
    /// The request's id.
    pub request: String,
    pub approved: bool,
    /// The device the approval paired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<WebDevice>,
}

fn pairing<'a>(ctx: &Ctx<'a>) -> Result<&'a dyn WebPairing, ApiError> {
    ctx.web.ok_or_else(|| ApiError::internal(anyhow::anyhow!("this daemon pairs no web devices")))
}

fn retry_secs(d: Duration) -> u64 {
    (d.as_secs() + u64::from(d.subsec_nanos() > 0)).max(1)
}

fn refused(r: Refused) -> ApiError {
    match r {
        Refused::Name(e) => ApiError::invalid(e.to_string()),
        Refused::TooMany { retry_after } => {
            ApiError::busy(format!("too many pairing requests are open: retry in {}s", retry_secs(retry_after)))
        }
        Refused::TooManyFromAddress { retry_after } => ApiError::busy(format!(
            "too many pairing requests are open from this address: retry in {}s",
            retry_secs(retry_after)
        )),
        Refused::TooSoon { retry_after } => ApiError::busy(format!(
            "a pairing request opened from this address just now: retry in {}s",
            retry_secs(retry_after)
        )),
        Refused::Draining => ApiError::busy("the daemon is restarting: retry in 1s"),
        Refused::Random(e) => ApiError::internal(anyhow::anyhow!(e)),
    }
}

#[derive(Deserialize)]
struct PairOpenParams {
    name: String,
    address: String,
}

fn web_pairing_open(p: PairOpenParams, ctx: &Ctx) -> Answer {
    let web = pairing(ctx)?;
    let opened = web.pairings().open(&p.name, &p.address).map_err(refused)?;
    web.opened(p.name.trim(), &p.address);
    to_value(PairingOpened { id: opened.id, code: opened.code, secret: opened.secret })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairWaitParams {
    id: String,
    secret: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

fn web_pairing_wait(p: PairWaitParams, ctx: &Ctx) -> Answer {
    let web = pairing(ctx)?;
    let timeout = p.timeout_ms.map_or(MAX_PAIRING_WAIT, |ms| Duration::from_millis(ms).min(MAX_PAIRING_WAIT));
    let state = |s: &str| PairingWaited { state: s.to_string(), token: None, device: None };
    let waited = match web.pairings().wait(&p.id, &p.secret, timeout) {
        WaitOutcome::Approved { token, device_id } => {
            PairingWaited { state: "approved".into(), token: Some(token), device: Some(device_id) }
        }
        WaitOutcome::Denied => state("denied"),
        WaitOutcome::Expired => state("expired"),
        WaitOutcome::Pending => state("pending"),
        WaitOutcome::Unknown => state("unknown"),
    };
    to_value(waited)
}

fn web_pairing_pending(ctx: &Ctx) -> Answer {
    let requests: Vec<PairingRequest> = pairing(ctx)?
        .pairings()
        .pending()
        .into_iter()
        .map(|r| PairingRequest { id: r.id, name: r.name, address: r.address, age: r.age_secs })
        .collect();
    Ok(json!({ "requests": requests }))
}

#[derive(Deserialize)]
struct PairDecideParams {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    deny: bool,
}

fn web_pairing_decide(p: PairDecideParams, ctx: &Ctx) -> Answer {
    let web = pairing(ctx)?;
    let pairings = web.pairings();
    let by_code = |code: &str| {
        pairings
            .lookup_by_code(code)
            .ok_or_else(|| ApiError::not_found(format!("no pending pairing request with code `{}`", crate::open::printable(code))))
    };
    let (id, decision) = match (p.id, p.code, p.deny) {
        (Some(id), _, true) => (id, Decision::Deny),
        (None, Some(code), true) => (by_code(&code)?, Decision::Deny),
        (None, None, true) => return Err(ApiError::invalid("denying takes the request's `id` or its `code`")),
        (_, None, false) => return Err(ApiError::invalid("approving takes the `code` the device shows")),
        (Some(id), Some(code), false) => (id, Decision::Approve { code }),
        (None, Some(code), false) => (by_code(&code)?, Decision::Approve { code }),
    };
    let decided = pairings.decide(&id, decision).map_err(|e| match e {
        DecideError::NotFound => ApiError::not_found(format!("no pending pairing request `{}`", crate::open::printable(&id))),
        DecideError::WrongCode => ApiError::invalid("the code doesn't match"),
        DecideError::Store(e) => ApiError::internal(e),
    })?;
    let answer = match decided {
        DecideOutcome::Approved(device) => {
            web.devices_changed();
            PairingDecided { request: id, approved: true, device: Some(WebDevice::new(device)) }
        }
        DecideOutcome::Denied => PairingDecided { request: id, approved: false, device: None },
    };
    to_value(answer)
}

fn web_devices_list(ctx: &Ctx) -> Answer {
    let devices = pairing(ctx)?.devices().list().map_err(ApiError::internal)?;
    let devices: Vec<WebDevice> = devices.into_iter().map(WebDevice::new).collect();
    Ok(json!({ "devices": devices }))
}

#[derive(Deserialize)]
struct DeviceRenameParams {
    id: String,
    name: String,
}

fn no_device(id: &str) -> ApiError {
    ApiError::not_found(format!("no web device `{}`", crate::open::printable(id)))
}

fn web_devices_rename(p: DeviceRenameParams, ctx: &Ctx) -> Answer {
    let web = pairing(ctx)?;
    let renamed = web.devices().rename(&p.id, &p.name).map_err(|e| match e.downcast_ref::<InvalidName>() {
        Some(bad) => ApiError::invalid(bad.to_string()),
        None => ApiError::internal(e),
    })?;
    let device = renamed.ok_or_else(|| no_device(&p.id))?;
    web.devices_changed();
    to_value(WebDevice::new(device))
}

#[derive(Deserialize)]
struct DeviceSetParams {
    id: String,
    host_terminals: bool,
}

fn web_devices_set(p: DeviceSetParams, ctx: &Ctx) -> Answer {
    if ctx.host.is_none_or(|host| host.caller != HostCaller::CommandLine) {
        return Err(ApiError::denied(host_terminals_only_here("web set DEVICE")));
    }
    let web = pairing(ctx)?;
    let device = web.devices().set_host_terminals(&p.id, p.host_terminals).map_err(ApiError::internal)?;
    let device = device.ok_or_else(|| no_device(&p.id))?;
    web.devices_changed();
    to_value(WebDevice::new(device))
}

#[derive(Deserialize)]
struct DeviceIdParams {
    id: String,
}

fn web_devices_revoke(p: DeviceIdParams, ctx: &Ctx) -> Answer {
    let web = pairing(ctx)?;
    if !web.devices().revoke(&p.id).map_err(ApiError::internal)? {
        return Err(no_device(&p.id));
    }
    web.devices_changed();
    ok()
}

#[derive(Deserialize)]
struct DeviceVerifyParams {
    token: String,
}

fn web_devices_verify(p: DeviceVerifyParams, ctx: &Ctx) -> Answer {
    let device = pairing(ctx)?.devices().verify(&p.token, crate::web_devices::unix_now()).map_err(ApiError::internal)?;
    let host_terminals = device.as_ref().is_some_and(|d| d.host_terminals);
    Ok(json!({ "device": device.map(|d| d.id), "host_terminals": host_terminals }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devsbd::notify::{Level, Record};
    use crate::inbox::form;
    use crate::inbox::thread::HostVerb;
    use crate::inbox::wire::*;
    use crate::inbox::{Block, FormRecord};
    use crate::inbox::{store, Action, Compose, State, ThreadPut};

    fn store_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("devsandbox-api-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("inbox.json")
    }

    fn action(id: &str) -> Action {
        Action { id: id.into(), label: id.to_uppercase(), ..Action::default() }
    }

    fn put(path: &Path, owner: &str, name: &str, key: &str, state: State) {
        let put = ThreadPut {
            key: key.into(),
            title: format!("{key} title"),
            state,
            compose: Some(Compose::default()),
            actions: vec![action("go")],
            ..ThreadPut::default()
        };
        store::update_at(path, |i| i.put(owner, name, 10, put)).unwrap();
    }

    fn notify(path: &Path, owner: &str, msg: &str) {
        let record = Record { level: Level::Warn, key: None, link: None, msg: msg.into(), at: 5 };
        store::update_at(path, |i| i.push(owner.into(), owner.into(), record, true)).unwrap();
    }

    fn run(path: &Path, method: &str, params: Value) -> Answer {
        call(method, params, &Ctx { inbox: path, client: "api:test", bridges: None, forwards: None, access: None, web: None, web_server: None, host: None })
    }

    fn on_default(container: &str) -> ContainerRef {
        ContainerRef::new(crate::runtime::default_runtime(), container)
    }

    #[derive(Default)]
    struct FakeBridges {
        agents: std::cell::RefCell<Vec<PathBuf>>,
        woken: std::cell::RefCell<Vec<ContainerRef>>,
        waits: std::cell::RefCell<Vec<(u64, Duration)>>,
        readiness: Option<Readiness>,
    }

    impl Bridging for FakeBridges {
        fn container(&self, instance: &str) -> anyhow::Result<Option<ContainerRef>> {
            match instance {
                "web" => Ok(Some(on_default("devsandbox-web"))),
                "broken" => anyhow::bail!("state unreadable"),
                _ => Ok(None),
            }
        }
        fn report_agent(&self, path: PathBuf) {
            self.agents.borrow_mut().push(path);
        }
        fn reconcile_now(&self, container: ContainerRef) -> u64 {
            self.woken.borrow_mut().push(container);
            self.woken.borrow().len() as u64
        }
        fn wait_ready(&self, container: &ContainerRef, ticket: u64, timeout: Duration) -> Readiness {
            assert_eq!(*container, on_default("devsandbox-web"));
            self.waits.borrow_mut().push((ticket, timeout));
            self.readiness.clone().unwrap()
        }
    }

    #[test]
    fn bridges_ensure_waits_only_when_asked_and_caps_the_wait() {
        let path = store_path("ensure-wait");
        let not = Readiness { ready: false, error: Some("helper in devsandbox-web is outdated".into()) };
        let fake = FakeBridges { readiness: Some(not), ..FakeBridges::default() };
        let ensure = |params: Value| call("bridges.ensure", params, &Ctx { inbox: &path, client: "api:test", bridges: Some(&fake), forwards: None, access: None, web: None, web_server: None, host: None });

        assert_eq!(ensure(json!({"instance": "web"})).unwrap(), json!({"ok": true}), "no wait: unchanged");
        assert!(fake.waits.borrow().is_empty());
        assert_eq!(
            ensure(json!({"instance": "web", "wait": 10})).unwrap(),
            json!({"ok": true, "ready": false, "error": "helper in devsandbox-web is outdated"})
        );
        ensure(json!({"instance": "web", "wait": 0.5})).unwrap();
        ensure(json!({"instance": "web", "wait": 3600})).unwrap();
        assert_eq!(
            *fake.waits.borrow(),
            [(2, Duration::from_secs(10)), (3, Duration::from_millis(500)), (4, MAX_ENSURE_WAIT)],
            "each wait is on its own request's ticket; the cap is a bit over the bridge's 10 s handshake timeout, so a timed-out handshake still reports why"
        );
        assert_eq!(code(ensure(json!({"instance": "web", "wait": -1}))), "invalid");
        assert_eq!(code(ensure(json!({"instance": "web", "wait": "soon"}))), "invalid");
        assert_eq!(fake.woken.borrow().len(), 4, "a bad wait wakes nothing");

        let ready = FakeBridges { readiness: Some(Readiness { ready: true, error: None }), ..FakeBridges::default() };
        let r = call("bridges.ensure", json!({"instance": "web", "wait": 10}), &Ctx { inbox: &path, client: "api:test", bridges: Some(&ready), forwards: None, access: None, web: None, web_server: None, host: None });
        assert_eq!(r.unwrap(), json!({"ok": true, "ready": true, "error": null}));
    }

    #[test]
    fn bridges_ensure_records_the_agent_and_reconciles_the_instance() {
        let path = store_path("ensure");
        let fake = FakeBridges::default();
        let ensure = |params: Value| call("bridges.ensure", params, &Ctx { inbox: &path, client: "api:test", bridges: Some(&fake), forwards: None, access: None, web: None, web_server: None, host: None });

        assert_eq!(ensure(json!({"instance": "web", "agent": "/tmp/ssh-x/agent.1"})).unwrap(), json!({"ok": true}));
        assert_eq!(ensure(json!({"instance": "web", "agent": null})).unwrap(), json!({"ok": true}));
        assert_eq!(ensure(json!({"instance": "web"})).unwrap(), json!({"ok": true}));
        assert_eq!(*fake.agents.borrow(), [PathBuf::from("/tmp/ssh-x/agent.1")]);
        assert_eq!(*fake.woken.borrow(), vec![on_default("devsandbox-web"); 3]);

        assert_eq!(code(ensure(json!({"instance": "nope", "agent": "/a"}))), "not-found");
        assert_eq!(code(ensure(json!({"instance": "web", "agent": "rel/agent"}))), "invalid");
        assert_eq!(code(ensure(json!({"instance": "web", "agent": ""}))), "invalid");
        assert_eq!(code(ensure(json!({"agent": "/a"}))), "invalid");
        assert_eq!(code(ensure(json!({"instance": "broken"}))), "internal");
        assert_eq!(fake.agents.borrow().len(), 1);
        assert_eq!(fake.woken.borrow().len(), 3);

        assert_eq!(code(run(&path, "bridges.ensure", json!({"instance": "web"}))), "internal");
    }

    fn code(r: Answer) -> &'static str {
        r.unwrap_err().code
    }

    fn id_of(path: &Path, owner: &str, key: &str) -> u64 {
        ops::thread_id(&ops::load(path).unwrap(), owner, key).unwrap()
    }

    #[test]
    fn list_filters_like_the_dashboard_views() {
        let path = store_path("views");
        put(&path, "d-id", "d", "asks", State::NeedsYou);
        put(&path, "d-id", "d", "busy", State::Active);
        put(&path, "d-id", "d", "over", State::Done);
        put(&path, "gone-id", "gone", "old", State::Active);
        store::update_at(&path, |i| i.archive_owner("gone-id")).unwrap();
        notify(&path, "w-id", "built\nsecond line");
        let inbox = ops::load(&path).unwrap();
        for view in View::ALL {
            let r = run(&path, "inbox.threads.list", json!({ "view": view.as_str() })).unwrap();
            let mut got: Vec<u64> = r.as_array().unwrap().iter().map(|t| t["id"].as_u64().unwrap()).collect();
            let mut want: Vec<u64> = inbox.threads.iter().filter(|t| view.shows(t)).map(|t| t.id).collect();
            got.sort();
            want.sort();
            assert_eq!(got, want, "{view:?}");
        }
        let all = run(&path, "inbox.threads.list", Value::Null).unwrap();
        assert_eq!(all.as_array().unwrap().len(), 5);
        let needs = run(&path, "inbox.threads.list", json!({"view":"needs-you"})).unwrap();
        let titles: Vec<&str> = needs.as_array().unwrap().iter().map(|t| t["title"].as_str().unwrap()).collect();
        assert_eq!(titles, ["asks title", "built"], "notify title is its first line; newest change first");
        assert_eq!(code(run(&path, "inbox.threads.list", json!({"view":"nope"}))), "invalid");
        assert_eq!(code(run(&path, "inbox.threads.list", json!({"view":3}))), "invalid");
    }

    #[test]
    fn summary_wire_shape() {
        let path = store_path("shape");
        put(&path, "d-id", "d", "pr-1", State::NeedsYou);
        let r = run(&path, "inbox.threads.list", json!({})).unwrap();
        let t = &r[0];
        assert_eq!(t["owner"], "d-id");
        assert_eq!(t["owner_name"], "d");
        assert_eq!(t["key"], "pr-1");
        assert_eq!(t["kind"], "thread");
        assert_eq!(t["state"], "needs-you");
        assert_eq!(t["status"], Value::Null);
        assert_eq!(t["unread"], true);
        assert_eq!(t["archived"], false);
        assert_eq!(t["needs_you"], true);
        assert_eq!(t["changed_at"], 10);
        assert!(t["id"].is_u64());
    }

    #[test]
    fn get_addresses_by_id_or_owner_and_key() {
        let path = store_path("get");
        put(&path, "d-id", "d", "pr-1", State::NeedsYou);
        notify(&path, "w-id", "hello");
        let id = id_of(&path, "d-id", "pr-1");

        let by_id = run(&path, "inbox.thread.get", json!({ "thread": id })).unwrap();
        let by_owner_id = run(&path, "inbox.thread.get", json!({"owner":"d-id","key":"pr-1"})).unwrap();
        let by_name = run(&path, "inbox.thread.get", json!({"owner":"d","key":"pr-1"})).unwrap();
        assert_eq!(by_id, by_owner_id);
        assert_eq!(by_id, by_name);
        assert_eq!(by_id["title"], "pr-1 title");
        assert_eq!(by_id["actions"][0]["id"], "go");
        assert_eq!(by_id["actions"][0]["sends_event"], true);
        assert_eq!(by_id["actions"][0]["host"], Value::Null);
        assert_eq!(by_id["compose"], json!({"placeholder": null, "hint": null}));
        assert_eq!(by_id["feed"], json!([]), "a new thread's feed is empty");
        assert_eq!(by_id["events_pending"], 0);
        assert_eq!(by_id["notes"], json!([]));

        let n = ops::load(&path).unwrap().threads.iter().find(|t| t.kind == Kind::Notify).unwrap().id;
        let note = run(&path, "inbox.thread.get", json!({ "thread": n })).unwrap();
        assert_eq!((note["kind"].as_str(), note["level"].as_str()), (Some("notify"), Some("warn")));
        assert_eq!(note["notes"][0]["msg"], "hello");

        assert_eq!(code(run(&path, "inbox.thread.get", json!({"thread": 999}))), "not-found");
        assert_eq!(code(run(&path, "inbox.thread.get", json!({"owner":"d","key":"pr-9"}))), "not-found");
        assert_eq!(code(run(&path, "inbox.thread.get", json!({"owner":"d"}))), "invalid");
        assert_eq!(code(run(&path, "inbox.thread.get", json!({"thread": id, "owner":"d","key":"pr-1"}))), "invalid");
        assert_eq!(code(run(&path, "inbox.thread.get", json!({}))), "invalid");
        assert_eq!(code(run(&path, "inbox.thread.get", json!({"thread": "x"}))), "invalid");
    }

    #[test]
    fn detail_feed_wire_shape() {
        let path = store_path("feed");
        let header = |state: State, status: &str| ThreadPut {
            key: "pr-1".into(),
            title: "t".into(),
            state,
            status: Some(status.into()),
            compose: Some(Compose { placeholder: Some("p".into()), hint: Some("h".into()) }),
            actions: vec![action("go"), Action { done: true, ..action("fin") }],
            ..ThreadPut::default()
        };
        let send = |text: &str| crate::inbox::MessageSend {
            thread: "pr-1".into(),
            id: "m".into(),
            blocks: vec![Block::Markdown { text: text.into() }],
        };
        store::update_at(&path, |i| {
            i.put("d-id", "d", 10, header(State::Active, "a"));
            i.send("d-id", 10, send("hello"));
        })
        .unwrap();
        let id = id_of(&path, "d-id", "pr-1");
        run(&path, "inbox.thread.act", json!({"thread": id, "action": "go"})).unwrap();
        run(&path, "inbox.thread.reply", json!({"thread": id, "text": "hi"})).unwrap();
        run(&path, "inbox.thread.done", json!({"thread": id})).unwrap();
        run(&path, "inbox.thread.reopen", json!({"thread": id})).unwrap();
        store::update_at(&path, |i| {
            i.put("d-id", "d", 20, header(State::NeedsYou, "b"));
            i.send("d-id", 20, send("hello again"));
        })
        .unwrap();

        let t = run(&path, "inbox.thread.get", json!({"thread": id})).unwrap();
        assert_eq!(t["compose"], json!({"placeholder": "p", "hint": "h"}));
        let mut feed = t["feed"].clone();
        for item in feed.as_array_mut().unwrap() {
            assert!(item["seq"].is_u64(), "{item}");
            assert!(item["at"].is_u64(), "{item}");
            let item = item.as_object_mut().unwrap();
            item.remove("seq");
            item.remove("at");
        }
        assert_eq!(
            feed,
            json!([
                {"type": "message", "id": "m", "blocks": [{"type": "markdown", "text": "hello again"}], "edited": true, "withdrawn": false},
                {"type": "action", "action": "go", "label": "GO"},
                {"type": "reply", "text": "hi"},
                {"type": "marker", "marker": "done", "from": null, "to": null},
                {"type": "marker", "marker": "reopen", "from": null, "to": null},
                {"type": "marker", "marker": "state", "from": "active", "to": "needs-you"},
                {"type": "marker", "marker": "status", "from": "a", "to": "b"},
            ])
        );
        let wire = t.to_string();
        assert!(!wire.contains("client") && !wire.contains("api:test"), "{wire}");
        let stored = ops::load(&path).unwrap().to_json().unwrap();
        assert!(stored.contains("api:test"));
    }

    #[test]
    fn audit_client_names() {
        assert_eq!(audit_client("tui"), "tui");
        assert_eq!(audit_client("cli"), "cli");
        assert_eq!(audit_client("npm:my-ext"), "api:npm:my-ext");
        assert_eq!(audit_client("api:x"), "api:x");
        assert_eq!(audit_client(""), "api");
    }

    #[test]
    fn owner_name_prefers_the_live_thread() {
        let path = store_path("names");
        put(&path, "old-id", "d", "pr-1", State::Active);
        store::update_at(&path, |i| i.archive_owner("old-id")).unwrap();
        put(&path, "new-id", "d", "pr-1", State::NeedsYou);
        let t = run(&path, "inbox.thread.get", json!({"owner":"d","key":"pr-1"})).unwrap();
        assert_eq!(t["owner"], "new-id");
        let t = run(&path, "inbox.thread.get", json!({"owner":"old-id","key":"pr-1"})).unwrap();
        assert_eq!(t["archived"], true);
    }

    #[test]
    fn user_ops_enqueue_events_and_check_their_target() {
        let path = store_path("ops");
        put(&path, "d-id", "d", "pr-1", State::NeedsYou);
        let id = id_of(&path, "d-id", "pr-1");
        let by_key = json!({"owner":"d","key":"pr-1"});

        assert_eq!(run(&path, "inbox.thread.markRead", by_key.clone()).unwrap(), json!({"ok": true}));
        assert!(!ops::load(&path).unwrap().threads[0].unread);

        run(&path, "inbox.thread.act", json!({"thread": id, "action": "go"})).unwrap();
        run(&path, "inbox.thread.reply", json!({"thread": id, "text": " hi "})).unwrap();
        run(&path, "inbox.thread.done", by_key.clone()).unwrap();
        run(&path, "inbox.thread.reopen", json!({ "thread": id })).unwrap();
        let events: Vec<(String, Option<String>, Option<String>)> = ops::events(&path, "d-id")
            .unwrap()
            .into_iter()
            .map(|(_, e)| (e.kind.as_str().to_string(), e.action, e.text))
            .collect();
        assert_eq!(
            events,
            [
                ("action".into(), Some("go".into()), None),
                ("reply".into(), None, Some("hi".into())),
                ("done".into(), None, None),
                ("reopen".into(), None, None),
            ]
        );

        assert_eq!(code(run(&path, "inbox.thread.act", json!({"thread": id, "action": "nope"}))), "not-found");
        assert_eq!(code(run(&path, "inbox.thread.act", json!({ "thread": id }))), "invalid");
        assert_eq!(code(run(&path, "inbox.thread.reply", json!({"thread": id, "text": "  "}))), "invalid");
        assert_eq!(code(run(&path, "inbox.thread.done", json!({"thread": 999}))), "not-found");
        assert_eq!(code(run(&path, "inbox.thread.markRead", json!({"thread": 999}))), "not-found");
        assert_eq!(code(run(&path, "inbox.thread.reopen", json!({"owner":"x","key":"pr-1"}))), "not-found");

        notify(&path, "w-id", "n");
        let n = ops::load(&path).unwrap().threads.iter().find(|t| t.kind == Kind::Notify).unwrap().id;
        assert_eq!(code(run(&path, "inbox.thread.done", json!({ "thread": n }))), "invalid");
        store::update_at(&path, |i| i.archive_owner("d-id")).unwrap();
        assert_eq!(code(run(&path, "inbox.thread.reply", json!({"thread": id, "text": "x"}))), "denied");
        assert_eq!(ops::events(&path, "d-id").unwrap().len(), 4, "refused ops enqueue nothing");
    }

    fn with_form(path: &Path) -> u64 {
        put(path, "d-id", "d", "pr-1", State::NeedsYou);
        let blocks = vec![Block::Form(form::tests::mixed())];
        let send = crate::inbox::MessageSend { thread: "pr-1".into(), id: "run-1".into(), blocks };
        store::update_at(path, |i| i.send("d-id", 11, send)).unwrap();
        id_of(path, "d-id", "pr-1")
    }

    #[test]
    fn form_methods_check_before_applying() {
        let path = store_path("forms");
        let id = with_form(&path);
        let call = |method: &str, answers: Value| run(&path, method, json!({"thread": id, "message": "run-1", "answers": answers}));

        assert_eq!(call("inbox.form.saveDraft", json!({"pick": "b"})).unwrap(), json!({"ok": true}));
        assert_eq!(call("inbox.form.saveDraft", json!({"tags": ["y"]})).unwrap(), json!({"ok": true}));
        let t = run(&path, "inbox.thread.get", json!({"thread": id})).unwrap();
        let block = &t["feed"][0]["blocks"][0];
        assert_eq!((block["state"].clone(), block["draft"].clone()), (json!("open"), json!({"pick": "b", "tags": ["y"]})));
        assert_eq!(block["answers"], Value::Null);
        for bad in [json!({"nope": "a"}), json!({"pick": "z"}), json!({"pick": ["a"]}), json!({"note": "toolong"}), json!({"sure": "yes"})] {
            assert_eq!(code(call("inbox.form.saveDraft", bad.clone())), "invalid", "{bad}");
        }
        let missing = call("inbox.form.submit", json!({})).unwrap_err();
        assert_eq!((missing.code, missing.message.as_str()), ("invalid", "required questions unanswered: note"));
        assert_eq!(code(call("inbox.form.submit", json!({"note": "hi", "tags": "x"}))), "invalid");
        assert!(ops::events(&path, "d-id").unwrap().is_empty(), "refused ops enqueue nothing");
        assert_eq!(call("inbox.form.submit", json!({"note": "hi"})).unwrap(), json!({"ok": true}));
        let events = ops::events(&path, "d-id").unwrap();
        let [(_, e)] = &events[..] else { panic!("{events:?}") };
        assert_eq!(e.answers, Some(json!({"pick": "b", "tags": ["y"], "note": "hi", "sure": null})));

        assert_eq!(code(call("inbox.form.submit", json!({}))), "closed-form");
        assert_eq!(code(call("inbox.form.saveDraft", json!({"note": "x"}))), "closed-form");
        let t = run(&path, "inbox.thread.get", json!({"thread": id})).unwrap();
        let block = &t["feed"][0]["blocks"][0];
        assert_eq!(block["state"], "submitted");
        assert_eq!(block["draft"], json!({}));
        assert_eq!(block["answers"], json!({"pick": "b", "tags": ["y"], "note": "hi", "sure": null}));
        let sub = &t["feed"][1];
        assert_eq!((sub["type"].as_str(), sub["message"].as_str(), sub["form"].as_str()), (Some("submission"), Some("run-1"), Some("f")));
        assert_eq!(sub["answers"], json!({"pick": "b", "tags": ["y"], "note": "hi", "sure": null}));
        assert!(!t.to_string().contains("api:test"), "{t}");

        let by_key = json!({"owner": "d", "key": "pr-1", "message": "run-1", "answers": {}});
        assert_eq!(code(run(&path, "inbox.form.submit", by_key)), "closed-form");
        let none = json!({"thread": id, "message": "nope", "answers": {}});
        assert_eq!(code(run(&path, "inbox.form.saveDraft", none)), "not-found");
        assert_eq!(code(run(&path, "inbox.form.submit", json!({"thread": 999, "message": "run-1"}))), "not-found");
        assert_eq!(code(run(&path, "inbox.form.submit", json!({"thread": id}))), "invalid", "no message");
        store::update_at(&path, |i| {
            let send = crate::inbox::MessageSend { thread: "pr-1".into(), id: "plain".into(), blocks: vec![Block::Markdown { text: "x".into() }] };
            i.send("d-id", 12, send)
        })
        .unwrap();
        assert_eq!(code(run(&path, "inbox.form.submit", json!({"thread": id, "message": "plain"}))), "not-found");
        let other = crate::inbox::MessageSend { thread: "pr-1".into(), id: "run-2".into(), blocks: vec![Block::Form(form::tests::mixed())] };
        store::update_at(&path, |i| {
            i.send("d-id", 13, other);
            i.withdraw("d-id", "pr-1", "run-2")
        })
        .unwrap();
        assert_eq!(code(run(&path, "inbox.form.submit", json!({"thread": id, "message": "run-2"}))), "closed-form");
    }

    #[test]
    fn host_only_actions_and_replyless_threads_are_refused() {
        let path = store_path("refused");
        let put = ThreadPut {
            key: "k".into(),
            title: "t".into(),
            actions: vec![Action {
                host: Some(HostVerb::Logs(Default::default())),
                ..action("logs")
            }],
            ..ThreadPut::default()
        };
        store::update_at(&path, |i| i.put("d-id", "d", 1, put)).unwrap();
        let addr = json!({"owner":"d-id","key":"k","action":"logs","text":"hi"});
        let t = run(&path, "inbox.thread.get", addr.clone()).unwrap();
        assert_eq!((t["actions"][0]["host"].as_str(), t["actions"][0]["sends_event"].as_bool()), (Some("logs"), Some(false)));
        assert_eq!(code(run(&path, "inbox.thread.act", addr.clone())), "invalid");
        assert_eq!(code(run(&path, "inbox.thread.reply", addr)), "denied");
        assert!(ops::events(&path, "d-id").unwrap().is_empty());
    }

    #[test]
    fn dismiss_removes_notifications_only() {
        let path = store_path("dismiss");
        put(&path, "d-id", "d", "pr-1", State::Active);
        notify(&path, "w-id", "a");
        notify(&path, "w-id", "b");
        let inbox = ops::load(&path).unwrap();
        let notes: Vec<u64> = inbox.threads.iter().filter(|t| t.kind == Kind::Notify).map(|t| t.id).collect();
        let thread = id_of(&path, "d-id", "pr-1");

        run(&path, "inbox.notify.dismiss", json!({ "thread": notes[0] })).unwrap();
        assert_eq!(ops::load(&path).unwrap().threads.len(), 2);
        assert_eq!(code(run(&path, "inbox.notify.dismiss", json!({ "thread": notes[0] }))), "not-found");
        assert_eq!(code(run(&path, "inbox.notify.dismiss", json!({ "thread": thread }))), "invalid");
        assert_eq!(code(run(&path, "inbox.notify.dismiss", json!({"all": true, "thread": notes[1]}))), "invalid");
        assert_eq!(code(run(&path, "inbox.notify.dismiss", json!({}))), "invalid");
        run(&path, "inbox.notify.dismiss", json!({"all": true})).unwrap();
        let left = ops::load(&path).unwrap();
        assert_eq!(left.threads.len(), 1);
        assert_eq!(left.threads[0].id, thread);
    }

    #[test]
    fn notify_mark_read_reads_notifications_only() {
        let path = store_path("markread");
        put(&path, "d-id", "d", "pr-1", State::NeedsYou);
        notify(&path, "w-id", "a");
        notify(&path, "v-id", "b");
        let unread = |path: &Path| -> Vec<(Kind, bool)> {
            ops::load(path).unwrap().threads.iter().map(|t| (t.kind, t.unread)).collect()
        };
        let thread = id_of(&path, "d-id", "pr-1");
        let notes: Vec<u64> = ops::load(&path).unwrap().threads.iter().filter(|t| t.kind == Kind::Notify).map(|t| t.id).collect();

        run(&path, "inbox.notify.markRead", json!({ "thread": notes[0] })).unwrap();
        assert_eq!(unread(&path).iter().filter(|(_, u)| *u).count(), 2);
        assert_eq!(code(run(&path, "inbox.notify.markRead", json!({ "thread": thread }))), "invalid");
        assert_eq!(code(run(&path, "inbox.notify.markRead", json!({ "thread": 999 }))), "not-found");
        assert_eq!(code(run(&path, "inbox.notify.markRead", json!({"all": true, "thread": notes[1]}))), "invalid");
        assert_eq!(code(run(&path, "inbox.notify.markRead", json!({}))), "invalid");

        assert_eq!(run(&path, "inbox.notify.markRead", json!({"all": true})).unwrap(), json!({"ok": true}));
        for (kind, unread) in unread(&path) {
            assert_eq!(unread, kind == Kind::Thread, "{kind:?}");
        }
    }

    #[test]
    fn instances_list_checks_its_dir_and_unknown_methods_say_so() {
        let path = store_path("instances");
        assert_eq!(code(run(&path, "instances.list", json!({}))), "invalid");
        assert_eq!(code(run(&path, "instances.list", json!({"dir": "rel/dir"}))), "invalid");
        assert_eq!(code(run(&path, "instances.list", json!({"dir": "/nonexistent/devsandbox-api"}))), "not-found");
        assert_eq!(code(run(&path, "inbox.poll.vote", json!({}))), "unknown-method");
    }

    fn state_file(name: &str, toml: &str) -> PathBuf {
        let path = store_path(name).with_file_name("state.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, toml).unwrap();
        path
    }

    fn instance(key: &str, sandbox: &str, progress: &str) -> String {
        format!(
            "[instance.{key}]\nsandbox = \"{sandbox}\"\ncontainer = \"devsandbox-{key}\"\nfolder = \"/w\"\n\
             workspace = \"/w\"\ncreated_unix = 1\n{progress}"
        )
    }

    fn empty_snapshot() -> crate::snapshot::Snapshot {
        crate::snapshot::Snapshot {
            instances: Vec::new(),
            sandboxes: Vec::new(),
            services: Vec::new(),
            sandbox_count: 0,
            runtimes: crate::snapshot::RuntimeView::disk().rows(),
            collected_at: std::time::Instant::now(),
            depth: crate::snapshot::Depth::Disk,
            error: None,
        }
    }

    #[test]
    fn rows_are_tagged_with_their_signed_root() {
        let dir = std::env::temp_dir().join(format!("devsandbox-api-mesh-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = dir.join("data");
        let bound = dir.join("cfg");
        let copy = crate::serve::fleet::mesh::tree_path(&data, "lent");
        let other = dir.join("other");
        for d in [&bound, &copy.join("sub"), &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            crate::serve::fleet::mesh::roots_path(&data),
            format!("cfg = {:?}\n", std::fs::canonicalize(&bound).unwrap().display().to_string()),
        )
        .unwrap();
        let roots = [Some(bound.clone()), Some(copy.clone()), Some(copy.join("sub")), Some(other), None];
        let text = |r: &Option<PathBuf>| r.as_ref().map(|r| r.display().to_string());
        let mut snapshot = empty_snapshot();
        snapshot.instances = roots
            .iter()
            .map(|r| crate::snapshot::InstanceRow { root: text(r), ..crate::serve::snapshots::tests::row("i", true, None) })
            .collect();
        let sandbox = |r: &Option<PathBuf>| -> crate::snapshot::SandboxRow {
            serde_json::from_value(json!({"name": "s", "source": "?", "services": [], "extends": [], "config_hash": "",
                "build_hash": "", "issues": [], "dispatcher": false, "root": text(r)}))
            .unwrap()
        };
        let service = |r: &Option<PathBuf>| -> crate::snapshot::ServiceRow {
            serde_json::from_value(json!({"name": "db", "scope": "global", "source": "?", "ports": [], "containers": [],
                "used_by": [], "env_len": 0, "config_hash": "", "drift": null, "root": text(r)}))
            .unwrap()
        };
        snapshot.sandboxes = roots.iter().map(sandbox).collect();
        snapshot.services = roots.iter().map(service).collect();
        let list = InstancesList::of(snapshot, &data.join("state.toml"));

        let want = [Some("cfg"), Some("lent"), None, None, None].map(|n| n.map(str::to_string));
        assert_eq!(list.snapshot.instances.iter().map(|r| r.mesh_root.clone()).collect::<Vec<_>>(), want);
        assert_eq!(list.snapshot.sandboxes.iter().map(|r| r.mesh_root.clone()).collect::<Vec<_>>(), want);
        assert_eq!(list.snapshot.services.iter().map(|r| r.mesh_root.clone()).collect::<Vec<_>>(), want);
        let v = serde_json::to_value(&list).unwrap();
        assert_eq!(v["sandboxes"][0]["mesh_root"], json!("cfg"));
        assert!(v["sandboxes"][2].get("mesh_root").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn instances_list_maps_depth_and_adds_thread_children() {
        use crate::snapshot::Depth;
        let state = state_file(
            "list",
            &[instance("d", "disp", ""), instance("web-one", "web", "dispatcher = \"d\"\n"), instance("p", "web", "")].concat(),
        );
        let dir = state.parent().unwrap().to_path_buf();
        let list = |params: Value| {
            let mut asked = None;
            let r = instances_list_with(parse(params)?, &state, |_: &Path, d| {
                asked = Some(d);
                empty_snapshot()
            });
            r.map(|v| (v, asked))
        };
        for (depth, want) in [(json!(null), Depth::Full), (json!("full"), Depth::Full), (json!("listing"), Depth::Listing), (json!("disk"), Depth::Disk)] {
            let (_, asked) = list(json!({"dir": dir, "depth": depth})).unwrap();
            assert_eq!(asked, Some(want), "{depth}");
        }
        let (v, _) = list(json!({"dir": dir})).unwrap();
        assert_eq!(v["thread_children"], json!({"d": {"one": "web-one"}}));
        assert_eq!(v["runtimes"][0]["installed"], true);
        assert_eq!(v["instances"], json!([]));
        let bad = list(json!({"dir": dir, "depth": "deep"})).unwrap_err();
        assert_eq!((bad.code, bad.message.as_str()), ("invalid", "unknown depth `deep` (disk, listing, full)"));
        let none = instances_list_with(parse(json!({"dir": dir})).unwrap(), &state.with_file_name("absent.toml"), |_: &Path, _| empty_snapshot());
        assert_eq!(none.unwrap()["thread_children"], json!({}));
    }

    #[test]
    fn instances_resolve_returns_every_match_of_the_winning_tier() {
        let rooted = format!("{}config_dir = \"/cfg\"\n", instance("web", "web", ""));
        let state = state_file("resolve", &[rooted, instance("web-2", "web", ""), instance("x", "web", "")].concat());
        let resolve = |params: Value| instances_resolve(parse(params)?, &state);
        let found = |name: &str, root: Option<&str>| json!({"name": name, "machine": null, "root": root, "sandbox": "web"});
        assert_eq!(
            resolve(json!({"name": "web"})).unwrap(),
            json!({"matches": ["web"], "found": [found("web", Some("/cfg"))]}),
            "exact wins"
        );
        let all = resolve(json!({"name": "w"})).unwrap();
        assert_eq!(all["matches"], json!(["web", "web-2", "x"]), "folder basename");
        assert_eq!(all["found"], json!([found("web", Some("/cfg")), found("web-2", None), found("x", None)]));
        assert_eq!(code(resolve(json!({"name": "nope"}))), "not-found");
        assert_eq!(code(resolve(json!({}))), "invalid");
        let none = instances_resolve(NameParams { name: "web".into() }, &state.with_file_name("absent.toml"));
        assert_eq!(code(none), "not-found");
    }

    #[test]
    fn instances_cancel_signals_only_while_in_flight() {
        let me = std::process::id();
        let progress = |key: &str, phase: &str| format!("[instance.{key}.progress]\nphase = \"{phase}\"\npid = {me}\n");
        let state = state_file(
            "cancel",
            &[instance("w", "web", &progress("w", "building")), instance("f", "web", &progress("f", "failed")), instance("r", "web", "")].concat(),
        );
        fn sent(_: u32) -> Result<(), String> {
            Ok(())
        }
        fn refused(_: u32) -> Result<(), String> {
            Err("EPERM".into())
        }
        let cancel = |params: Value, signal| instances_cancel(parse(params)?, &state, signal);
        assert_eq!(cancel(json!({"instance": "w"}), sent).unwrap(), json!({"ok": true, "pid": me}));
        let done = cancel(json!({"instance": "f"}), sent).unwrap_err();
        assert_eq!((done.code, done.message.as_str()), ("invalid", "`f` is not building any more"));
        assert_eq!(code(cancel(json!({"instance": "r"}), sent)), "invalid", "ready");
        assert_eq!(code(cancel(json!({"instance": "nope"}), sent)), "not-found");
        assert_eq!(code(cancel(json!({"instance": "w"}), refused)), "internal");
        assert_eq!(code(cancel(json!({}), sent)), "invalid");
    }

    #[test]
    fn instances_signal_checks_before_reaching_the_runtime() {
        let state = state_file("signal", &instance("web", "web", ""));
        let sent = std::cell::RefCell::new(Vec::new());
        let signal = |params: Value| {
            instances_signal(parse(params)?, &state, |i, pid, n| {
                sent.borrow_mut().push((i.container.name().unwrap().to_string(), pid.to_string(), n));
                Ok(())
            })
        };
        assert_eq!(signal(json!({"instance": "web", "pid": "42", "signal": "TERM"})).unwrap(), json!({"ok": true}));
        signal(json!({"instance": "web", "pid": "7", "signal": "KILL"})).unwrap();
        assert_eq!(*sent.borrow(), [("devsandbox-web".to_string(), "42".to_string(), 15), ("devsandbox-web".to_string(), "7".to_string(), 9)]);
        for bad in [
            json!({"instance": "web", "pid": "42", "signal": "INT"}),
            json!({"instance": "web", "pid": "42", "signal": "SIGTERM"}),
            json!({"instance": "web", "pid": "-1", "signal": "TERM"}),
            json!({"instance": "web", "pid": "0", "signal": "TERM"}),
            json!({"instance": "web", "pid": "", "signal": "TERM"}),
            json!({"instance": "web", "pid": "4 2", "signal": "TERM"}),
            json!({"instance": "web", "pid": 42, "signal": "TERM"}),
            json!({"instance": "web", "signal": "TERM"}),
        ] {
            assert_eq!(code(signal(bad.clone())), "invalid", "{bad}");
        }
        assert_eq!(code(signal(json!({"instance": "nope", "pid": "42", "signal": "TERM"}))), "not-found");
        assert_eq!(sent.borrow().len(), 2, "refused before the runtime");
        let failing = instances_signal(parse(json!({"instance": "web", "pid": "42", "signal": "TERM"})).unwrap(), &state, |_, _, _| {
            anyhow::bail!("No such container: devsandbox-web")
        });
        assert_eq!(code(failing), "internal");
    }

    #[test]
    fn sessions_go_to_the_instances_helper_in_its_root() {
        let dir = store_path("sessions").with_file_name("cfg");
        let other = dir.with_file_name("other");
        let rooted = |key: &str, helper: bool| {
            format!(
                "{}instance_id = \"id-{key}\"\nconfig_dir = {:?}\n{}",
                instance(key, "web", ""),
                dir.to_str().unwrap(),
                if helper { "devsbd_arch = \"x86_64\"\n" } else { "" }
            )
        };
        let state = state_file("sessions", &[rooted("web", true), rooted("bare", false)].concat());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let asked = std::cell::RefCell::new(Vec::new());
        let rpc = |answer: Result<Obj, ApiError>| {
            let asked = &asked;
            move |c: &ContainerRef, m: &str, p: Obj| {
                asked.borrow_mut().push((c.to_string(), m.to_string(), p));
                answer
            }
        };
        let lines = Obj::new().with("sessions", vec!["1700000000-ab12 running detached 2023-11-14T22:13:20Z sh".to_string()]);
        let list = |params: Value, answer| sessions_list(parse(params)?, &state, |_, _, _| panic!("none is on the host"), rpc(answer));
        assert_eq!(
            list(json!({"root": dir, "instance": "id-web"}), Ok(lines.clone())).unwrap(),
            json!({"sessions": ["1700000000-ab12 running detached 2023-11-14T22:13:20Z sh"]}),
            "by id"
        );
        assert_eq!(*asked.borrow(), [("devsandbox-web".to_string(), "session.ls".to_string(), Obj::new())]);
        assert_eq!(code(list(json!({"root": other, "instance": "web"}), Ok(lines.clone()))), "not-found", "another root's");
        assert_eq!(code(list(json!({"root": dir, "instance": "bare"}), Ok(lines.clone()))), "unsupported", "no helper");
        assert_eq!(code(list(json!({"root": "rel", "instance": "web"}), Ok(lines.clone()))), "invalid");
        assert_eq!(code(list(json!({"root": dir}), Ok(lines.clone()))), "invalid");
        assert_eq!(code(list(json!({"root": dir, "instance": "web"}), Ok(Obj::new()))), "failed", "no `sessions`");
        assert_eq!(code(list(json!({"root": dir, "instance": "web"}), Err(ApiError::unsupported("not root")))), "unsupported");
        assert_eq!(asked.borrow().len(), 3, "refused before the helper");

        asked.borrow_mut().clear();
        let rm = |params: Value| sessions_rm(parse(params)?, &state, |_, _, _| panic!("none is on the host"), rpc(Ok(Obj::new())));
        assert_eq!(rm(json!({"root": dir, "instance": "web", "id": "1700000000-ab12"})).unwrap(), json!({"ok": true}));
        assert_eq!(asked.borrow()[0].2, Obj::new().with("id", "1700000000-ab12"));
        assert_eq!(code(rm(json!({"root": dir, "instance": "web", "id": "../x"}))), "invalid");
        assert_eq!(code(rm(json!({"root": dir, "instance": "nope", "id": "1700000000-ab12"}))), "not-found");
        assert_eq!(asked.borrow().len(), 1);
    }

    #[test]
    fn what_runs_on_the_host_answers_its_own_user_here_and_nobody_else() {
        let dir = std::env::temp_dir().join(format!("dsv-api-on-host-{}", std::process::id())).join("root");
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.with_file_name("state.toml");
        let record = format!(
            "[instance.app]\nsandbox = \"app\"\ninstance_id = \"id-app\"\ncontainer = false\nfolder = {dir:?}\nworkspace = \"/w\"\n\
             created_unix = 0\nconfig_dir = {dir:?}\n"
        );
        std::fs::write(&state, record).unwrap();
        let asked = |user_here: bool, method: &str, params: Value| {
            let caller = if user_here { HostCaller::Dashboard } else { HostCaller::Other };
            let host = HostPaths { state: &state, home: None, data: None, member: None, caller };
            let ctx = Ctx { inbox: &dir.join("inbox.json"), client: "api:test", bridges: None, forwards: None, access: None, web: None, web_server: None, host: Some(host) };
            call(method, params, &ctx)
        };
        let here = json!({"root": dir, "instance": "app"});
        let procs = json!({"instances": ["app"]});
        let signal = json!({"instance": "app", "pid": std::process::id().to_string(), "signal": "TERM"});
        let end = json!({"root": dir, "instance": "app", "id": "1700000000-ab12"});
        let mine = [asked(true, "sessions.list", here.clone()), asked(true, "instances.procs", procs.clone())];
        let not_its_own = asked(true, "instances.signal", signal.clone());
        let no_session = asked(true, "sessions.rm", end.clone());
        let theirs = [asked(false, "sessions.list", here), asked(false, "sessions.rm", end), asked(false, "instances.signal", signal)];
        let seen = asked(false, "instances.procs", procs).unwrap();
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
        assert_eq!(mine[0].as_ref().unwrap(), &json!({"sessions": []}));
        assert_eq!(mine[1].as_ref().unwrap(), &json!({"app": {"processes": [], "signalable": true, "runs": [], "sessions": []}}));
        assert!(not_its_own.unwrap_err().message.contains("no process"), "this very test isn't one of its processes");
        assert!(no_session.unwrap_err().message.contains("no session"));
        let [list, end, signal] = theirs.map(|refused| refused.unwrap_err());
        assert_eq!((list.code, end.code), ("denied", "denied"));
        assert!(list.message.contains("terminals from elsewhere are off"), "{}", list.message);
        assert!(signal.message.contains("only its own user"), "{}", signal.message);
        assert!(seen["app"]["error"].as_str().unwrap().contains("only its own user"), "{seen}");
    }

    #[test]
    fn instances_rename_moves_the_key_and_maps_refusals() {
        let me = std::process::id();
        let building = format!("[instance.b.progress]\nphase = \"building\"\npid = {me}\n");
        let state = state_file("rename", &[instance("web", "web", ""), instance("api", "web", ""), instance("b", "web", &building)].concat());
        let rename = |params: Value| instances_rename(parse(params)?, &state);
        assert_eq!(rename(json!({"instance": "web", "newName": " web-x "})).unwrap(), json!({"instance": "web-x"}));
        let s = crate::state::State::load_at(&state).unwrap();
        assert!(!s.instances.contains_key("web"));
        assert_eq!(s.instances["web-x"].container.name(), Some("devsandbox-web"), "only the key moves");
        let taken = rename(json!({"instance": "web-x", "newName": "api"})).unwrap_err();
        assert_eq!((taken.code, taken.message.as_str()), ("invalid", "an instance named `api` already exists"));
        for new in ["", "a b", "web-x"] {
            assert_eq!(code(rename(json!({"instance": "web-x", "newName": new}))), "invalid", "{new:?}");
        }
        assert_eq!(code(rename(json!({"instance": "b", "newName": "b2"}))), "invalid", "in flight");
        assert_eq!(code(rename(json!({"instance": "web", "newName": "w"}))), "not-found");
        assert_eq!(code(rename(json!({"instance": "api", "new_name": "w"}))), "invalid", "camelCase");
        let after = crate::state::State::load_at(&state).unwrap();
        assert_eq!(after.instances.keys().collect::<Vec<_>>(), ["api", "b", "web-x"]);
        std::fs::write(&state, "not = [toml").unwrap();
        assert_eq!(code(rename(json!({"instance": "api", "newName": "w"}))), "internal");
    }

    #[test]
    fn instances_set_profile_switches_and_maps_refusals() {
        let state = store_path("set-profile").with_file_name("state.toml");
        let cfg = state.with_file_name("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(
            cfg.join("devsandboxes.toml"),
            "[profiles.work]\n[profiles.personal]\n[sandbox.web]\nimage = \"x\"\nprofiles = [\"work\", \"personal\"]\n",
        )
        .unwrap();
        let rooted = format!("project = \"abc12345\"\nconfig_dir = {:?}\n", cfg.to_str().unwrap());
        std::fs::write(&state, [instance("web", "web", &rooted), instance("bare", "web", "")].concat()).unwrap();
        let set = |params: Value| instances_set_profile(parse(params)?, &state);
        assert_eq!(set(json!({"instance": "web", "profile": "personal"})).unwrap(), json!({"instance": "web", "profile": "personal"}));
        let s = crate::state::State::load_at(&state).unwrap();
        assert_eq!(s.instances["web"].profile.as_deref(), Some("personal"));
        assert_eq!(s.last_profile["abc12345"]["web"], "personal");
        let other = set(json!({"instance": "web", "profile": "other"})).unwrap_err();
        assert_eq!(
            (other.code, other.message.as_str()),
            ("invalid", "sandbox `web` doesn't allow profile `other`; allowed: work, personal")
        );
        assert_eq!(code(set(json!({"instance": "bare", "profile": "work"}))), "invalid", "no recorded root");
        assert_eq!(code(set(json!({"instance": "nope", "profile": "work"}))), "not-found");
        assert_eq!(code(set(json!({"instance": "web"}))), "invalid", "a profile is needed");
        assert_eq!(crate::state::State::load_at(&state).unwrap().instances["web"].profile.as_deref(), Some("personal"));
        std::fs::write(&state, "not = [toml").unwrap();
        assert_eq!(code(set(json!({"instance": "web", "profile": "work"}))), "internal");
    }

    #[test]
    fn instances_done_sets_and_clears_the_flag() {
        let state = state_file("done", &instance("web", "web", ""));
        let done = |params: Value| instances_done(parse(params)?, &state);
        let flag = || crate::state::State::load_at(&state).unwrap().instances["web"].done;
        assert_eq!(done(json!({"instance": "web", "done": true})).unwrap(), json!({"instance": "web", "done": true}));
        let since = flag().expect("marked done");
        done(json!({"instance": "web", "done": true})).unwrap();
        assert_eq!(flag(), Some(since), "idempotent: the original `since` is kept");
        assert_eq!(done(json!({"instance": "web", "done": false})).unwrap(), json!({"instance": "web", "done": false}));
        assert_eq!(flag(), None);
        let unknown = done(json!({"instance": "nope", "done": true})).unwrap_err();
        assert_eq!((unknown.code, unknown.message.as_str()), ("not-found", "no instance `nope`"));
        assert_eq!(code(done(json!({"instance": "web"}))), "invalid");
    }

    #[test]
    fn sandboxes_list_names_the_configs_sandboxes() {
        let root = store_path("sandboxes").with_file_name("cfg");
        std::fs::create_dir_all(&root).unwrap();
        let list = |root: &Path| run(&store_path("sandboxes-x"), "sandboxes.list", json!({"root": root}));
        assert_eq!(list(&root).unwrap(), json!([]), "no config: none");
        std::fs::write(root.join(crate::config::CONFIG_FILE), "[sandbox.web]\nimage = \"alpine\"\n[sandbox.api]\nisolation = \"none\"\n").unwrap();
        let canon = std::fs::canonicalize(&root).unwrap();
        assert_eq!(list(&root).unwrap(), json!([{"name": "api", "root": canon, "on_host": true}, {"name": "web", "root": canon}]));
        std::fs::write(root.join(crate::config::CONFIG_FILE), "[sandbox.web\n").unwrap();
        let bad = list(&root).unwrap_err();
        assert!(bad.code == "invalid" && bad.message.contains("devsandboxes.toml"), "{bad:?}");
        assert_eq!(code(list(Path::new("rel"))), "invalid");
        assert_eq!(code(list(Path::new("/nonexistent/devsandbox-api"))), "not-found");
        assert_eq!(code(run(&root, "sandboxes.list", json!({}))), "invalid");
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn roots_list_answers_the_recorded_roots_and_home() {
        let base = store_path("roots").with_file_name("roots");
        let (shared, bad, gone, home) = (base.join("shared"), base.join("bad"), base.join("gone"), base.join("home"));
        let with_root = |key: &str, root: &Path| format!("{}config_dir = {:?}\n", instance(key, "web", ""), root.to_str().unwrap());
        let state = state_file(
            "roots",
            &[
                with_root("a", &shared),
                with_root("b", &shared.join("../shared")),
                with_root("c", &bad),
                with_root("d", &gone),
                instance("old", "web", ""),
            ]
            .concat(),
        );
        for d in [&shared, &bad, &home.join(".devsandboxes")] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(shared.join(crate::config::CONFIG_FILE), "[sandbox.web]\nimage = \"a\"\n[sandbox.api]\nimage = \"a\"\n").unwrap();
        std::fs::write(bad.join(crate::config::CONFIG_FILE), "[sandbox.web\n").unwrap();
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap();
        let mut want = vec![
            json!({"root": canon(&shared), "sandboxes": [{"name": "api"}, {"name": "web"}], "error": null}),
            json!({"root": canon(&bad), "sandboxes": [], "error": ""}),
            json!({"root": gone, "sandboxes": [], "error": format!("no directory {}", gone.display())}),
            json!({"root": canon(&home.join(".devsandboxes")), "sandboxes": [], "error": null, "home": true}),
        ];
        want.sort_by(|a, b| a["root"].as_str().cmp(&b["root"].as_str()));
        let mut got = roots_list(&state, Some(&home), None, None).unwrap();
        for row in got.as_array_mut().unwrap() {
            if row["root"] == json!(canon(&bad)) {
                assert!(row["error"].as_str().unwrap().contains("devsandboxes.toml"), "{row}");
                row["error"] = json!("");
            }
        }
        assert_eq!(got, Value::Array(want));
        let (picked, member) = (base.join("picked"), base.join("member.toml"));
        std::fs::create_dir_all(&picked).unwrap();
        let roots = vec![picked.clone(), shared.join("../shared"), base.join("lost")];
        crate::serve::fleet::member::write_for_test(&member, &crate::serve::fleet::member::Member { roots, ..Default::default() });
        let listed = roots_list(&state.with_file_name("absent.toml"), None, None, Some(&member)).unwrap();
        let roots: Vec<&Value> = listed.as_array().unwrap().iter().map(|r| &r["root"]).collect();
        let mut want = vec![json!(base.join("lost")), json!(canon(&picked)), json!(canon(&shared))];
        want.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        assert_eq!(roots, want.iter().collect::<Vec<_>>());
        let lost = listed.as_array().unwrap().iter().find(|r| r["root"] == json!(base.join("lost"))).unwrap();
        assert!(lost["error"].as_str().unwrap().starts_with("no directory"), "{lost}");
        let (data, copy_member) = (base.join("data"), base.join("copy-member.toml"));
        let copy = crate::serve::fleet::mesh::tree_path(&data, "cfg");
        std::fs::create_dir_all(copy.join("sub")).unwrap();
        let roots = vec![copy.clone(), copy.join("sub")];
        crate::serve::fleet::member::write_for_test(&copy_member, &crate::serve::fleet::member::Member { roots, ..Default::default() });
        let listed = roots_list(&state.with_file_name("absent.toml"), None, Some(&data), Some(&copy_member)).unwrap();
        let copies: Vec<(&Value, &Value)> = listed.as_array().unwrap().iter().map(|r| (&r["root"], &r["copy"])).collect();
        assert_eq!(copies, [(&json!(canon(&copy)), &json!("cfg")), (&json!(canon(&copy.join("sub"))), &Value::Null)]);
        std::fs::write(&member, "trust = \"most\"\n").unwrap();
        assert_eq!(roots_list(&state.with_file_name("absent.toml"), None, None, Some(&member)).unwrap(), json!([]));
        let none = roots_list(&state.with_file_name("absent.toml"), Some(&base), None, None).unwrap();
        assert_eq!(none, json!([]));
        assert_eq!(roots_list(&state.with_file_name("absent.toml"), None, None, None).unwrap(), json!([]));
        let _ = std::fs::remove_dir_all(base.parent().unwrap());
    }

    #[test]
    fn roots_list_through_call_uses_the_ctx_home() {
        let base = store_path("roots-call").with_file_name("roots-call");
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home");
        let state = base.join("state.toml");
        let host = HostPaths { state: &state, home: Some(&home), data: None, member: None, caller: HostCaller::Other };
        let ctx = Ctx { inbox: &base.join("inbox.json"), client: "api:test", bridges: None, forwards: None, access: None, web: None, web_server: None, host: Some(host) };
        let candidates = call("roots.list", Value::Null, &ctx).unwrap();
        assert_eq!(candidates, json!([]), "no state, no ~/.devsandboxes");
        std::fs::create_dir_all(home.join(".devsandboxes")).unwrap();
        let candidates = call("roots.list", json!({}), &ctx).unwrap();
        assert_eq!(candidates[0]["root"], json!(std::fs::canonicalize(home.join(".devsandboxes")).unwrap()));
        let _ = std::fs::remove_dir_all(&base);
    }

    fn listing(pid: &str) -> ProcsListing {
        ProcsListing {
            processes: vec![Process { pid: pid.into(), ppid: "0".into(), args: "sleep 9".into() }],
            signalable: true,
            runs: vec![crate::runtime::procs::Run {
                id: "1790000000-a1b2".into(),
                state: "exited 4".into(),
                started: "2026-09-21T14:13:20Z".into(),
                argv: "sh -c x".into(),
            }],
            sessions: Some(vec![crate::runtime::procs::Session {
                id: "1790000001-0000".into(),
                state: "running".into(),
                attached: false,
                started: "2026-09-21T14:13:21Z".into(),
                argv: "bash".into(),
            }]),
        }
    }

    #[test]
    fn instances_procs_answers_every_instance_failures_included() {
        let state = state_file("procs", &[instance("web", "web", ""), instance("off", "web", "")].concat());
        let fetch = |i: &crate::state::Instance| match i.container.name().unwrap() {
            "devsandbox-web" => Ok(listing("1")),
            _ => Err("not running".to_string()),
        };
        let procs = |params: Value| instances_procs(parse(params)?, &state, fetch);
        let r = procs(json!({"instances": ["web", "off", "nope", "web"]})).unwrap();
        assert_eq!(
            r,
            json!({
                "web": {
                    "processes": [{"pid": "1", "ppid": "0", "args": "sleep 9"}],
                    "signalable": true,
                    "runs": [{"id": "1790000000-a1b2", "state": "exited 4", "started": "2026-09-21T14:13:20Z", "argv": "sh -c x"}],
                    "sessions": [{"id": "1790000001-0000", "state": "running", "attached": false, "started": "2026-09-21T14:13:21Z", "argv": "bash"}],
                },
                "off": {"error": "not running"},
                "nope": {"error": "no instance `nope`"},
            })
        );
        let back: ProcsAnswer = serde_json::from_value(r).unwrap();
        assert_eq!(back["web"], InstanceProcs::Listed(listing("1")));
        assert_eq!(back["off"], InstanceProcs::Failed { error: "not running".into() });
        assert_eq!(procs(json!({"instances": []})).unwrap(), json!({}));
        assert_eq!(code(procs(json!({}))), "invalid");
        std::fs::write(&state, "not = [toml").unwrap();
        assert_eq!(code(procs(json!({"instances": ["web"]}))), "internal");
    }

    #[test]
    fn instances_build_log_reads_by_name_or_id_next_to_the_state() {
        let state = state_file(
            "buildlog",
            &[instance("web", "web", "instance_id = \"web-id\"\n"), instance("new", "web", "instance_id = \"new-id\"\n")].concat(),
        );
        let log = state.with_file_name("logs").join("web-id");
        std::fs::create_dir_all(&log).unwrap();
        std::fs::write(log.join(crate::build_log::FILE), "one\ntwo\nthree\n").unwrap();
        let read = |params: Value| instances_build_log(parse(params)?, &state);
        assert_eq!(read(json!({"instance": "web"})).unwrap(), json!({"text": "one\ntwo\nthree", "cut": false}));
        assert_eq!(read(json!({"instance": "web-id", "lines": 2})).unwrap(), json!({"text": "two\nthree", "cut": true}));
        assert_eq!(read(json!({"instance": "new"})).unwrap(), Value::Null, "no log yet");
        assert_eq!(code(read(json!({"instance": "gone"}))), "not-found");
        assert_eq!(code(read(json!({"instance": "web", "lines": -1}))), "invalid");
        assert_eq!(code(read(json!({"instance": "web", "ansi": "yes"}))), "invalid");
        assert_eq!(code(read(json!({}))), "invalid");
        assert_eq!(read(json!({"instance": "web", "ansi": true})).unwrap(), json!({"text": "one\ntwo\nthree", "cut": false}));
        let pty = "$ devsandbox run\n# 1970-01-01T00:00:00Z\n# tty 80x24\n\x1b[32mok\x1b[0m\r\n";
        std::fs::write(log.join(crate::build_log::FILE), pty).unwrap();
        let ask = |ansi: bool| read(json!({"instance": "web", "lines": 1, "ansi": ansi})).unwrap();
        assert_eq!(ask(false), json!({"text": "ok", "cut": true}));
        assert_eq!(ask(true), json!({"text": "\u{1b}[0;32mok\u{1b}[0m", "cut": true}));
        let page = read(json!({"instance": "web", "offset": 52, "lines": 1, "ansi": true})).unwrap();
        assert_eq!(page, json!({"text": "\x1b[32mok\x1b[0m\r\n", "next": pty.len(), "tty": true, "complete": true}));
        assert_eq!(read(json!({"instance": "new", "offset": 0})).unwrap(), Value::Null, "no log yet");
        assert_eq!(code(read(json!({"instance": "web", "offset": -1}))), "invalid");
    }

    #[test]
    fn build_log_pages_say_whether_the_build_goes_on() {
        let me = std::process::id();
        let state = state_file(
            "buildlog-page",
            &instance("web", "web", &format!("instance_id = \"web-id\"\n[instance.web.progress]\nphase = \"building\"\npid = {me}\n")),
        );
        let log = state.with_file_name("logs").join("web-id");
        std::fs::create_dir_all(&log).unwrap();
        std::fs::write(log.join(crate::build_log::FILE), "$ devsandbox run\n# x\nstep 1\n").unwrap();
        let page = instances_build_log(parse(json!({"instance": "web-id", "offset": 21})).unwrap(), &state).unwrap();
        assert_eq!(page, json!({"text": "step 1\n", "next": 28, "tty": false, "complete": false}));
    }

    #[test]
    fn containers_methods_take_only_devsandbox_containers() {
        let asked = std::cell::RefCell::new(Vec::new());
        let logs = |params: Value| {
            containers_logs(parse(params)?, |c, n| {
                asked.borrow_mut().push((c.to_string(), n));
                Ok("hello\n".to_string())
            })
        };
        assert_eq!(logs(json!({"container": "devsandbox-web"})).unwrap(), json!({"text": "hello\n"}));
        logs(json!({"container": "devsandbox-web", "lines": 5})).unwrap();
        logs(json!({"container": "devsandbox-web", "lines": 1_000_000})).unwrap();
        assert_eq!(
            *asked.borrow(),
            [("devsandbox-web".to_string(), 50), ("devsandbox-web".to_string(), 5), ("devsandbox-web".to_string(), MAX_LINES)]
        );
        for bad in [json!({"container": "postgres"}), json!({"container": "x-devsandbox-web"}), json!({}), json!({"container": "devsandbox-web", "lines": "all"})] {
            assert_eq!(code(logs(bad.clone())), "invalid", "{bad}");
        }
        assert_eq!(asked.borrow().len(), 3, "refused before the runtime");
        let failing = containers_logs(parse(json!({"container": "devsandbox-x"})).unwrap(), |_, _| {
            Err(ApiError::internal(anyhow::anyhow!("No such container: devsandbox-x")))
        });
        assert_eq!(
            failing.unwrap_err().message,
            "No such container: devsandbox-x",
            "runtime errors pass through as `internal`: a missing container isn't told apart from a runtime that's down"
        );

        let inspect = |container: &str, out: &'static str| {
            containers_inspect(parse(json!({"container": container}))?, |_| Ok(out.to_string()))
        };
        assert_eq!(inspect("devsandbox-web", r#"[{"Id": "abc"}]"#).unwrap(), json!([{"Id": "abc"}]));
        assert_eq!(code(inspect("devsandbox-web", "not json")), "internal");
        assert_eq!(code(inspect("web", "[]")), "invalid");
    }

    #[test]
    fn sandboxes_get_and_services_get_answer_the_config_text() {
        let root = store_path("config-get").with_file_name("cfg");
        std::fs::create_dir_all(&root).unwrap();
        let get = |method: &str, name: &str| run(&root.join("x"), method, json!({"root": root, "name": name}));
        assert_eq!(code(get("sandboxes.get", "web")), "not-found", "no config file: no sandbox");
        assert_eq!(code(get("services.get", "db")), "not-found");
        std::fs::write(
            root.join(crate::config::CONFIG_FILE),
            "[template.base]\nimage = \"alpine\"\n[sandbox.web]\nextends = [\"base\"]\nfolder = \"/w\"\n\
             [sandbox.broken]\nextends = [\"missing\"]\n[services.db]\nimage = \"postgres\"\n",
        )
        .unwrap();
        let web = get("sandboxes.get", "web").unwrap();
        assert_eq!(web["original"], "extends = [\"base\"]\nfolder = \"/w\"\n");
        assert_eq!(web["resolved"], "folder = \"/w\"\nimage = \"alpine\"\n");
        let cfg = crate::config::Config::load(&root).unwrap();
        assert_eq!(web["hash"], cfg.resolved_table("web").unwrap().1);
        let back: crate::config::SandboxText = serde_json::from_value(web).unwrap();
        assert_eq!(back, cfg.sandbox_text("web"));
        let broken = get("sandboxes.get", "broken").unwrap();
        assert!(broken["resolved"].as_str().unwrap().contains("missing"), "{broken}");
        assert_eq!(broken["hash"], "");
        assert_eq!(code(get("sandboxes.get", "nope")), "not-found");
        assert_eq!(get("services.get", "db").unwrap(), json!({"original": "image = \"postgres\"\n"}));
        assert_eq!(code(get("services.get", "web")), "not-found", "a sandbox isn't a service");
        assert_eq!(code(run(&root, "sandboxes.get", json!({"root": "rel", "name": "web"}))), "invalid");
        assert_eq!(code(run(&root, "services.get", json!({"root": "/nonexistent/devsandbox-api", "name": "db"}))), "not-found");
        assert_eq!(code(run(&root, "sandboxes.get", json!({"root": root}))), "invalid");
        std::fs::write(root.join(crate::config::CONFIG_FILE), "[sandbox.web\n").unwrap();
        assert_eq!(code(get("sandboxes.get", "web")), "invalid");
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn config_findings_migrate_and_ack() {
        let state = state_file("identity", "");
        let root = state.with_file_name("cfg");
        std::fs::create_dir_all(&root).unwrap();
        let host = HostPaths { state: &state, home: None, data: None, member: None, caller: HostCaller::Other };
        let run = |method: &str, params: Value| {
            call(method, params, &Ctx { inbox: &state.with_file_name("inbox.json"), client: "api:test", bridges: None, forwards: None, access: None, web: None, web_server: None, host: Some(host) })
        };
        let file = root.join(crate::config::CONFIG_FILE);
        assert_eq!(code(run("config.findings", json!({"root": root}))), "not-found", "no config file");
        assert_eq!(code(run("config.findings", json!({"root": "rel"}))), "invalid");
        let toml = "[template.base]\nmounts = [\"source=/a,target=/root/.a\"]\n\
                    [sandbox.web]\nextends = \"base\"\nimage = \"img\"\n\
                    [sandbox.api]\nimage = \"img\"\nremoteUser = \"root\"\n[sandbox.ok]\nimage = \"img\"\n";
        std::fs::write(&file, toml).unwrap();
        let project = crate::commands::services::project_id(&root).unwrap();
        std::fs::write(
            &state,
            [instance("web", "web", ""), instance("web-2", "web", ""), instance("api", "api", ""), instance("ok", "ok", "")]
                .concat()
                .replace("created_unix = 1\n", &format!("created_unix = 1\nproject = \"{project}\"\n")),
        )
        .unwrap();

        let all = run("config.findings", json!({"root": root})).unwrap();
        assert_eq!(all["file"], json!(file));
        assert_eq!(all["format"], "toml");
        assert_eq!(all["fileHash"], crate::config_identity::file_hash(toml));
        let found = all["findings"].as_array().unwrap();
        assert_eq!(found.len(), 2);
        let (mount, user) = (&found[0], &found[1]);
        assert_eq!(mount["table"], "template.base");
        assert_eq!(mount["kind"], "root-target");
        assert_eq!(mount["sandboxes"], json!(["web"]));
        assert_eq!(mount["edit"], "template.base: mounts entry \"source=/a,target=/root/.a\" -> \"source=/a,target=${containerEnv:HOME}/.a\"");
        assert_eq!(user["kind"], "root-user");
        assert_eq!(user["acked"], false);
        let api = run("config.findings", json!({"root": root, "sandbox": "api"})).unwrap();
        assert_eq!(api["findings"].as_array().unwrap().len(), 1);
        assert_eq!(api["findings"][0]["id"], user["id"]);
        assert_eq!(run("config.findings", json!({"root": root, "sandbox": "ok"})).unwrap()["findings"], json!([]));
        assert_eq!(code(run("config.findings", json!({"root": root, "sandbox": "nope"}))), "not-found");

        assert_eq!(run("config.ack", json!({"root": root, "ids": [user["id"]]})).unwrap(), json!({"acked": [user["id"]]}));
        let again = run("config.findings", json!({"root": root})).unwrap();
        assert_eq!(again["findings"][1]["acked"], true);
        assert_eq!(again["findings"][0]["acked"], false);
        assert_eq!(code(run("config.ack", json!({"root": root, "ids": ["nope"]}))), "invalid");

        let hash = all["fileHash"].clone();
        assert_eq!(code(run("config.migrate", json!({"root": root, "fileHash": "stale"}))), "conflict");
        assert_eq!(code(run("config.migrate", json!({"root": root, "ids": ["nope"], "fileHash": hash}))), "invalid");
        assert_eq!(code(run("config.migrate", json!({"root": root}))), "invalid", "fileHash is required");
        let got = run("config.migrate", json!({"root": root, "ids": [mount["id"]], "fileHash": hash})).unwrap();
        assert_eq!(got, json!({"edits": 1, "drifted": ["web", "web-2"]}));
        assert!(std::fs::read_to_string(&file).unwrap().contains("target=${containerEnv:HOME}/.a"));
        assert_eq!(run("config.ack", json!({"root": root, "ids": []})).unwrap(), json!({"acked": [user["id"]]}));
        let hash = run("config.findings", json!({"root": root})).unwrap()["fileHash"].clone();
        let got = run("config.migrate", json!({"root": root, "ids": [], "keep": [user["id"]], "fileHash": hash})).unwrap();
        assert_eq!(got, json!({"edits": 1, "drifted": ["api"]}));
        assert_eq!(run("config.findings", json!({"root": root})).unwrap()["findings"], json!([]));
        assert_eq!(run("config.ack", json!({"root": root, "ids": []})).unwrap(), json!({"acked": []}));
        assert!(crate::state::State::load_at(&state).unwrap().identity_acks.is_empty());

        std::fs::remove_file(&file).unwrap();
        let yaml = "sandbox:\n  web:\n    image: img\n    remoteUser: root\n";
        std::fs::write(root.join("devsandboxes.yaml"), yaml).unwrap();
        let y = run("config.findings", json!({"root": root})).unwrap();
        assert_eq!(y["format"], "yaml");
        let err = run("config.migrate", json!({"root": root, "fileHash": y["fileHash"]})).unwrap_err();
        assert_eq!(err.code, "unsupported");
        assert!(err.message.contains("sandbox.web: remove remoteUser = \"root\""), "{}", err.message);
        assert_eq!(std::fs::read_to_string(root.join("devsandboxes.yaml")).unwrap(), yaml);
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test_utils::docker_test]
    fn containers_and_procs_against_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-api-test-{stamp}");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            let up = crate::test_support::runtime_cmd()
                .args(["run", "-d", "--name", &name, "alpine:3.20", "sh", "-c", "echo hello-api; exec sleep 300"])
                .output();
            if !matches!(up, Ok(o) if o.status.success()) {
                return Err("docker run alpine:3.20 failed");
            }
            let backend = crate::runtime::backend();
            let mut text = String::new();
            for _ in 0..50 {
                let r = containers_logs(parse(json!({"container": name})).unwrap(), |c, n| {
                    backend.logs_tail(c, n).map_err(ApiError::internal)
                })
                .unwrap();
                text = r["text"].as_str().unwrap().to_string();
                if text.contains("hello-api") {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(text.contains("hello-api"), "{text:?}");
            let inspected = containers_inspect(parse(json!({"container": name})).unwrap(), |c| {
                backend.inspect_json(c).map_err(ApiError::internal)
            })
            .unwrap();
            assert_eq!(inspected[0]["Name"].as_str().map(|n| n.trim_start_matches('/')), Some(name.as_str()));
            let listing = procs_in(backend, &name).unwrap();
            assert!(listing.signalable);
            assert!(listing.processes.iter().any(|p| p.args == "sleep 300"), "{listing:?}");
            assert!(listing.runs.is_empty());
            let missing = containers_inspect(parse(json!({"container": format!("{name}-gone")})).unwrap(), |c| {
                backend.inspect_json(c).map_err(ApiError::internal)
            });
            assert_eq!(code(missing), "internal");
            crate::test_support::runtime_cmd().args(["stop", "-t", "0", &name]).output().map_err(|_| "docker stop failed")?;
            assert_eq!(procs_in(backend, &name).unwrap_err(), "not running");
            Ok(())
        })
    }

    #[test]
    fn npm_typings_match_the_instance_and_sandbox_answers() {
        use crate::serve::dts::{assert_matches, prop_type, union_members};
        fn v(x: &impl Serialize) -> Value {
            serde_json::to_value(x).unwrap()
        }
        let found = |machine: Option<&str>, root: Option<&str>| Found {
            name: "web".into(),
            machine: machine.map(Into::into),
            root: root.map(Into::into),
            sandbox: Some("web".into()),
        };
        let resolved = Resolved { matches: vec!["web".into(), "m/web".into()], found: vec![found(None, None), found(Some("m"), Some("/cfg"))] };
        assert_matches("InstancesResolved", &v(&resolved));
        assert_matches("ResolvedInstance", &v(&found(None, None)));
        assert_matches("InstanceCancelled", &v(&Cancelled { ok: true, pid: 1 }));
        assert_matches("SandboxEntry", &v(&SandboxEntry::named("web".into())));
        let listed = SandboxEntry { name: "web".into(), machine: Some("m".into()), root: Some("/cfg".into()), on_host: true };
        assert_matches("SandboxEntry", &v(&listed));
        let list = InstancesList { snapshot: empty_snapshot(), thread_children: Default::default() };
        assert_matches("InstancesList", &v(&list));
        let cfg = crate::config::Config::parse("[sandbox.web]\nimage = \"alpine\"\nremoteUser = \"root\"\n").unwrap();
        let (rows, _) = crate::snapshot::sandbox_rows(&std::env::temp_dir(), &cfg, &Default::default());
        assert_matches("SandboxRow", &v(&rows[0]));
        assert_matches("IdentityNote", &v(&rows[0].identity[0]));
        let drift = crate::snapshot::Drift { kind: crate::snapshot::DriftKind::Both, parts: vec!["dockerfile".into()] };
        assert_matches("Drift", &v(&drift));
        assert_eq!(prop_type("Drift", "kind").as_deref(), Some("'config' | 'build' | 'both'"));
        let listed = listing("1");
        assert_matches("ProcsListing", &v(&listed));
        assert_matches("ProcessRow", &v(&listed.processes[0]));
        assert_matches("RunRow", &v(&listed.runs[0]));
        assert_matches("SessionRow", &v(&listed.sessions.unwrap()[0]));
        assert_matches("ProcsListing", &v(&ProcsListing { sessions: None, ..listing("1") }));
        assert_matches("ProcsError", &v(&InstanceProcs::Failed { error: "not running".into() }));
        assert_eq!(union_members("InstanceProcs"), ["ProcsListing", "ProcsError"]);
        assert_matches("BuildLogTail", &v(&crate::build_log::Tail { text: "t".into(), cut: false }));
        assert_matches("BuildLogPage", &v(&crate::build_log::Page { text: "t".into(), next: 1, tty: false, complete: false }));
        assert_matches("ContainerLogs", &v(&ContainerLogs { text: "t".into() }));
        assert_matches("SandboxConfig", &v(&cfg.sandbox_text("web")));
        assert_matches("ServiceConfig", &v(&ServiceConfig { original: "t".into() }));
        assert_matches("InstanceRenamed", &v(&Renamed { instance: "w".into() }));
        assert_matches("InstanceProfileSet", &v(&ProfileSet { instance: "w".into(), profile: "work".into() }));
        assert_matches("InstanceDone", &v(&DoneSet { instance: "w".into(), done: true, warning: None }));
        assert_matches("InstanceDone", &v(&DoneSet { instance: "w".into(), done: true, warning: Some("no link".into()) }));
        assert_matches("SessionsList", &v(&SessionsList { sessions: vec!["1700000000-ab12 running detached 2023-11-14T22:13:20Z sh".into()] }));
        {
            use crate::config_identity::ops::{ConfigAcked, ConfigFindings, ConfigMigrated, IdentityFinding};
            let finding = IdentityFinding {
                id: "i".into(),
                table: "sandbox.web".into(),
                kind: "root-user",
                key: "remoteUser".into(),
                value: "root".into(),
                edit: None,
                sandboxes: vec!["web".into()],
                acked: false,
            };
            assert_matches("IdentityFinding", &v(&finding));
            let findings = ConfigFindings { file: "/f".into(), format: "toml", file_hash: "h".into(), findings: vec![finding] };
            assert_matches("ConfigFindings", &v(&findings));
            assert_matches("ConfigMigrated", &v(&ConfigMigrated { edits: 1, drifted: vec!["web".into()] }));
            assert_matches("ConfigAcked", &v(&ConfigAcked { acked: vec!["i".into()] }));
        }
        for (method, result) in [
            ("config.findings", "ConfigFindings"),
            ("config.migrate", "ConfigMigrated"),
            ("config.ack", "ConfigAcked"),
            ("instances.list", "InstancesList"),
            ("instances.watch", "OkResult"),
            ("instances.unwatch", "OkResult"),
            ("instances.resolve", "InstancesResolved"),
            ("instances.cancel", "InstanceCancelled"),
            ("instances.procs", "Record<string, InstanceProcs>"),
            ("instances.buildLog", "BuildLogTail | BuildLogPage | null"),
            ("instances.signal", "OkResult"),
            ("sessions.list", "SessionsList"),
            ("sessions.rm", "OkResult"),
            ("instances.rename", "InstanceRenamed"),
            ("instances.setProfile", "InstanceProfileSet"),
            ("instances.done", "InstanceDone"),
            ("containers.logs", "ContainerLogs"),
            ("containers.inspect", "unknown"),
            ("sandboxes.list", "SandboxEntry[]"),
            ("roots.list", "RootCandidate[]"),
            ("sandboxes.get", "SandboxConfig"),
            ("services.get", "ServiceConfig"),
            ("code.haves", "CodeHaves"),
            ("mesh.folders", "MeshFolders"),
            ("instances.fetch", "InstancesFetched"),
            ("placements.fetch", "PlacementsFetched"),
            ("webPairing.open", "PairingOpened"),
            ("webPairing.wait", "PairingWaited"),
            ("webPairing.pending", "PairingPending"),
            ("webPairing.decide", "PairingDecided"),
            ("webDevices.list", "WebDevicesList"),
            ("webDevices.rename", "WebDevice"),
            ("webDevices.set", "WebDevice"),
            ("webDevices.revoke", "OkResult"),
            ("webDevices.verify", "WebDeviceVerified"),
            ("access.claimDecide", "ClaimDecided"),
            ("access.ls", "AccessListing"),
            ("access.revoke", "AccessRevoked"),
        ] {
            let ty = prop_type("ApiMethods", method).unwrap_or_else(|| panic!("ApiMethods lacks `{method}`"));
            assert!(ty.contains(&format!("result: {result} ")), "{method}: {ty}");
        }
    }

    #[test]
    fn watch_dirs_are_absolute_and_exist_to_watch() {
        let tmp = std::env::temp_dir();
        assert_eq!(watch_dir(json!({"dir": tmp}), true).unwrap(), tmp);
        assert_eq!(watch_dir(json!({"dir": "rel"}), true).unwrap_err().code, "invalid");
        assert_eq!(watch_dir(json!({"dir": "rel"}), false).unwrap_err().code, "invalid");
        assert_eq!(watch_dir(json!({}), true).unwrap_err().code, "invalid");
        let gone = tmp.join(format!("dsv-gone-{}", std::process::id()));
        assert_eq!(watch_dir(json!({"dir": gone}), true).unwrap_err().code, "not-found");
        assert_eq!(watch_dir(json!({"dir": gone}), false).unwrap(), gone, "a root deleted meanwhile can still be let go");
    }

    #[test]
    fn parse_ignores_unknown_fields_so_a_newer_clients_additions_dont_break_an_older_daemon() {
        #[derive(Deserialize)]
        struct P {
            #[serde(default)]
            name: String,
        }
        let p: P = parse(json!({"name": "web", "added_later": true})).unwrap();
        assert_eq!(p.name, "web");
        assert_eq!(parse::<P>(Value::Null).unwrap().name, "", "absent params count as `{{}}`");
    }

    #[test]
    fn topics_parse_and_reject_unknown_ones() {
        assert_eq!(
            topics(json!({"topics":["inbox","instances","forwards","opens","roots","access","web"]})).unwrap(),
            [Topic::Inbox, Topic::Instances, Topic::Forwards, Topic::Opens, Topic::Roots, Topic::Access, Topic::Web]
        );
        let named = crate::serve::dts::union_members("ApiTopic");
        assert_eq!(named, ["'inbox'", "'instances'", "'forwards'", "'opens'", "'roots'", "'access'", "'web'"]);
        let e = topics(json!({"topics":["ports"]})).unwrap_err();
        for t in &named {
            assert!(e.message.contains(t.trim_matches('\'')), "{}", e.message);
        }
        assert_eq!(topics(json!({"topics":["ports"]})).unwrap_err().code, "invalid");
        assert_eq!(topics(Value::Null).unwrap_err().code, "invalid");
    }

    #[derive(Default)]
    struct FakeForwards {
        adds: std::cell::RefCell<Vec<AddRequest>>,
        lists: std::cell::RefCell<Vec<(Option<PathBuf>, bool)>>,
    }

    impl Forwarding for FakeForwards {
        fn list(&self, dir: Option<PathBuf>, machines: bool) -> Result<Vec<ForwardRow>, ApiError> {
            self.lists.borrow_mut().push((dir, machines));
            Ok(vec![ForwardRow {
                id: 1,
                dir: "/cfg".into(),
                local: "127.0.0.1:3000".into(),
                target: "web:3000".into(),
                process: None,
                state: "active".into(),
                conns: 0,
                configured: true,
                open: false,
                machine: None,
            }])
        }
        fn add(&self, req: AddRequest) -> Result<Added, ApiError> {
            if req.instance.as_deref().is_some_and(|i| i != "web") {
                return Err(ApiError::not_found("no instance"));
            }
            self.adds.borrow_mut().push(req);
            Ok(Added { id: 2, local: "127.0.0.1:3001".into(), target: "web:3000".into() })
        }
        fn rm(&self, id: u64) -> Result<Removed, ApiError> {
            match id {
                1 => Ok(Removed { local: "127.0.0.1:3000".into(), configured: true }),
                _ => Err(ApiError::not_found(format!("no forward {id}"))),
            }
        }
    }

    #[test]
    fn forwards_methods_validate_then_call_the_registry() {
        use crate::devsbd::forward::HostPort;
        let path = store_path("forwards");
        let fake = FakeForwards::default();
        let fwd = |method: &str, params: Value| call(method, params, &Ctx { inbox: &path, client: "api:test", bridges: None, forwards: Some(&fake), access: None, web: None, web_server: None, host: None });

        let rows = fwd("forwards.list", json!({"dir": "/cfg"})).unwrap();
        assert_eq!(rows[0]["id"], 1);
        assert_eq!(rows[0]["configured"], true);
        fwd("forwards.list", Value::Null).unwrap();
        fwd("forwards.list", json!({"machines": true})).unwrap();
        assert_eq!(*fake.lists.borrow(), [(Some(PathBuf::from("/cfg")), false), (None, false), (None, true)]);
        assert_eq!(code(fwd("forwards.list", json!({"machines": "yes"}))), "invalid");
        assert_eq!(code(fwd("forwards.list", json!({"dir": "rel"}))), "invalid");

        let added = fwd("forwards.add", json!({"dir": "/cfg", "instance": "web", "spec": "8080:3000"})).unwrap();
        assert_eq!(added, json!({"id": 2, "local": "127.0.0.1:3001", "target": "web:3000"}));
        fwd("forwards.add", json!({"dir": "/cfg", "instance": "", "service": "db", "address": "0.0.0.0", "spec": "5432", "machine": ""}))
            .unwrap();
        fwd("forwards.add", json!({"dir": "/far/cfg", "instance": "web", "spec": "3000", "machine": "box"})).unwrap();
        let adds = fake.adds.borrow().clone();
        assert_eq!(
            adds,
            [
                AddRequest {
                    dir: "/cfg".into(),
                    instance: Some("web".into()),
                    service: None,
                    bind: "127.0.0.1".parse().unwrap(),
                    host_port: HostPort::Fixed(8080),
                    container_port: 3000,
                    machine: None,
                },
                AddRequest {
                    dir: "/cfg".into(),
                    instance: None,
                    service: Some("db".into()),
                    bind: "0.0.0.0".parse().unwrap(),
                    host_port: HostPort::Prefer(5432),
                    container_port: 5432,
                    machine: None,
                },
                AddRequest {
                    dir: "/far/cfg".into(),
                    instance: Some("web".into()),
                    service: None,
                    bind: "127.0.0.1".parse().unwrap(),
                    host_port: HostPort::Prefer(3000),
                    container_port: 3000,
                    machine: Some("box".into()),
                },
            ]
        );
        for bad in [
            json!({"dir": "rel", "instance": "web", "spec": "3000"}),
            json!({"dir": "/cfg", "spec": "3000"}),
            json!({"dir": "/cfg", "instance": "web", "spec": "0"}),
            json!({"dir": "/cfg", "instance": "web", "spec": "a:b"}),
            json!({"dir": "/cfg", "instance": "web", "spec": "3000", "address": "localhost"}),
            json!({"dir": "/cfg", "instance": "web"}),
            json!({"dir": "rel", "instance": "web", "spec": "3000", "machine": "box"}),
        ] {
            assert_eq!(code(fwd("forwards.add", bad.clone())), "invalid", "{bad}");
        }
        assert_eq!(fake.adds.borrow().len(), 3);
        assert_eq!(code(fwd("forwards.add", json!({"dir": "/cfg", "instance": "nope", "spec": "3000"}))), "not-found");

        assert_eq!(
            fwd("forwards.rm", json!({"id": 1})).unwrap(),
            json!({"ok": true, "local": "127.0.0.1:3000", "configured": true})
        );
        assert_eq!(code(fwd("forwards.rm", json!({"id": 9}))), "not-found");
        assert_eq!(code(fwd("forwards.rm", json!({}))), "invalid");

        assert_eq!(code(run(&path, "forwards.list", json!({}))), "internal");
    }

    fn held_ask(scope: &str, route: &str) -> asks::Ask {
        asks::Ask {
            key: asks::AskKey {
                instance_id: "web-1-id".into(),
                credential: "github-work".into(),
                scope: scope.into(),
                repo: Some("o/r\u{1b}[2J".into()),
                presence: None,
            },
            instance: "web-1".into(),
            sandbox: "web".into(),
            kind: "github".into(),
            method: "POST".into(),
            route: route.into(),
            hold: Duration::from_secs(30),
            login: None,
        }
    }

    #[test]
    fn access_methods_list_and_answer_the_requests() {
        use crate::credentials::{answers, home};
        let path = store_path("access");
        let data = path.parent().unwrap().join("data");
        let registry = Registry::new(data.clone());
        home::update(&home::path(&data), |h| Ok(h.insert("github-work".into(), home::Entry::new("github", None)))).unwrap();
        let access = |method: &str, params: Value| {
            call(method, params, &Ctx { inbox: &path, client: "api:test", bridges: None, forwards: None, access: Some(&registry), web: None, web_server: None, host: None })
        };
        assert_eq!(access("access.pending", Value::Null).unwrap(), json!({"requests": []}));

        let ids: Vec<String> = ["once", "instance", "always"]
            .iter()
            .map(|s| registry.ask(&held_ask(s, "/repos/o/r/pulls\n\u{7}")).unwrap().id().to_string())
            .collect();
        registry.ask(&held_ask("once", "/again")).unwrap();
        let listed = access("access.pending", json!({})).unwrap();
        let rows = listed["requests"].as_array().unwrap();
        assert_eq!(rows.iter().map(|r| r["id"].as_str().unwrap()).collect::<Vec<_>>(), ids);
        let first = &rows[0];
        assert_eq!(first["route"], "/repos/o/r/pulls\\n\\u{7}");
        assert_eq!(first["repo"], "o/r\\u{1b}[2J");
        assert_eq!((first["held"].as_bool(), first["waiting"].as_u64()), (Some(true), Some(2)), "the second call joined");
        assert_eq!(
            (&first["instance"], &first["instance_id"], &first["sandbox"], &first["credential"], &first["scope"], &first["kind"], &first["method"]),
            (&json!("web-1"), &json!("web-1-id"), &json!("web"), &json!("github-work"), &json!("once"), &json!("github"), &json!("POST"))
        );
        assert!(first["opened_at"].as_u64().unwrap() > 1_700_000_000);
        crate::serve::dts::assert_matches("AccessPending", &listed);
        crate::serve::dts::assert_matches("AccessRequest", first);

        for (id, answer) in ids.iter().zip(["once", "instance", "always"]) {
            let decided = access("access.decide", json!({"request": id, "answer": answer})).unwrap();
            assert_eq!(decided["request"]["id"], id.as_str(), "{answer}");
            crate::serve::dts::assert_matches("AccessDecided", &decided);
        }
        let markers: Vec<String> =
            [asks::Answer::Once, asks::Answer::Instance, asks::Answer::Always, asks::Answer::Deny].iter().map(|a| format!("'{}'", a.marker())).collect();
        assert_eq!(crate::serve::dts::union_members("AccessAnswer"), markers);
        assert_eq!(access("access.pending", json!({})).unwrap(), json!({"requests": []}));
        let kept = answers::load(&answers::path(&data)).unwrap();
        assert_eq!(answers::lookup(&kept, &held_ask("instance", "/").key).map(|a| a.answer), Some(answers::Kind::Instance));
        assert_eq!(home::load(&home::path(&data)).unwrap()["github-work"].rules[0].id.as_deref(), Some(ids[2].as_str()));

        let deny = registry.ask(&held_ask("deny", "/")).unwrap().id().to_string();
        assert_eq!(code(access("access.decide", json!({"request": deny, "answer": "yes"}))), "invalid");
        assert_eq!(code(access("access.decide", json!({"request": deny}))), "invalid");
        access("access.decide", json!({"request": deny, "answer": "deny"})).unwrap();
        let kept = answers::load(&answers::path(&data)).unwrap();
        assert_eq!(answers::lookup(&kept, &held_ask("deny", "/").key).map(|a| a.answer), Some(answers::Kind::Deny));
        assert_eq!(code(access("access.decide", json!({"request": deny, "answer": "once"}))), "not-found");
        assert_eq!(code(access("access.decide", json!({"request": "R-0000000000AB", "answer": "once"}))), "not-found");

        let mut tag = held_ask("git.push", "/repos/o/r/git/refs/tags/v1");
        tag.key.presence = Some(asks::PresenceAt { route: "DELETE /repos/o/r/git/refs/tags/v1".into(), target: "v1\u{1b}".into() });
        let id = registry.ask(&tag).unwrap().id().to_string();
        let listed = access("access.pending", json!({})).unwrap();
        assert_eq!(listed["requests"][0]["presence"], "v1\\u{1b}");
        crate::serve::dts::assert_matches("AccessRequest", &listed["requests"][0]);
        let e = access("access.decide", json!({"request": id, "answer": "always"})).unwrap_err();
        assert_eq!(e.code, "invalid");
        assert!(e.message.contains("once or for this instance, never always"), "{}", e.message);
        assert_eq!(access("access.pending", json!({})).unwrap()["requests"][0]["id"], id.as_str(), "still pending");
        access("access.decide", json!({"request": id, "answer": "instance"})).unwrap();

        let mut login = held_ask("login", "/v1/oauth/token");
        (login.key.repo, login.key.credential, login.kind) = (None, "anthropic".into(), "anthropic".into());
        login.login =
            Some(asks::LoginAsk { account: Some("alice@example.com\u{1b}[2J".into()), new: true, profile: None, note: Some("terms".into()), replaces: None });
        let id = registry.ask(&login).unwrap().id().to_string();
        let listed = access("access.pending", json!({})).unwrap();
        let row = &listed["requests"][0];
        assert_eq!(row["login"], json!({"account": "alice@example.com\\u{1b}[2J", "new": true, "profile": null, "note": "terms", "replaces": null}));
        crate::serve::dts::assert_matches("AccessRequest", row);
        crate::serve::dts::assert_matches("AccessLogin", &row["login"]);
        assert_eq!(listed, json!({"requests": [row.clone()]}));
        for (answer, name, says) in [
            ("instance", None, "confirm it once or deny it"),
            ("always", None, "confirm it once or deny it"),
            ("once", Some("Not A Name"), "credential name `Not A Name`"),
        ] {
            let e = access("access.decide", json!({"request": id, "answer": answer, "name": name})).unwrap_err();
            assert_eq!(e.code, "invalid", "{answer}");
            assert!(e.message.contains(says), "{}", e.message);
        }
        let decided = access("access.decide", json!({"request": id, "answer": "once", "name": "claude-work"})).unwrap();
        assert_eq!(decided["request"]["login"]["new"], true);
        login.key.credential = "claude".into();
        login.login = Some(asks::LoginAsk {
            account: None,
            new: false,
            profile: None,
            note: None,
            replaces: Some("a pasted token\u{1b}[2J".into()),
        });
        let id = registry.ask(&login).unwrap().id().to_string();
        let listed = access("access.pending", json!({})).unwrap();
        let row = listed["requests"].as_array().unwrap().iter().find(|r| r["id"] == id.as_str()).unwrap().clone();
        assert_eq!(row["login"]["replaces"], "a pasted token\\u{1b}[2J");
        assert_eq!(row["login"]["account"], Value::Null, "a claim naming no account field");
        crate::serve::dts::assert_matches("AccessLogin", &row["login"]);
        login.key.credential = "anthropic@personal".into();
        login.login = Some(asks::LoginAsk { account: None, new: false, profile: Some("personal".into()), note: None, replaces: None });
        let id = registry.ask(&login).unwrap().id().to_string();
        let listed = access("access.pending", json!({})).unwrap();
        let row = listed["requests"].as_array().unwrap().iter().find(|r| r["id"] == id.as_str()).unwrap().clone();
        assert_eq!((&row["credential"], &row["login"]["profile"], &row["login"]["replaces"]), (&json!("anthropic@personal"), &json!("personal"), &Value::Null));
        crate::serve::dts::assert_matches("AccessLogin", &row["login"]);
        let e = access("access.decide", json!({"request": id, "answer": "once", "name": "claude-personal"})).unwrap_err();
        assert!(e.message.contains("adds profile `personal`'s secret to credential `anthropic`: it takes no name"), "{}", e.message);
        let scope = registry.ask(&held_ask("pr.read", "/")).unwrap().id().to_string();
        let e = access("access.decide", json!({"request": scope, "answer": "once", "name": "x"})).unwrap_err();
        assert_eq!(e.code, "invalid");

        assert_eq!(code(run(&path, "access.pending", json!({}))), "internal");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn access_claim_decide_approves_or_drops_a_pending_claim_version() {
        use crate::credentials::home::{self, tests::sentry, Entry, Version};
        let path = store_path("claim-decide");
        let data = path.parent().unwrap().join("data");
        let registry = Registry::new(data.clone());
        let home_path = home::path(&data);
        let fenced = crate::broker::policy::tests::org_fenced();
        let mut newer = sentry();
        newer.pinned.never.pop();
        home::update(&home_path, |h| {
            let mut e = Entry::new("sentry", None);
            e.orgs = vec!["acme".into()];
            e.approve(Version::of(&sentry()));
            h.insert("s".into(), e);
            h.insert("t".into(), Entry::new("sentry", None));
            home::record_pending(h, "s", &newer.canonical())?;
            home::record_pending(h, "s", &fenced.canonical())
        })
        .unwrap();
        let decide = |credential: &str, version: &str, answer: &str| {
            let ctx = Ctx { inbox: &path, client: "api:test", bridges: None, forwards: None, access: Some(&registry), web: None, web_server: None, host: None };
            call("access.claimDecide", json!({"credential": credential, "version": version, "answer": answer}), &ctx)
        };
        let (newer_v, fenced_v, approved_v) = (newer.version(), fenced.version(), sentry().version());
        let short = |v: &str| v[..12].to_string();

        let e = decide("s", &newer_v, "yes").unwrap_err();
        assert_eq!((e.code, e.message.as_str()), ("invalid", "unknown answer `yes` (approve, drop)"));
        assert_eq!(code(decide("s", &newer_v, "")), "invalid");
        let e = decide("s", &approved_v, "drop").unwrap_err();
        assert_eq!(e.code, "conflict", "dropping an approved version stays the CLI's");
        assert!(e.message.contains(&format!("`devsandbox access revoke s --version {}`", short(&approved_v))), "{}", e.message);
        assert_eq!(code(decide("s", &approved_v, "approve")), "not-found", "approved: not pending");
        assert_eq!(code(decide("s", &newer_v[..12], "approve")), "not-found", "the full version, never a prefix");
        assert_eq!(code(decide("gone", &newer_v, "approve")), "not-found");
        assert_eq!(code(decide("gone", &newer_v, "drop")), "not-found");

        let approved = decide("s", &newer_v, "approve").unwrap();
        assert_eq!(approved, json!({"line": format!("approved claim version {} for `s`", short(&newer_v)), "note": null}));
        crate::serve::dts::assert_matches("ClaimDecided", &approved);
        let e = &home::load(&home_path).unwrap()["s"];
        assert_eq!(e.latest_approved().map(|v| v.version.clone()), Some(newer_v.clone()));
        assert_eq!(e.pending.iter().map(|v| v.version.clone()).collect::<Vec<_>>(), std::slice::from_ref(&fenced_v));
        assert_eq!(code(decide("s", &newer_v, "approve")), "not-found", "approved meanwhile");

        let dropped = decide("s", &fenced_v, "drop").unwrap();
        assert_eq!(dropped, json!({"line": format!("dropped pending claim version {} of `s`", short(&fenced_v)), "note": null}));
        let e = &home::load(&home_path).unwrap()["s"];
        assert!(e.pending.is_empty() && e.approved.len() == 2, "only the pending version went");
        assert_eq!(code(decide("s", &fenced_v, "drop")), "not-found", "dropped meanwhile");

        home::update(&home_path, |h| home::record_pending(h, "t", &fenced.canonical())).unwrap();
        let noted = decide("t", &fenced_v, "approve").unwrap();
        assert!(noted["note"].as_str().is_some_and(|n| n.starts_with("`t` names no orgs")), "{noted}");
        crate::serve::dts::assert_matches("ClaimDecided", &noted);

        assert_eq!(code(run(&path, "access.claimDecide", json!({"credential": "s", "version": fenced_v, "answer": "drop"}))), "internal");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    const RULE_ID: &str = "R-AAAAAAAAAAAA";
    const KEPT_ID: &str = "R-BBBBBBBBBBBB";

    fn access_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        use crate::credentials::answers::{self, Kind, Remembered};
        use crate::credentials::home::{self, tests::sentry, Entry, Rule, Version};
        let path = store_path(tag);
        let data = path.parent().unwrap().join("data");
        home::update(&home::path(&data), |h| {
            let mut s = Entry::new("sentry", None);
            s.approve(Version::of(&sentry()));
            h.insert("s".into(), s);
            let mut gh = Entry::new("github", None);
            gh.rules = vec![
                Rule { scope: "pr.write".into(), repo: Some("o/r\u{1b}[2J".into()), sandbox: Some("web".into()), profile: None, id: Some(RULE_ID.into()) },
                Rule { scope: "issues.read".into(), repo: None, sandbox: None, profile: Some("work".into()), id: None },
            ];
            h.insert("gh".into(), gh);
            Ok(())
        })
        .unwrap();
        answers::update(&answers::path(&data), |a| {
            answers::record(
                a,
                Remembered {
                    id: KEPT_ID.into(),
                    instance_id: "web-1-id".into(),
                    instance: "web-1".into(),
                    credential: "s".into(),
                    scope: "other".into(),
                    repo: None,
                    presence: Some(asks::PresenceAt { route: "DELETE /x".into(), target: "v1".into() }),
                    answer: Kind::Deny,
                    at: "2026-11-23T10:00:00Z".into(),
                },
            )
        })
        .unwrap();
        let state = path.with_file_name("state.toml");
        crate::state::State::update_at(&state, |s| {
            use crate::broker::policy::tests::{claims, instance};
            s.instances.insert("web-1".into(), instance("web-1", claims(&[sentry()], &["sntrys_x"])));
            Ok(())
        })
        .unwrap();
        (path, data, state)
    }

    #[test]
    fn access_ls_lists_this_hosts_credentials_as_the_cli_does() {
        use crate::commands::access::{Expires, Token};
        use crate::credentials::store::{Record, Store};
        use crate::serve::dts::{assert_matches, assert_variant, union_members};
        let (path, data, state) = access_fixture("access-ls");
        let registry = Registry::new(data.clone());
        Store::in_data(&data).put("gh", &Record::token(crate::credentials::store::Secret::new("ghp_REALSECRET".into()))).unwrap();
        let host = HostPaths { state: &state, home: None, data: None, member: None, caller: HostCaller::Other };
        let ls = |params: Value| {
            call("access.ls", params, &Ctx { inbox: &path, client: "api:test", bridges: None, forwards: None, access: Some(&registry), web: None, web_server: None, host: Some(host) })
        };

        let all = ls(Value::Null).unwrap();
        assert_matches("AccessListing", &all);
        assert!(!all.to_string().contains("ghp_REALSECRET"), "{all}");
        let creds = all["credentials"].as_array().unwrap();
        assert_eq!(creds.iter().map(|c| c["name"].as_str().unwrap()).collect::<Vec<_>>(), ["gh", "s"]);
        let (gh, s) = (&creds[0], &creds[1]);
        for c in creds {
            assert_matches("AccessCredential", c);
            assert_matches("AccessSecret", &c["secrets"][0]);
            assert_matches("AccessReach", &c["secrets"][0]["reach"]);
        }
        assert_variant("AccessTokenStatic", &gh["secrets"][0]["token"]);
        assert_variant("AccessTokenMissing", &s["secrets"][0]["token"]);
        assert_eq!(gh["rules"][0]["repo"], "o/r\u{1b}[2J", "as credentials.toml holds it: the client prints it plain");
        for rule in gh["rules"].as_array().unwrap() {
            assert_matches("AccessRule", rule);
        }
        assert_matches("AccessVersion", &s["approved"][0]);
        let answer = &s["secrets"][0]["answers"][0];
        assert_matches("AccessKeptAnswer", answer);
        assert_matches("AccessPresence", &answer["presence"]);
        let used = &s["secrets"][0]["instances"][0];
        assert_matches("AccessUse", used);
        assert_eq!(used["instance"], "web-1");
        assert!(used["unknown"].as_str().unwrap().contains("cannot read its config"), "a config that doesn't load: {used}");
        let mut oauth = serde_json::to_value(Token::OAuth { expires_at: Some(1), refresh_expires_at: None, refreshable: false, scope: None }).unwrap();
        assert_variant("AccessTokenOAuth", &oauth);
        oauth = serde_json::to_value(Token::Unreadable { error: "e".into() }).unwrap();
        assert_variant("AccessTokenUnreadable", &oauth);
        assert_eq!(union_members("AccessToken"), ["AccessTokenStatic", "AccessTokenOAuth", "AccessTokenMissing", "AccessTokenUnreadable"]);
        assert_matches("AccessExpires", &serde_json::to_value(Expires { at: 1, days: 0, expired: true, warn: false }).unwrap());
        let mut broken = s.clone();
        broken["secrets"][0]["broken"] = json!({"at": "2026-11-21T10:00:00Z", "reason": "refused"});
        assert_matches("AccessBroken", &broken["secrets"][0]["broken"]);
        let listed: AccessListing = serde_json::from_value(all.clone()).unwrap();
        assert_eq!(serde_json::to_value(&listed).unwrap(), all, "the dashboard reads back what it is sent");

        let one = ls(json!({"credential": "gh"})).unwrap();
        assert_eq!(one["credentials"].as_array().unwrap().len(), 1);
        assert_eq!(one["credentials"][0], *gh);
        let e = ls(json!({"credential": "nope\u{1b}"})).unwrap_err();
        assert_eq!(e.code, "not-found");
        assert!(e.message.starts_with("no credential `nope\\u{1b}` in "), "{}", e.message);
        assert_eq!(code(run(&path, "access.ls", json!({}))), "internal", "a daemon brokering no credentials");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn access_revoke_drops_what_a_request_left_and_nothing_else() {
        use crate::credentials::{answers, home};
        let (path, data, _) = access_fixture("access-revoke");
        let registry = Registry::new(data.clone());
        let revoke = |request: &str| {
            let ctx = Ctx { inbox: &path, client: "api:test", bridges: None, forwards: None, access: Some(&registry), web: None, web_server: None, host: None };
            call("access.revoke", json!({"request": request}), &ctx)
        };
        for arg in ["gh", "s@work", "", "r-aaaaaaaaaaaa"] {
            let e = revoke(arg).unwrap_err();
            assert_eq!(e.code, "invalid", "{arg}");
            assert!(e.message.contains("is no request id (R-…)") && e.message.contains("`devsandbox access revoke`"), "{}", e.message);
        }
        assert_eq!(home::load(&home::path(&data)).unwrap().len(), 2, "a credential is never revoked here");

        let dropped = revoke(KEPT_ID).unwrap();
        crate::serve::dts::assert_matches("AccessRevoked", &dropped);
        assert_eq!(dropped["line"], format!("dropped the deny answer of request {KEPT_ID} (`s` other for instance `web-1`): its calls are asked again"));
        assert!(answers::load(&answers::path(&data)).unwrap().answers.is_empty());
        let dropped = revoke(RULE_ID).unwrap();
        assert_eq!(dropped["line"], format!("dropped the rule of request {RULE_ID} on `gh` (pr.write on o/r\\u{{1b}}[2J, sandbox web): its calls are asked again"));
        assert_eq!(home::load(&home::path(&data)).unwrap()["gh"].rules.len(), 1, "the hand-written rule stays");
        let e = revoke(RULE_ID).unwrap_err();
        assert_eq!((e.code, e.message), ("not-found", format!("no rule or kept answer from request {RULE_ID} on this host")));
        assert_eq!(code(revoke("R-0000000000AB")), "not-found");
        assert_eq!(code(run(&path, "access.revoke", json!({"request": KEPT_ID}))), "internal");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    struct FakeWeb {
        devices: std::sync::Arc<Devices>,
        pairings: Pairings,
        opened: std::cell::RefCell<Vec<(String, String)>>,
        changed: std::cell::Cell<u32>,
    }

    impl FakeWeb {
        fn new(dir: &Path) -> FakeWeb {
            let devices = std::sync::Arc::new(Devices::new(dir));
            let pairings = Pairings::new(devices.clone());
            FakeWeb { devices, pairings, opened: Default::default(), changed: Default::default() }
        }
    }

    impl WebPairing for FakeWeb {
        fn devices(&self) -> &Devices {
            &self.devices
        }

        fn pairings(&self) -> &Pairings {
            &self.pairings
        }

        fn opened(&self, name: &str, address: &str) {
            self.opened.borrow_mut().push((name.into(), address.into()));
        }

        fn devices_changed(&self) {
            self.changed.set(self.changed.get() + 1);
        }
    }

    fn web_call<'a>(path: &'a Path, web: &'a FakeWeb) -> impl Fn(&str, Value) -> Answer + 'a {
        move |method, params| call(method, params, &Ctx { inbox: path, client: "api:test", bridges: None, forwards: None, access: None, web: Some(web), web_server: None, host: None })
    }

    fn other_code(code: &str) -> &'static str {
        if code == "000000" { "000001" } else { "000000" }
    }

    #[test]
    fn a_web_device_pairs_by_its_code_and_is_listed_renamed_and_revoked() {
        use crate::serve::dts::assert_matches;
        let path = store_path("web-pair");
        let web = FakeWeb::new(path.parent().unwrap());
        let api = web_call(&path, &web);
        assert_eq!(api("webPairing.pending", Value::Null).unwrap(), json!({"requests": []}));
        assert_eq!(api("webDevices.list", Value::Null).unwrap(), json!({"devices": []}));

        let opened = api("webPairing.open", json!({"name": " iPhone · Safari ", "address": "192.168.1.23"})).unwrap();
        assert_matches("PairingOpened", &opened);
        let (id, pin, secret) = (opened["id"].as_str().unwrap(), opened["code"].as_str().unwrap(), opened["secret"].as_str().unwrap());
        assert_eq!(*web.opened.borrow(), [("iPhone · Safari".to_string(), "192.168.1.23".to_string())]);
        for (name, address) in web.opened.borrow().iter() {
            let body = crate::serve::daemon::pairing_popup(name, address);
            assert!(body.contains("iPhone · Safari") && body.contains("192.168.1.23"), "{body}");
            assert!(!body.contains(pin) && !body.contains(secret), "{body}");
        }
        let pending = api("webPairing.pending", json!({})).unwrap();
        assert_matches("PairingPending", &pending);
        assert_matches("PairingRequest", &pending["requests"][0]);
        assert_eq!(pending["requests"][0], json!({"id": id, "name": "iPhone · Safari", "address": "192.168.1.23", "age": 0}));
        assert!(!pending.to_string().contains(pin) && !pending.to_string().contains(secret), "{pending}");

        let waited = api("webPairing.wait", json!({"id": id, "secret": secret, "timeoutMs": 0})).unwrap();
        assert_eq!(waited, json!({"state": "pending"}));
        assert_matches("PairingWaited", &waited);
        let e = api("webPairing.decide", json!({"id": id, "code": other_code(pin)})).unwrap_err();
        assert_eq!((e.code, e.message.as_str()), ("invalid", "the code doesn't match"));
        assert_eq!(code(api("webPairing.decide", json!({"id": id}))), "invalid", "approving takes the code");
        assert_eq!(web.changed.get(), 0);

        let decided = api("webPairing.decide", json!({"id": id, "code": pin})).unwrap();
        assert_matches("PairingDecided", &decided);
        assert_matches("WebDevice", &decided["device"]);
        assert_eq!((&decided["request"], &decided["approved"], &decided["device"]["name"]), (&json!(id), &json!(true), &json!("iPhone · Safari")));
        assert_eq!(web.changed.get(), 1);
        let device = decided["device"]["id"].as_str().unwrap();
        assert_eq!(code(api("webPairing.decide", json!({"id": id, "code": pin}))), "not-found");

        assert_eq!(api("webPairing.wait", json!({"id": id, "secret": "0".repeat(64)})).unwrap(), json!({"state": "unknown"}));
        let waited = api("webPairing.wait", json!({"id": id, "secret": secret})).unwrap();
        assert_matches("PairingWaited", &waited);
        assert_eq!((&waited["state"], &waited["device"]), (&json!("approved"), &json!(device)));
        let token = waited["token"].as_str().unwrap();
        assert_eq!(api("webPairing.wait", json!({"id": id, "secret": secret})).unwrap(), json!({"state": "unknown"}), "answered once");

        let verified = api("webDevices.verify", json!({"token": token})).unwrap();
        assert_matches("WebDeviceVerified", &verified);
        assert_eq!(verified, json!({"device": device, "host_terminals": false}));
        assert_eq!(api("webDevices.verify", json!({"token": "nope"})).unwrap(), json!({"device": null, "host_terminals": false}));
        assert_eq!(web.changed.get(), 1, "a verify is no change");

        let listed = api("webDevices.list", json!({})).unwrap();
        assert_matches("WebDevicesList", &listed);
        assert_matches("WebDevice", &listed["devices"][0]);
        assert_eq!(listed["devices"].as_array().unwrap().len(), 1);
        assert!(!listed.to_string().contains(token), "{listed}");

        let renamed = api("webDevices.rename", json!({"id": device, "name": "phone"})).unwrap();
        assert_matches("WebDevice", &renamed);
        assert_eq!((&renamed["id"], &renamed["name"]), (&json!(device), &json!("phone")));
        assert_eq!(web.changed.get(), 2);
        assert_eq!(code(api("webDevices.rename", json!({"id": device, "name": "a\u{202E}b"}))), "invalid");
        assert_eq!(code(api("webDevices.rename", json!({"id": "D-ZZZZZZZZZZZZ", "name": "x"}))), "not-found");
        assert_eq!(web.changed.get(), 2);

        assert_eq!(api("webDevices.revoke", json!({"id": device})).unwrap(), json!({"ok": true}));
        assert_eq!(web.changed.get(), 3);
        assert_eq!(code(api("webDevices.revoke", json!({"id": device}))), "not-found");
        assert_eq!(api("webDevices.verify", json!({"token": token})).unwrap(), json!({"device": null, "host_terminals": false}));
        assert_eq!(api("webDevices.list", json!({})).unwrap(), json!({"devices": []}));

        assert_eq!(code(run(&path, "webDevices.list", json!({}))), "internal", "no web pairing in this context");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn host_terminals_are_given_on_the_command_line_and_open_a_sandboxed_instances_sessions() {
        let path = store_path("web-host-terminals");
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let state = dir.join("state.toml");
        let record = |name: &str, more: &str| {
            format!(
                "[instance.{name}]\nsandbox = \"app\"\ninstance_id = \"id-{name}\"\ncontainer = false\nfolder = {dir:?}\nworkspace = \"/w\"\n\
                 created_unix = 0\nconfig_dir = {dir:?}\n{more}"
            )
        };
        std::fs::write(&state, record("app", "") + &record("bare", "[instance.bare.os_sandbox]\noff = true\n")).unwrap();
        let web = FakeWeb::new(&dir);
        let (device, token) = web.devices.mint("phone", 1).unwrap();
        let api = |caller: HostCaller, method: &str, params: Value| {
            let host = HostPaths { state: &state, home: None, data: None, member: None, caller };
            call(method, params, &Ctx { inbox: &path, client: "api:test", bridges: None, forwards: None, access: None, web: Some(&web), web_server: None, host: Some(host) })
        };
        let machine = |allowed| HostCaller::Machine { name: "box", allowed };
        let set = |caller, on: bool| api(caller, "webDevices.set", json!({"id": device.id, "host_terminals": on}));
        for caller in [HostCaller::Dashboard, machine(false), machine(true), HostCaller::Other] {
            let e = set(caller, true).unwrap_err();
            assert_eq!(e.code, "denied", "{caller:?}");
            assert!(e.message.contains("`devsandbox web set DEVICE --host-terminals on|off`"), "{}", e.message);
        }
        assert_eq!(web.changed.get(), 0);

        let list = |caller, instance: &str, device: Option<&str>| {
            let params = json!({"root": dir, "instance": instance, "device": device});
            let end = json!({"root": dir, "instance": instance, "device": device, "id": "1700000000-ab12"});
            let ended = api(caller, "sessions.rm", end).unwrap_err();
            let listed = api(caller, "sessions.list", params).map_err(|e| e.message);
            assert_eq!(ended.code == "failed", listed.is_ok(), "`rm` goes by the same rule as `list`: {}", ended.message);
            listed
        };
        let refused = |answer: Result<Value, String>, why: &str| {
            let message = answer.unwrap_err();
            assert!(message.contains(why), "{message}");
        };
        let command = format!("`devsandbox web set {} --host-terminals on`", device.id);
        refused(list(HostCaller::Other, "app", Some(&token)), &command);
        let row = set(HostCaller::CommandLine, true).unwrap();
        crate::serve::dts::assert_matches("WebDevice", &row);
        assert_eq!((&row["host_terminals"], web.changed.get()), (&json!(true), 1));
        assert_eq!(api(HostCaller::Other, "webDevices.verify", json!({"token": token})).unwrap(), json!({"device": device.id, "host_terminals": true}));
        assert_eq!(list(HostCaller::Other, "app", Some(&token)), Ok(json!({"sessions": []})));
        refused(list(HostCaller::Other, "bare", Some(&token)), "`os-sandbox = false`");
        refused(list(HostCaller::Other, "app", Some("nope")), "terminals from elsewhere are off");
        refused(list(HostCaller::Other, "app", None), "terminals from elsewhere are off");
        refused(list(machine(false), "app", Some(&token)), "`devsandbox machine set box --host-terminals on`");
        assert_eq!(list(machine(true), "app", None), Ok(json!({"sessions": []})));
        refused(list(machine(true), "bare", None), "`os-sandbox = false`");
        assert_eq!(list(HostCaller::Dashboard, "bare", None), Ok(json!({"sessions": []})), "its own user's");
        set(HostCaller::CommandLine, false).unwrap();
        refused(list(HostCaller::Other, "app", Some(&token)), &command);
        assert_eq!(set(HostCaller::CommandLine, true).unwrap()["id"], json!(device.id));
        assert_eq!(code(api(HostCaller::CommandLine, "webDevices.set", json!({"id": "phone", "host_terminals": true}))), "not-found", "by id");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pairing_is_decided_by_its_code_alone_or_denied() {
        let path = store_path("web-decide");
        let web = FakeWeb::new(path.parent().unwrap());
        let api = web_call(&path, &web);
        let open = |address: &str| api("webPairing.open", json!({"name": "d", "address": address})).unwrap();

        let a = open("10.0.0.1");
        assert_eq!(code(api("webPairing.decide", json!({"code": other_code(a["code"].as_str().unwrap())}))), "not-found");
        let decided = api("webPairing.decide", json!({"code": a["code"]})).unwrap();
        assert_eq!((&decided["request"], &decided["approved"]), (&a["id"], &json!(true)));

        let b = open("10.0.0.2");
        let denied = api("webPairing.decide", json!({"id": b["id"], "deny": true})).unwrap();
        assert_eq!(denied, json!({"request": b["id"], "approved": false}));
        crate::serve::dts::assert_matches("PairingDecided", &denied);
        assert_eq!(api("webPairing.wait", json!({"id": b["id"], "secret": b["secret"]})).unwrap(), json!({"state": "denied"}));

        let c = open("10.0.0.3");
        let denied = api("webPairing.decide", json!({"code": c["code"], "deny": true})).unwrap();
        assert_eq!(denied["request"], c["id"]);
        assert_eq!(code(api("webPairing.decide", json!({"deny": true}))), "invalid");
        assert_eq!(code(api("webPairing.decide", json!({"id": c["id"], "deny": true}))), "not-found");
        assert_eq!(web.changed.get(), 1, "only the approval paired a device");
        assert_eq!(api("webDevices.list", json!({})).unwrap()["devices"].as_array().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn opening_past_a_limit_is_busy_with_when_to_retry() {
        use crate::web_devices::pairing::{MAX_PENDING, OPEN_EVERY};
        let path = store_path("web-limits");
        let web = FakeWeb::new(path.parent().unwrap());
        let api = web_call(&path, &web);
        let open = |address: &str| api("webPairing.open", json!({"name": "d", "address": address}));
        open("10.0.0.1").unwrap();
        let e = open("10.0.0.1").unwrap_err();
        assert_eq!(e.code, "busy");
        assert!(e.message.contains("from this address just now: retry in"), "{}", e.message);
        let secs: u64 = e.message.rsplit(' ').next().unwrap().trim_end_matches('s').parse().unwrap();
        assert!((1..=OPEN_EVERY.as_secs()).contains(&secs), "{}", e.message);
        for i in 2..=MAX_PENDING {
            open(&format!("10.0.0.{i}")).unwrap();
        }
        let e = open("10.0.0.9").unwrap_err();
        assert_eq!(e.code, "busy");
        assert!(e.message.starts_with("too many pairing requests are open: retry in "), "{}", e.message);
        let e = api("webPairing.open", json!({"name": "\u{200B}", "address": "10.0.1.1"})).unwrap_err();
        assert_eq!(e.code, "invalid");
        assert_eq!(code(api("webPairing.open", json!({"name": "d"}))), "invalid");
        assert_eq!(web.opened.borrow().len(), MAX_PENDING);
        web.pairings.drain();
        let e = open("10.0.2.1").unwrap_err();
        assert_eq!((e.code, e.message.as_str()), ("busy", "the daemon is restarting: retry in 1s"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[derive(Default)]
    struct FakeServer {
        calls: std::cell::RefCell<Vec<String>>,
        fail: bool,
    }

    impl FakeServer {
        fn shown(&self, enabled: bool, port: u16, reaches: crate::daemon_config::WebReaches) -> WebStatus {
            let lan = Some(std::net::Ipv4Addr::new(192, 168, 0, 237));
            let idle = crate::serve::web::idle_status(port, &reaches, lan, &crate::serve::web::Node::Absent);
            WebStatus { enabled, running: enabled, pid: enabled.then_some(42), ..idle }
        }
    }

    impl WebServing for FakeServer {
        fn status(&self) -> WebStatus {
            self.calls.borrow_mut().push("status".into());
            self.shown(false, 7690, local())
        }

        fn start(&self, port: Option<u16>, reaches: Option<crate::daemon_config::WebReaches>) -> anyhow::Result<WebStatus> {
            self.calls.borrow_mut().push(format!("start {port:?} {reaches:?}"));
            if self.fail {
                anyhow::bail!("cannot write daemon.config.toml");
            }
            Ok(self.shown(true, port.unwrap_or(7690), reaches.unwrap_or_else(local)))
        }

        fn stop(&self) -> anyhow::Result<WebStatus> {
            self.calls.borrow_mut().push("stop".into());
            Ok(self.shown(false, 7690, local()))
        }
    }

    fn local() -> crate::daemon_config::WebReaches {
        [crate::daemon_config::WebReach::Local].into()
    }

    #[test]
    fn the_web_server_is_started_stopped_and_shown() {
        use crate::serve::dts::assert_matches;
        let path = store_path("web-server");
        let server = FakeServer::default();
        let api = |method: &str, params: Value| {
            call(method, params, &Ctx { inbox: &path, client: "api:test", bridges: None, forwards: None, access: None, web: None, web_server: Some(&server), host: None })
        };
        let status = api("web.status", Value::Null).unwrap();
        assert_matches("WebStatus", &status);
        assert_eq!((&status["enabled"], &status["reaches"]), (&json!(false), &json!(["local"])));
        assert_eq!(
            status["choices"],
            json!([
                {"reach": "local", "on": true, "available": true, "why": null, "address": "http://127.0.0.1:7690/"},
                {"reach": "network", "on": false, "available": true, "why": null, "address": "http://192.168.0.237:7690/"}
            ])
        );
        assert_matches("WebReachChoice", &status["choices"][0]);
        let reaches: Vec<String> = crate::daemon_config::WebReach::ALL.iter().map(|r| format!("'{r}'")).collect();
        assert_eq!(crate::serve::dts::union_members("WebReach"), reaches);
        let started = api("web.start", json!({"port": 7699, "reaches": ["network", "local", "network"]})).unwrap();
        assert_matches("WebStatus", &started);
        let urls = json!(["http://127.0.0.1:7699/", "http://192.168.0.237:7699/"]);
        assert_eq!((&started["running"], &started["pid"], &started["urls"]), (&json!(true), &json!(42), &urls));
        assert_eq!(started["reaches"], json!(["local", "network"]));
        assert_eq!(started["choices"][1]["on"], true);
        api("web.start", json!({})).unwrap();
        assert_eq!(api("web.stop", json!({})).unwrap()["enabled"], false);
        assert_eq!(*server.calls.borrow(), ["status", "start Some(7699) Some({Local, Network})", "start None None", "stop"]);

        let e = api("web.start", json!({"reaches": ["local", "everywhere"]})).unwrap_err();
        assert_eq!((e.code, e.message.as_str()), ("invalid", "`reach` must be `local`, `network` or `tailscale`, got `everywhere`"));
        let e = api("web.start", json!({"reaches": []})).unwrap_err();
        assert_eq!((e.code, e.message.as_str()), ("invalid", "`reaches` must name at least one of `local`, `network` or `tailscale`"));
        assert_eq!(code(api("web.start", json!({"reaches": "local"}))), "invalid");
        assert_eq!(code(api("web.start", json!({"port": 0}))), "invalid");
        assert_eq!(code(api("web.start", json!({"port": 70000}))), "invalid");
        assert_eq!(server.calls.borrow().len(), 4, "refused before the server");
        let failing = FakeServer { fail: true, ..Default::default() };
        let r = call("web.start", json!({}), &Ctx { inbox: &path, client: "api:test", bridges: None, forwards: None, access: None, web: None, web_server: Some(&failing), host: None });
        assert_eq!(code(r), "internal");
        assert_eq!(code(run(&path, "web.status", json!({}))), "internal", "no web server in this context");
    }

    #[test]
    fn a_guard_thread_is_listed_but_answered_only_on_the_host() {
        let path = store_path("guard");
        let ask = crate::inbox::GuardAsk { key: "G-1".into(), title: "A sandbox changed x".into(), body: "b".into() };
        store::update_at(&path, |i| i.guard_put("d-id", "d", 10, ask)).unwrap();
        let id = ops::load(&path).unwrap().threads[0].id;
        let listed = run(&path, "inbox.threads.list", json!({"view": "needs-you"})).unwrap();
        assert_eq!((listed[0]["kind"].clone(), listed[0]["id"].clone()), (json!("guard"), json!(id)));
        let calls = [
            ("inbox.thread.act", json!({"thread": id, "action": "keep"})),
            ("inbox.thread.done", json!({"thread": id})),
            ("inbox.thread.reopen", json!({"thread": id})),
            ("inbox.thread.reply", json!({"thread": id, "text": "hi"})),
            ("inbox.form.submit", json!({"thread": id, "message": "G-1"})),
        ];
        for (method, params) in calls {
            let e = run(&path, method, params).unwrap_err();
            assert_eq!(e.code, "invalid", "{method}");
            assert!(e.message.contains("`devsandbox guard keep G-1`") && e.message.contains("`devsandbox guard dismiss G-1`"), "{method}: {}", e.message);
        }
        for method in ["inbox.notify.dismiss", "inbox.notify.markRead"] {
            let e = run(&path, method, json!({"thread": id})).unwrap_err();
            assert!(!e.message.contains("owner thread") && e.message.contains("`devsandbox guard keep G-1`"), "{method}: {}", e.message);
        }
        let t = &ops::load(&path).unwrap().threads[0];
        assert_eq!((t.state, t.events.len()), (Some(State::NeedsYou), 0));
    }

    #[test]
    fn npm_typings_match_the_wire_structs() {
        use crate::serve::dts::{assert_matches, assert_variant, union_members};
        use crate::serve::proto::{ErrorBody, HelloParams, HelloResult};
        fn v(x: &impl Serialize) -> Value {
            serde_json::to_value(x).unwrap()
        }
        let summary = || ThreadSummary {
            id: 1,
            owner: "o-id".into(),
            owner_name: "o".into(),
            key: Some("k".into()),
            kind: "thread",
            state: Some("active"),
            status: Some("s".into()),
            title: "t".into(),
            level: None,
            unread: true,
            archived: false,
            needs_you: false,
            changed_at: 1,
            ask: None,
        };
        let detail = ThreadDetail {
            summary: summary(),
            link: None,
            child: None,
            compose: Some(ThreadCompose { placeholder: None, hint: None }),
            actions: vec![],
            feed: vec![],
            notes: vec![],
            events_pending: 0,
        };
        let action = ThreadAction { id: "go".into(), label: "Go".into(), done: false, host: None, sends_event: true };
        let note = ThreadNote { id: 1, level: "info", msg: "m".into(), link: None, at: 1 };
        let row = ForwardRow {
            id: 1,
            dir: "/cfg".into(),
            local: "127.0.0.1:3000".into(),
            target: "web:3000".into(),
            process: None,
            state: "active".into(),
            conns: 0,
            configured: false,
            open: false,
            machine: Some("box".into()),
        };
        let added = Added { id: 1, local: "127.0.0.1:3000".into(), target: "web:3000".into() };
        let removed = ForwardRemoved { ok: true, local: "127.0.0.1:3000".into(), configured: false };
        let hello = HelloParams { version: "0.6.0".into(), build: 1, client: "api:x".into(), force: false };
        let hello_result = HelloResult { version: "0.6.0".into(), build: 1, protocol: 1, handoff: true };
        let error = ErrorBody { code: "failed".into(), message: "m".into(), data: Some(json!({"exit": 1})) };

        let root = RootCandidate {
            root: "/cfg".into(),
            sandboxes: vec![SandboxEntry::named("web".into())],
            error: None,
            fleet: false,
            copy: Some("cfg".into()),
            home: true,
        };

        let cases: [(&str, Value); 13] = [
            ("ThreadSummary", v(&summary())),
            ("ThreadDetail", v(&detail)),
            ("ThreadCompose", v(&ThreadCompose { placeholder: None, hint: None })),
            ("ThreadAction", v(&action)),
            ("ThreadNote", v(&note)),
            ("ForwardRow", v(&row)),
            ("ForwardAdded", v(&added)),
            ("ForwardRemoved", v(&removed)),
            ("HelloParams", v(&hello)),
            ("HelloResult", v(&hello_result)),
            ("ApiErrorBody", v(&error)),
            ("OkResult", ok().unwrap()),
            ("RootCandidate", v(&root)),
        ];
        for (iface, value) in &cases {
            assert_matches(iface, value);
        }
        assert_matches("MessageField", &v(&MessageField { label: "Head".into(), value: "36b1".into() }));
        let blocks = vec![MessageBlock::Markdown { text: "t".into() }];
        let variants: [(&str, Value); 6] = [
            ("FeedMessage", v(&FeedItemView::Message { seq: 1, at: 1, id: "m".into(), blocks, edited: false, withdrawn: false })),
            ("FeedReply", v(&FeedItemView::Reply { seq: 1, at: 1, text: "t".into() })),
            ("FeedAction", v(&FeedItemView::Action { seq: 1, at: 1, action: "go".into(), label: "Go".into() })),
            ("FeedMarker", v(&FeedItemView::Marker { seq: 1, at: 1, marker: "done", from: None, to: None })),
            ("MarkdownBlock", v(&MessageBlock::Markdown { text: "t".into() })),
            ("FieldsBlock", v(&MessageBlock::Fields { items: vec![MessageField { label: "l".into(), value: "v".into() }] })),
        ];
        for (iface, value) in &variants {
            assert_variant(iface, value);
        }
        let mixed = form::tests::mixed();
        let open = FormRecord::open("f");
        let submitted = FormRecord {
            state: form::FormState::Submitted { at: 1, answers: Default::default(), client: "tui".into() },
            ..open.clone()
        };
        let example = form::tests::example();
        let questions: Vec<Value> = example.questions.iter().chain(&mixed.questions).map(|q| v(&FormQuestion::of(q))).collect();
        let forms: Vec<(&str, Value)> = [
            ("FormBlock", v(&MessageBlock::of(&Block::Form(mixed.clone()), Some(&open)))),
            ("FormBlock", v(&MessageBlock::of(&Block::Form(mixed.clone()), Some(&submitted)))),
            ("FeedSubmission", v(&FeedItemView::Submission { seq: 1, at: 1, message: "m".into(), form: "f".into(), answers: json!({}) })),
        ]
        .into_iter()
        .chain(questions.into_iter().map(|q| {
            let iface = match q["type"].as_str() {
                Some("choice") => "ChoiceQuestion",
                Some("text") => "TextQuestion",
                _ => "ConfirmQuestion",
            };
            (iface, q)
        }))
        .collect();
        for (iface, value) in &forms {
            assert_variant(iface, value);
        }
        assert_matches("ChoiceOption", &v(&OptionView { id: "a".into(), label: "A".into(), description: None }));
        assert_eq!(union_members("FeedItem"), ["FeedMessage", "FeedReply", "FeedAction", "FeedSubmission", "FeedMarker"]);
        assert_eq!(union_members("MessageBlock"), ["MarkdownBlock", "FieldsBlock", "FormBlock"]);
        assert_eq!(union_members("FormQuestion"), ["ChoiceQuestion", "TextQuestion", "ConfirmQuestion"]);
        assert_eq!(crate::serve::dts::prop_type("FormBlock", "state").as_deref(), Some("'open' | 'submitted' | 'withdrawn'"));
        assert_eq!(union_members("FormAnswer"), ["string", "string[]", "boolean"]);
        assert_eq!(
            crate::serve::dts::prop_type("FeedMarker", "marker").as_deref(),
            Some("'done' | 'reopen' | 'state' | 'status' | 'gone' | 'expired'")
        );
        let mut inbox = Inbox::default();
        let ask = crate::inbox::GuardAsk { key: "G-1".into(), title: "t".into(), body: "b".into() };
        inbox.guard_put("o-id", "o", 1, ask);
        let guard = v(&ThreadDetail::of(&inbox.threads[0]));
        assert_matches("ThreadDetail", &guard);
        assert_matches("ThreadAction", &guard["actions"][0]);
        let union = |iface: &str, prop: &str| crate::serve::dts::prop_type(iface, prop).unwrap_or_default();
        assert!(union("ThreadSummary", "kind").contains(&format!("'{}'", guard["kind"].as_str().unwrap())));
        assert!(union("ThreadAction", "host").contains(&format!("'{}'", guard["actions"][0]["host"].as_str().unwrap())));

        let put = crate::inbox::AskPut {
            key: "R-1".into(),
            owner: "o-id".into(),
            owner_name: "o".into(),
            title: "t".into(),
            message: vec![],
            ask: crate::inbox::HostAsk::Access { answers: crate::inbox::AccessAnswers::Presence },
        };
        let mut inbox = Inbox::default();
        inbox.ask_sync(crate::inbox::ask::Source::Access, 1, &[put], &|_| crate::inbox::AskEnd::Expired);
        let asked = v(&ThreadDetail::of(&inbox.threads[0]));
        assert_matches("ThreadDetail", &asked);
        assert_matches("ThreadAction", &asked["actions"][0]);
        assert!(union("ThreadSummary", "kind").contains(&format!("'{}'", asked["kind"].as_str().unwrap())));
        assert!(union("ThreadAction", "host").contains(&format!("'{}'", asked["actions"][0]["host"].as_str().unwrap())));
        assert_eq!(union_members("HostAsk"), ["AccessAsk", "PairingAsk", "ClaimAsk"]);
        assert_variant("AccessAsk", &asked["ask"]);
        assert_eq!(union("AccessAsk", "answers"), "'scope' | 'presence' | 'login'");
        assert_eq!(union("ThreadSummary", "ask"), "HostAsk | null");
        inbox.ask_sync(crate::inbox::ask::Source::Access, 2, &[], &|_| crate::inbox::AskEnd::Expired);
        let expired = v(&ThreadDetail::of(&inbox.threads[0]));
        let marker = expired["feed"].as_array().unwrap().last().unwrap()["marker"].as_str().unwrap().to_string();
        assert_eq!(marker, "expired");
        assert!(union("FeedMarker", "marker").contains(&format!("'{marker}'")));

        let put = crate::inbox::AskPut {
            key: "P-1".into(),
            owner: crate::inbox::HOST_OWNER.into(),
            owner_name: "devsandbox".into(),
            title: "t".into(),
            message: vec![],
            ask: crate::inbox::HostAsk::Pairing,
        };
        let mut inbox = Inbox::default();
        inbox.ask_sync(crate::inbox::ask::Source::Pairing, 1, &[put], &|_| crate::inbox::AskEnd::Expired);
        let paired = v(&ThreadDetail::of(&inbox.threads[0]));
        assert_matches("ThreadDetail", &paired);
        assert_variant("PairingAsk", &paired["ask"]);
        assert!(union("ThreadAction", "host").contains(&format!("'{}'", paired["actions"][0]["host"].as_str().unwrap())));

        let version = "0123456789abcdef".repeat(4);
        let put = crate::inbox::AskPut {
            key: format!("s:{version}"),
            owner: crate::inbox::HOST_OWNER.into(),
            owner_name: "devsandbox".into(),
            title: "t".into(),
            message: vec![],
            ask: crate::inbox::HostAsk::Claim { credential: "s".into(), version },
        };
        let mut inbox = Inbox::default();
        inbox.ask_sync(crate::inbox::ask::Source::Claim, 1, &[put], &|_| crate::inbox::AskEnd::Expired);
        let claimed = v(&ThreadDetail::of(&inbox.threads[0]));
        assert_matches("ThreadDetail", &claimed);
        assert_variant("ClaimAsk", &claimed["ask"]);
        assert!(union("ThreadAction", "host").contains(&format!("'{}'", claimed["actions"][0]["host"].as_str().unwrap())));
        assert_eq!(union_members("ClaimAnswer"), ["'approve'", "'drop'"]);
    }
}
