# Fleet

Machines as one pool of capacity (what's still planned:
[fleet](../../plans/active/fleet.md)). What exists is the link primitive
the fleet's links are built on and the [peer links](#peer-links) built on
it, which carry every machine; what goes over a machine's link
([over a link](#over-a-link)); [control-plane mode](#control-plane-mode); every daemon's
[capacity report](#capacity), carried by its snapshots, and
[placement](#placement), which scores it and which the control plane's `run` verb
follows; the link's [`TRANSFER`](#transfer) streams, both ways, with
[moving code](#moving-code) on them (a config root and its repos onto
the machine a `run` is placed on); [versions](#versions): every member but the authority
follows the build the authority pins in the membership log, a published one
downloaded, a dev one received over `TRANSFER` from a peer that has it;
and the [member side](#member-side): `member.toml`, `member.*` with
`devsandbox machine trust|roots|allow|key`, the trust table and the worker
policy that every remote caller goes through; and [member
identity](#member-identity): each member's key (never reachable from a
container), the [membership log](#membership-log) only the fleet's
authority signs, the [key proof](#key-proof) every peer link starts
with, and the [approvals and pushes](#approvals-and-pushes) that carry
membership changes; and routing: the [link graph](#link-graph) of the
members' signed link reports, the [routed streams](#routed-streams)
that reach a member with no link here through others, each proving its
origin to its destination and sealed end to end between them
([routed streams](decisions.md#routed-streams)),
and the [exposure](#exposure) the graph shows.

**How a machine joins**: on a laptop
L, `devsandbox machine add <control-plane>` registers the control plane K in L's
`machines.toml`; L's daemon then dials K (`ssh <control-plane> devsandbox
fleet-link --peer <L's member name>`, `fleet::dialer`) and holds that
link. K's `fleet-link --peer` announces L to K's daemon as an inbound
neighbor (`links.inbound`), so L is a machine on K, of kind `inbound`:
its rows, quick calls, verbs, terminals, forwards and placement reach
it over the link L holds. L's agent reaches K's instances while L
grants K agent (`member.toml`'s `[[agent]]`, [AGENT](#agent)), and K's
reaches L's only while K grants L agent.

The add is also the join (`machines::join::plan`, run by `machines.add`
over this host's `member.toml` and the target's `member.get` and
`machines.list` on the add-time probe;
[machines.md](machines.md#devsandbox-machine-addlssetupgradeunlinkrmcontrol-planependingapprovedenykeytrustrootsallow)).
`machine add X` run on H, with "control plane K" a member's control plane by name (its own
name when it's `self`):

| H | X | result |
|---|---|---|
| control plane K | in no fleet | X joins K's fleet: X's `control_plane` = K |
| in no fleet | control plane K | H joins K's fleet: H's `control_plane` = K |
| in no fleet | in no fleet | a fleet of two: X's `control_plane` = H's name, H's `control_plane` = `self`; with `--control-plane`, X's `control_plane` = `self`, H's `control_plane` = X's name |
| control plane K | control plane K | an extra link in the same fleet: the membership logs exchanged |
| control plane K | control plane L | refused (`denied`), naming both |

`machine add --control-plane` (`machines.add`'s mandatory `control_plane`) only picks the
control plane of a new fleet: with either end in a fleet it is refused (`denied`)
unless X already is the control plane (its `control_plane` is `self`), when the table goes
on as without it; moving the role to another member isn't a join's. So
a laptop holding the configs makes an always-on server the control plane without
the server ever dialing the laptop.

The link is H → X in every row. X is registered under its member name;
`--name` renames X (its `member.set {name}`) only while X joins (or
becomes the control plane under `--control-plane`), and must be X's name when X is in a fleet
already. A joiner whose name the fleet has is refused: X's against H's
name, H's machines and H's control plane; H's against X's name and X's
`machines.list`. X's name is never H's.

No `control_plane` is written from the table: each end's comes from the
[membership log](#membership-log) it adopts (`membership.adopt`, which
writes `control_plane` and pins the name the log knows it by). Who signs what
(`machines::join::logs`, pure, over both ends' `membership.get` and
keys; every check on both logs before anything is written, as the
rest of the add):

- **A new fleet**: H's key signs `genesis` (H the authority, [fleet
  authority](decisions.md#fleet-authority);
  the control plane H, or X under `--control-plane`) then X's `add`; both ends adopt it.
- **X joins H's fleet**: H the authority signs X's `add`; H another
  member of the log signs an introduction of X (X is capped
  until the authority adds it); H only introduced itself (capped) is
  refused (`denied`). Both ends adopt the result.
- **H joins X's fleet**: X lets H in over the add-time probe
  (`membership.sign {name, key}` there: an `add` when X is the
  authority, else an introduction, refused when X is capped), and H
  adopts X's answer. An introduction X signed goes out to X's links at
  once (`changes::push_introduction`), so the authority holds it before
  it approves; once H's writes are done, H asks X over the same probe to
  propose it (`membership.propose {name}`, [Approvals and
  pushes](#approvals-and-pushes)), the answer's `proposed` saying the id
  or why not, never failing the add.
- **An extra link**: each end adopts the other's log (the end behind
  takes the later entries); another fleet's log or a fork is refused,
  and so is an end the merged log doesn't list (member or introduced).
- A host in a fleet with no log (a fleet made before member keys) is
  refused (`failed`), saying to make the fleet again.

X's key is the one the user confirmed: `machine add` shows the
fingerprint `machines.probe` answers and asks (`--yes` off a TTY), and
`machines.add {key}` refuses (`denied`, naming both fingerprints) when
X's `member.get` says another
([machines.md](machines.md#devsandbox-machine-addlssetupgradeunlinkrmcontrol-planependingapprovedenykeytrustrootsallow)).
ssh's first-use trust of the target is the root of this check.

**How a machine leaves** (`machines::leave`): `machine unlink <m>` (`machines.unlink`) only
drops this host's registry entry for `m`, which stays a member. `machine
rm <m>` (`machines.rm`) takes `m` out of the fleet, revoke first
(`leave::plan` decides from this host's name, `control_plane`, machines, the log's
authority and whether `m` is in the log):

- **On the authority**: it signs `revoke {m, key}` with its own key
  (`changes::revoke`; refused for the control plane, whose role moves first with
  `machine control-plane`, and
  for the authority itself; a name the log already revokes signs nothing
  again, so a retry only re-runs the rest), stores it through the adopt
  path and pushes its log to every machine it holds (`fleet.sync`,
  [Approvals and pushes](#approvals-and-pushes)); then the removal: run
  here when this host is the control plane, else asked of the control plane with `fleet.rm
  {name: m}` over any path to it, which the push let in. The answer (`changes::Signed`) says
  whom the push reached and what the removal did; a control plane not reached is
  `error`, the revoke stands.
- **On another member**: it proposes `revoke m` to the authority
  (`fleet.propose`, `changes::propose`) over any path to it (its direct
  link while up, else a route), and answers the proposal's id there
  (`approve there with devsandbox machine approve <id>`). With no path to
  the authority it fails naming it and why.
- **The removal**, on the control plane, `m` in its log or one of its machines: it
  sends each machine it tells its log first (`fleet.sync`, best effort,
  so the revoke the next call follows is there even before a push
  reached it), then `fleet.leave {}` to `m`, and on `m` that clears `control_plane`, removes its
  `membership.json` and drops all of `m`'s own registry entries; then
  `fleet.forget {name: m}` to every other machine it links to and every
  routed member (`leave::forget_targets`), each of which drops its entry for `m`
  or, if `m` is an inbound neighbor there, ends `m`'s link; then it
  unlinks `m` here (its entry dropped, or its inbound link ended). Each
  of these calls goes over any path (`leave::call`,
  `service::Handle::call_member`: the member's own link while it's
  connected, else a routed stream over the link graph; with neither, why
  names both). Nothing is refused for a member that can't be reached: the answer
  (`leave::Removed`) says whether `m` was `told`, `unreachable` (with
  why) or `leaving` (it asked itself), which members `forgot` it, and
  which were `missed` (with why).
- **`m` is this host's own member name** (leaving): on a member, it
  proposes its own revoke to the authority when that's another host
  (best effort, `leave::Left::proposed`), sends `fleet.rm {name:
  <itself>}` to the control plane (best effort: an unreachable control plane is a note in the
  answer, `leave::Left::error`), then clears its own `control_plane`, removes its
  `membership.json` and drops all its registry entries. The control plane drops
  its entry for it; the other members forget it only once the authority
  approves the revoke. On the control plane with any machine it's refused (`the control plane
  can't leave while it has members: machine rm each first`); alone, it
  just clears `control_plane`.

The link a call came on may be one the call ends: `m` answering
`fleet.leave` (its `control_plane` change ends every link), the control plane answering a
leaving member's own `fleet.rm` (its unlink ends that member's link).
The files are written before the answer; the links follow
(`leave::After`, `leave::apply`) only once the answer is out
(`daemon::ConnState::after`, after `AFTER_ANSWER`). An inbound link ends
as a control-plane change ends it: `links.cycle` on the neighbor's held
`links.inbound` connection, here with `{why}` (`Shared::end_inbound`;
`fleet-link` prints it). Who may send `fleet.*` is decided by the key
the sender's link proved, never by the name it announced, and the
removals follow a valid revoke ([the trust table](#the-trust-table)).
A `fleet.sync` that revokes the receiving
host's own key is taken (`membership_api::sync_into`), so its
`fleet.leave` has the revoke to follow; its links then no longer prove.

Code: `src/serve/fleet/mod.rs` (`LINK`), `src/serve/fleet/link.rs`
(`Spec`, `cap_of`, `Handler`, `Serves`, `Endpoint`, `Socket`,
`opener_with`, `answerer_with`, `run`, `Out`, `Outlet`, `Outlet::is_up`,
`Outlet::hang_up`, `End`, `splice`, `write_sentinel`, `match_sentinel`),
`src/serve/fleet/transport.rs` (`Transport`),
`src/serve/fleet/transfer.rs` (`Header`, `Received`,
`send`, `receive`, `Receivers`, `parse_header`, `check_header`,
`receive_then`, `check_size`, `encode_reply`, `parse_reply`, `digest`),
`src/serve/fleet/code/mod.rs` (`Transfer`, `LinkTransfer`, `Haves`,
`offer`, `Offer`, `send`, `prepare`, `Prepared`, `Unprepared`, `layout`,
`pack_root`, `receivers`, `haves_call`, `haves_of`, `cache_path`,
`RepoOffer`, `send_repo`), `src/serve/fleet/code/tar.rs`
(`Writer`, `read`, `extract`, `check_path`, `check_link`),
`src/serve/fleet/code/repo.rs` (`probe`, `has_branch`, `TempRef`,
`unbundle`, `set_refs`, `land_from`, `check_branch`); peer links:
`src/commands/fleet_link.rs` (`fleet_link_peer`, `run_peer`,
`PeerOptions`, `Announce`, `REANNOUNCE`, `attach_stream`),
`src/serve/fleet/dialer.rs` (`Dialer`, `Dialer::hold`, `link_args`,
`member_name`, `dial`, `Open`), `src/serve/endpoint.rs` (`fleet_socket`,
`link_agent_socket`, `accept_any`), `src/serve/fleet/link.rs`
(`connect`),
`src/serve/machines/inbound.rs` (`Neighbors`, `Neighbor`, `Guard`,
`taken`), `src/serve/daemon.rs` (`machine_dialer`, `links_inbound`),
`src/serve/fleet/lent.rs` (`with_fleet_root`); over a
link: `src/serve/fleet/pty_client.rs` (`Request`, `header`, `End`,
`exit_of`, `Terminal`, `attach`, `dial`), `src/serve/machines/cli.rs`
(`dials`, `reconnect_loop`, `session_exec`, `pipe_mode`); control-plane mode:
`src/serve/fleet/member.rs` (`ControlPlane`, `Member::control_plane`), `src/serve/daemon.rs`
(`Shared::control_plane`, `Shared::is_control_plane`, `Shared::set_control_plane`),
`src/serve/machines/join.rs` (`plan`, `Plan`, `Fleet`, `Joined`,
`logs`, `Logs`, `Side`), `src/serve/machines/api.rs` (`add`, `probe`,
`Probed`),
`src/serve/machines/leave.rs` (`plan`, `Plan`, `Here`, `Authority`,
`rm`, `remove`, `fleet_call`, `After`, `apply`, `Removed`, `Left`,
`RmAnswer`), `src/serve/machines/changes.rs` (`revoke`, `propose`,
`push`, `call`, `fleet_call`, `rotate`, `can_rotate`, `plan_rotate`,
`Signed`, `Proposed`, `Approved`, `Rotation`),
`src/serve/fleet/proposals.rs` (`Change`, `check`, `Proposal`,
`Proposals`, `Proposals::queue`, `update`),
`src/serve/fleet/membership_api.rs` (`sync`, `sync_into`),
`src/serve/daemon.rs` (`fleet_call`, `Shared::end_inbound`,
`Shared::key_rotated`),
`src/serve/fleet/lent.rs` (`admit_fleet`),
`src/serve/machines/service.rs` (`ControlPlane`, `save_loop`, `log_failure`,
`Handle::cycle`), `src/commands/fleet_link.rs` (`LINKS_CYCLE`,
`AnnounceEnd`),
`src/serve/machines/saved.rs` (`Saved`, `of`, `machines`, `load`,
`save`, `save_wait`), `src/serve/snapshots.rs` (`Machine::set_link`,
`Remotes::restore`); channels: `src/devsbd/proto.rs` (`channel::API`,
`channel::PTY`, `channel::TUNNEL`, `channel::AGENT`, `channel::ROUTE`, `channel::CRED` and their `caps`,
`channel::flows`); capacity: `src/serve/capacity.rs` (`Capacity`,
`Caps`, `GpuReport`, `Own`, `HostFacts`, `EngineCache`, `HostCapacity`,
`Capacity::with_own`, `parse_meminfo`, `parse_size`, `over_caps`,
`over_note`, `summary`), `src/runtime/identity.rs` (`EngineInfo`,
`docker_engine_info`, `podman_engine_info`), `Backend::engine_info`,
`src/serve/host.rs` (`poll`, `running_instances`),
`src/serve/snapshots.rs` (`Snapshots::set_capacity`,
`Machine::capacity`, `SnapshotMachine::capacity`); placement:
`src/serve/fleet/place.rs` (`place`, `score`, `Spec`, `Candidate`,
`MachineRef`, `Placement`, `NoPlace`, `has_image`, `reachable`),
`src/serve/fleet/placed.rs` (`worth_placing`, `workers`,
`reachable_workers`, `fleet_root`, `CAPACITY_WAIT`, `with_fresh`,
`spec`, `candidates`, `Ask`, `decide`, `Placed`, `start_point`, `lines`,
`forwarded`, `Forward`, `tag_answer`, `Tagged`), `src/serve/fleet/placements.rs`
(`Entry`, `fresh_id`, `record`, `settle`, `check_placed_run`), `src/serve/daemon.rs`
(`placed_run`, `record_placement`, `settle_placement`, `fresh_capacities`, `fleet_root_on`, `remote_verb`,
`Shared::capacity`, `Shared::own`, `Options::local_capacity`), `src/serve/verbs.rs` (`RunParams::place`,
`RunParams::placement`), `src/commands/run/profile.rs` (`choose_at`), `src/commands/run/remotes.rs` (`record_at`),
`src/serve/verbs_client.rs` (`run_target`, `Streaming`),
`src/serve/machines/cli.rs` (`plan`); versions:
`src/serve/fleet/update.rs` (`HELLO`, `hello_of`, `hello_for`, `is_control_plane`,
`control_plane_of`, `same_fleet`, `platform_of`, `Build`, `decide`, `Decision`, `pushes`, `Source`, `push`,
`install_received`, `lock_update`, `under_lock`, `scratch_dir`, `release_target`, `asset_name`,
`release_url`, `SUMS`, `SUMS_SIG`, `RELEASE_KEY`,
`verify_sums`, `sum_of`, `fetch_verified`, `curl_argv`, `update`,
`Steps`, `Release`), `release-signing.pub`, `src/serve/fleet/follow.rs`
(`Follow`, `Incoming`, `PUSH_WAIT`, `EndLink`, `shutting`),
`src/commands/fleet_link.rs` (`Authority`, `pinned`, `push_build`, `own_binary`),
`src/serve/daemon.rs` (`follow_pin`, `Options::update_steps`),
`src/main.rs` (`Command::FleetHello`), `build.rs` (`stamp_build`),
`src/serve/machines/install.rs` (`install_local`, `version_of`),
`src/serve/proto.rs` (`HelloParams::force`), `src/serve/client.rs`
(`hello_with`), `src/serve/endpoint.rs` (`peer_is_own_user`),
`src/serve/daemon.rs` (`hello`); the member side:
`src/serve/fleet/member.rs` (`Member`, `SoftCaps`, `load`, `check`,
`update`, `default_name`, `check_member_name`, `merge`, `call`, `MemberInfo`,
`key_path`, `set_fleet`), `src/serve/fleet/membership_api.rs` (`call`,
`MembershipInfo`, `Summary`, `adopt`, `adopt_into`, `sign`, `sign_into`,
`can_sign`, `Signs`, `lists`, `Own`, `settle`), `src/serve/fleet/identity.rs` (`PublicKey`, `Signature`,
`Signer`, `SigningKey`, `KeyStore`, `FileKeyStore`, `Statement`,
`STATEMENT_DOMAIN`, `Seen`, `Accepted`, `Refusal`),
`src/serve/fleet/membership.rs` (`Op`, `Entry`, `Head`, `Membership`,
`apply`, `Log`, `Compare`, `compare`, `Introduction`,
`check_introduction`, `countersign_rotate`, `control_plane_for`, `Stored`, `Wire`,
`path`, `load`, `update`), `src/serve/fleet/proof.rs` (`prove`,
`Identity`, `Auth`, `Proven`, `DOMAIN`, `control_plane_moved`, `resolve`); routing:
`src/serve/fleet/graph.rs` (`Report`, `LinkReport`, `Graph`,
`Graph::apply`, `Graph::paths`, `MAX_HOPS`, `exposure`,
`exposed_workers`, `exposed_note`), `src/serve/fleet/reports.rs`
(`Tracker`, `Publisher`, `Published`, `Flood`, `report_call`,
`graph_call`), `src/serve/fleet/route.rs` (`Header`, `serve`,
`relay_header`, `came_from`, `open`, `connect`, `OPENING`),
`src/serve/fleet/routes.rs` (`Routes`, `wanted`, `first_open`, `reach`,
`ATTEMPT`), `src/serve/daemon.rs` (`Shared::serve_route`,
`Shared::route_next`, `Shared::serve_routed`, `Shared::open_routed`,
`Shared::routed_reach`); `src/key_guard.rs`
(`Guard`, `check_argv`, `check_mount`, `Exposure`),
`src/serve/locked_file.rs` (`update`, `lock_at`, `write_atomic_mode`),
`src/commands/machine.rs` (`trust`, `roots`, `key`,
`rotate_key`, `confirm_key`, `pending`, `approve`, `deny`), `src/serve/fleet/lent.rs` (`Peer`,
`Channel`, `attach_params`, `peer_fleet_root`, `Files`, `Reach`,
`own_roots`, `decide`, `admit`, `confine_path`, `lent_instances`,
`filter_answer`, `filter_snapshot`, `cut_containers`),
`src/serve/daemon.rs` (`Options::member`, `Options::peer_env`,
`Options::host_agent`, `member_path`, `Table`, `Shared::reach_files`,
`Shared::open_lent`, `Shared::serve_channel`, `link_attach`, `Handoff`,
`agent_for`), `src/serve/fleet/grants.rs` (`granted`, `granted_names`,
`grant`, `withdraw`), `src/serve/fleet/agent.rs` (`SERVING`, `NOT_SERVING`,
`Status`, `status_of`, `Action`, `decide`, `Opener`, `ToMember`, `serve`,
`PROBE`, `answer`), `src/serve/fleet/cred.rs` (`Request`, `Answer`,
`Op`, `Handlers`, `dispatch`, `read_line`, `serve`, `refuse`, `refused`, `open`,
`request`, `LINE_LIMIT`, `DRAIN_LIMIT`), `src/serve/fleet/wiring.rs`
(`WireRequest`, `WireClaim`, `Template`, `WireAnswer`, `ClaimAnswer`,
`Filled`, `Refusal`, `authorize`, `matched`, `answer`, `serve`, `ask`, `ANSWER_WAIT`, `MINTED_KINDS`),
`src/serve/fleet/cred_call.rs` (`CallFields`, `OpenFields`, `OpenAnswer`,
`authorize`, `claim_upstream`, `record`, `Placed`, `call`, `serve_call`,
`open`, `serve_open`, `relay`, `open_on_placer`), `src/serve/fleet/agent_routes.rs` (`wanted`,
`AgentRoutes`, `Io`), `Options::agent_probe` and
`Shared::agent_routed_members` in `src/serve/daemon.rs`,
`src/serve/fleet/pty.rs` (`METHOD`, `code`, `Header`, `parse_header`,
`gate`, `attach_params`, `serve`), `src/serve/fleet/tunnel.rs`
(`read_request`, `scoped`, `confine`, `check_service`, `serve`),
`src/commands/tunnel.rs` (`Request`, `resolve`, `Header::of`, `Via`,
`remote_opener`), `src/commands/port.rs` (`resolver_in`, `LoadState`,
`uses_service`), `src/devsbd/bridge.rs` (`Transport`, `attach`),
`src/commands/exec.rs` (`ExecContext`, `exec_context`),
`src/serve/helper.rs` (`HelperClient::call_with_input`, `Input`),
`src/serve/api.rs` (`sessions_list`, `sessions_rm`,
`session_container`, `helper_rpc`, `SessionsList`),
`src/worker_policy.rs` (`Trust`, `Allow`, `Policy`, `fleet_root_of`,
`load_member`, `enforce`, `enforce_argv`, `Refusal`).

## Link

A link is one byte pipe between two hosts (a [transport](#transport)'s
connection: an ssh's stdin/stdout in production) carrying the helper's [frame protocol](../helper/protocol.md),
with the roles of a container's link moved onto the two hosts. A connection
to a socket on one host becomes a stream on the mux, answered on the other
host by a connection made there. A `Spec` says what a link is: its
sentinel line (`\n<sentinel> <version>\n`), the channel it stands for
(the opener requires the peer to serve it), and the `Hello` hash (on the
fleet link the build, which a member [follows](#versions)).

**Channels, from either end.** Both ends are a `link::Endpoint`: OUT,
the socket it binds (`Endpoint::socket`, optional) and an `Outlet` its own
code opens streams through; IN, a table of the channels it serves
(`link::Serves`: channel → `Handler`, a callback handing back the local
end of a stream the peer opens, `None` to refuse it). Its `Hello`
advertises the table's caps (`link::cap_of`: `SSH_AGENT`, `API`,
`TRANSFER`, `PTY`, `TUNNEL`, `AGENT`, `ROUTE`, `ENDPOINT`, `CRED`). An `Open` on a channel missing
from the table is refused with `Close` and the link stays up. Either end
opens streams on a channel the other advertised, and only those. The
socket is bound at a temp name next to its path (0600) and renamed over
the path, before the end's `Hello`, so the newest end binding a path
wins (`link::Socket`, `link::Existing::Replace`); the temp name is short
enough to fit a socket address, and a path too long for one, temp name
included, is refused naming the path. Each accepted connection (`link::accept`) names
its channel in its first byte (`link::connect`), read on a thread of its
own so a silent client holds up only itself (`link::read_channel`,
`CHANNEL_WAIT`), and becomes one `Open { channel }` stream on it, or is
dropped unopened when it names nothing in time or a channel the peer
didn't advertise. The end unlinks the socket when the link ends, only
while it is still its own (same device and inode), never a newer end's:
the opener when its reader ends, its writer fails or the keepalive hears
nothing for `mux::KEEPALIVE_TIMEOUT`, the answerer when its reader ends
(`on_dead` ends it after that same silence), so a partitioned link can't
leave a socket that accepts and hangs. The
outlet is set to the link from the `Hello`s until it ends:
`Outlet::open(channel)` opens a stream (flowing channels only), an error
when no link is up or the peer didn't advertise the channel;
`Outlet::hang_up` ends the live link from that end's own code, as if the
peer's stream had ended. Handlers run
on the mux's read thread, so they return at once: a local connect, or a
socket pair whose other end a thread of its own takes
(`transfer::Receivers::accept`).

Past the `Hello`s both roles run one body (`link::run`): the outlet set,
the keepalive (`mux::KEEPALIVE_INTERVAL` / `KEEPALIVE_TIMEOUT`), the
accept loop on a thread of its own, the peer's frames served, and the
first ending (the stream closed, a write failed, the keepalive heard
nothing, a listener failed) stopping the accepts and closing every
stream. The roles differ in the handshake, the stream id space
(`link::Out`) and how an ending ends them:

- **The opener** (`link::opener_with`, the end ssh runs: a
  [peer link](#peer-links)'s dialed end) binds its socket, writes the
  sentinel, exchanges `Hello`s and requires the peer to advertise the
  spec's channel. With an `Endpoint::auth` it then runs the
  [key proof](#key-proof) (`proof::prove`); a failed one ends the opener
  with why. Its `on_ready` callback runs next, with a `link::Ready`: the
  peer's `Hello` (what it derefs to; its `hash` is the far end's spec
  `hello`) and the peer's proven identity (`Ready::proven`); an error
  there ends the opener with it. It opens ids below 2^31 (`Mux::attach`: a socket's
  connection attached as it is, flow-controlled on a flowing channel,
  `channel::flows`, legacy otherwise; an outlet's a socket pair). The
  peer's `Open`s carry high-bit ids, admitted through `Mux::on_host_open`
  and answered from its table. Its reader runs on a thread of its own, so
  any ending ends it: `Ok` when the reader ends or the writer fails, an
  error when the keepalive hears nothing or a listener fails.
- **The answerer** (`link::answerer_with`, the end that dials: a
  [peer link](#peer-links)'s dialer) skips what the login
  shell printed up to the sentinel (`ssh::skip_lines`, at most
  `SENTINEL_LIMIT` bytes; another sentinel version is a handshake failure
  saying which side to update), binds its socket, exchanges `Hello`s,
  runs the [key proof](#key-proof) when its `Endpoint` has an `auth`,
  and answers each low-bit `Open` from its table. Its `on_ready` gets the
  opener's `Hello` and proven identity (`link::Ready`); a failed proof or
  its `Err` ends the link before anything is served. It
  opens high-bit ids (`Mux::open_host`: flowing channels only, which every
  link channel is; a socket's connection spliced to the stream,
  `link::splice`). Its reader runs on the caller's thread until the
  stream ends; a failed listener ends only the accepts. It returns an
  `End`: the handshake failed (with the first line of noise, or a socket
  not bound), the key proof failed or `on_ready` refused (`Refused`,
  with why), the keepalive ran
  `on_dead` (which must end the reader, e.g. kill the ssh), or the stream
  closed.

One spec exists:

| spec | sentinel | channel | cap | opener / answerer |
|---|---|---|---|---|
| `fleet::LINK` | `devsandbox-fleet 2` | `API` (flowing) | `caps::API` | `commands::fleet_link::run_peer` (a [peer link](#peer-links)'s dialed end) / `fleet::dialer::Dialer::hold` (the dialer); each end's `hello` `update::hello_of` |

Each end binds one socket, `fleet-<peer>.sock` (`endpoint::fleet_socket`):
a connection's first byte names its channel (`link::connect` writes it;
the end reads it off its accept loop, `link::read_channel`, within
`CHANNEL_WAIT`, 10 s, and drops a connection that names none or one the
peer doesn't serve), the rest is that channel's stream. Each end
serves `API`, `TRANSFER`, `PTY` ([PTY](#pty)), `TUNNEL`
([TUNNEL](#tunnel)) and `AGENT` ([AGENT](#agent), answered by its
host's agent grant) with its daemon. Each `API` connection to
an end's socket is one connection to the far host's daemon, so a
`client::Conn` on one host says its hello to, and calls, the daemon on
the other.

**No sentinel inside a stream.** An `API` stream is the daemon from its
first byte: a mux stream has no login shell in it to skip, so `machines::link::handshake` says its hello at once
(`Over::Link`). Only the link itself, and `machine add`'s probe over ssh
(`api --stdio --sentinel`, [machines.md](machines.md#link-handshake)),
start with a sentinel line.

## Transport

What carries a link's bytes is one seam, `fleet::transport::Transport`:
`Transport::dial(target, program, args)` reaches `<program> <args>` on
`target` (`[user@]host`, an ssh-config alias or `ssh://[user@]host[:port]`)
and hands back a `machines::ssh::Duplex`, one byte pipe to that
command's stdio. ssh is its only implementation (`Transport::ssh`: `ssh
-T -o BatchMode=yes [-p N] -- <host> <program> <args>` through the
target's login shell, built by `ssh::target_argv`, the builder every
machine argv uses, and spawned by `ssh::spawn`; `BatchMode`: the daemon
has no TTY to prompt on). Swapping ssh, or spreading a link over several
connections for bandwidth, changes that module and nothing that dials.
Callers name the target, the program (a machine entry's `command`) and
the devsandbox args only (`dialer::link_args`); the daemon's is
`Transport::ssh` in production, `Options::link_transport` in tests,
which build a `Transport::new` whose far end runs in-process and see
both.

**A transport's pipe is secure.** The fleet adds no encryption to a
link: a direct link's streams travel as the transport carries them, so
every `Transport` owes the link three things. Confidentiality and
integrity, so nothing on the network reads or changes the bytes. And
an authenticated far end, so that no middleman can sit in the pipe: the
[key proof](#key-proof) signs both ends' nonces, `Hello`s and names but
isn't bound to the pipe, so on a pipe that only encrypted, a middleman
could pass both proofs through and then read or alter the link.
`Transport::ssh` gives all three (ssh's encryption, and the host key
`BatchMode` checks against `known_hosts`). A transport that doesn't
brings its own handshake over the pipe. A link's two ends see its
streams in the clear, so a relay, an end of both links it joins, sees
the [routed streams](#routed-streams) it carries.

## Peer links

`machine add K` run on L makes a link L → K ([links over plain
ssh](decisions.md#links-over-plain-ssh)): L dials `devsandbox fleet-link --peer L` on K through the
[transport](#transport), `L` being L's member name
(`dialer::member_name`: `member.toml`'s `name`, else the hostname's,
read at each dial), and both ends run both halves of a link. K's end
is `commands::fleet_link::run_peer` (`fleet_link_peer` from the CLI:
the required `--peer` passes `machines::check_name`), ssh's child
there, its stdio the link: the opener of `fleet::LINK` (it writes the
sentinel), saying `update::hello_for` this host's `control_plane` and member name
(below, *Versions*), read from `member.toml` once at its start (each
dial is a process of its own).

- **IN.** Each stream L opens on `API`, `PTY`, `TUNNEL`, `TRANSFER`,
  `ENDPOINT`, `CRED` or `ROUTE` ([routed streams](#routed-streams)) is answered by
  `attach_stream`: a socket pair whose far end a thread takes,
  connecting K's daemon socket and sending `link.attach {peer: L,
  channel, key, introduced_by}` (the key and introducer L proved on this
  link, `attach_params`; a stream before the proof is refused) as the
  connection's first line, reading the answer byte by
  byte (nothing past it), then splicing the stream to the connection
  (`link::splice`); an `API` stream is K's daemon from its first byte
  ([no sentinel inside a stream](#link)). Every
  stream is therefore served by K's daemon under K's trust table for L,
  with L's fleet root `fleet/L/` (`Shared::serve_channel`); a refused
  attach closes the stream, with why on stderr. An `AGENT` stream is
  answered by K's grant for L's key ([machine agent
  relay](decisions.md#machine-agent-relay)). Per-stream connects reach
  whichever daemon is up, a successor after a version handoff included.
- **OUT.** K binds `fleet-L.sock` (`endpoint::fleet_socket`): each
  accepted connection is a stream to L on the channel it names, which
  L's daemon answers. While L serves `AGENT`,
  `agent::serve` binds `agent-link-L.sock` (`endpoint::link_agent_socket`,
  through K's outlet): an `agent-*.sock`, so K's bridges pick it as a
  relayed agent (`endpoint::agent_sockets`).
- **The inbound neighbor.** Once the `Hello`s and the
  [key proof](#key-proof) are through (and this end follows nobody), K's
  end announces L on a connection of its own
  (`links.inbound {peer, version, control_plane}`, the version L's `Hello` hash, the
  control-plane flag `update::is_control_plane` of it) and holds that connection for the
  link's life (`Announce`): K's daemon keeps L in its inbound neighbors
  (`machines::inbound::Neighbors`) while the connection lives, the newest
  announce of a name winning (`Guard`). L is then a machine on K like a
  registered one, of kind `inbound`: K's `Machines` service holds a link
  to it over `fleet-L.sock` while the neighbor is up, whose `roots.list`
  at link-up gives L's roots (L answers with its own roots and K's fleet
  root there, flagged `fleet`, `lent::with_fleet_root`), so its rows, quick calls, verbs, the CLI's re-runs,
  terminal tabs, forwards and placement reach L through the socket this
  end binds ([over a link](#over-a-link)), each stream served by L's
  daemon under L's trust table for K
  ([machines](machines.md#inbound-neighbors)). A name that
  `machines.toml` has is refused, and the refusal ends the
  link with why on stderr (L sees ssh's stderr tail); `machines.add`
  refuses a live neighbor's name in turn. When the held
  connection drops (K's daemon handed off or restarted), `Announce`
  connects and announces again, backing off from `REANNOUNCE` (100 ms) to
  5 s; the link stays up meanwhile. A refusal then ends the link, as
  does a `links.cycle` notification on that connection (`LINKS_CYCLE`,
  sent when K's control plane changes: [Control-plane mode](#control-plane-mode)): `fleet-link` hangs
  up its outlet and exits with `this host's control plane changed: the link ends
  so L redials it`.

L's end is the daemon's: each ssh machine `K` in L's `machines.toml` is
held by its `serve-machine-K-link` thread running
`fleet::dialer::Dialer::hold` (the service's `Hold`, built by
`daemon::machine_dialer`; [machines](machines.md#held-links-machines)),
redialed after the backoff (`service::backoff`: 1 s doubling to 30 s)
whenever it ends, the far end's refusal (ssh's stderr tail) its error.
It is the answerer of `fleet::LINK` (it reads the sentinel), saying
`update::hello_for` L's control plane as the daemon keeps it (`Dialer::hello`,
read at each dial), with the sentinel, the `Hello`s and the
[key proof](#key-proof) within `machines::service::Timing::handshake`,
a bound cleared after them, as the mux reads unbounded.

- **OUT.** L binds `fleet-K.sock` in its socket dir (newest binder wins:
  a successor daemon's link takes it over, the old daemon's ssh dying
  with it); each accepted connection a stream to K. Every client here
  reaches K through it ([over a link](#over-a-link)).
- **IN.** Each stream K opens on `API`, `PTY`, `TUNNEL`, `TRANSFER`,
  `AGENT`, `ENDPOINT`, `CRED` or `ROUTE` goes to L's daemon in-process (`dialer::Open`, given the link's
  `Proven`: `Shared::open_lent` with peer `{name: K, fleet_root:
  fleet/K/, env: the daemon's, key and introduced_by: what K proved}`,
  `Shared::fleet_peer`), the
  `serve_channel` a `link.attach` connection gets; `AGENT`
  is answered with L's agent while L grants it to the key K proved
  (`daemon::agent_for`, read per stream). While the control plane's
  binary is on its way every stream but that `binary` transfer is
  refused.

### Key proof

Both ends of a peer link prove their member keys right after the
`Hello`s, on the raw pipe before the mux (`src/serve/fleet/proof.rs`,
`proof::prove`; [fleet authority](decisions.md#fleet-authority)): ssh vouches only for the end of
one hop, the key for the member. Each end's identity
(`proof::Identity::load`: its member name, `member.key`, its
`membership.json`, which must list it under that name and key, and a
pending rotation's `member.key.next`, promoted first when that log lists
it, [Member identity](#member-identity)) is read at
the link's start: by the dialer at each dial (`Dialer::identity`), by
`fleet-link` once (each dial is a process of its own,
`PeerOptions::member`). A host with no key or no membership log links
with no one: the error says to make the fleet again with `machine add`;
there is no unproven fallback. Each end expects one
name: the dialer its entry's, `fleet-link` its `--peer`.

Each message is a u32 big-endian length, a tag byte (a message, or a
refusal whose body says why) and the body, bounded per round (4 KiB; the
sync 8 MiB); the opener writes each round first, the answerer reads
first, so the two never block writing at once. An end that refuses
writes its refusal in place of its next message, and the peer reports
it as `` `<name>` refused the link: … ``.

1. **hello**: the member name, 32 random bytes (a nonce, `getrandom`)
   and the membership log's `Head`. A name other than the expected one is
   refused. The heads are compared (`membership::compare`): another
   fleet's log (another genesis) or a fork (one authority signed two
   histories) refuses the link, logged (the daemon's log, `fleet-link`'s
   stderr).
2. **sync**: what the peer lacks, as `membership::Wire` JSON: the
   entries past its head when ours is ahead (`Log::entries_after`), and
   every introduction held. This replaces a separate fetch: the entries
   are self-verifying (authority-signed, chained to the receiver's
   head), so any member carries them. The end behind extends a copy of
   its log (`Log::extend`; entries that don't continue it, or don't reach
   the head the peer said, refuse the link), holds the introductions that
   check (one that doesn't is logged and dropped), then resolves the
   peer's name to a key: its key in the log, else a held introduction's
   (the peer is capped: `Proven::introduced_by`). A name in neither is
   refused.
3. **proof**: the end's public key and its signature in `proof::DOMAIN`
   (`devsandbox/link/v1`) over the transcript (`proof::transcript`: the
   opener's then the answerer's name, nonce, `Hello` digest (its hash
   string and caps) and head, length-prefixed) followed by its own role
   (`opener` / `answerer`), so a signature is good for one link and one
   side only. The key must be the one the name resolved to (a revoked key
   is refused as revoked, another as not its key) and the signature must
   verify. An end with a pending rotation proves with its next key when
   the log it just merged lists it so, else with its key
   (`proof::Identity::signer_for`).
4. **confirm**: the opener's verdict on the answerer's proof, so both
   ends agree the link is proven before either serves anything.

The outcome is `proof::Proven {name, key, introduced_by, newer}`, handed
to `on_ready` (`link::Ready::proven`). `newer` is this end's stored log
and introductions with what the peer carried, when that changed them;
the end stores it before anything else: the dialer through the daemon's
own `membership.adopt` path in-process (`Dialer::adopt`:
`membership_api::adopt`, then `Shared::set_control_plane`), `fleet-link` with a
`membership.adopt` call to its daemon before `links.inbound`. Either
way `member.toml`'s `control_plane` follows the log; when the log's control plane isn't the
one this end's `Hello` said (`proof::control_plane_moved`), the link ends so both
ends redial saying it.

## Over a link

Every client reaches a member through `route::connect`, naming its
channel first: the socket its link's local end binds, `fleet-<name>.sock`
in the daemon's socket dir (`link::connect`), when it answers, else the
daemon's `route-<name>.sock` for a member it has no link up to
([routed streams](#routed-streams)), the same bytes either way; neither
there, the error names both sockets.

- **The dial** (`fleet::dialer::dial`, the daemon's `Dial` for every
  registered or inbound machine): an `API` connection to its
  `fleet-<name>.sock` as a plain `ssh::Duplex::socket`; down, `its link
  isn't up (…)`. Never the route socket: this connection is the
  machine's link state, which this host's link report says. A routed
  machine's `API` streams go through `route::connect`
  (`dialer::routed`, [machines](machines.md#routed-machines)). Each
  connection is one `API` stream to the machine's daemon, so the held
  link (`service::Machines`), the quick calls and `forward::verb` (one
  stream per verb, a hang-up the stream's close) run on it. A link's failure is
  logged only when it differs from the last one logged since the link
  was up (`service::log_failure`), so an absent machine is one line in
  `serve.log`, not one per retry.
- **Terminals**: a tty `exec` on a machine (and its `--attach`,
  `--sessions`) and the dashboard's instance and service tabs, which run
  that `exec` locally, are `PTY` streams ([PTY](#pty), *The caller's
  end*); so is an `exec` without a tty, as a piped `PTY` stream
  ([PTY](#pty), *Pipe mode*).
- **Port forwards**: the daemon's forwards into a machine (`forwards.add`
  with `machine`) and a `devsandbox port` on one are `TUNNEL` streams
  ([TUNNEL](#tunnel), *The caller's end*).
- **The agent**: with `machine set <name> --agent on` this host grants
  its agent to that member's key ([AGENT](#agent),
  [machines](machines.md#agent)), for a machine of any kind; it reaches
  every instance on the machine as `AGENT` streams: over the link to a
  machine this host dials or that dials it, or routed to a routed one,
  the machine binding its socket while it finds the grant in this host's
  link report.
- **The CLI's other commands on a machine** are API calls with `machine`
  ([links over plain ssh](decisions.md#links-over-plain-ssh)), within the machine's trust: `logs`
  (`containers.logs`), `logs --build` (`instances.buildLog`; `--follow`,
  its pages by `offset`), `inspect` (`containers.inspect`), `done` /
  `undone` (`instances.done`), `rename` (`instances.rename`), `profile`
  (`instances.setProfile`; without a profile, the `instances.list` row), `--machine
  m ls` (`instances.list` per config root under the
  fleet root; `service ls` too, its service rows), `--machine m ps`
  (one `instances.list`), printed as the
  local commands print them ([machines](machines.md#the-cli-clirs),
  `machines::cli::calls`). `--machine m gc [--force]` is the `gc` verb
  per config root (`verbs_client`'s `CliVerb::Gc`), which the machine
  runs under `full` trust only: under `worker` its refusal is the error.
  The dashboard's logs and inspect views go through the same quick calls.
- **What has no link form yet** is refused, each in its own words:
  `vscode` (`cli::calls::refusal`, on any machine) and the dashboard's
  tab on a global service no instance uses (`tui::remote::service_argv`:
  a service dial goes through an instance using it). No ssh argv is
  built for an inbound machine: `machines::ssh`'s `argv_with` takes
  `Entry::ssh_target`, an error for one.

## Transfer

A link may also carry bulk transfers on flowing `TRANSFER` streams, in
both directions; `fleet::LINK`'s two ends do (each serving `TRANSFER`).
Both ends then advertise `caps::TRANSFER` in their `Hello`s, and each
opens `TRANSFER` streams only toward a peer that advertised it.

**One transfer per stream** (`serve::fleet::transfer`):

1. The sender writes a header line, JSON (`Header`, `encode_header`):
   `{"kind":"root-tar","name":"cfg.tar","size":3,"sha256":"ba78…"}`.
   `kind` (`[a-z0-9-]`, at most 32 bytes: `binary`, `root-tar`, `bundle`,
   `mesh-folder`)
   picks the receiver; `name` is a file name (no `/`, not `.`/`..`, at most
   255 bytes); `size` the body's length; `sha256` its lowercase hex hash;
   an optional `to`, where below the receiver's tree the body belongs (a
   relative path of plain components, at most 1024 bytes; left out when
   unset), for a kind that places more than its file (`check_header`;
   a `bundle` without one is cache-only, the control-plane mirror's).
   A `bundle` (and a `mesh-folder`) also names its `repo` (a repo identity, 16 lowercase hex)
   and its `refs` (full ref name → commit id, at most `HEADER_REFS_MAX`
   8, names `repo::check_ref`'s, ids `repo::check_oid`'s); both are left
   out when unset. A body may be 0 bytes (a `bundle` with nothing new).
   At most `HEADER_MAX` (4 KiB) with its newline.
2. The receiver (`receive`) checks the header and `size` against its
   limit (`check_size`), asks its `decide` where the body goes, creates a
   temp file next to there (`.<file>.<pid>-<n>.part`, 0600, its dir
   created) and answers `ready` (`READY`); any refusal answers
   `error <why>` instead and the sender sends no body.
3. The sender writes exactly `size` raw bytes, then half-closes (`Eof`).
4. The receiver writes the body into the temp file and requires it to
   end at `size` (fewer bytes before the `Eof`, or any byte after, is an
   error) with the header's sha256; then renames it into place.
5. A kind that unpacks its body does so now, on the placed file
   (`receive_then`, `Receivers::then`): its error is the answer and the
   file is removed, so the sender hears an unpacking that failed.
6. The receiver answers one line, `ok` or `error <why>` (`encode_reply`),
   and both close. On any error the temp file is removed; a bad body is
   first read to its end and dropped (at most `size` plus `DRAIN_EXTRA`,
   64 KiB): a receiver that closes while the sender is still writing
   loses its answer on the mux, the sender seeing only a broken pipe.
   `send` returns the receiver's why as `transfer refused: <why>`.

**A pull** (`transfer::pull`) goes the other way on a stream the puller
opened: it writes a `PullRequest` line, `{"pull":"<kind>","name":"<file>"}`
(`kind` and `name` under a header's rules; `deny_unknown_fields`, and a
`Header` needs `kind`, so neither line parses as the other). The serving
end answers a `Header` line (that kind and name, the file's `size` and
`sha256`) then exactly `size` raw bytes, or `error <why>` and nothing
else. The puller refuses a header for another kind or name, or a `size`
over its limit; reads exactly `size` bytes into a temp file next to its
destination, checks the sha256 and renames it into place; then answers
one line, `ok` or `error <why>` (the temp file removed on any error).
The serving end keeps its stream open until that answer, so the puller
never reads past the body (no half-close), and only a pull answered
`ok` counts as sent. A refusal reaches the puller as `pull refused:
<why>`.

**Receivers.** A `TRANSFER` stream is handed to a `Receivers`: one entry
per kind (`Receivers::with`: a size limit, `decide`, and a `done` run
with each `Received` after its `ok`). The handler answers the `Open`
with one end of a socket pair (`Receivers::accept`) and receives on a
`fleet-transfer` thread of its own; a kind with no entry is refused
("nothing here receives \`<kind>\` transfers").
`Receivers::on_failure` adds a kind's hook for a transfer that failed
after its `decide` took it. `Receivers::serves` adds a pull provider by
kind (a `resolve` from the asked name to the file, its error the refusal,
and a `sent` run once the puller answered `ok`); the file is opened
`O_NOFOLLOW` and must be a regular one. `Receivers::receive` reads a
stream's first line and serves a pull request or receives a transfer by
it. Each read and write on such a stream is bounded by
`transfer::STREAM_WAIT` (5 min: a body flows, a sender waits on a landing
it doesn't read meanwhile); a socket read with a timeout fails with
`EINTR` even under `SA_RESTART`, so the read of an answer retries it.
Each end's streams reach its daemon's
`Shared::serve_channel` (the dialed end's through `link.attach`, the
dialer's in-process), which receives `root-tar` / `bundle` and serves
`fetch-bundle` ([Moving code](#moving-code)) with `code::receivers` over
the peer's fleet root and, with a data dir, serves `mesh-bundle` pulls
(`mesh::serves`) and receives `mesh-folder` from the fleet's authority
(`code::folders::receivers`, [Config versions](#approvals-and-pushes)),
which the authority sends for its `run` aimed at that member's copy
(`code::folders::bring`, `TRANSFER` streams over its link or a route,
`code::LinkTransfer`), and, with a package store (`Options::packages`,
else `daemon_config::package_store`), serves `package-blob` pulls
(`packages::serves`: a blob of its package cache by URL key, which a
worker pulls on a placed instance's miss,
[package cache](package-cache.md#filled-from-the-placing-member)). While an end waits for the fleet's pinned build, its link's own
`binary` receiver takes the one transfer instead (`update::BINARY_KIND`,
at most `BINARY_LIMIT`, 256 MiB: the pinned dev build,
`follow::Incoming::receiver`, [Versions](#versions)).

**Directions.** The opener's streams carry ids below 2^31, the
answerer's high-bit ids (`Outlet::open(TRANSFER)`), so the two
directions never share an id space. A process on either host connects
to `fleet-<peer>.sock` for `TRANSFER` (`link::connect`) and calls
`transfer::send` on it.

## Moving code

A sandbox goes to the machine it's placed on (the worker) as its config
root and its folders' repos, so the worker runs the config as the control plane
has it (dockerfiles, local features) on a checkout of the branch with
the work not yet committed ([code moves from the
checkout](decisions.md#code-moves-from-the-checkout): straight from the
folder's own checkout on the placing host, the one whose config it is,
never from a remote; a worker never needs credentials). It sits behind one seam, `serve::fleet::code`'s
`Transfer` (`haves`, `send`, `pull`; `offer` builds what goes, `receivers` takes
it), so a sync layer can replace the git + tar implementation;
`LinkTransfer` asks `haves` as one `code.haves` on a fresh `API` stream
of any path to the machine (`route::connect`: its link socket, else its
route socket; hello within `HAVES_HELLO_WAIT`, the answer within
`HAVES_WAIT`) and sends each body as one `TRANSFER` along the same path,
its writes bounded by `SEND_WRITE_WAIT` and the wait for the answer by
`ANSWER_WAIT` (the worker lands the body before it answers, each git
step bounded by `repo::WHOLE`); a `pull` is one `TRANSFER` of that path
too, each read and write bounded by `SEND_WRITE_WAIT`.
`prepare(transfer, worker root, config root, sandbox, branch)` is
`offer` then `send`, answering `Prepared` (the config root on the
worker, `remote_root`, and each moved folder with its branch) or
`Unprepared`: `NotMovable(why)` (it runs where it is, the why for the
user) or `Failed`. The placed `run` calls it
([In the `run` verb](#in-the-run-verb)).

**Offer** (`offer`, on the placing host). The sandbox resolves from the
config root (canonical) as `run` resolves it. Its `folder` and every
`folders` entry outside the root must each be a checkout's root
(`repo::probe`: a `.git` there; no remote needed); a `folders` entry
inside the root travels in its tar instead (its `.git` doesn't), one
with a `${…}` variable doesn't move, nor does a `folder` in the root.
A sandbox with ties (below) is `NotMovable`
before any repo is read, its ties the why. The branch (`RepoOffer`) is
the requested one (`run --branch`, for `folder` only) when the checkout
has `refs/heads/<branch>` (`repo::has_branch`) and it isn't the one
checked out: it goes as committed, no WIP. Else it's the checkout's
current branch (what `HEAD` names, maybe with no commit yet), with the
working tree's snapshot (`RepoOffer::wip`); a detached `HEAD` is
`NotMovable` (check out a branch first). Its identity
(`RepoOffer::id`) is `repo::identity` of the branch, or, for a branch
with no commit, of the devsandbox root `repo::ensure_root` makes there
once (`refs/devsandbox/root`, kept; fetch-back's hidden refs, below,
are the only others devsandbox leaves in a user's repo). The offer only reads the checkouts; the snapshot is made by
`send`.

**Ties** (`ties`, `ties_of`; [placement on
request](decisions.md#placement-on-request)). What keeps a
sandbox on its host, known from the merged config before anything
moves. First the pin: a sandbox with `placement = "home"`
(`config::Placement::Home`, through `extends` like any scalar) is tied,
as `` `placement = "home"` ``, even where nothing else would keep it.
Then what's inferred: what a [worker policy](#worker-policy) with no allowances would
refuse, with the config root and the folders that move with it
(`folder`, `folders` entries outside the root) as the only paths that
travel. From the config, every `worker_policy::Policy::config_refusals`
item (`initializeCommand`, `dispatcher`, `inbox`,
`privileged`, `global` services, local features outside those paths, each `${localEnv:NAME}`
in the merged sandbox or its services; a required GPU isn't a tie,
since [Placement](#placement) filters for it); from each `mounts` bind (its
source substituted as `run` does, `${localWorkspaceFolder}` the
`folder`), `Policy::check_bind`'s: a source outside those paths, a
runtime socket. `${sharedVolumes}` binds (whatever their dir resolves to
here: a source under the root's `shared-volumes/` with no `..` is
skipped), `caches`, `persist-shell-history` and `worktree-link` aren't
ties: `shared-volumes/` and `shared-files/` never travel (`ROOT_SKIPS`),
and on a worker `worktree-link` is skipped (see [the worker
policy](#worker-policy)). A bind whose source reads
`${localEnv:…}` counts once, as that variable. The sandbox's and its
services' `build` context and dockerfile (relative to the config root)
must be under those paths too (`Policy::check_path`). Each tie is a line for
the user (``bind mount of `/home/u/.config/gh` (outside the config
root)``, `` `${localEnv:HOME}` (this host's env) ``, `` privileged ``). Any
tie keeps the sandbox home whatever a worker's trust or allowances.

**Layout** (`layout`, pure). Paths stay as the config says: each folder
relative to the root climbs `n` times (`..`) then goes down, and the
root's members sit under its last `max(n, 1)` path components on the control plane,
so every folder lands at its own relative offset with the control plane's names:
root `/w/.devsandboxes` with `folder = "../web"` is `.devsandboxes/` and
`web/` in the tree. A root too shallow, a folder holding the root, and
two folders where one holds the other are `NotMovable`.

**The root's tar** (`pack_root`, `code::tar`). Written in-process, never
by a `tar` program: ustar with pax `path` / `linkpath` records past 100
bytes, members sorted, mtime 0, owner 0, modes 0644 / 0755 by the owner's
exec bit, so the same content (and layout) is the same bytes on every
control plane. Left out: `.worktrees`, `shared-volumes` and `shared-files` at the
top (`ROOT_SKIPS`), `.git` at any depth, and anything but dirs, regular
files and symlinks; ignore files aren't read. Symlinks are stored, never
followed; one whose target isn't relative with its `..`s first and no
more of them than it has parents in the root (`tar::check_link`), a
non-UTF-8 name, or a tar over `ROOT_TAR_LIMIT` (256 MiB) refuses the
root. Its name is `root-<hash>.tar`, `<hash>` the sha256's first 16 hex.

**Haves** (`haves_of`, on the worker; the `code.haves` API call,
`haves_call`). What the caller's fleet root here has: `roots`, the root
hashes unpacked under `roots/` (real dirs named as one, sorted, at most
`ROOTS_CAP`), and `tips`, for each repo identity asked about (at most
`HAVES_REPOS_MAX`) with a cache `repos/<id>.git` there, its
`repo::tips`. The daemon answers it on a peer's connection only, about
that peer's fleet root (`lent::Peer::fleet_root`), under either trust.

**Send** (`send`, `send_repo`). One `haves` asks about every repo's
identity. The tar goes unless `roots` lists its hash. Then per repo,
from its checkout: for the checked-out branch a fresh `wip::snapshot`
onto a transient `refs/devsandbox/wip/send-<nonce>` (`repo::TempRef`,
deleted once the bundle is written and on any error, so the user's repo
keeps none), then `repo::bundle_refs` of the branch (or
`refs/devsandbox/root` for one with no commit) and that ref, `--not` the
worker's tips of that repo; a requested other branch is bundled alone.
The bundle is a temp file in the checkout's git dir (`repo::TempPath`:
never in its working tree, on the objects' disk), removed after the
send. It goes as `bundle` with `to` = `<hash>/<folder's offset>`,
`repo` its identity and `refs` `refs/heads/<branch>` at the base commit
plus, with a snapshot, `refs/devsandbox/wip/<branch>` at it (for a
branch with no commit the worker's `refs/heads/<branch>` is the
devsandbox root, the snapshot over it); when the worker has every
commit the body is 0 bytes. Ignored files don't travel. The user's
index, working tree, `HEAD`, branches and stash don't change. A refusal
is the receiver's why (`Failed`). `send` answers what each repo's bundle
carried (`Prepared::sent`, `code::Sent`: the repo, its checkout, the
header's `refs`) for the control-plane mirror.

**Control-plane mirror** (`mirror`, `mirror_repo`). A
member placing on a worker that isn't its control plane sends the same refs into
the control plane's cache too, after the worker's transfer (`daemon.rs`
`move_code`): one `code.haves` to the control plane, then per repo a bundle from
the same checkout of the same refs at the same commits, each on a
transient ref (`repo::TempRef::at`: the snapshot has no ref left, but
its objects are still in the repo), `--not` the control plane's tips of that
repo, 0 bytes when it has everything; no root tar, and the header has
no `to`, so nothing is checked out there. Best effort: each repo that
didn't make it is a line ``note: the control plane `<control-plane>` has no copy of
<folder>: <why>`` in the daemon's log and the run's output (after the
placement's lines, `Prepared::notes` through `placed::moved`), and the
run goes on. The control plane's own placements and placements on the control plane send
nothing more.

**Receive** (`receivers`, on the worker, into the sender's fleet root
there). Bodies wait in `roots/.in/` (a cache-only bundle's in
`repos/.in/`): a root tar under its own name, `root-<sha16>.tar`; a
bundle as `<sha256>-<nonce>.bundle`, as two empty bodies share a sha256.

- `root-tar`: the name must be `root-<its sha256's first 16 hex>.tar`.
  `tar::read` refuses an absolute path, a `.` / `..` / empty component, a
  symlink outside `check_link`'s shape, any other member type (hard
  links, devices, global pax headers), a pax key other than `path` /
  `linkpath`, a bad checksum and more than `MEMBERS_MAX` members.
  `tar::extract` writes into a fresh temp dir, every parent a real
  directory it made (never through a symlink), never over a member,
  then renames it to `roots/<hash>/`; a hash already there is kept.
- `bundle`: `to` must be `<hash>/<path>` with `roots/<hash>/` there (the
  tar goes first) and no symlink on the way; `repo` and `refs` must be
  there, `refs` exactly one `refs/heads/<branch>` and at most that
  branch's WIP ref, `refs/devsandbox/wip/<branch>` (`repo::wip_ref`).
  The body goes into the repo's cache under the fleet root,
  `repos/<repo>.git` (one per repo and sender: the fleet root is the
  sender's), made by `git init --bare` if missing, `repos/` and the
  cache real dirs (never through a symlink): `repo::unbundle` (`git
  bundle unbundle`: objects only, no ref; a bundle whose prerequisites
  the cache lacks fails with git's why) unless the body is 0 bytes, then
  `repo::set_refs` sets each header ref, forced, once every one names a
  commit the cache has. `repo::land_from` then cuts the checkout from
  the cache, with no remote: a new one (no `.git`; a dir that exists and
  isn't empty is refused) by `git init`, HEAD to `refs/heads/<branch>`,
  a fetch from the cache, `reset --hard`, `clean -fd` and, with a WIP
  ref, `wip::apply_wip` of it (the ref fetched for it then dropped). An
  existing one is asked about first: `code::receivers` takes an
  `code::InUse` predicate, the daemon's `code::mounted` over its
  `state.toml` (an instance's `folder`, or a `folders` entry mounted
  without a worktree, is the checkout, inside it or holds it; worktree
  instances based on it don't count; an unreadable `state.toml` counts
  as in use). One no instance mounts is recut the same way as a new one:
  the sent branch checked out, untracked files removed but ignored ones
  (build outputs) kept, the WIP applied, so it holds exactly what was
  sent. One in use keeps its working tree: its checked-out branch is
  fast-forwarded only when `status --porcelain` is empty and the sent
  tip descends from it, else it stays where it is (`repo::Landed::Kept`,
  a line in the worker's log; the transfer is still `ok`, the tip in the
  cache); another branch's ref is moved to the cache's; no WIP applied.
  Caches are never pruned.
- `bundle` with no `to` (cache-only, the control-plane mirror): the same `repo`
  and `refs` checks, into `repos/<repo>.git` the same way (made if
  missing, `unbundle`, `set_refs`), no checkout and no root needed.

`code::receivers` also serves the peer's `fetch-bundle` pulls
(`fetch::serves`, below).

**Fetch-back** (`code::fetch`; [fetch-back by the
placer](decisions.md#fetch-back-by-the-placer)). The host that
placed an instance pulls its work back: `devsandbox fetch
<machine>/<instance>` (`commands/fetch.rs`) asks this host's daemon
`placements.fetch`, which needs the placement's record in
`placements.json` ([In the `run` verb](#in-the-run-verb), *The placement
record*): its `moved` folder (`placed::MovedFolder`: the local checkout
of `folder`, its path on the worker, the repo identity and the branch
sent); an entry without one has nothing to land in, so `rm` and `done`
don't fetch it (`daemon.rs` `moved_code`). `rm` and `done` read a
`placements.json` of another version as empty, with a warning
(`placements::load_for_removal`): this version can fetch nothing back
from it, so it doesn't hold up removing an instance; one that doesn't
read or parse still refuses `rm` (below). `placements::find` takes
`machine` and `instance`, or a bare `instance` that exactly one named
entry has (an entry whose run hasn't answered yet has none). Then
(`fetch::fetch_back`):

- The local checkout must still be the repo sent (`fetch::check_local`:
  the identity of its placed branch, of its devsandbox root or of
  `HEAD` is the entry's repo); its `repo::tips` are the haves.
- `instances.fetch {instance, haves}` on the worker
  (`LinkTransfer::fetch_instance`: an `API` stream of any path, hello
  within `HAVES_HELLO_WAIT`, the answer within `fetch::FETCH_WAIT`, 65
  min: a snapshot and a bundle there, each git step bounded by
  `repo::WHOLE`, plus a margin; `devsandbox fetch` waits `fetch::CLI_WAIT`,
  4 h, for its daemon: `FETCH_WAIT` plus the pull and the unbundle here).
  The worker (`fetch::fetch_call`,
  `fetch_of`) finds the instance in its `state.toml` by name or id;
  under `worker` trust `lent` admitted it only under the caller's fleet
  root ([The trust table](#the-trust-table)). Its `folder` (a worktree
  instance's worktree) is snapshotted onto
  `refs/devsandbox/wip/<instance_id>`, which stays there as the
  instance's latest WIP (the previous commit kept when the tree and base
  are the same, so nothing new carries nothing); its branch is a
  worktree instance's recorded one, else the checkout's current one (a
  detached `HEAD` is refused). `repo::bundle_refs` of
  `refs/heads/<branch>` and that ref `--not` the haves goes to
  `<the caller's fleet root>/out/<nonce>.bundle` (`out/` a real dir; its
  files older than `fetch::OUT_STALE`, 1 h, swept first). The answer
  (`fetch::Fetched`): the repo identity over the WIP's history, the
  branch, both refs at their commits, and the bundle's name, `null` when
  the caller has every commit.
- The answer's repo must be the entry's. A bundle is pulled
  (`Transfer::pull`, kind `fetch-bundle`, at most `BUNDLE_LIMIT`) into a
  temp file in the local checkout's git dir, removed after. The worker
  serves only a name it makes (`[0-9a-f-]` then `.bundle`) under the
  caller's own `out/`, a regular file, and removes it once the pull is
  answered `ok`.
- `fetch::land`: the answer's two refs named
  `refs/devsandbox/<machine>/<instance>/heads/<branch>` and
  `refs/devsandbox/<machine>/<instance>/wip`, then `fetch::land_refs`:
  the bundle's objects into the checkout (`repo::unbundle_into`, no ref
  touched), each ref checked to name a commit there, then set. Machine
  and instance names must be plain ref components
  (`fetch::hidden_prefix`; `wip`, `root` and `clone` are refused as
  machine names, `clone` being a clone instance's
  ([worktrees](../instances/worktrees.md#clones), which lands through
  `land_refs` too). The user's branches,
  index, `HEAD`, working tree and stash never change, and the checkout
  comes from `placements.json`, never from the worker's answer.

Only the `folder` repo of a placement comes back.

At `rm` and `done` (`serve::daemon`'s
`remote_rm`, `remote_done`, the choice `fetch::before`): a request with
`machine` typed on this host (the CLI's or the dashboard's, the same
daemon paths) naming an instance that `placements.json` has for that
machine fetches it back first (`fetch_placement`, the same as
`placements.fetch`), on the request's connection thread before anything
is forwarded (a hang-up meanwhile is seen once the forward starts).

- `rm`: the fetch's lines (`commands::fetch::lines`) go into the rm's
  output, then the `rm` is forwarded. A fetch-back that fails (or a
  `placements.json` that doesn't load) refuses it, `failed`, naming why,
  `devsandbox fetch <machine>/<instance>` to retry and `rm --force` to go
  without; nothing is forwarded. `force` skips the fetch-back (it already
  discards uncommitted work), a line saying so. Every attempt fetches,
  rm's `ask` round's too (an `ask` that needs no question removes); a
  second fetch brings nothing new. A forwarded `rm` answered `ok` drops
  the entry (`placements::remove`) and the *this instance* answers kept
  under its id (`answers::forget_instance`), as a failed run's settle
  does; an instance removed any other way (on the worker, or from
  another host) keeps its entry.
- `instances.done` with `done: true`: best effort. A failure is logged
  and the answer's `warning` (the flag is set either way), which `done
  <machine>/<instance>` prints on stderr (`machines::cli::calls`) and the
  dashboard shows as its status line. `undone` doesn't fetch.

All of it is host git through `run::git`'s family
([host git](../instances/decisions.md#host-git)):
`host_git` on checkouts, `host_git_bare` on the cache, `host_git_new`
for `git init`; hooks and fsmonitor off, repo config checked. Branch
names are `repo::check_branch`'s (plain characters, no `..`, no
component starting `.` or `-`): narrower than git's own rules, as are
the ref, revision and commit id checks below, so a name that passes is
also one no option parser reads as a flag. Under the fleet root the moved root and
checkouts fall under the [worker policy](#worker-policy) like any other.
Every git child is bounded (`repo::run`, `repo::optional` over
`runtime::bounded::run`): a stdout cap, `repo::QUICK` (1 min) for
queries and plumbing, `repo::WHOLE` (30 min) for work over a whole repo
or tree (fetch, bundle, `add -A`, a checkout's reset); each git is its
own process group, killed whole at its timeout.

**Git plumbing** (what the repo caches,
sending from the checkout and fetch-back build on). Revisions reaching
git's argv are checked first: `repo::check_rev` (`HEAD`, a full ref
`repo::check_ref`, or a 40/64-hex commit id `repo::check_oid`).

- `repo::identity` (a checkout or a bare cache, `repo::Repo`): the first
  16 hex of the sha256 over the sorted root commit ids of a revision's
  history, each followed by `\n`. The same in every clone; merging an
  unrelated history changes it.
- `repo::ensure_root`: for a checkout whose `HEAD` has no commit,
  `refs/devsandbox/root` (`repo::ROOT_REF`), an empty-tree commit made
  once (create-only `update-ref`) with devsandbox's fixed identity
  (`repo::IDENTITY`), unsigned, a nonce in its message so two empty repos
  differ.
- `wip::snapshot`: the working tree as one commit (`wip::Snapshot`: base,
  branch, wip) over `HEAD` (or the root), onto a `refs/devsandbox/…` ref
  (`wip::check_wip_ref`). A temp index in the checkout's own git dir (a
  linked worktree's for one), removed on drop, through `GIT_INDEX_FILE`:
  `read-tree <base>`, `add -A` (tracked changes, deletions, untracked
  non-ignored files), `write-tree`, `commit-tree` with `repo::IDENTITY`,
  `update-ref`. The user's index, `HEAD`, branches, stash and working
  tree don't change.
- `wip::apply_wip`: a checkout's working tree set to a snapshot's tree
  (`read-tree -u --reset`, LFS smudge off) and its index back at `HEAD`
  (mixed `reset`), so the snapshot's changes show as uncommitted ones.
  It overwrites the working tree.
- `repo::bundle_refs`: full refs bundled `--not` the haves that are
  commits there (`cat-file --batch-check` over a temp list; unknown ones
  dropped, at most `repo::HAVES_CAP` considered); nothing new
  (`rev-list --count` is 0) is no bundle.
- `repo::tips`: the commits a repo's refs point at, newest first,
  deduped, at most `repo::HAVES_CAP`. Haves only make a bundle smaller,
  so the cap trades a bigger bundle for a bounded argv and query.

## Control-plane mode

`control_plane = "self"` in `member.toml` (`member::ControlPlane::This`; `serve install` on the server keeps the daemon running)
makes this host the control plane; `control_plane = "<name>"` names another member as its
fleet's control plane, absent is in no fleet. The daemon is the file's only
writer ([member file written by the
daemon](decisions.md#member-file-written-by-the-daemon)), so it reads `control_plane` once at start into
`Shared::control_plane` and from then on keeps it there itself: `control_plane` is written
only from an accepted membership log (`membership.adopt`,
`machines.add` adopting the log it makes, a link's
[key proof](#key-proof) sync, a `fleet.sync` push;
`member::set_fleet`) or cleared on leaving, and `Shared::set_control_plane` follows each write. Everything below asks
`Shared::is_control_plane` at its use (the control-plane-only `fleet.*` calls ask the
stored log's control plane instead, `lent::admit_fleet`), so a change applies
under a running daemon. A change also ends every link this host has, so both ends
redial saying the new control plane ([Versions](#versions)): each ssh machine's
carrier (`service::Handle::cycle`: its transport's socket shut, redialed
at once, not after the backoff), and each `fleet-link --peer` it is
dialed on (a `links.cycle` notification on that `fleet-link`'s held
`links.inbound` connection, whose `Announce` hangs up the link; the
dialer then redials). Both ends end it, so right after a change a link
can drop twice before it settles.

The role moves with `devsandbox machine control-plane <m>`: a `control_plane` entry in the
membership log, signed by the authority only ([Approvals and
pushes](#approvals-and-pushes)). The role moves, links stay: every host
the change reaches rewrites `control_plane` and cycles its links as above, after
the change has left it; one it misses learns at its next link's proof
(`proof::control_plane_moved`). The new control plane's federated view is the machines it
links to, one hop, as the old one's was. A control plane:

- **Never idles out**: the daemon's loop passes `keep_alive` to
  `idle::decide` while it's the control plane. Nothing else keeps a daemon alive
  for the fleet.
- **Its links say `control_plane`**: the `Hello` of every peer link it holds or is
  dialed on says `control_plane` and its own member name (`update::hello_for`), so
  the member at the other end follows its build ([Versions](#versions)),
  and it pushes its dev build to a member that takes one.
- **Places runs**: its `run` verb places a `run --place` request
  ([In the `run` verb](#in-the-run-verb)).
- **Federates for its members**: a link peer's `instances.watch
  {machines: true}` is served only here (`daemon::watch_root`; elsewhere
  `denied`), under the trust table for that peer, merged with every
  machine's rows but the asking peer's own (`snapshots::merge`'s
  `except`, the peer's name). The control plane watches its members plain, so no
  rows go round in a cycle. A member watches its control plane that way (the
  control plane's fleet root for it, with `machines: true`) while a local watcher
  wants machines, and shows each machine the control plane links to as one of its
  own, `via` the control plane, after the machines it links to itself (which win
  over a same-named one via the control plane), never itself
  ([federated snapshots](machines.md#federated-snapshots)). Those, and
  the graph's members with no link here, are
  [routed machines](machines.md#routed-machines): their rows the control plane's
  view's, everything else (calls, verbs, terminals, forwards,
  placement) over routed streams.
- **Saves the machines' rows**, `remotes.json` next to `state.toml`
  (`machines::saved::path`; `Options::remotes` in tests), so a restarted
  control plane shows the fleet before its machines reconnect: restored at the
  start when this host is the control plane then. The `serve-remotes` thread
  (`service::save_loop`, `service::ControlPlane::is_control_plane` asked at each save:
  nothing is saved while this host isn't the control plane) saves when the rows
  change (a pushed snapshot, a hello's version, a registry reload), at
  most every `saved::SAVE_EVERY` (5 s, `saved::save_wait`), and once more
  after the links stop; through `locked_file::update` (under
  `remotes.lock`, temp file + rename, unchanged content not rewritten).
  The file:

  ```json
  {
    "version": 2,
    "machines": {
      "lap": {
        "at": 1761566400,
        "version": "0.6.0",
        "roots": ["/remote/root"],
        "rows": { "/remote/root": { "dir": "/remote/root", "instances": [] } }
      }
    }
  }
  ```

  `at` is when the rows were pushed (unix seconds), `version` the
  machine's devsandbox from its last hello, `roots` its roots as its link
  last listed them (in order, `snapshots::Machine::roots`), `rows` each
  remote root's last `instances.snapshot` params, as `Remotes` holds them;
  a machine with neither rows nor a version isn't saved. Kind, target and
  the rest come from `machines.toml`. A file of another `version` or one that
  doesn't parse is ignored and overwritten by the next save.
- **At start** `Machines::spawn` loads the file (`saved::load`,
  `saved::machines`) into `Remotes` (`Remotes::restore`) before the first
  registry sync, which drops the machines no longer registered (and the
  next save drops them from the file). A kept machine's restored roots
  and rows stay until its link lists (`roots.list` at link-up:
  `LinkLoop::apply_roots` drops the rows of roots no longer listed).
  Restored machines are
  `restored`: `Machine::set_link` shows them `unreachable`, `error` saying
  why with the rows' time (`not reconnected since this daemon started
  (rows from Oct 27 12:00 UTC)`, or the link's failure with the same
  suffix), and ignores `connecting` meanwhile, until their link connects.

## Capacity

Every daemon reports its host's capacity in its snapshots (wire: [Capacity](../../reference/api.md#capacity)), what
[placement](#placement) scores against. The host poll
(`host.rs` `poll`) builds one `capacity::Capacity` per tick while a root
is watched (`HostCapacity::report`, over `Capacity::build`, pure) and
hands it to the snapshot cache (`Snapshots::set_capacity`), which puts
it top-level in every root's `instances.snapshot` params it collects
next; a new watch's first, disk-depth push has none. On demand,
`capacity.get` answers the same report watched or not
([api](../../reference/api.md#capacityget)): `capacity::HostCapacity`
holds the one `EngineCache` and the running count the poll sets from
every listing (watched or not), and the daemon adds `member.toml`'s caps
and GPU lending (`Shared::capacity`, `Capacity::with_own`); tests replace the
rest with `Options::local_capacity`. It is on the trust table under either trust, so
a host asks its machines before it places.

- **`cpus`, `mem_total`**: the runtime's `info`
  (`Backend::engine_info`: `docker info`'s `NCPU` / `MemTotal`,
  `identity::docker_engine_info`; podman's `host.cpus` / `host.memTotal`,
  `identity::podman_engine_info`; unknown on Apple `container`), the same
  output the identity probe's fast path reads. Asked at most every
  `capacity::ENGINE_TTL` (60 s, `EngineCache::get`, pure over `Instant`s;
  a failed call keeps the last answer and waits out the same interval). A
  VM-backed engine reports its VM.
- **Native Linux** (`EngineInfo::native`): the engine runs on this host's
  own kernel, by the fast path's own rules: Linux, no remote endpoint
  (`tcp://`, `ssh://`), no VM marker (Docker Desktop, OrbStack, Rancher
  Desktop, colima/lima names or contexts, a VM's socket path; for podman,
  no remote service off a local `unix://` socket). Only then does
  `HostFacts::read` add `mem_available` (`/proc/meminfo` `MemAvailable`,
  `capacity::parse_meminfo`) and `disk_free` / `disk_total` (`statvfs` of
  the runtime's data root, `DockerRootDir` / podman's `store.graphRoot`,
  when it exists here); otherwise they are unknown.
- **`running`**: the instances in `state.toml` whose container the
  poll's last listing has running (`host.rs` `running_instances`; services
  and strays don't count), every instance on the host, the fleet root's
  or not.
- **`caps`**: `member.toml`'s `[caps]` in bytes (`Caps::of`; none when
  no cap is set), read through `Shared::own` (`capacity::Own`) each
  time, so a hand edit shows on the next report.
- **`gpu`**: present when the runtime can give a container every NVIDIA
  GPU (`Backend::gpu_support` answers `Gpus` or `Cdi`;
  [runtimes.md](../runtimes.md#gpus)), asked at most every `ENGINE_TTL`
  through an `EngineCache` of its own (`HostCapacity`'s injected
  `GpuSupportFn`), else `None`, which placement reads as no GPU; a
  report without the field reads as `None`. `count` (`GpuReport`) is the
  `/dev/nvidia<N>` nodes for a native Linux engine (`HostFacts::read`,
  `gpu::nvidia_device_count`), `None` otherwise or while none exists yet
  (the driver makes them on first use; `Capacity::build`). `lent`: placed work may use it
  here, `member.toml`'s `[allow] gpus = true` or `trust = "full"`
  (`Member::lends_gpu`, read through `Shared::own` each time like the
  caps). A host with no runtime reports none and asks nothing.
- **`runtimes`**: the container runtimes installed, the default first and
  marked (`capacity::host_runtimes` over `runtime::installed::installed_on`,
  a cached `PATH` lookup, no spawn; `HostCapacity`'s injected `RuntimesFn`;
  [host-poll.md](host-poll.md#a-host-with-no-runtime)). Listed is not up:
  the `run` there finds out. None is a driver, which placement never picks.
  Everything else in the report is the default runtime's: without that one
  it is the caps and nothing else (no `info` asked, `running` 0).

**Soft caps never refuse.** `capacity::over_caps` (pure) lists what
exceeds one: memory in use (`mem_total - mem_available`) over `mem`,
disk in use (`disk_total - disk_free`) over `disk`, `running` over
`instances`; `cpus` caps no use (none is reported), and an item whose use
is unknown is never over. `over_note` makes the text, `over cap: mem
18G/16G`.

**A machine's capacity** is the one its own snapshots carry: the link
stores each pushed root's params (`service.rs` `LinkLoop::store`), and
`Machine::capacity` takes the first of its roots' that has one, into
`SnapshotMachine::capacity` (federated snapshots) and `machines.list`'s
`capacity`; last known while the link is down, and restored with a control plane's
`remotes.json` rows. The trust table's snapshot filter
(`lent::filter_snapshot`) leaves it as is. The dashboard's Machines tab
and `devsandbox machine ls` show it as CAPACITY (`capacity::summary`:
`8 cpu · 12/32G · 120G free · 3 run`, memory in use / total, then the
over-cap note; `no runtime` for a driver).

## Placement

Where new work goes ([placement on
request](decisions.md#placement-on-request)). `place::place` is pure over a `Spec` (the sandbox, its
`config_hash` / `build_hash`, the repo, the requester, an optional pin,
its GPU need, its `runtime`)
and the `Candidate`s, each a `MachineRef` (this host or a machine name)
with `reachable`, its `Capacity` (or none yet), `has_image` and
`has_repo`. It answers a `Placement` (the machine, `warnings`, the
`score` and its `reasons` as text) or a `NoPlace`. It runs on the control plane,
for the control plane's own runs and, through `fleet.place`, for its members'
([A member's run](#a-members-run)).

- **A pin wins** (`Spec::pinned`: `--machine m` or a qualified name).
  It is refused only when the machine isn't a candidate
  (`NoPlace::UnknownPin`), is unreachable (`NoPlace::PinUnreachable`) or
  has no container runtime for the sandbox (`NoPlace::PinNoRuntime`, with
  why), or, for a required
  GPU, gives none (`NoPlace::PinNoGpu`, with why); over a cap, it is
  used with a warning.
- **New work never goes** to an unreachable machine, nor to one without a
  container runtime for it (`place::runtime_check` over its capacity's
  `runtimes`, the requester's own host included; no report yet is taken to
  have it): none at all (`no container runtime`, a driver), not the one the
  sandbox pins (`no podman, which the sandbox's `runtime` asks for`), or,
  unpinned, not its default. None left: `NoPlace::NoCandidate`, each skipped one with
  why.
- **A GPU** (`Spec::gpu`, `placed::gpu_need`: required when the sandbox
  or one of its services requires one, else optional when any asks for
  one; [GPU placement](decisions.md#gpu-placement)). A candidate gives
  one (`place::gpu_check`) when its capacity's `gpu` is there (no report
  is no GPU) and lent (`GpuReport::lent`), or when it is the requester's
  own host, whose run is under no worker policy and needs only the GPU.
  Required: the others are skipped (`no GPU`, `GPU not lent`). Optional:
  nothing is skipped; one that gives it scores `GPU` (400).
  Each placed run's worker still checks it (`check_run`).
- **Soft caps never refuse.** Among the rest, the highest `place::score`
  wins; ties go to the lowest `MachineRef` (this host first, then
  machines by name). Every exceeded cap (`capacity::over_caps`)
  subtracts `OVER` (2000), more than an in-cap machine can score, so a
  machine over a cap ranks below every one that isn't; when all are
  over, the best is still used and its `warnings` carry
  `<machine>: over cap: mem 18G/16G` (`capacity::over_note`).
- **Score**: headroom, each item `0..=100` points and an unknown one
  `NEUTRAL` (50), so a machine with no report is neither best nor worst:
  memory ×3 (`mem_available / mem_total`, or the room left under the
  `mem` cap when smaller), disk ×2 (`disk_free / disk_total`, or under
  `disk`), slots ×2 (room left under `instances`; unknown without the
  cap), cpu ×1 (`running` per cpu, the `cpus` cap lowering the count;
  `0` at one instance per cpu). Then locality: `IMAGE` (300) when
  `has_image`, `REPO` (150) when `has_repo`; and `REQUESTER` (50) when
  the candidate is the requester's own host. `GPU` sits above `IMAGE`
  (a missing image costs one build, a missing GPU the whole run) and
  below the headroom span, so a full GPU host still loses to an idle one.

Candidates come from what the daemon already keeps:
`Candidate::local` (this host: always reachable) and
`Candidate::from_machine` over a `snapshots::Machine` of either kind (its
`Machine::capacity`; `place::reachable`: while its link is `connected`),
and `Candidate::from_routed` over a routed machine (`snapshots::Routed`:
reachable while a path to it starts with a link up here, its capacity as
the control plane's view reports it, no image locality).
`place::has_image` reads roots' `instances.snapshot` params: a sandbox
row of the spec's name at its `config_hash` (and `build_hash`, when the
spec has one) with a ready, non-drifted instance of that sandbox from
the same root, since image tags are per config root, on the runtime a new
one would go on (the pin, else that host's default). No snapshot says
which repos a host has, so `has_repo` is the caller's to fill. No
caller fills either: `fleet::placed` builds every `Spec` with no `repo`
and every `Candidate` with `has_repo` false, so `REPO` scores only in
`place`'s tests.

### In the `run` verb

A run the user types (CLI, dashboard) runs on the member whose config it
names, never placed: the user's own sandboxes
stay on their machine and nothing waits on the control plane. Only a request with
`place` (`run --place`, `RunParams::place`; `placed::asked`) is placed:
without it `daemon.rs` `placed_run` returns at once, nothing asks the
control plane or probes a machine's capacity.
A control plane's (`member.toml`'s `control_plane = "self"`) `run` verb places a `place`
request that names no `machine` (`daemon.rs` `placed_run`, the decisions
pure in `fleet::placed`); a member's asks the control plane ([A member's run](#a-members-run));
a host in no fleet runs it here. On the control plane the candidates are
this host, every machine, ssh or inbound (`placed::workers`:
placement candidates are every neighbor), and every routed machine
(`service::Handle::routed`), the ones whose link is up or that a path
reaches taking new work; code moves over the machine's link (a routed
one's route) into this host's fleet root there, which every peer link's
`TRANSFER` receives into (`Shared::serve_channel`, a routed stream's
destination the same way), so a placed run needs no ssh of its own. A
`--machine` or qualified run is forwarded as before.

- **Worth it?** `placed::worth_placing`: some machine reachable (its
  link `connected`, or a routed one's path starting with a link up, read
  from the links' and the graph's last states, no I/O). If none,
  the run is local with nothing else read or asked.
- **Tied?** `code::ties_of` over the request's root and sandbox
  ([Moving code](#moving-code)), before the control plane is asked or any machine
  probed, on a control plane and a member alike: any tie runs it here with
  `note: not placed: <tie>, <tie>…; running here` first in the output
  (`placed::tied`). A config that doesn't load or resolve is left to the
  local run to report (no note).
- **The profile** (`run::profile::choose_at`): chosen here, as a local
  `run` of the request's root would choose it (`profile::choose`: the
  request's `profile`, else this host's `last_profile` for the root's
  project and sandbox while still allowed, else the first allowed), once
  a machine wins and before its code moves: the `prepare` that
  `placed::decide` and `placed::by_control_plane` call chooses it, then
  moves the code, and hands both to `Placed::Worker` (`with`). One that
  can't be chosen (a `profile` the sandbox doesn't allow) refuses the run
  (`failed`, `cannot place on <worker>: …`), nothing moved or forwarded;
  a run that stays here leaves it to the local `run`. A `profile`
  the user typed sets this host's `last_profile`, as a local run's does.
- **Fresh reports** (`daemon.rs` `fresh_capacities`): each reachable
  machine is asked `capacity.get`, in parallel, each on a fresh `API`
  stream over any path to it (`service::Handle::open_member`: its link's
  dial while connected, else a route; `machines::link::handshake`, then
  the call), each bounded by `placed::CAPACITY_WAIT` (2 s) for the dial and
  hello and again for the answer. An answer replaces the machine's saved
  report (`placed::with_fresh`, pure); a timeout or an error leaves the
  saved one (its last push, or `remotes.json`'s).
- **Candidates** (`placed::candidates`): `Candidate::local` with this
  host's capacity built now (`Shared::capacity`, as `capacity.get`
  answers it) and every watched root's snapshot, `from_machine` for
  each machine and `from_routed` for each routed one, with its fresh
  report. The `Spec` (`placed::spec`) takes the sandbox's
  `config_hash` / `build_hash` from the request root's snapshot when it
  is watched, its GPU need and `runtime` from the config the tie check loaded
  (`code::ties_of`; none when it doesn't load), and the requester is
  this host.
- **Decide** (`placed::decide`): this host wins (the `REQUESTER` bias
  breaks a tie) → the local verb, unchanged. Nothing qualifies (a
  required GPU no candidate lends, `NoPlace`) → the local verb with
  `note: not placed: <why>; running here` first, whose GPU check then
  refuses it unless this host has one. A machine wins →
  `code::prepare` for it: its fleet root for this host is the row its
  `roots.list` flags `fleet`, asked over a fresh `API` stream of any
  path (`daemon::fleet_root_on` over `Handle::open_member`,
  `placed::fleet_root`; none, or no answer within `CAPACITY_WAIT`, is a
  `NotMovable`), the transfer its `LinkTransfer` (`route::connect`:
  `fleet-<name>.sock`, else `route-<name>.sock`), the config root the
  request's, the branch its `branch`. `NotMovable(why)` runs it here with
  `note: not placed on <worker>: <why>; running here` first in the
  output; `Failed` is the verb's `failed` error (`cannot place on
  <worker>: …`), nothing runs elsewhere.
- **The placement record** (`daemon.rs` `record_placement`,
  `fleet::placements`), before the forward: `placements.json` next to
  `state.toml` (versioned, a locked read-modify-write renamed into
  place) gets one `placements::Entry` per placed run: a placement id
  minted here (`placements::fresh_id`: `P-` and 12 random Crockford
  base32 characters), the worker by this host's name for it, the
  instance's name there (empty until the answer), the sandbox, the local
  config root, the profile chosen here, the `folder` repo `placed::moved`
  carries (`Placed::Worker`'s `placed::MovedFolder`: the local checkout,
  its path on the worker, the branch, the repo identity; none when no
  repo was sent) for fetch-back ([Moving code](#moving-code)), and the
  remotes of every checkout the code came from (`Placed::Worker`'s
  `hosts`), recorded here by `remotes::record_at` into this host's
  `state.toml` as a local run records them (once per folder, never
  re-read: [GitHub fence](../credentials/fence.md)), each folder's
  record and the GitHub fence they make kept on the entry. The worker's
  `CRED` `wire` ([CRED](#cred)) adds the claims it wired
  (`placements::PlacedClaim`: kind, version, phantoms) and its LFS
  listener port, and `state` the digest of the last state the worker
  took (`Entry::sent`). The record's
  lines and the profile note (`profile::profile_note`) go into the
  output. A record or write that fails refuses the run (`failed`), nothing
  forwarded; a `placements.json` of another version is never rewritten,
  so placing refuses until it is deleted, the error saying so and that
  its placements then can't be fetched back. Once the forward ends
  (`daemon.rs` `settle_placement`, `placed::ended` over the
  `machines::forward::Forwarded` it ended with, `placements::settle`):
  an answer that names the instance (a successful or a detached one, or
  a failure that kept its instance: `data.instance`) names the entry,
  replacing an older entry of that name on that machine; a name that
  isn't an instance name (`placements::valid_instance`) counts as none.
  An answer that names none, or a forward that never reached the worker
  (`Forwarded::NotSent`: no link, the dial or hello failed), drops it. A
  forward that may have reached it without an answer
  (`Forwarded::Unsettled`: the link lost, the call erred, the client
  left) keeps it pending: the worker's instance, if the run made one,
  carries its id. Nothing names a pending entry later (the worker's
  rows don't carry the id), nor does `rm` drop it, which goes by name.
  A write that fails there is a line in the daemon's log. The worker's
  own record of the placement is the id alone (`Instance::placement`).
- **Forward**: the request as a `machine` one (`placed::forwarded`
  over a `placed::Forward`: `machine` the worker, `root` its
  `Prepared::remote_root`, `place` dropped so the worker never places
  again, `placement` the entry's id, `profile` the one chosen here, or
  none), through `remote_verb` as any machine verb
  ([machines](machines.md#forwarded-requests); a routed worker's over
  its route, `Handle::dial`). Its output starts with
  `placed on <worker> (<reasons>)` and a `warning: <worker>: over cap: …`
  line per warning (`placed::lines`); its `progress`, result and detached
  answer carry `machine` (`placed::Tagged`, `placed::tag_answer`), so the
  CLI prints `<worker>/<instance>`, cancels there on Ctrl-C, and the
  dashboard's status line names it so.
- **On the worker**: the forwarded `run` is `run --placement <id>`
  (`RunParams::placement`, `verbs::argv`; the flag hidden), which `run`
  refuses unless the id has the minted shape and the root is under a
  fleet root (`placements::check_placed_run`,
  `worker_policy::fleet_root_of`). It keeps the id on the instance
  (`Instance::placement`; `rebuild` keeps it), and takes the profile as
  sent (`profile::as_sent`: checked against its copy of the config, none
  when none was sent, never its own `last_profile` or first allowed),
  printing no profile note and setting no `last_profile`. A
  CLI `run --placement` runs in-process, never through the daemon
  (`verbs_client::from_command`).
- **A new branch** (`placed::start_point`): a `--branch` the source
  checkout doesn't have was bundled as its current branch
  (`code::offer`), and the moved checkout has no remote for `run` to
  start a branch from (`worktree_start_point` falls back to `HEAD`,
  whichever branch the checkout was last cut on). So without the user's `--base`
  the worker gets `--base <the bundled branch>`: the new branch starts
  at the source checkout's branch tip, where run in place it would
  start at `origin/HEAD` when there is one.

The moving runs on the request's connection thread before the forward
(the snapshots, the transfers), so a hang-up meanwhile is only
seen once the forward starts. Placement starts from this host's config:
with `--place` the CLI resolves the sandbox among this host's only
(`verbs_client::run_target`) and refuses a qualified one, and `--place`
with `--machine` is refused (`machines::cli::plan`). The dashboard's
`:run … --place` is the same verb request (`tui::prompt::PromptAction::Run`'s
`place`), refused on a machine's sandbox (`tui::routed_verb_call`). With
no daemon to send it to, `run --place` runs in-process here with a note
(`main`).

### A member's run

On a member (`control_plane = "<name>"`) the control plane decides where a `run --place`
goes (a run without it stays here and
asks nothing), and the member moves the code and forwards
over its own paths (`daemon.rs` `placed_run`, `placed::by_control_plane`):

- **The ask** (`daemon.rs` `ask_control_plane`): `fleet.place` to the control plane over a
  fresh `API` stream of any path to it (`Handle::open_member`: its link
  while connected, else a route; dial and hello bounded by
  `CAPACITY_WAIT`, the answer by `placed::PLACE_WAIT`, 6 s), with
  `placed::PlaceParams`: the spec as `placed::spec` built it here
  (`placed::PlaceSpec`: the sandbox, its hashes, its GPU need and its `runtime`), this host's capacity now (`Shared::capacity`)
  and `reachable`, the machines this host reaches
  (`placed::reachable_workers`): those with a connected link here and
  the routed ones a path reaches, the control plane among them.
- **The control plane's answer** (`daemon.rs` `fleet_place`, admitted by
  `lent::admit_fleet` only on the control plane and from a member of its log or a
  held introduction, by the key the requester proved):
  `placed::for_member` scores with `place::place` over the requester
  (the capacity it sent, its image as the control plane's view of its rows shows,
  `REQUESTER`'s bias as the spec's requester), the control plane itself
  (`Shared::capacity`, its watched roots) and each machine it reaches
  (a connected link, or a route) named in `reachable` but the requester
  (`placed::member_workers`), each with a fresh `capacity.get`
  (`fresh_capacities`). Every candidate goes by the control plane's name for it,
  the control plane by its member name. It answers a `placed::PlaceAnswer`: `on`
  (`requester`, `control_plane` or `machine`), `machine`, and the `placed::lines`
  the run's output starts with.
- **The requester**: the run is local, the control plane's lines first in its
  output (`Placed::Here`).
- **The control plane or another machine this host reaches**: `placed::moved`,
  the control plane's own path for a worker: `daemon.rs` `move_code` moves the code
  into this host's fleet root there (over its link, or a route), on a
  machine other than the control plane then mirrors it into the control plane's cache
  ([Control-plane mirror](#moving-code), its failures notes in the output), then the run is forwarded
  (`placed::forwarded`, `remote_verb`), its output starting with the control plane's
  lines. A sandbox that can't move runs here with `note: not placed on
  <worker>: …`.
- **No answer**: no path to the control plane, the dial, hello or call fails,
  or no answer within `PLACE_WAIT`: the run is local, its output starting
  ``note: the control plane `<control-plane>` is unreachable (<why>): running here``. An
  error answer: ``note: the control plane `<control-plane>` didn't place it (<why>): running
  here``. A machine this host has no path to: ``note: the control plane `<control-plane>`
  placed it on <machine>, which this host has no path to: running
  here``.

### The placed instance

A placed run is the worker's `run` verb over the moved config root under
its fleet root, so the instance is the worker's: its record in the
worker's `state.toml` under its own name, its container under the
worker's [worker policy](#worker-policy), its bridge the worker daemon's
(`devsbd::bridge::Bridges`, one per helper-capable running instance,
each with the daemon's broker). Its intercepting credential claims are
wired as a local instance's, their credentials checked by the placing
member over `CRED`'s `wire` ([CRED](#cred)); its base-URL claims, and
every claim of one without a placement id, are skipped with a warning
(`commands::run::claims::brokered_here`). Its `caches` registries are bound all the same (the cache
holds no credential) and served from the worker's own package cache,
under the worker's member CA ([package cache](package-cache.md#fleet)).
A miss there asks the placing member first (`fleet::packages::placer`
names it from the record's config root under its fleet root), with a
`package-blob` pull over the worker's link or a route, and goes upstream
when that fails or takes over `packages::PEER_WAIT`.

## Member side

What a host is to the machines linked with it: its name, trust, roots,
soft caps and allowances in `member.toml`, and how it serves a link
peer's streams. A peer reaches this host only through its link, and
there only through the trust table.

- **`member.toml`** (`<data>/devsandbox/member.toml`, next to
  `state.toml`, `fleet::member::path`; `Options::member` in tests) is
  this host as a member. Keys: `name` (what this host goes by on the
  links it dials; absent is the hostname's first label,
  `member::default_name`; either must pass `member::check_member_name`:
  `machines::check_name`, and never `self`, which `control_plane` reads as this
  host), `control_plane`
  (`self` on the control plane, else the control plane's member name; absent is in no fleet:
  [Control-plane mode](#control-plane-mode)),
  `trust` (`worker` | `full`, absent is `worker`: [Trust](#trust)),
  `dev-builds` (take the fleet's pinned dev build from a peer that has it,
  [Versions](#versions); absent is `false`, left out of the file while
  `false`), `roots` (config roots this host shows the fleet besides
  those its `state.toml` has instances in, absolute; `devsandbox machine
  roots add|rm` on this host sets them:
  [machines.md](machines.md#devsandbox-machine-addlssetupgradeunlinkrmcontrol-planependingapprovedenykeytrustrootsallow)),
  an `[allow]` table, the [worker policy](#worker-policy)'s allowances,
  and a `[caps]` table, the soft caps of the
  [capacity report](#capacity) (`member::SoftCaps`: `cpus`, `mem`,
  `disk`, `instances`, each optional; `mem` and `disk` sizes like `16G`,
  checked by `capacity::parse_size`), and `[[agent]]` tables, the agent
  grants (`member::Grant`: `name`, `key` as `ed25519:<hex>`; none by
  default; [AGENT](#agent)), with `[[host-terminals]]` ones of the same
  shape, who may open [terminals on this
  host](../instances/lifecycle.md#terminals-from-elsewhere). Unknown keys are ignored.
  `member::check`: a `name` that's set is a valid member name, a `control_plane` that's set is
  `self` or a valid name, `roots` are absolute,
  `[caps]` and `[allow]` well-formed, each grant's `name` a valid member
  name and one grant per name in each. The daemon is its only writer
  ([Member: `member.*`](#member-member)), with `member::update`, a
  read-modify-write under the sibling `member.lock`, written to a temp
  file and renamed (`locked_file::update`, which `machines.toml` and
  `forwards.toml` are written with too; a rewrite, so hand comments
  don't survive it); `[allow]` is written by `member.set {allow}`
  (`devsandbox machine allow`, or `machine add`'s on the machine it
  adds, over the add's ssh session) or by hand, `dev-builds` and `[caps]` by
  hand only (no call changes them), all read at each use; the grants are written by `machines.set` and, the agent's,
  `machines.add {agent}` (`fleet::grants::grant` / `withdraw`, through
  `member::update`) and read per stream.
- **`member.key`** (next to `member.toml`, `member::key_path`) is this
  member's private key ([Member identity](#member-identity)).
- **A peer's fleet root** is `<data>/devsandbox/fleet/<peer>/`
  (`lent::peer_fleet_root`, `<peer>` the link peer's machine name),
  created when the peer's first stream is served. What the peer places
  here goes under it ([moving code](#moving-code)).
- **Each `API`, `PTY`, `TUNNEL`, `TRANSFER`, `AGENT`, `ENDPOINT` and `CRED` stream** a peer
  opens reaches `Shared::serve_channel`, the one server of a peer's
  channel streams: through a `link.attach {channel}` connection on the
  dialed end, through `Shared::open_lent` (a socket pair whose daemon end
  goes there) on the dialer ([the trust table](#the-trust-table)). An
  `API` end is served like any connection from its first byte ([no
  sentinel inside a stream](#link)) (`spawn_conn_as`), with the `Peer`
  table; its connection id comes from the same counter as the
  listener's. A `PTY` end is `fleet::pty::serve`'s on a `serve-pty`
  thread ([PTY](#pty)), refused without a host side (no helper client);
  a `TUNNEL` end `fleet::tunnel::serve`'s ([TUNNEL](#tunnel)); an
  `ENDPOINT` end `fleet::endpoint::serve`'s on a `serve-endpoint` thread
  ([ENDPOINT](#endpoint)), answered `internal` without a helper client
  (`endpoint::refuse`); a `CRED` end `fleet::cred::serve`'s on a
  `serve-cred` thread ([CRED](#cred)). All are refused once the daemon stops.

### Versions

Every member but the fleet's authority runs the build the authority
pinned in the [membership log](#membership-log) (the latest `build`
entry, `membership::Pin`), on whichever [peer link](#peer-links) it
can take it from; the authority follows no one:

- **The build in the `Hello`.** A peer link's `hello` is
  `update::hello_of(control_plane, fleet, dev_builds)`: `fleet::update::HELLO`, `<semver> <git>
  <published|dev> <os>/<arch>` (`0.8.0 1a2b3c4d5e6f dev linux/x86_64`),
  then a fifth word, `control_plane` when that end's host is the control plane, else
  `member` (`update::is_control_plane` reads it), a sixth, the fleet's control plane by
  member name (the control plane's own name on the control plane), `-` in no fleet
  (`update::control_plane_of` reads it; [one fleet](decisions.md#one-fleet)), a seventh, the first 16 hex
  digits of the sha256 of that end's own binary (`update::own_sha_word`
  over `update::own_sha256`: `commands::fleet_link::own_binary` hashed
  once per process; `-` when it can't be read; `update::sha_of` reads
  it), and an eighth, `dev` when that end takes dev builds
  (`member::Member::takes_dev_builds`), else `nodev`
  (`update::takes_dev_builds` reads it): `<build> control_plane k
  0123456789abcdef nodev`, `<build> member - 0123456789abcdef dev`.
  `update::hello_for` makes it of `member.toml`'s `control_plane`, this
  host's member name and its dev builds (the dialer reads them at each
  dial, `fleet-link --peer` at its start); a name that would overflow the
  `Hello` hash (255 bytes) is said as `-`, the other words kept. `link::Spec`'s
  `hello` is `&'static`: each distinct one a process says is leaked once
  (`hello_of` interns them). `HELLO` alone is `fleet::LINK`'s and what
  `fleet-hello` prints. `HELLO` is from
  `build.rs`'s `stamp_build`: `DEVSANDBOX_BUILD_PLATFORM` is the target's
  `CARGO_CFG_TARGET_OS` / `CARGO_CFG_TARGET_ARCH` (what
  `std::env::consts` says); `DEVSANDBOX_BUILD_GIT` is `git rev-parse
  --short=12 HEAD` of the source tree (`unknown` when git or the repo is
  missing; the build never fails for it), watched through `HEAD`, the
  ref it names and `packed-refs`; `DEVSANDBOX_BUILD_KIND` is `published`
  when the build ran with `DEVSANDBOX_PUBLISHED=1`, else `dev`. The
  release workflow (`.github/workflows/release.yml`, its `build` job) sets
  it for every release asset, so the GitHub archives and the npm platform
  packages (staged from those archives) are `published`, all of one tag's
  commit; its `Check the fleet stamp` step fails the job unless each
  binary's `fleet-hello` is exactly the tag's version, the `version` job's
  `git rev-parse --short=12 HEAD`, `published` and the runner's
  `<os>/<arch>`. A crates.io build (`cargo install`) is `dev`, its git hash
  whatever repo encloses cargo's source dir (`unknown` in none). `Build::parse` reads the first three words back
  (a missing one is `unknown` / dev), `update::platform_of` the fourth
  (`unknown` without one): the platform isn't part of the build, one
  release being built for several; both ignore the rest.
  `devsandbox fleet-hello` (hidden) prints `HELLO`, without the sha256
  (the release workflow's stamp check compares it whole); what a
  machine's binary is, `machine upgrade` reads from `install::CHECK`'s
  own `sha256` line ([machines.md](machines.md#install)).
- **Two fleets never link** (`update::same_fleet`, pure, over both
  `Hello`s): when both ends name a control plane and the names differ the link is
  refused before anything else, on both ends (the dialer's answerer
  callback, `run_peer`'s opener callback), with `` `<peer>` is in
  `<X>`'s fleet, this host in `<Y>`'s: a link between two fleets is
  refused ``. One end in no fleet, or both, links.
  [Control-plane mode](#control-plane-mode)'s change of `control_plane` ends the links so both ends
  say the new one.
- **The pin of a link** (`commands::fleet_link::pinned`): the latest
  `build` entry (`Membership::build`) of the newest log the end holds
  once the [key proof](#key-proof) is through (`proof::Proven`'s
  `newer`, else the identity's stored log), the same log `Authority::of`
  reads which ends are the authority: its authority key
  (`Membership::is_authority`) against this end's keys
  (`proof::Identity::public_keys`, a pending rotation's next key
  included) and the key the peer proved. The dialed end decides in
  `run_peer`'s `on_ready`, the dialer (`fleet::dialer`) in the
  answerer's; both ends decide, whichever dialed.
- **The decision** (`update::decide`, pure, over this end's `Hello`,
  whether it takes dev builds (`member.toml`'s `dev-builds`, or trust
  `full`: `member::Member::takes_dev_builds`, read at each link's
  `Hello`s through `follow::Follow::dev_builds`), the `Authority`, the
  pin and the peer's `Hello`): the authority, or a log with no pin, is
  `Same`. A published pin: a host running that release (published, that
  semver) is `Same`; else one with no release asset for its platform
  (`update::platform_target`: `release_target` of the `<os>/<arch>`
  word) is `Behind` (`published build: no devsandbox release is built
  for <os>/<arch> (the fleet's build is <pin>)`), since the download
  would fail the same way at every link; else `Download { semver,
  sums_sha256 }`, only on a link whose peer runs that release or is the
  authority, so one link starts it, not each. A dev pin: a host whose
  binary's sha256 prefix (the `Hello`'s seventh word, `update::sha_of`)
  is the pin's (`update::sha_word`) is `Same`, the build being its bytes
  and its label only for display; else another platform than the pin's
  is `Behind` (`dev build: can't run on <os>/<arch> (the fleet's build
  is <pin>)`), checked first since `dev-builds` can't help there; else
  dev builds not taken is `Behind` (`` dev build: not taken
  (`dev-builds = true` in member.toml or `devsandbox machine trust full`
  takes it; the fleet's build is <pin>) ``); else `Receive` when the peer
  has the pin (its sha256 prefix is the pin's, or it is the authority,
  which keeps a copy of every dev build it pinned), and `Same` otherwise:
  the host waits for a link to a peer that has it.
- **Behind**: the link is served as on `Same`, the host keeping its
  build; why goes to the log (`fleet-link: behind: <why>` on `run_peer`'s
  stderr, `machine <name>: behind: <why>` in `serve.log` on the dialer).
  Each end also knows whether the peer is behind, from the peer's `Hello`
  alone (`update::peer_behind`: `decide` over its `Hello`, its eighth
  word's dev builds and the mirrored `Authority`, as `pushes` mirrors
  it), and records both (`update::Behind`) in the machine's state: the
  dialer through `service::Held::behind`, the dialed end in its
  `links.inbound` announce (`behind_here`, `behind`). A behind machine
  stays `connected`, not `unreachable`: `machines.list` and the
  federated snapshot carry `behind` (the machine) and `behind_here`
  (this host), `machine ls` shows `connected (behind: <why>)` and `note:
  this host is behind: <why>`, the dashboard header `box: behind: <why>`
  and `this host: behind: <why>`
  ([machines.md](machines.md#held-links-machines)). The authority's pin
  guard's skip (below, *The authority pins its build*) is `member.get`'s
  `pin_skipped`, a `note:` under `machine ls`.
  The links between hosts on different builds work by the frame
  protocol's match alone, so what the update path itself rides on stays
  compatible across versions, an exception to breaking the wire freely:
  the frame `VERSION`, `sentinel_version`, the proof's hello and sync
  messages, `Op` serde and the `TRANSFER` header.
- **One update at a time** (`update::under_lock`): a `Download` or
  `Receive` takes this host's update lock first (`update::lock_update`:
  `update.lock` in the socket dir, `endpoint::update_lock_path`,
  `flock`ed), held to the handoff; a link that finds it held serves as
  `Same` and logs `an update is already under way`.
- **The push** (`update::pushes`, pure, over the pin, both `Hello`s and
  the `Authority`): an end pushes when it has the pin, its own binary
  when its sha256 prefix is the pin's (`update::Source::Own`:
  `commands::fleet_link::own_binary`), else the authority's kept copy
  (`Source::Kept`: `<data>/fleet/.builds/<sha256 hex>`,
  `follow::Follow::builds`), and the peer would `Receive` by the
  decision over its own `Hello` (its dev builds as its eighth word says,
  `update::takes_dev_builds`) and the mirrored `Authority`: the exact
  mirror of the receiver's rule, so both ends agree from the `Hello`s
  alone and no binary goes to a host that won't take it. Either end of
  a link pushes, whichever dialed, from a thread of its own
  (`commands::fleet_link::push_build`): `update::push`, one `binary`
  transfer named `devsandbox` through the link's `fleet-<peer>.sock`,
  never over a route (a host waiting for the binary serves nothing
  else, `ROUTE` included, so a routed push through waiting hosts would
  deadlock). A host that took the pin then pushes it to its own
  neighbours. On a dialed end the binary is the `fleet-link` process's
  (`own_binary`: `/proc/self/exe` on Linux, the inode it runs even if the
  path was replaced since; `current_exe()` elsewhere): the one that said
  the link's `Hello`.
- **`Receive`**, the follower's side: every stream but the `binary`
  transfer is refused and a wait is set up (`follow::Incoming`, carrying
  the pin: a private scratch dir under the temp dir,
  `update::scratch_dir`). The `binary` receiver takes one transfer while
  a wait is on (else `this member isn't waiting for a binary`) into
  `<scratch>/devsandbox` (0600, as every transfer lands), then ends the
  link. No transfer started within `PUSH_WAIT` (60 s: `Incoming::watch`)
  or one that failed ends it too, with why. With the link down,
  `update::install_received` over `Follow::steps`: the file's sha256 must
  be the pin's, whole, before anything else (the transfer header's comes
  from the sender), so bytes other than the pin's are never run; then
  it is made 0755, its `fleet-hello` (`Steps::build`) must say the pin's
  build (semver, git, `dev`, platform), it is installed by
  `install::install_local` as a download is, the installed binary's
  `fleet-hello` checked again, then the forced handoff, below. The
  scratch dir is removed either way.
- **`Download`**: `update::update` over `Follow::steps` (`update::Release`
  in production; `Options::update_steps` in tests): the asset
  `devsandbox-<v>-<target>.tar.gz` of release `v<v>` (`asset_name`, `release_url`:
  `https://github.com/Nemikolh/devsandboxes/releases/download/…`, `<v>`
  limited to a semver's characters; `<target>` by `release_target` from
  `std::env::consts`: `x86_64-unknown-linux-musl`,
  `aarch64-unknown-linux-musl`, `aarch64-apple-darwin`, none elsewhere)
  is fetched into a private scratch dir under the temp dir with curl
  (`Steps::download`, `curl_argv`: `--fail --location --proto =https
  --proto-redir =https --tlsv1.2`, a stall of 30 s gives up, and so does
  a download still running after `DOWNLOAD_MAX_TIME`, 600 s,
  `--max-time`), verified, and unpacked with `tar` (`Steps::unpack`).
  The verification ([signed release checksums](decisions.md#signed-release-checksums);
  `update::fetch_verified`): the release's `SHA256SUMS` and
  `SHA256SUMS.sig` (`SUMS`, `SUMS_SIG`, by `release_url`) are
  downloaded first, the signature (raw ed25519, 64 bytes, over the
  file's bytes) verified strictly against `Steps::release_key`
  (`update::verify_sums`; in production `RELEASE_KEY`, the repo's
  `release-signing.pub` parsed at build time by `parse_key`), the file's
  sha256 checked against the pin's `sums_sha256` (`release v<v>'s
  SHA256SUMS hashes to …, not the fleet's build's …`), then the
  asset's one line found by exact name (`update::sum_of`: `<sha256>
  <name>`, ` *<name>` too; none, several or a malformed line is an
  error); only then is the archive downloaded and its sha256 checked
  (`check_sum`), and only a matching one is unpacked. Each failure says
  which check failed (`release v<v> isn't signed by the release key: …`,
  `SHA256SUMS doesn't list …`, `<asset>'s sha256 is …, not
  SHA256SUMS's …`). The release workflow's `release` job (`Sign the
  checksums`) makes both files: `sha256sum` over every archive, signed
  with `openssl pkeyutl -sign -rawin` by the `RELEASE_SIGNING_KEY`
  secret, refused unless that key's public half is `release-signing.pub`,
  and verified against `release-signing.pub` before publishing. `update` refuses an `os`/`arch` with no release itself
  too, though `decide` never says `Download` there. Its
  `fleet-hello` (`Steps::build`) must be the pinned release, published
  and that semver (`update::check_release`), so the new daemon is on the
  pin (else every link would download it again); it is installed
  over `exe::devsandbox()` (refused while that path is gone) by
  `install::install_local`, `machines::install::INSTALL` run locally as
  `sh -c INSTALL sh <dest>` (temp file next to it, its own `--version`
  check, rename); the installed binary must be the pinned release too. The
  scratch dir is removed either way. Then the handoff, below.
- **The authority pins its build** (`machines::changes::sign_build`):
  the fleet's authority signs its daemon's own build into the
  [membership log](#membership-log) as the next `build` entry, and
  pushes the log as a membership change goes (`changes::push`). What is
  pinned is `changes::plan_pin`'s (pure, over the daemon's `HELLO`, its
  platform, `update::own_sha256`, the log's latest pin and what is known
  of the control plane): a published build is pinned by release
  (`Pin::Published`, with the sha256 of that release's `SHA256SUMS`,
  fetched and its signature checked against the release key by
  `update::release_sums_sha256`) unless the latest pin is that release;
  a dev build is its bytes (`Pin::Dev`: semver, git, platform, sha256),
  pinned unless the latest pin is exactly it, and only where the control
  plane can run it: this host is the control plane, or the control
  plane's platform as its link's `Hello` says is this host's. With no
  link to the control plane up the platform is unknown and nothing is
  pinned; another platform pins nothing either; `serve.log` says why
  (`changes::BuildSigned::log_lines`, as `fleet: build: dev build … not
  pinned: …`), and the daemon keeps the last such why
  (`changes::pin_skipped`: cleared once a pin is signed or none is due,
  kept over a failure) as `member.get`'s `pin_skipped`, which `machine ls`
  shows as a `note:`. Before a dev pin is signed the binary is copied to
  `<data>/fleet/.builds/<sha256 hex>` (`update::keep_build`: dir 0700,
  file 0755, through a temp file whose sha256 must be the pin's, then
  renamed; `update::KEPT_BUILDS`, 3, newest kept), since a later
  `cargo build` replaces the file `current_exe()` names; a dot name, so
  no machine's fleet root (`fleet/<name>/`) can be it. The triggers, on
  the daemon's `serve-pin` thread (`daemon::Shared::pin_build`, one at a
  time, best effort, logged; `daemon::Options::pin_builds`, off in
  tests): the daemon's start, and a link coming up to a peer whose
  `Hello` says it is the control plane (the dialer's `linked` hook, given
  the peer's `Hello`; `links.inbound` with `control_plane`), its platform
  then known. A failure (no copy, an offline `SHA256SUMS` fetch, a
  signing error) signs nothing; the next trigger tries again.
- **The forced handoff** (`Release::handoff`): a hello on the daemon's
  own socket with `force` (`client::hello_with`, `HelloParams::force`)
  as client `fleet-update`. `daemon::hello` hands off on a forced hello
  only from a `Full` connection whose peer runs as the daemon's uid
  (`endpoint::peer_is_own_user`: `SO_PEERCRED` on Linux, `getpeereid`
  elsewhere); a `Peer` connection never hands off, forced or not, and a
  refused force is logged. Then the successor is started as a newer
  client's handoff starts it (`install::lazy_start` with
  `StartReason::Handoff`: the service manager's unit, rewritten to this
  path, when installed; else detached), and waits for the lock while the
  old daemon drains ([role](role.md#version-handoff)). The new daemon is
  on the pin.
- **On the dialed end** (`run_peer`): `Download` ends the link from
  `on_ready`, then installs and hands off; `Receive` ends the link with
  `Outlet::hang_up` once the binary is in or the wait is over, then
  `install_received`. Either way `fleet-link` then exits with what
  happened (`updated to devsandbox <build>, handing off`, or the
  failure), so the dialer redials and reaches the new binary.
- **On the dialer** (`fleet::dialer`, its `Follow` from
  `daemon::follow_pin`): `Download` refuses the link (`End::Refused`),
  then kills the ssh, installs and hands off; `Receive` ends the link
  once the binary is in or the wait is over, then `install_received`
  and the handoff. The outcome (`updating to <build>`, `updated to
  <build>: handing off`, `update to <build> failed: <why>`) is the
  machine's `error` until the next attempt, after the backoff, which
  decides again.

### Member: `member.*`

`member.toml` is the daemon's ([member file written by the
daemon](decisions.md#member-file-written-by-the-daemon)):
`member.get` and `member.set` (`fleet::member::call(method, params,
path, hostname, exposure)`, over the daemon's `Shared::member` path,
`Shared::hostname` and `Shared::exposed_workers`) are the only way to
change it. Local only: never on
a `Peer` connection (`lent::admit` refuses them under either trust).
Wire: [`member.*`](../../reference/api.md#member).

- **`member.get`** answers `MemberInfo`: the `name` this host goes by
  (`Member::name_or`: the file's, else the hostname's first label; `null`
  when neither is valid), `control_plane` (`self`, the control plane's name, or `null` in no
  fleet), `trust`, `dev_builds` as the file says, `roots`, `allow`
  (`member::AllowInfo`: `[allow]` with every key, snake case), and this
  member's public `key` with its `fingerprint` ([Member
  identity](#member-identity); the first ask makes the key), and
  `exposed_by`: this host's [exposure](#exposure) chain while it's
  `worker` and exposed through another machine, else `null`. `member.set`
  answers them too, `exposed_by` at the new trust.
- **`member.set {name?, trust?, roots_add?, roots_rm?, allow?}`** merges what's
  given into the file (`member::merge`, pure: `name` a
  `member::check_member_name`, `""` clears it; `roots_add` absolute, one
  already there kept once; `roots_rm` drops what it names; `allow` a
  `member::AllowPatch`, each on/off allowance given set, `binds_add`
  absolute and `local_env_add` a `member::check_env_name`, each kept
  once, `binds_rm` / `local_env_rm` dropping what they name), checks it and
  writes it. Being local only, `allow` is never a peer's or the control
  plane's to set: the allowances are this host's own grant. The worker
  policy reads `[allow]` at each check (`worker_policy::load_member`), the
  capacity report's `gpu.lent` at each report (`Member::lends_gpu`), so a
  change applies from the next one. It answers the `MemberInfo` after the change. A changed
  name is what the next dial of each link says (`dialer::member_name`
  reads it per dial); a changed `trust` makes this host's [link
  report](#link-graph) due at once (`Published::republish`), so the other
  members' [exposure](#exposure) of it follows. `control_plane` isn't a param: `member::set_fleet` writes it
  (with the name the log knows this host by) from an accepted
  [membership log](#membership-log), and clears it on leaving; the daemon
  follows it (`Shared::set_control_plane`), which ends this host's links ([Control plane
  mode](#control-plane-mode)).

### Member identity

Each member holds an ed25519 key (`src/serve/fleet/identity.rs`): the
key file, the public key's text form and fingerprint, domain-separated
signatures, signed statements and the rollback rule.

- **The key file**: `member.key` next to `member.toml`
  (`member::key_path`), behind the `KeyStore` seam; `FileKeyStore` is
  its file implementation. One line, `ed25519-seed:<64 lowercase hex>`
  (the 32-byte seed), mode 0600. `KeyStore::signing_key` loads it, or
  creates it when there's none: under the sibling `member.key.lock`
  (`locked_file::lock_at`; its own lock, not `member.lock`, since a
  `member.toml` write may load the key), the file is checked again, then
  a new seed from the OS RNG (`SigningKey::generate`, `getrandom`) is
  written to a temp file created 0600 and renamed
  (`locked_file::write_atomic_mode`), so concurrent creators end with one
  key. `FileKeyStore::load` refuses a file group or others can reach
  (naming the path and `chmod 600`) and a malformed one (never echoing
  its text); neither is replaced. `member.get` (and `member.set`) answer
  its public half, making the key on the first ask; `devsandbox machine
  key` prints it ([machines.md](machines.md#devsandbox-machine-addlssetupgradeunlinkrmcontrol-planependingapprovedenykeytrustrootsallow)).
- **Rotation**: `devsandbox machine key rotate` (`membership.rotate`,
  `machines::changes::rotate`) makes the next key, `member.key.next`
  (`FileKeyStore::next_path`, `KeyStore::next_key`: the same format and
  mode, made under the same lock; a pending one is reused, so a second
  rotate proposes the same key again), and countersigns it with the key
  (`countersign_rotate`): a `rotate {name, old, new, by_old}` of this
  host's own key, checked against the log (`changes::plan_rotate`). Only
  a member of the log by its key rotates: an introduced (capped) member
  has no log key, and is refused before any key is made
  (`changes::can_rotate`). On the authority the `rotate` is signed with
  the old key and stored through the adopt path, which promotes the
  next key; then pushed. Elsewhere it's proposed to the authority
  ([Approvals and pushes](#approvals-and-pushes)) and the member keeps
  its key. The next key is promoted (`KeyStore::promote`: under the key
  lock, a rename of `member.key.next` over `member.key`, only when the
  pending key is the one expected, so idempotent) when a log this host
  takes lists it under the next key (`membership_api::settle`, run after
  every store on the adopt path: a link's sync, `membership.adopt`,
  `fleet.sync`), and by every read of this host's key (`membership_api::own`,
  `proof::Identity::load`), which catches up a crash between storing the
  log and the rename. The adopt path takes a log that lists this host
  under the next key while one is pending (`membership_api::Own::next`);
  one listing neither key is refused. From the promotion on this host
  signs and proves with the new key. A peer keeps the key a link proved
  (`lent::Peer::key`), so a host that promoted ends every link it's on,
  as on a control-plane change (`daemon::Shared::key_rotated`, `Taken::rotated`:
  its held links' `service::Handle::cycle`, `links.cycle` to each
  `fleet-link` it's dialed on), and both ends redial proving the new key.
  The authority ends them after its push, so its peers hold the `rotate`
  when they redial; a member promoting on a `fleet.sync` sends the log on
  to its other machines first and ends its links once its answer is out
  (`leave::After::Rotated`); one promoting on a link's sync or
  `membership.adopt` ends them then (the link that carried the log
  redials once more). `member.get` and `membership.get` answer a
  pending rotation's next key as `next` (`{key, fingerprint}`), which
  `machine key` prints.
- **Key at rest**: the key is never reachable from a container, on every
  host, for every config and trust level (`full` included), with no
  `[allow]` entry to lift it (`src/key_guard.rs`, not the
  [worker policy](#worker-policy)). `key_guard::Guard` holds the key files
  (`daemon_config::member_key_files`: `member.key`, `member.key.next`,
  `member.key.lock`, from `daemon_config::member_key`, which
  `member::key_path` and `FileKeyStore` share) and, the same way, the
  credential broker's files beside it (`daemon_config::credential_files`:
  `credentials.toml`, the file store `credentials-store.toml`, the
  reserved `access.json`, `asks.json`, `replaced.json`, the member CA's `member-ca.key` and
  `member-ca.toml` ([member CA](../credentials/ca.md)), the web
  dashboard's `web-devices.json` ([web devices](../web/devices.md)), and
  their `.lock`s;
  [credentials CLI](../../reference/credentials-cli.md)), and
  `daemon.config.toml` (`daemon_config::DAEMON_CONFIG`: its `[web]
  tailscale-auth-key`), each as written and
  resolved; a host path covers them when it is one of them or a dir
  above (`$HOME`, `~/.local/share`, the data dir, `/`), taken as written
  (made absolute, `..` dropped as the runtime cleans it, `~` as `$HOME`)
  and resolved (symlinks). The [package cache](package-cache.md)'s store
  (`daemon_config::package_store`, `Guard::with_package_store`) is guarded
  as a whole dir: a path covering it or inside it is refused; so are the
  web dashboard's tailnet node state (`daemon_config::tailnet_node_dir`,
  `<data dir>/tsnet`, its private key and login;
  [server](../web/server.md#the-tailnet-node)).
  `key_guard::check_argv` runs on the final argv
  of every container devsandbox creates (`run_container`,
  `services::ensure_service`) and of every build (`image::base_image_for`,
  the features image's `features_build`, `services::service_image`),
  before the worker policy's check: a `run`'s binds (`-v`, `--volume`,
  `--mount type=bind`, read with `worker_policy::args`,
  `volume_source`, `mount_fields`; named volumes and tmpfs aren't host
  paths), read up to the image only: devsandbox writes every flag before
  it, so the walk knows which take a value, and a malformed tail is left
  to the runtime; and a build's context (its last argument, where
  `services::build_args` puts it), `-f`, `--build-context`, `--secret`'s
  `src` and `--ssh` files (found flag by flag, not by walking the argv:
  `build.options` is free-form, so a flag's arity isn't known). `key_guard::check_mount` refuses a config `mounts` bind
  earlier, before `mounts::resolve_mounts` creates missing sources. The
  refusal names the path, the key file and why, and points to a narrower
  path. devsandbox never loads the key into an ssh-agent (no code path
  runs `ssh-add` or speaks the agent protocol's add), so a relayed agent
  never carries it. `KeyStore` is the seam for other stores; the file is
  the only implementation.
- **Public keys** (`PublicKey`): text form `ed25519:<64 lowercase hex>`
  (`Display`, `FromStr`, serde as that string; parsing refuses uppercase
  and bytes that aren't a curve point). The fingerprint
  (`PublicKey::fingerprint`) is `SHA256:` and the first 16 bytes of the
  sha256 of the raw 32 key bytes, in lowercase hex, in eight groups of
  four joined by `-`: 128 bits, beyond any second-preimage search and
  short enough to compare by eye or read aloud; hex because no base64
  crate is a direct dependency.
  Signatures (`Signature`) are 128 lowercase hex digits.
- **Domain separation**: every signature is over `domain || 0x00 ||
  message`, `domain` a constant per use (`Signer::sign(domain,
  message)`, `PublicKey::verify(domain, message, sig)`, which verifies
  strictly), so a signature made for one use never verifies as another.
- **Statements** (`Statement {signer, key, kind, payload_sha256, version,
  sig}`): `signer` says, with `key`, that the payload hashing to
  `payload_sha256` is its `kind` at `version`. `Statement::sign` signs,
  in `STATEMENT_DOMAIN` (`devsandbox/statement/v1`),
  `Statement::signed_bytes`: each field in order, length-prefixed (u32
  big-endian), the key and hash raw, the version a u64 big-endian; never
  the serde output. `Statement::verify` checks the signature by `key`,
  `Statement::verify_payload` also that a payload is the one hashed. On
  the wire (serde) the hash is 64 lowercase hex digits, the key and
  signature their text forms.
- **On a link**: each peer link's ends prove their keys after the
  `Hello`s, signing a per-link transcript in `proof::DOMAIN`
  ([key proof](#key-proof)); a name resolves to its key in the
  [membership log](#membership-log) or a held introduction. An end with a
  pending rotation proves with the next key when the log it merged in
  that link's sync lists it so (`Identity::signer_for`), else with its
  key.
- **The rollback rule** (`Seen::accept`, pure): per signer key (not
  name) and `kind`, the highest version accepted and its payload hash. A
  statement that doesn't verify is refused; a higher version is recorded
  (`Accepted::Newer`); the same version with the same payload is
  `Accepted::Again`; the same version with another payload
  (`Refusal::Equivocation`) or a lower one (`Refusal::Rollback`) is
  refused, and a refusal records nothing.

#### Membership log

Who is in the fleet, with which key, and which member is the control plane is a
hash chain of entries only the authority signs
(`src/serve/fleet/membership.rs`, pure but for its file).

- **Entries** (`Entry {op, prev, statement}`): `prev` is the previous
  entry's hash (zeros for the first), `statement` the authority's
  `Statement` of kind `membership` whose `version` is the entry's
  sequence number (0 for the first) and whose payload is `prev` then
  the op, each field length-prefixed (u32 big-endian), keys and
  signatures raw; never the serde output. An entry carries its op, so
  `Statement::verify_payload` checks it alone. An entry's hash
  (`Entry::hash`) is the sha256 of the statement's signed bytes and its
  signature.
- **Ops** (`Op`): `genesis {id, authority, key, control_plane}` (the first entry,
  and only it: the authority, a member with `key`, signs it and every
  later entry; the control plane may be a member a later entry adds; `id` is 16
  random bytes, 32 hex digits on the wire, drawn by `Op::genesis`, since
  signing is deterministic and a fleet one authority makes again with the
  same control plane would otherwise have the same genesis, the same fleet to a
  member holding the first one's log), `add {name, key}`,
  `revoke {name, key}`, `rotate {name, old, new, by_old}`, `control_plane
  {name}`, `build {version, pin}` (the fleet's build, `pin` a `Pin`:
  `{kind: dev, semver, git, platform, sha256}` or `{kind: published,
  semver, sums_sha256}`, the sha256 of the binary or of the release's
  `SHA256SUMS`, 64 hex on the wire; encoded as `build`, the version 8
  bytes big-endian, then `dev` or `published` and the pin's fields; the
  authority's daemon signs it, [Versions](#versions)) and `config {root, version, hash}` (a config root's version:
  `root` its directory's name (`membership::check_root_name`), `hash` its
  bundle's (`mesh::Bundle::hash`, see *Config versions* below: the
  config's structure and the files it references, by relative path, so
  not where the root is); `version` 8 bytes big-endian in the
  payload).
  `rotate`'s `by_old` is the old key's signature
  (`countersign_rotate`, in `ROTATE_DOMAIN`) over the fleet's genesis
  hash, the name and the new key, so the authority's key alone can't
  swap a member's.
- **Rules** (`apply`, entry by entry): numbered from 0 with no gap;
  each one's `prev` the hash of the one before; signed by the authority's
  name and its key as of that entry (a `rotate` of the authority changes
  the key later entries are signed with). `add` refuses a name already a
  member, a revoked key and another member's key, and names go through
  `member::check_member_name`; `revoke` needs the member's current key
  and refuses the authority (it rotates instead) and the control plane (another is
  named first); `rotate` needs the current key as `old`, a valid
  `by_old`, and a `new` neither revoked nor in use, and revokes `old`;
  `control_plane` names a current member (never an introduced one): `devsandbox
  machine control-plane <m>` signs it ([Approvals and
  pushes](#approvals-and-pushes)); `config` needs a `version` above its
  root's current one (none: 0), so a log never takes a root back;
  `build` needs a `version` exactly the latest one + 1 (1 for the
  first) and each of the pin's words non-empty with no whitespace or
  control character; it is never proposed (`fleet::proposals` has no
  such change), so only the authority's own daemon signs one. The
  result, `Membership`: the authority (name and key), the control plane, the
  members and their keys, the revoked keys, each root's latest config
  version and hash (`config`), the latest `build` entry's version and
  pin (`build`; only the latest counts, an older build is pinned again
  only as a newer entry), the head and the genesis hash (which
  fleet this is).
  `membership::control_plane_for` is what this host's `member.toml` `control_plane` reads as
  from it (`self` when the log's control plane is this host).
- **The log** (`Log`) is kept verified: `Log::append` signs the next
  entry and takes it only if it applies; `Log::extend` takes a peer's
  entries that continue ours (a run we already have is skipped), refusing
  a gap, an entry that differs from ours or doesn't follow our head (a
  fork; named as another fleet's entries when they differ at the
  genesis, past it the heads' comparison tells which) and any that
  doesn't apply, leaving the log unchanged. `Log::entries_after(len)` is
  what a peer whose log has `len` entries lacks.
- **Heads** (`Head {len, hash, genesis}`: the hashes of the last and
  the genesis entry, zeros when empty) compare on their own (`compare`):
  equal is `Same`; two non-empty logs with different genesis hashes are
  `Fork { another_fleet: true }` (another fleet), whatever their
  lengths; otherwise a longer head is `Behind` (the entries, when they
  come, go through `Log::extend`), a shorter one `Ahead` when our entry
  at its end hashes as it does (an empty log is behind every log), and
  the rest `Fork { another_fleet: false }`: one authority signed two
  histories.
- **Introductions** (`Introduction {name, key, introducer, statement}`)
  sit outside the chain: a member's word that `name` is `key`, a
  `Statement` of kind `introduction` by the introducer's key (version 0:
  it is checked against the log, not against the introducer's earlier
  ones) over the genesis hash, the name and the key, so it holds in one fleet
  only. `check_introduction` takes it when the introducer is a member of
  the log with that key (an introduced member is capped and introduces no
  one), the name and key aren't in the log, and the signature holds.
  `Membership::drop_settled` drops those the log has since settled: the
  name or key now in it (added, or decided otherwise) or the introducer
  no longer a member with the key that signed it.
- **`membership.json`**, next to `member.toml` (`membership::path` of
  it, as `member::key_path`; both next to `state.toml`), written by the
  daemon only: `{"entries": [...], "introductions":
  [...]}`, an entry on the wire being its op's fields (tagged by `op`)
  beside `prev` and `statement`. A missing file is no fleet's log.
  `membership::load` verifies the log and every held introduction (one
  per name and key) and refuses a file that doesn't verify rather than
  dropping any of it; `membership::update` is a read-modify-write under
  `membership.lock` (`locked_file`) that drops settled introductions and
  saves only state that verifies, never overwriting a file that doesn't.
  `machine rm` of this host (and `fleet.leave` from its control plane) removes it:
  leaving a fleet drops its log.
- **`membership.*`** (`src/serve/fleet/membership_api.rs`, `call`;
  local only like `member.*`: `lent::admit` refuses them on every link;
  the add-time probe reaches them on the machine as a local client there,
  its ssh login being the user's). Wire:
  [`membership.*`](../../reference/api.md#membership).
  - `membership.get` answers `MembershipInfo`: the stored log and
    introductions (`Wire`, `null` in no fleet's log) and a `Summary`
    (authority, control plane, members with key and fingerprint, introductions with
    introducer and fingerprint, head).
  - `membership.adopt {entries, introductions}` verifies them
    (`Stored::from_wire`) and takes them (`adopt_into`, pure): with no log
    here, theirs; ours behind, their later entries (`Log::extend`); the
    same or ahead, ours; another fleet's or a fork is `denied`. Their
    introductions the result hasn't settled are held (one that doesn't
    check refuses the whole). The result must list this host (its name
    with its own key, as a member or introduced): a host never takes a
    fleet that doesn't contain it. Then `member.toml`'s `control_plane` and name
    from the log (`control_plane_for`, `member::set_fleet`), and the daemon follows
    the control plane (`Shared::set_control_plane`). It answers as `membership.get`.
  - `membership.sign {name, key}` (`sign_into`, over `can_sign`): the
    authority appends `add`; another member of the log signs an
    introduction; a host only introduced (capped) or in no
    fleet's log is `denied`; the name already in under that key signs
    nothing (`Signs::Already`), so an add that failed after the target
    signed can be run again; a name or key the log or a held
    introduction has otherwise is `invalid`. Stored; it answers the whole `Wire`, for the
    joining host to adopt. When the stored log holds the introduction
    of `name` this host signed, the daemon then sends it to every
    machine it holds (`changes::push_introduction`: `fleet.sync`, on a
    thread of its own, best effort, logged).
  - `membership.propose {name}` (`changes::propose_introduction`, over
    the pure `changes::plan_introduction`): the introduction of `name`
    this host signed, proposed to the authority as an `add` (`not-found`
    with none held, `invalid` on the authority or for a name in the log
    already); it answers `changes::Proposed`.
  - `membership.pending`, `.approve {id}`, `.deny {id}` are the
    authority's proposal queue, `membership.rotate` this host's key
    rotation, `membership.controlPlane {name}` a move of the control-plane role; these and
    `membership.propose` run in `machines::changes::call`, needing the
    links ([Approvals
    and pushes](#approvals-and-pushes), *Rotation* above).

#### Approvals and pushes

The authority's key is the only one that signs membership changes, and
it never signs on a remote request alone ([fleet
authority](decisions.md#fleet-authority);
`machines::changes`, `fleet::proposals`):

- **Proposals.** A member's change goes to the authority as
  `fleet.propose {op}` over any path to it (`changes::propose` through
  `leave::call`: its direct link while up, else a route over the link
  graph, the authority admitting it by the routed origin's proven key;
  no path: `failed`, naming the authority and why), `op` `{"kind": "revoke", "name"}` (a member's
  `machine rm`, or its own when it leaves) or `{"kind": "add",
  "introduction"}` (the introduction a non-authority member signs: its
  own `machine add` of a machine (`machines.add` proposes it after the
  add), or a joining host's `machine add` of it (`membership.sign` over
  the add-time probe, then `membership.propose {name}` there,
  `changes::propose_introduction`); best effort either way, the add's
  answer's `proposed` saying the id or why not). The authority admits it
  only from a member of its log by its key (a capped one proposes
  nothing), checks it against its log now
  (`proposals::check`: a revoke of a member's current key, never the
  authority's or the control plane's; an introduction that holds), and queues it in
  `proposals.json` next to `membership.json` (`{"next", "pending": [{"id",
  "from", "op", "at"}]}`, daemon-written, locked and atomic like the
  other stores; a pending proposal of the same change answers its own
  id, `Proposals::queue`). A new one is shown on the desktop
  (`Ctx::notify`, `devsbd::desktop` on the host side): `<from> proposes
  to remove <m> from the fleet: devsandbox machine approve <id>`.
  `devsandbox machine pending|approve|deny` (`membership.pending`,
  `.approve`, `.deny`, local only) list them, sign one (checked against
  the log again, then signed, pushed and, for a revoke, removed as
  `machine rm` typed there would) or drop one. A proposal that no longer
  applies stays queued, `invalid` saying why, until `deny` drops it.
- **Rotations.** A member's `machine key rotate` proposes `{"kind":
  "rotate", "name", "old", "new", "by_old"}` the same way
  ([Member identity](#member-identity)). `proposals::check` takes it only
  from the member it names (a member rotates only its own key), from its
  current key, countersigned by that key, to a key the log doesn't know
  (`Membership::check_op`); a rotate to the key the log already has says
  it's signed. The queue collapses a rotate of the same name to the same
  key. Approved, the `rotate` is signed and pushed like any change; how
  the member then takes its next key is under *Rotation* above.
- **Control plane moves.** `devsandbox machine control-plane <m>` (`membership.controlPlane {name}`,
  `changes::control_plane` over the pure `changes::plan_control_plane`) asks for a `control_plane`
  entry naming member `m` ([control-plane
  swap](decisions.md#control-plane-swap)). On the authority the user
  typing it is the approval: signed at once. Elsewhere it's proposed as
  `{"kind": "control_plane", "name"}`, collapsing with a pending one of the same
  name, and approved there with `machine approve`. `proposals::check`
  takes a name that is a member of the log (an introduced member can't
  be the control plane) and isn't the control plane already (`invalid` otherwise: nothing to
  sign); only a member by its key asks (a capped host is `denied`). `m`
  needn't be reachable, so a dead control plane can be replaced.
- **Config versions.** The verbs typed on the authority sign them, the
  consent a local edit already takes effect by: a `run`, `rebuild` or
  `start` from a local client (the CLI, the dashboard; `Table::Full`)
  first bundles its config root, and when the bundle's hash
  isn't the root's latest `config` entry's, stores the bundle then signs
  the next version (1 for the first) and pushes it like any change
  (`daemon::sign_config` over `changes::sign_config`), logged in
  `serve.log` (`changes::ConfigSigned::log_lines`: the root's name and
  version, and one more line naming the machines the push missed and
  why). A machine the push missed is one it didn't reach (its link not
  up, no answer: `changes::MissKind::NotReached`), or one whose
  `fleet.sync` answer says an install failed (`changes::Synced::install_error`,
  `changes::MissKind::NotInstalled`; `changes::push_config`). The verb's output starts
  with what it did, as `stderr` `output` lines under the verb's request
  id (`changes::ConfigSigned::notes`): ``note: signed config `<name>`
  v<N>``, then for each machine the push missed ``note: `<machine>` not
  reached, config `<name>` v<N> not sent: <why>`` or ``note: `<machine>`
  doesn't have config `<name>` v<N>: <why>``; or ``note: config
  `<name>` not signed: <why>``. The CLI
  prints them under `-d` too (`verbs_client::held_notes`: of the output
  held back, only its `note:` stderr lines); the dashboard drops a
  verb's output, these lines included (`tui::spawn_verb`). The
  bundle (`fleet::mesh::collect`) is the config file plus each file
  under the root it references: sandboxes' (merged with their templates)
  and services' `build` dockerfile and context, bind sources written
  `${configDir}/…` with no other variable, enabled local features. A
  reference is bundled only when written relative to the config dir and
  resolving (canonicalized, so a symlink out is left out) under the root,
  not the root itself (a `build.context` of `.`), `code::ROOT_SKIPS` or a
  `.git`; an absolute path or another variable is a host path, resolved
  per host like `folder`; a missing one is skipped; a directory brings
  its files. `folder`/`folders` never count. Notes, logs and other files
  in the root are neither hashed nor bundled. The hash
  (`mesh::Bundle::hash`) is sha256 over `mesh::HASH_DOMAIN`, the config
  file's table as written (not merged; YAML read into the same table) in
  a canonical encoding (key-sorted TOML: comments, whitespace and key
  order don't count), then each referenced file in path order as
  length-prefixed (path, exec bit, sha256 of contents); `collect` runs
  over any dir, so the bundle's tar unpacked hashes the same. The tar
  (`mesh::Bundle::tar`, written by `code::tar`, members at their relative
  paths, the config file as written) is stored by hash at
  `<data>/devsandbox/mesh/bundles/<hash>.tar` (`mesh::store`, next to
  `member.toml`, outside `fleet/`; 0600) before the entry is signed, so
  the authority keeps every version it signed. `mesh::store` leaves a
  file there alone only when it is a regular file with exactly the
  bundle's tar bytes (the tar is deterministic) and replaces anything
  else (cut short, garbage); it writes a temp name of its own (pid +
  `next_seq`: two signings of one hash can run at once), syncs it,
  renames it into place and syncs `bundles/`, so a crash leaves the old
  file or the whole new one. A verb whose root is unchanged signs
  nothing but still runs `mesh::store`, so a damaged bundle the
  authority would serve is rewritten at its next verb, then pushes the
  log again to the machines the version's last push missed only
  (`changes::ConfigSigned::Resent`): the retry. The daemon keeps them in
  memory per data dir and root name (`changes::CONFIG_MISSED`), set by
  each push of the root: a new version's replaces them, a re-send's
  keeps those it misses again. With none kept the verb pushes nothing
  and says nothing (`sign_config` is `None`), so a verb on an unchanged
  root waits on no machine that has the head. A restarted daemon
  forgets them; each link-up follows the configs anyway
  (`daemon::follow_configs`). When every machine re-sent to has it,
  nothing is said or logged, else ``note: config `<name>` v<N>
  re-sent`` then the same per-machine line for each one missed again,
  and one `serve.log` line naming them. A `machine add` from a local client on the authority signs
  too ([signed configs](decisions.md#signed-configs)),
  so a new member gets the configs with no verb typed first: after this
  host's adopt and `control_plane_changed`, before the links reload
  (`machines::api::add`), `changes::sign_configs` runs `sign_config` over
  `changes::add_roots` (`changes::roots_to_sign`: `~/.devsandboxes` when
  it's a directory, then `member.toml`'s `roots`, canonicalized, once
  each, never a signed config's copy, never `state.toml`'s other config
  dirs, since the first sign binds a name for good), dropping no-fleet,
  no-config and `NotAuthority` results (an add on another member signs
  nothing and says nothing of it). The lines go to `serve.log` as a
  verb's, prefixed ``machine add `<name>` ``, and their notes are the
  answer's `configs`, which `machine add` prints on stderr; a failure is
  a note, never a failed add. The push reaches the members already
  linked; the new machine isn't in `links.entries()` yet, so it isn't a
  miss: its first link-up carries the newer log and it installs the
  bundles from there (`daemon::follow_configs`, below). An add from a
  link peer (`trust = "full"` reaches `machines.*`) signs nothing. A
  config that doesn't load (`Config::load`, or a sandbox's merge, a
  `build`, `mounts` or `features` that doesn't read), a bundle over
  `code::ROOT_TAR_LIMIT` or a store that fails is logged too
  (`not signed: <why>`) and the verb runs anyway. The log names a root
  by its directory's name, so the authority binds a name to the
  canonical path it first signs it from (`mesh::bind`, in
  `<data>/devsandbox/mesh/roots.toml`, `name = "/path"`, written under
  `serve::locked_file` before that first entry is signed;
  `mesh::bound_root` looks one up): another root with that name is
  refused the same way, its message naming both paths. A verb aimed at a
  machine names that machine's path as `root`, so it signs, before it is
  forwarded, the local root bound to that path's last component
  (`daemon::sign_remote_config` over `changes::bound_root`); a name with
  no binding signs nothing. Nothing is bundled off the authority or in
  no fleet. Snapshot rows carry the name as `mesh_root` (`mesh::root_id`:
  the binding, else the copy the root is exactly;
  [machines](machines.md#federated-snapshots)). On a member that isn't the authority, a local root with a
  config file is `ConfigSigned::NotAuthority` unless it is a signed
  config's copy here (`mesh::copy_of`, the copy itself;
  `changes::sign_config`), and so is any verb aimed at a machine, bound
  name or not, unless its root's last component is a config name in
  this host's log (`changes::authority_elsewhere`: that machine runs the
  authority's signed copy; the name decides, as this host can't know
  the machine's data dir). The note catches a wrong setup order (a
  config typed on a host the user took for the authority), so it is
  said only for a name the log doesn't sign, once per root per daemon
  process (`daemon::config_notes`,
  `Shared::told_not_authority`; a local root by its path, a machine's
  by its name): ``note: config `<name>` not signed: the fleet's
  authority is `<authority>`, not this host, and configs here aren't
  signed``, not logged; in no fleet nothing is said. A verb from a link peer, `--in-process` ones (the dispatcher's, the in-process
  fallback) and the autostart pass never sign. Never proposed.
  Another member keeps its copy of a root at
  `<data>/devsandbox/mesh/tree/<name>/` (`mesh::tree_path`), outside
  `fleet/`, so no [worker policy](#worker-policy) covers it, `worker`
  trust or not: the authority's signature is the consent
  ([signed configs](decisions.md#signed-configs)),
  and the authority's key is worth root on every member (a privileged
  sandbox with the runtime socket on the authority can read it:
  `key_guard` covers binds and builds only, and runs on copies as
  everywhere). No request field carries config: the receiver resolves
  `root` on its own disk, a peer's verb runs with the receiver daemon's
  env (`lent::peer_env`, so `${localEnv:…}` is that host's), `profile` is
  checked against the sandbox. What hangs off the config dir
  (`${configDir}`, `${sharedVolumes}`, `.worktrees`, `shared-files`) is
  the copy's, per host; a relative `folder` or `folders` entry of `../x`
  lands at `mesh/tree/x`. The bundle carries no code: the authority's
  `run` on that copy brings it from its own checkout (below), or the user clones it there (a
  symlink works: folders are canonicalized). `mesh.folders {root,
  sandbox}` (`code::folders::folders_call`, peer-callable, `root`
  confined by the trust table and required to be exactly an installed
  copy) answers each entry's path relative to `mesh/tree/` and its state
  (`code::folders::classify`, pure, over `code::folders::probe`):
  `missing`; `landed`, a checkout devsandbox landed, marked by
  `.git/devsandbox-landed` (`code::folders::MARKER`, in `.git/` so never
  in the working tree) holding the repo identity it was landed as;
  `user`, anything else there (a hand clone, a symlink, a file), never
  touched; `unsupported` with why: a `${…}` variable, an absolute path,
  one in the copy itself (`folder = "."`) or in another installed copy
  (every name `mesh::copy_names` lists), one out of `mesh/tree/`, two
  entries nesting, or a missing one whose way there crosses a symlink, a
  file or a checkout. A `missing` or `landed` folder travels from the
  authority as one `mesh-folder` [transfer](#transfer) (`code::folders::send`:
  `code::send_repo`'s bundle of the branch and its WIP `--not` the
  member's tips, `to` the path relative to `mesh/tree/`). The member's
  receiver (`code::folders::receivers`, in `daemon`'s transfer channel
  next to `code::receivers`) takes one only while the peer is the log's
  authority, its name and its proven key both the log's (read per
  transfer), with a `bundle`'s `repo` and `refs` and a `to` that passes
  `code::folders::check_to` (plain components, its first no installed
  copy's name) and whose probe is `missing`, or `landed` as the same
  repo; it checks that before the body comes and again before landing.
  Who sends, and when: the authority, for a `run` a local client aims at
  a machine (`daemon::bring_folders`, gated by `daemon::brings_folders`;
  not `start` or `rebuild`, whose instance and folders are there
  already, nor a link peer's run), whose remote `root`'s last component
  is a name bound here while this host is the log's authority
  (`changes::authority_root`), right after its config is signed and
  before the run is forwarded, on the request's thread
  (`code::folders::bring`). It asks `mesh.folders` over the machine's
  link or a route (`code::LinkTransfer::folders`); an error answer (not
  a copy there, no such sandbox, a config that doesn't load there)
  brings nothing, only logged, and the run says the rest itself.
  `code::folders::plan` (pure) sends each `missing` or `landed` path once
  and says a `note:` for each `user` one (left alone) and `unsupported`
  one (not sent, with why: the member's run reports it if it's missing
  there); the run's `--branch` goes with the first entry, the `folder`.
  `code::folders::send_planned` maps each to the checkout at the bound
  root joined with the entry, canonicalized, which must be a checkout's
  root, and reads it as a placed run's repo is (`code::repo_offer`, the
  per-repo part of `code::offer` without its `ties` or layout checks:
  the signature is the consent): `--branch` when the checkout has it,
  else its current branch and WIP; a detached `HEAD` is refused, and so
  is a `landed` one whose marker names another repo than this
  checkout's. One `code.haves` asks the member's tips of every repo,
  then each folder is sent ``note: sent `<config>` (<branch>) to
  <machine>``. Any failure stops the run before it's forwarded, answered
  `failed` naming the folder and the machine (``cannot bring `<config>`
  to <machine>: …``).
  The objects go into the authority's repo cache on the member,
  `<data>/fleet/<authority>/repos/<id>.git` (`code::make_cache`,
  `repo::set_refs`; the incoming bundle named `<sha256>-<nonce>.bundle`,
  as for `bundle`), so the authority's `code.haves` there is the next
  delta's base. A `missing` path gets its parents made (real dirs), a
  checkout cut fresh next to it (`.<name>.landing-<nonce>`,
  `repo::land_from`: the branch checked out, the WIP applied), the
  marker written, then renamed into place (removed on any error, so a
  landing cut short leaves nothing seen as landed). A `landed` one goes
  through `repo::land_from` as a checkout in use: another branch's ref
  moved, the checked-out branch fast-forwarded on a clean tree only,
  else kept (logged), the WIP left in the cache; never recut. A `user`
  path or a marker naming another repo is refused. A `run` of a copy
  with a folder still missing names it and its absolute path, says the
  signed config carries no code and to run it from the fleet's
  authority (named from the log) or clone it there
  (`code::folders::missing_in`, from `commands::run::missing_folder`
  for `folder` and `folders` alike). `mesh::install` takes a bundle's tar only as
  the version the log's head names: unpacked into a temp dir under
  `mesh/` (`code::tar`'s checks), re-collected there and refused unless
  it hashes to the head's hash, the guard against an older version's
  bundle or a tampered one (a transfer checks only its sender's header).
  The re-collected bundle, not the tar's members, is what lands: stored
  in `bundles/`, then each file written into the copy in place (temp +
  rename, parents real dirs: a file or a symlink in the way of a parent,
  or a dir where a file goes, is removed first, a link itself and never
  what it points to; `mesh::write_in`), the files the previous install
  listed and this one doesn't removed, then every entry under the
  bundle's dirs that its list doesn't name (`mesh::strays`, what
  `mesh::unlisted` refuses, a `.git` included), so a file added to a
  context in the copy doesn't outlive the next install; `mesh/installed.toml` records per name
  the hash and file list installed (the union first, so a cut install
  still lists what the next must remove) and the bundle's dirs
  (`Bundle::dirs`: the build contexts and local features it references
  under the root, what a build reads whole; they follow from the config's
  table, so the hash covers them without a field of its own). Nothing
  else in the copy is touched (`ROOT_SKIPS`, local files outside the
  bundle's dirs such as the dispatcher's `.leader`). A name `mesh::bind` bound on this host is refused: the
  authority's original is the root. Every host serves the bundles it
  keeps as `TRANSFER` pulls of kind `mesh-bundle` (`mesh::serves`, in
  `daemon`'s transfer channel next to `code::receivers`; only a
  `<64 hex>.tar` name, a regular file); `mesh::pull_bundle` pulls one by
  hash through a `code::Transfer`, at most `code::ROOT_TAR_LIMIT`.
  A member installs on two occasions. A `fleet.sync` from a peer, moving
  the log or not, that leaves a `config` head in it not installed here
  (`changes::sync`, `changes::configs_due` over `mesh::due`, unless the
  sync cycles the links) runs `daemon::follow_configs_now` against that
  peer through `Ctx::log_from` on the request thread, before the sync
  answers and before the log is sent on. The answer names each config
  due and not installed, and why (`Synced::install_error`; the sync is
  answered either way, the log being taken), which a config version's
  push (`changes::push_config`, from `changes::sign_config`)
  counts as a miss; a membership change's push and a flood
  (`changes::push`) count the machine reached, the entry being there. A
  sync that cycles the links installs nothing and, with a head due,
  answers an `install_error` saying the configs install after the link
  cycles: a miss, retried by the authority's next verb on the root or
  the redial's link-up. A relay has the bundle in `bundles/` before the hosts it
  floods to pull from it. With nothing due the check is two small reads
  (`mesh/installed.toml`, `mesh/roots.toml`). So an authority whose push
  reached a machine with no miss can go offline. The push waits
  `changes::SYNC_WAIT` (10 minutes) per answer (a full
  `code::ROOT_TAR_LIMIT` bundle in that time needs about 0.45 MB/s)
  (`service::Handle::forward_within`), not `Timing::call`, whose timeout
  ends the link. The sender's link thread is blocked meanwhile, but the
  pull is a `TRANSFER` stream of its own that the sender's daemon serves
  on a `serve-transfer` thread (`Shared::serve_channel`), reading
  `bundles/` with no lock the push holds. Each link coming up, on either
  end (`dialer::Dialer::linked` past the handshake, which takes a newer
  log the peer carries; `links.inbound` on the dialed end), runs it on a
  `serve-mesh` thread instead (`daemon::follow_configs`). Either way
  `mesh::follow` reads the log's `config` heads and picks (`mesh::due`)
  each name whose head isn't what `installed.toml` holds
  (`mesh::installed`) and that this host hasn't bound, plus each name
  whose head is installed but whose copy fails `mesh::verify` (edited in
  place, a file added to a context, a dir turned into a link:
  `mesh::Due::changed`, logged as ``config `<name>` vN is installed but
  its copy isn't the signed one, reinstalling: <why>``); its bundle is
  installed from `bundles/` when stored there, else pulled from the peer
  (`code::LinkTransfer`), then `mesh::install`ed. A stored bundle that
  can't be read or that `install` refuses as not the head's
  (`mesh::BadBundle`: over the limit, it won't unpack or collect, or it
  hashes to another) is removed and pulled in the same pass, else it
  would be refused forever
  (`mesh::Due::dropped`, logged as ``dropped the stored bundle of config
  `<name>` vN, pulling it: <why>``); any other failure (the copy can't be
  written) keeps it. Every install is `mesh::verify`d after; one that
  still fails (a second config file next to the installed one, outside
  what an install touches) is that name's error (``installed, but still
  not the signed config``), retried only by the next follow. The repair
  rehashes every installed copy once per follow (its listed files, a
  walk of its dirs, at most `code::ROOT_TAR_LIMIT` bytes read), so it
  runs where a follow does: at link-up, at a sync with a head due (not
  at every sync: `changes::configs_due` reads only the hashes), and when
  the daemon refuses a build from a copy (`daemon::check_mesh_copy` →
  `daemon::repair_config`: that name's head followed on a `serve-mesh`
  thread with no peer, `daemon::NoPeer`, so from its stored bundle; the
  refused verb's next try can pass). Runs are one at a time
  per process, the heads read inside, so an older log's run never
  installs after a newer one's. Each outcome goes to `serve.log`
  (installed config `<name>` vN from `<peer>`, or why not); a peer
  without the bundle is a logged failure, and the next sync (the
  authority's next `run`, `rebuild` or `start` there re-sends one) or link-up tries again. So a member keeps, and runs from, the latest version it
  got while the authority is offline, and hands it on to the members
  that link to it. `mesh/installed.toml` also names the config file
  installed, apart from the referenced files the hash covers.
  The copy is one of the member's own roots: `fleet::lent::own_roots`
  adds `mesh::roots` (each installed name's `mesh/tree/<name>/`,
  canonical) under the data dir (`member.toml`'s for a `lent::Reach`,
  `api::HostPaths::data` for `roots.list`), so `roots.list` lists it and
  a `worker` peer reaches it exactly, like any own root, never what's
  nested in it. A host with no container runtime (a driver,
  [host-poll.md](host-poll.md#a-host-with-no-runtime)) keeps its copies
  (it still hands bundles on) but `roots.list` lists none: the daemon's
  `local_call` passes no `HostPaths::data` then, so no machine watches
  or offers `<driver>/<sandbox>` rows it couldn't run, and a bare `run
  <sandbox>` elsewhere isn't ambiguous with it. A host that registered the member by `machine add`
  before the copy was installed reaches it too, as one of the machine's
  live roots ([machines.md](machines.md#held-links-machines)). A config dir under `mesh/tree/` is built from only
  while `mesh::check_root_in` admits it: a root inside a copy but not
  the copy is refused, as is anything else under `mesh/` that isn't a
  copy (`mesh/tree` itself, `mesh`: `mesh::in_mesh`), else `mesh::verify` checks the copy against the
  log's head for its name (`Membership::config`). No head or no
  install: ``config root `<name>` has no signed version here yet``;
  installed hash not the head (not pulled yet): ``config root `<name>`
  v<N> isn't here yet``; the copy rehashed not the head: ``config root
  `<name>` isn't the signed config (v<N>): its copy was changed here``.
  Two places run it. The daemon, for a `run`, `rebuild`, `start` or
  `services.rebuild` from any client, local or over a link, before a
  placement or the runner (`daemon::check_mesh_copy`, after signing,
  answered `denied`); for a linked or routed peer (`daemon::Table::Peer`)
  it also refuses a root that isn't a copy but whose last path component
  (as asked or canonical) is a `config` name in the log, unless it's in
  that peer's own fleet root (`lent::Peer::fleet_root`, a placed run's
  moved code) (`mesh::check_peer_root_in`: ``config root `<root>` has the name of the
  signed config `<name>` but isn't its copy here (<copy>): run it from
  the copy``), so a peer's `<machine>/<name>` that matches this host's own
  dir of that name too (say `~/.devsandboxes`) never builds it unsigned.
  And every command that builds from a config dir,
  at its entry, before it reads the config (`mesh::check_root`, over the
  data dir and `member.toml` of the process env): `commands::run::run`,
  `commands::rebuild::rebuild`, `commands::start::start` (once for
  every instance it starts) and `start::start_instance` (autostart's
  starts), `commands::services::rebuild`. So what never passes the
  daemon's verb path is checked too: the dispatcher's child ops
  (`devsandbox --in-process` subprocesses, `commands::dispatch`), the
  autostart pass (`commands::autostart::autostart`, in-process in the
  daemon and the CLI) and the CLI's in-process fallback. A copy edited
  before a build starts is refused. The check runs once, at entry;
  `Config::load` and the image build read the copy after it, so a
  writer racing the build (a process in a sandbox that mounts its copy
  read-write) isn't stopped. Such a sandbox is privileged, root on the
  host regardless. A verb's own subprocess checks again, under the env
  it runs with: the daemon's own for a peer (`lent::peer_env`), a local
  client's, which can name another data dir; then only the daemon's
  check is over this member's copies. `config.migrate` never edits a
  copy: `config_identity::ops::migrate` answers `denied` for a root
  `mesh::copy_of` matches (the data dir `state.toml`'s), for every
  caller, saying to edit the config on the authority. `config.ack`
  writes only `state.toml`. The rehash
  goes through `Bundle::hash`'s own encoding (`mesh::hash_parts`) over
  the config file's parsed table (the file `config::find` picks must be
  the installed one) and exactly the files `installed.toml` lists, each
  a regular file reached through real dirs; not a fresh `collect`, so a
  bind source `run` creates under the copy (`ensure_bind_source`) or a
  file a container writes through a read-write `${configDir}` mount
  doesn't count, while an edit to the structure or to a listed file (or
  its removal, or a link in its place) does. Then `mesh::unlisted` walks
  each recorded dir in the copy (reached through real dirs; a missing one
  holds nothing) and refuses any entry but a real dir that the list
  doesn't name, a regular file, a symlink or anything else, a `.git`
  included (`collect` never bundles one, yet a build reads it), and a
  recorded dir's parent that isn't a real dir: ``config root `<name>`
  isn't the signed config (v<N>): `<path>` was added to its copy here``,
  since a file dropped into a context would be built. A copy refused so
  is not stuck until the authority signs again: the daemon's refusal
  repairs it from the stored bundle (above), as does the next link-up.
  `stop` and `rm` aren't checked: they build nothing.
- **Following a control-plane change** ([control-plane
  swap](decisions.md#control-plane-swap)). A host follows a control-plane change
  (`Ctx::control_plane_changed`, `Shared::set_control_plane`: `control_plane` kept, every link ended so
  both ends redial saying it) only once the change has left it: cycling
  first would cut the links carrying it. The authority signs and stores
  (`changes::sign`), pushes over the links as they are, then follows
  (`changes::follow`, which also ends the links after a rotate of its own
  key). A host a `fleet.sync` moved sends the log on before answering and
  follows once the answer is written (`leave::After::ControlPlane`, applied after
  the answer as `After::Rotated` is; a sync that also rotated this host's
  key needs that one cycle only). A host the push misses learns at its
  next link's proof (`proof::control_plane_moved`).
- **Pushes.** After every change it signs, the authority sends its whole
  log to every machine it holds, registry and inbound (`changes::push`,
  `fleet.sync`). The receiver, from a member or an introduced peer,
  merges it as a link's handshake does (self-verifying; another fleet's
  log or a fork refused; `membership_api::sync`), and when that made its
  log newer, sends it on to every other machine it holds, not back to
  the sender: on a thread of its own once any moved `config` head is
  installed (above), or before its answer when the links end after it
  (a moved control plane, a rotated key: above). A host that
  takes nothing sends nothing on, so a push floods the connected graph
  once. A host not reached catches up at its next link's head comparison
  (`fleet::proof`). A push and its flood go over direct links only
  (`leave::call_on_within`), as the link reports do; every other
  membership call to a member goes over any path (`leave::call`: its
  link, else a route).

### Routing

A member reaches another it has no link to through members that have
one ([routed streams](decisions.md#routed-streams)).
Every member signs a report of its own links and the members flood
them, so each holds the fleet's [link graph](#link-graph); a client
connects to the daemon's `route-<member>.sock`, and the daemon opens a
[routed stream](#routed-streams) along the graph's paths in order, each
hop a peer link that's up. The stream's origin and destination prove
their keys to each other at its opening and agree its session, so the
destination serves it under its trust for the origin, never for a
relay, and relays carry its ciphertext whatever their own trust. Members reached only this way are
[routed machines](machines.md#routed-machines): calls, verbs,
terminals, forwards, placement and the `fleet.*` calls
(`leave::call`, `service::Handle::call_member`) reach them, and `AGENT`
behind the destination's grant ([AGENT](#agent)).

#### Link graph

The fleet's links are the members' own signed reports: the model in
`src/serve/fleet/graph.rs` (pure), how they travel in
`src/serve/fleet/reports.rs`.

- **A report** (`graph::Report`) is a member's trust, whether it's
  always on, each of its links (`LinkReport`: the peer, whether this
  member dials it, its `LinkState`, since when in unix ms), and `agent`,
  the members it grants its agent to. It's an
  identity `Statement` of kind `links` by the member's key over
  `graph::encode`: the fleet's genesis hash, then every field
  length-prefixed, so a report is one fleet's. Its version is
  `graph::next_version`, the time in ms unless that isn't past the last
  one signed (`sign_report`, which also puts the links in peer order and
  the grantees in name order, once each).
- **Taking one** (`Graph::apply`): only from a name that resolves, by the
  key that signed, to a member of the log or a held introduction
  (`proof::resolve`); a revoked key, a link to itself, two links to one
  peer, a payload not signed for this fleet are refused. `Seen` keeps
  versions per key: the report held is unchanged, an older one or another
  at the same version refused, and a refusal changes nothing.
  `Graph::prune` drops the reports whose member no longer resolves to the
  key that signed them (revoked, rotated, gone).
- **An edge is up** when the newer of its two ends' reports (by version)
  says the link is connected; a report not listing the other end says it
  isn't, one end's alone decides, and at equal versions either saying up
  is enough.
- **Paths** (`Graph::paths(stored, from, to, max_hops)`, `MAX_HOPS` 4,
  the header's TTL): every simple path over up edges through members the
  log or a held introduction names, each the hops after `from`, in the
  order to try: fewest hops (the direct link first), then fewest hops
  through members not always on (the destination not counted), then the
  longest up (its edges' newest `since` oldest), then by name.
- **This host's report** (`reports::Tracker`, pure) follows its machines'
  links (`Remotes`, `reports::links_of`): `dials` for an ssh machine (this
  host has a shell there), not for an inbound one; `since` when the link
  last came up or went down. A down link moving between `idle`,
  `connecting` and `unreachable` keeps the state first recorded, so a
  retrying link doesn't flap. A peer new or gone, a link up or down, or
  `dials` changed makes a report due `reports::DEBOUNCE` (1.5 s) later,
  later changes joining it; the control-plane link coming up, a `member.set`
  that changed `trust`, or an agent grant changed by `machines.set` or
  `machines.add` (`Published::republish`, which wakes the thread; the
  latter through `machines::api::Ctx::agent_changed`), makes it due at
  once.
  The report lists only peers the log or a held introduction names; its
  trust is `member.toml`'s, its grantees `member.toml`'s grants that hold
  now (`grants::granted_names` against the stored log), and it's always
  on when the daemon never idles out (keep-alive, or the control plane).
- **Sending it** (`reports::Publisher`, the `serve-fleet-graph` thread,
  woken by `service::Hooks::changed` through `Published::poke`): signed
  with `member.key`, taken into this host's own graph, and sent to the
  control plane as `fleet.report {statement, report}` while that link is up. The
  control plane takes it (`reports::report_call`: the sender's own report only).
- **Flooding** (`reports::Flood`). On every member, control plane or not, a graph
  change (its own new report, or newer reports taken from a
  `fleet.report`, a `fleet.graph` call or an exchange's answer) sends
  every report it holds on to each machine whose link is up, as
  `fleet.graph {reports}` over the direct link only (`leave::call_on`),
  as a `fleet.sync` floods the log: not back to the peer when every
  change since the last flood came from that one peer. Only a strictly
  newer report changes a graph, so a flood ends once every connected
  host holds the newest reports, and a member with no link to the control plane
  (or one whose neighbor's links changed after their first exchange)
  stays current.
- **Exchanges.** On each link that comes up, both ends send `fleet.graph
  {reports}` with every report they hold, and take the answer: every
  report the peer holds. `reports::graph_call` takes what's carried
  (each verifies by its signer's key whoever carried it, so a member with
  no link to the control plane gets the graph from a neighbor; a refusal, an older
  one included, is logged, not fatal) and answers the whole graph; a
  change floods on. A host's own report coming back from a
  peer moves its next version past it (`reports::take_into`).
- **Held in memory** (`Shared::graph`, `reports::Published`), never
  persisted: a restarted daemon starts empty and rebuilds from its own
  report and its peers' exchanges. Each take and each read prunes it
  against the log as stored then (`Graph::prune`), so a log change drops
  revoked, rotated or removed members' reports at the next use.
  `graph.get` answers it to local clients (`lent::admit` refuses
  `graph.*` over a link).

#### Routed streams

A routed stream is a link stream on its own channel, `ROUTE` (11,
`caps::ROUTE`; host-to-host only, the in-container helper never opens
or serves it), that reaches its destination through other members. Its
opening is `src/serve/fleet/route.rs`, over any byte pipe, on the key
proof's framing (`proof::write_raw`, `proof::read_frame`, `proof::Chan`:
a `u32` length, a tag byte, a message or a refusal, the body). Each
refuser writes its refusal naming itself (`route::refuse`), so the
origin reads which hop refused and why.

- **The header** (`route::Header`, the stream's first message, at most
  `route::HEADER_LIMIT`, 4 KiB): the destination, the origin, the inner
  channel, the path (the hops after the origin, ending in the
  destination) and a TTL, each field length-prefixed. `Header::new` sets
  the TTL to `graph::MAX_HOPS` (4). Every hop that reads it
  (`route::read_header`) checks it (`Header::check`): the channel is
  `API`, `PTY`, `TUNNEL`, `TRANSFER`, `ENDPOINT`, `CRED` or `AGENT` (answered by the
  destination's agent grant for the origin's key, never a relay's:
  [AGENT](#agent); a route carries no route), the TTL is 1 to 4, the path is 1 to 4 hops
  and ends in the destination, every name is a member name, and neither
  the origin nor any hop comes twice (a loop). `route::write_header`
  checks the same before writing.
- **Serving one** (`route::serve`): both ends of every peer link serve
  `ROUTE` (the dialed end's `fleet-link` through `link.attach {channel:
  "route"}`, the dialer in-process), each stream on a `serve-route`
  thread of the daemon's own (`Shared::serve_route`, counted in
  `Shared::channels` while it lasts), as this host's identity read then
  (`proof::Identity::load`). Each read of the opening waits at most
  `route::OPENING` (10 s). The header must have come from the link peer
  that sent it (`route::came_from`: the hop before this member on the
  path, its origin for the first hop), so a peer can't hand a stream on
  as if it came through another, nor have it sent back to itself.
- **A relay** (`route::relay_header`): it is on the path and not its
  end, the TTL covers the hops left from it, its next hop and the
  destination resolve in its log or held introductions
  (`proof::resolve`). The next hop must be a machine here, registered or
  inbound, whose link is connected (`Shared::route_next`; else the
  refusal says it has no link here, or the link's state and error); the
  relay connects that link's `fleet-<next>.sock` on `ROUTE`, forwards the
  header with the TTL one lower (`route::Hop`) and splices the rest
  unread both ways until both end (`route::splice`). Relaying isn't
  access: no trust table applies, so a `worker` member
  relays too.
- **The proof**, after the header (SIGMA-style: the key agreement
  takes no round trip beyond the proof's): the
  destination (`route::dest_side`) resolves the origin (a log member, or
  a held introduction, capped) and sends a challenge, a fresh ephemeral
  x25519 public key (`session::Ephemeral`, seeded from the OS RNG). The
  origin (`route::origin_side`) answers with its own ephemeral key, its
  member key and its signature, in `route::DOMAIN`
  (`devsandbox/route/v2`, apart from the link proof's), over the
  transcript (`route::transcript`: the fleet's genesis hash, origin,
  destination, channel, path and both ephemeral keys, the origin's
  first; not the TTL, which each relay lowers) and its role (`origin`).
  The destination checks the key is the one the origin's name resolved
  to (a revoked key says so) and the signature (`proof::check_proof`),
  then proves itself back the same way in its role (`destination`); the
  origin checks that key is the destination's, so a relay answering in
  its place is refused, and sends its verdict (empty, or a refusal).
  Fresh ephemeral keys on each side mean no recorded proof verifies
  again, and a relay that swaps either for its own breaks the signature
  over it. Each end refuses a peer's ephemeral key whose DH output isn't
  contributory (`Ephemeral::agree`: a low-order key), the origin before
  it signs. The destination comes out with `route::Routed` (the origin,
  its proven key, its introducer, the inner channel); both ends with the
  session's keys (`session::Keys`). A destination proves with the key a
  link would (`Identity::signer_for` its own log).
- **The session** (`src/serve/fleet/session.rs`): each
  end derives the keys from the DH output and the transcript
  (`Keys::derive`: HKDF-SHA256, the transcript's SHA-256 as salt, one
  key per direction with the direction in the info, so a record
  reflected to its sender doesn't open), and every byte of the inner
  channel after the verdict is a sealed record (`session::Sealer`,
  `session::Opener`): a `u16` length, then a ChaCha20-Poly1305
  ciphertext of at most `session::MAX_RECORD` (16 KiB) of plaintext, its
  nonce the direction's record counter (from 0, never wrapping), its type (data or end) its
  associated data; the type follows from the length, an end record
  being the only empty one. Each direction ends with an end record:
  `session::pump` turns a plaintext EOF into an end record and a
  half-close of the sealed side, and an end record read into a half-close
  of the plaintext side, the stream's clean end. A bare EOF,
  a record that doesn't authenticate (altered, dropped, reordered,
  replayed or reflected) or a byte after the end is an error that tears
  both directions down (`session::pump`: it opens the sealed side into
  the plaintext one on a `route-session` thread and seals the other
  way on the caller's), never a half-close. The
  session's ends are the two daemons: the origin's `Shared::serve_routed`
  pumps between the client's connection and the stream, the
  destination's `Shared::serve_route` between the stream and one end of
  a socket pair whose other end its inner channel's handler serves, on
  the `serve-route` thread. Handlers and relays are as for a direct
  link's streams; a relay carries ciphertext only, and can't read,
  change, inject into, replay or redirect a stream. Direct link streams
  carry no session: ssh secures them.
- **The destination** serves the inner channel
  (`Shared::serve_channel`) as one of the origin's own streams: its
  `Peer` is built as a direct peer's (`Shared::fleet_peer`: the proven
  key, its introducer, so a capped origin stays capped, its fleet root
  `fleet/<origin>/`, the daemon's env) with no agent, under this host's
  trust table for the origin.
- **The origin** over a link (`route::open`): a `ROUTE` connection to its
  first hop's `fleet-<hop>.sock`, the header, `route::origin_side`, its
  reads within one budget together (`route::Until`); it returns the
  stream and the session's keys, the inner channel's bytes (for `API`,
  the hello as over a link) carried sealed through them.
- **The requester** (`src/serve/fleet/routes.rs`): the
  daemon (with a `member.toml`) binds `route-<member>.sock`
  (`endpoint::route_socket`) in its socket dir for every member its graph
  names (`Graph::members`) that its log or held introductions know, but
  itself and those it has a link up to (`routes::wanted`; a connected
  link's `fleet-<member>.sock` is there). The `serve-routes` thread
  (`routes::Routes`) binds and unbinds them (`link::Socket`, the newest
  binder wins) whenever the graph changes or a link moves
  (`reports::Published::on_change`, called on its `poke` from the machine
  links' `changed` hook and on every graph change), and sweeps the
  `route-*.sock` a dead daemon left when it starts (under the start
  lock). Each connection names its channel first, as on a
  `fleet-*.sock` (`link::read_channel`), and is served on a
  `serve-routed` thread counted in `Shared::channels`
  (`Shared::serve_routed`): the channel and names are checked once
  (`Header::check`), then `Graph::paths` from this host to the member
  are tried in order (`routes::first_open`, `Shared::open_routed`): a path
  whose first hop has no connected link here is skipped, the others
  opened with `route::open` as this host's identity read then (its key
  as a link proves it, `Identity::signer_for`), each attempt within
  `routes::ATTEMPT` (5 s) and all of them within the machine links'
  handshake wait (`service::Timing::handshake`, a client's hello waiting
  as long); a refusal, a timeout or a failed connect is the next path's
  turn. The first that opens is pumped to the connection through its
  session (`session::pump`). None opening, the failures are logged in path order
  (`routes::failure`: ``no path to `<member>` opened: via <hops>: <why>;
  …``, or ``no path to `<member>` in this host's link graph``); an `API` client gets
  that as the error answering its hello (`routes::refuse_api`, code
  `failed`, after reading the hello line), an `ENDPOINT` or `CRED` one
  a refusal answering its request (`endpoint::refuse`, `cred::refuse`),
  any other channel's connection is closed. Once open, a stream stays on its path.

### Trust

`member.toml`'s `trust` is this member's own setting, changed only on it:
`devsandbox machine trust [worker|full]` (`commands::machine::trust`) is
`member.set {trust}`, or `member.get` without an argument, printing the
trust (under `full`, with a note that remote callers get this host's
whole API; under `worker`, a warning when this host is
[exposed](#exposure)); `--machine` refuses it with the rest of `machine`
(`serve::machines::cli::machine_use`). It is read for every request a
remote caller sends (`lent::Reach::load`), so a change applies to the
next one. It applies to every link peer alike, whichever end dialed.
`worker` is the default: a remote caller reaches this host's own roots
and its fleet root
through the [trust table](#the-trust-table), placed
work under the [worker policy](#worker-policy). `full` gives it the API a
local client has (but `member.*`, `membership.*`, `graph.*`, `link.*`
and `links.*`), lifts the worker policy
(`worker_policy::Policy::detect` answers none) and takes a control plane's dev
builds ([Versions](#versions)).

#### Exposure

`worker` protects this host from the other machines inside devsandbox,
not from an ssh into it: a machine that dials it has a shell here and
could rewrite `member.toml`. `graph::exposure(graph, stored)` (pure, over
the [link graph](#link-graph)) says where that bites: the control plane is exposed
(chain `[control_plane]`); so is every member an exposed one dials, and every
`full` member (by its report) an exposed one reaches, to a fixed point.

- **Dials**: either end's report says so (the dialer's `dials`, or the
  dialed one listing it with `dials` false), whatever the link's state: a
  configured ssh link is a standing shell credential while down, and an
  exposed member leaving a link out of its own report doesn't hide it
  while the dialed one's lists it.
- **Reaches**: a chain of links in any state (either end listing it)
  within `MAX_HOPS` (a routed stream's TTL), through members the log or a
  held introduction names: a down link comes back on its own, so the
  answer doesn't flicker with link state. A `full` member gives its whole
  API to any caller, so an exposed caller controls it. An agent grant
  (a report's `agent`) doesn't count.
- **Chains**: the steps from the control plane, each member dialing or reaching the
  next (`[box, lap]`: box dials lap), the fewest steps, ties to the
  smallest chain by name. Revoked and unknown members never appear;
  outside a fleet's log, or before its control plane is added, nothing is exposed.

`graph::exposed_workers(graph, stored, me)` keeps the members that
exposure makes `worker` buy little for: a chain of two or more (the control plane's
own `[control_plane]` warns of nothing) and `worker` (or no report: the default),
a `full` one being exposed by design; `me` puts this host's trust as
`member.toml` has it now over its report's. Its chain's last but one
(`graph::dialer`) is the machine with a shell there. Each host computes it
from its own graph (`Shared::exposed_workers`): `member.get`'s
`exposed_by`, `machines.list`'s and the federated snapshot's machine
entries' `exposed_by` (`machines::api::Ctx::exposed`; `snapshots::merge`
sets it on every entry, a control-plane view's lifted ones included).
`devsandbox machine trust` prints a `warning:` on stderr while
`exposed_by` is set (`commands::machine::exposure_warning`), naming the
machine that dials this host and the chain; `machine ls` and the
Machines tab mark the row `exposed via <dialer>` (`graph::exposed_note`).

### The trust table

Every connection has a table (`daemon::Table`): `Full` for local clients,
`Peer(Peer)` for a link peer's `API` stream: a `link.attach {channel:
"api"}` connection on the dialed end, an `API` stream `Shared::open_lent`
hands the daemon on the dialer, and a routed `API` stream's at its
destination, whose `Peer` is the stream's proven origin
([routed streams](#routed-streams)). A `Peer` (`fleet::lent::Peer`) is who it
is (the peer's machine name, for the log), its fleet root (canonical),
the env its verbs get (this host's own, the daemon's
`Shared::peer_env`; a `Peer` without one, only in tests, keeps a verb's
as sent), the member key its link proved (`Peer::key`, from
`proof::Proven`; `None` only in tests) and its introducer while it's held
as an introduction (`Peer::introduced_by`: capped). The
`PTY`, `TUNNEL` and `ENDPOINT` streams have no table: `fleet::pty::serve`,
`fleet::tunnel::serve` and `fleet::endpoint::serve` read the same `Reach`
for their `Peer` and gate the instance (and the root, for the first two)
against it ([PTY](#pty), [TUNNEL](#tunnel), [ENDPOINT](#endpoint)). For each request on a `Peer` connection the daemon reads
a `lent::Reach` from this host's files (`Reach::load` over
`Shared::reach_files`: `member.toml` and `state.toml`, the home):

- **`trust`**, `member.toml`'s; no file (or no data dir) is `worker`. A
  `member.toml` that doesn't load fails closed: `worker`, no picked roots,
  the error logged.
- **Own roots** (`Reach::own`): `lent::listed_roots`, what `roots.list`
  answers: `lent::own_roots` (every `config_dir` in `state.toml`,
  `~/.devsandboxes` and the signed configs' copies) and `member.toml`'s
  `roots`, canonicalized where they exist; those are written
  by `devsandbox machine roots add` (`commands::machine::roots`). Placed instances'
  config roots are in `state.toml` too. A `state.toml` that doesn't load
  is taken as no instances, the error logged.
- **The fleet root**, the `Peer`'s: `fleet/<peer>/` in the data dir
  (`lent::peer_fleet_root`).

`Reach::admits` takes a canonical path that is under the fleet root or
exactly one of the own roots (a dir nested in an own root isn't one);
`Reach::admits_recorded` the same for a recorded `config_dir` (canonical
when it exists, never with a `..`). Every gate below uses it.

Each request goes through `lent::admit` at the top of `handle`, before
any dispatch. Under either trust `member.*`, `membership.*`, `graph.*`,
`link.*`, `links.*`, `placements.*`, `access.*`, `credentials.*`,
`web.*`, `webPairing.*` and `webDevices.*` are `denied`, and so is a
`subscribe` naming the `access` or `web` topic: this member's own
settings, membership log, link graph, links, placements, brokered
credentials with their permission requests, and its web dashboard's
server, devices and pairing requests are its local clients' only.
A call naming an instance [on the host](../instances/lifecycle.md#on-the-host)
is `denied` as well (`lent::refuse_on_host`; `not-found` when the peer
doesn't reach its root), but for `sessions.*` from one with
[the permission](#host-terminals), and a peer's `run` can't make one.
A peer's `run` with `place` is `denied` too (`lent::admit_placed`): only
this member's own user places, so a peer never makes this host the home
of a placement, whose credentials would be this host's. A peer's `run`
with `placement` is admitted only into that peer's own fleet root here
(the root canonicalized), the one its placed runs move into. The daemon
holds the same rule at dispatch (`daemon.rs` `placement_from`,
`placed_run`): a local client's `run` with `placement` is `denied` (only
a placer's daemon sends one, over its link), and `placed_run` places for
a local client only.

`fleet.*` (a removal from the fleet: *How a machine leaves*, at the top;
a member's placed run) goes by the key the caller proved, not by trust:
`daemon::fleet_call` takes it before the table, through
`lent::admit_fleet` (pure, over the method, its params, the `Peer` and
`lent::Log`: this host's stored log and held introductions,
`membership.json` read per call, its own member name and its own key).
Over a routed stream the `Peer` is the stream's proven origin
(`daemon.rs` `serve_route`), never the relay, so these calls are judged
by who sent them whichever path they took.
`fleet.leave` and `fleet.forget` are admitted only from the log's control plane,
its name and its key there both (the control plane's name over another key, or the
control plane's key under another name, is `denied`), and only after a revoke:
`leave` once the log revokes this host's own key, `forget {name}` once
it revokes `name` (`Log::revoked_name`); `fleet.rm` and `fleet.place`
only on the control plane (the log's control plane is this host's name), from a member of
the log by its name and key, `fleet.rm {name}` only of the member itself
(leaving) or of one the log revokes; `fleet.place` also from a held
introduction's name and key, but an introduced member's `fleet.rm` is
`denied` (capped: it changes no one's membership).
`fleet.propose` is admitted only on the authority (this host's name and
key the log's authority's) and from a member of the log, never an
introduced one; `fleet.sync` from a member or an introduced peer
([Approvals and pushes](#approvals-and-pushes)); `fleet.report` only on
the control plane, from a member of the log or a held introduction's name and key,
and `fleet.graph` anywhere from a member or an introduced peer
([Link graph](#link-graph)). A local client, a peer
that proved no key and a host in no log are `denied` all of them (a
local client uses `machines.rm` / `machines.unlink` /
`membership.approve`); `admit` itself refuses `fleet.*` should one reach
it.

Under **`full`** that's all: the request runs as a local client's would,
any root, any instance, no filter on its answer or its pushes, except
that a verb's `env` is still replaced when the `Peer` has one, and a hello
never hands the daemon off (below). Under **`worker`**:

- **`decide`** (pure, over method and params) lets through `hello`,
  `subscribe` / `unsubscribe` with only the `instances` and `roots`
  topics (`roots` says no more than `roots.list`),
  `instances.watch` / `unwatch`, the quick calls
  (`machines::forward::QUICK`), `capacity.get`, `code.haves` (about the
  caller's own fleet root), `mesh.folders` (its `root` an installed
  copy, [Approvals and pushes](#approvals-and-pushes)), `instances.fetch`
  (fetch-back, below),
  `roots.list` (read-only), `open.deliver` (a URL for this host's desktop: [Opening
  URLs](#opening-urls)) and the verbs (`verbs::is_verb`) but `gc`. It refuses
  (`denied`) any request with a `machine` param or `machines: true`
  (nothing federates past the member) but an `instances.watch`'s, which
  the daemon serves on the control plane only ([Control-plane mode](#control-plane-mode)), `gc` (host maintenance: it reaps
  services and the host's agent links, not one root's instances), and
  every other method:
  `machines.*`, `shutdown`, `helper.call`, `forwards.*`,
  `bridges.ensure`, the Inbox, each refusal naming `devsandbox machine
  trust full` as what opens it. Refusals are logged.
- **Paths**: a `root` or `dir` param must be absolute, have no `..`, and
  canonicalize (symlinks resolved) to a path the reach admits
  (`lent::confine_path`); it is rewritten to the canonical path. A path that
  doesn't exist is `not-found`, except an unwatch's, checked as written.
  `open.deliver`'s `root` is the exception, passed as it came
  (`lent::Gate::Open`): it is the caller's path, the instance being
  there; under both trusts the daemon's own check gates it (only an
  instance this host attached to on the caller, [Opening
  URLs](#opening-urls)).
  `instances.list`, the watches, `sandboxes.*`, `services.get`, `config.*`,
  `sessions.*` and the verbs must carry theirs. `config.migrate` and
  `config.ack` edit a config, so their `root` must be under the fleet
  root: an own root's is `denied`, naming `machine trust full`.
- **Instances**: an `instance` (exact name or id, `sessions.*`' and
  `instances.rename` / `setProfile`'s included: `lent::instance_keys`), `instances.procs`'
  `instances` and the `containers.*` `container` must be an instance whose
  `config_dir` the reach admits (`lent::lent_instances`, from
  `state.toml`), else `not-found`; a `containers.*` `container` may also
  be a service container of those roots (its `devsandbox-svc-<project>-`
  name). A verb's `instance` is resolved as the
  CLI resolves it (`commands::instance_matches`), and every match must be
  lent; `rebuild` / `start` / `stop` / `rm` must name one, or carry
  `all`: `--all` is every instance in `state.toml`, not the root's, so
  it is admitted only while the reach admits every one of them (an
  instance without a recorded `config_dir` stops it, `denied`).
- **Fetch-back**: `instances.fetch`'s `instance` (name or id) must be
  an instance whose `config_dir` and `folder` both canonicalize under
  the caller's fleet root (`lent::fetch_in_fleet_root`), else
  `not-found`: never one of this member's own roots, even one the
  caller's quick calls reach. The check is on
  those recorded paths; where the folder's `.git` (or its `commondir`)
  points is `host_git`'s to follow. Under `full`, any instance; the
  bundle goes under the caller's fleet root either way.
- **Env**: a verb's `env` is replaced by the `Peer`'s when it has one:
  the daemon's own process env (`verbs_client::caller_env`,
  `Options::peer_env` in tests), never what the peer sent, its
  `SSH_AUTH_SOCK` the peer's relayed agent (`Peer::agent`:
  `agent-link-<peer>.sock`) while that socket answers.
- **Answers and pushes**: a snapshot lists every instance in `state.toml`,
  whatever its `dir`, so `instances.list` answers and every
  `instances.snapshot` pushed to the connection (`Pending::reach`: the
  notifier reads the reach per push, outside the pending lock) are
  cut by `lent::filter_snapshot`: instance rows whose `root` the reach
  admits, their names alone in services' `used_by` and in
  `thread_children`, their ids alone in `isolated` services' `containers`
  (whose names carry the instance id). Rows tagged `machine` (a control plane's
  federated push: other machines' rows, their `root` a path there) aren't
  this host's and stay as they are, so is `machines`; the asking peer's
  own were left out by the merge. `instances.resolve`'s matches are cut the same way
  (`lent::filter_answer`); none left is `not-found`.

**Hello** on a `Peer` connection never hands the daemon off, whatever
version it says and even with `force`, under either trust: only a local
client's newer binary (or this user's forced hello, [Versions](#versions))
replaces it.

**`link.attach {peer, channel, key, introduced_by}`** turns a `Full` connection into one
stream of a link peer's: a `fleet-link --peer` sends it first on each
stream it hands its daemon ([peer links](#peer-links)). The daemon
(`daemon::link_attach`) takes it only from a `Full` connection of its own
user (`endpoint::peer_is_own_user`); `lent::attach_params` wants `peer`
(at most 255 bytes, no control characters, and a machine name,
`machines::check_name`, since it names a directory) and `channel`, one
of `api`, `pty`, `tunnel`, `transfer`, `agent`, `route`, `endpoint`,
`cred` (`lent::Channel`; required), `key`, the member key the link proved (required: no fallback)
and `introduced_by`, its introducer when held as an introduction
(`lent::Attach`). The peer is `Peer { name: peer, fleet_root:
Some(<data>/fleet/<peer>/), env: Some(<the daemon's env>), agent:
Some(agent-link-<peer>.sock), key: Some(key), introduced_by }`. It is one-way: a second `link.attach`
is `link.*`, which the table refuses. It logs `connection N: <channel>
stream from <peer>, trust <t>` and answers `{ok, trust}`. `api` switches
the connection in place to `Table::Peer`, its pushed snapshots filtered
from then on (`Pending::reach`, as `Shared::spawn_conn_as` sets it for
the dialer's `API` streams). Any other channel sets `ConnState::handoff`: once the
answer is out, `serve_conn` ends its loop, the connection leaves `conns`
(so the drain no longer cuts it) and its stream, `BufReader::into_inner`
with nothing read past the line and its write timeout cleared, goes to
`Shared::serve_channel`:

- `pty` → `fleet::pty::serve`, `tunnel` → `fleet::tunnel::serve`, each
  gating the root and instance on the peer's reach; `endpoint` →
  `fleet::endpoint::serve`, gating the instance on it;
- `transfer` → one `fleet::transfer::Receivers::receive` over
  `fleet::code::receivers` of the peer's fleet root;
- `agent` → `fleet::agent::answer` with `Options::host_agent`'s agent
  while this host's `member.toml` grants it to the key the peer proved
  (`daemon::agent_for`), else none (`NOT_SERVING`, then the close):
  this host's agent gated by its own grant ([machine agent
  relay](decisions.md#machine-agent-relay)), whichever end dialed.

Each runs on a thread of its own, counted in the `clients` holders
(`Shared::channels`) until it returns. The wait-for-answer rule: the
client sends nothing after the attach line before it read the answer, so
the daemon refuses (`invalid`) an attach whose connection reader already
holds bytes past the line (`ConnState::buffered`), and one on a
subscribed connection (its notifier could still write past the answer).

### PTY

A terminal into a lent instance over the link: each `PTY` stream a link
peer (the caller) opens is one session attach (or the helper's session
client where its daemon can't attach: *Session client*; a piped exec:
*Pipe mode*; a tty exec without a helper: *Tty fallback*; a service
container's terminal: *Service terminals*, all below), the serving host's
daemon calling the instance helper's `session.attach` itself over its
bridge (`HelperClient::call_with_input`): no `exec -it`, no client
in the container. The stream carries `rpc` records
(`src/devsbd/rpc.rs`, [protocol](../helper/protocol.md)), and
`fleet::pty::serve` relays them; it parses none past the header.

- **The header** is the caller's first record (within 30 s): a `call` of
  `session.attach` (`pty::METHOD`) whose params are `{"root": <abs
  config root>, "instance": <exact name or instance id>, "session":
  <id>, "create"?: {"argv"?: [...]}}` (`pty::parse_header`). The session
  id must pass `control::valid_run_id`. No `create` (or `null`) attaches
  only; `create` creates the session unless it exists, then attaches,
  running `argv`, or the login shell (`exec::SHELL_FALLBACK_CMD`) when
  `argv` is absent or empty.
- **The gate** (`pty::gate`, pure but for canonicalizing `root`):
  `root` confined as an `API` request's is (`lent::confine_path` over
  the link's `lent::Reach`, read per stream: under the fleet root or an
  own root under `worker`, any root under `full`); the instance found by
  exact name, else by id, among the lent ones (`lent::lent_instances`)
  whose config root is under `root`. Then `pty::decide` (pure) picks the terminal from whether the
  instance has the helper (`Instance::devsbd_arch`) and whether it offers
  `session.attach` (`HelperClient::offers`): offered, the attach below
  (`pty::Terminal::Attach`); no bridge up, `not-running`; a helper whose
  daemon doesn't offer it (`session.attach` is `needs_root`: a
  `containerUser` instance, or an older helper), the *Session client*,
  with `create` or without; no helper, the *Tty fallback* for a header
  with `create`, and for an attach-only one `no-session` (nothing
  resumable exists), its message saying the instance's terminals over
  the link aren't resumable.
- **The attach**: `session.attach {id, create?: {argv, cwd, env, user?}}`
  (`pty::attach_params`), `create` as an exec into the instance runs
  (`exec::exec_context`, which `exec_argv_with` builds its argv from too:
  the workspace, the remote user when set, `Instance::exec_env` then
  `SSH_AUTH_SOCK`), caller `fleet control plane <peer>`. It queues behind the
  container's `helper::MAX_CALLS` like any call, abandoned if the caller
  hangs up meanwhile.
- **Records**: caller → server `stdin`, `resize`, `stdin-eof` (any other is
  ignored, as the helper ignores it), into the call's `Input` on a thread
  of their own; server → caller the helper's records unchanged: `stdout`…,
  then exactly one end record, `exit` (`128 + n` for a signal) or
  `error {code, message}` with the helper's code (`no-session`,
  `detached`, `version`, `bad-request`, `failed`). After it the server
  closes the stream.
- **Hang-up**: the caller closing its end cancels the call; the session
  lives on in the container (detached), for a later attach. Nothing more
  is written.
- **Refusals and losses** are one `error` record and the stream's close:
  `bad-request` (no or a malformed header, a relative `root`), `denied`
  (`root` outside the fleet root; logged), `not-found` (no such root, no
  such lent instance in it, a service it doesn't use), `not-running` (no
  live bridge to its helper), `no-session` (attach only, without a
  helper), `unsupported` (the helper stopped offering
  `session.attach` between the check and the call), `failed`
  (`state.toml` or the config doesn't read, the helper couldn't be asked,
  a terminal couldn't be spawned), and `lost`: the attach ended without an end record
  (the bridge or its call broke), so the caller can't tell how the session
  is, only that the attach is gone.

**Pipe mode** is a `PTY` stream for an `exec` without a tty: no session,
no helper, a `<runtime> exec` on the serving host with its stdio piped.

- **The header** has `"pipe": {"argv": [...], "interactive"?: bool}`
  instead of `session` / `create` (`pty::Mode::Pipe`; with either of
  them, or without a command in `argv`, it is `bad-request`: the caller
  sends the login shell itself). `interactive` is `exec -i`: whether the
  caller's stdin is forwarded.
- **The gate** is `pty::gate`'s, without the helper: the root confined,
  the instance lent and under it; nothing is asked of a helper (an instance that isn't running is the runtime exec's own
  error, on `stderr`).
- **The exec** is `pty::runtime_exec` of a `pty::Target::Instance`: the
  runtime's `exec_argv_with(instance, interactive, false, argv,
  host_agent)`, the same argv a local `exec` without `-t` runs (`-i` when
  interactive), its stdin the caller's or empty, its stdout and stderr
  piped. The daemon passes `runtime_exec` to `pty::serve` as a
  `pty::ExecCommand` (a pipe's and a tty's argv alike); tests pass a
  program of their own.
- **Records** (`pty::run_pipe`): caller → server `stdin` into the exec's
  stdin, `stdin-eof` closing it (anything else ignored); server → caller
  its stdout as `stdout` and its stderr as `stderr` records (up to 64
  KiB each), then, once it exited and both pipes are drained, one `exit`
  (`pty::exit_record`: its code, or `Exit::Signal` for the signal that
  killed it); a spawn or wait failure is `failed`. Then the server
  closes the stream.
- **Hang-up**: the caller closing its end before the exit kills and reaps
  the exec; nothing more is written. The caller's end closes when its own
  stdout's reader went away (`| head`): `pty_client::attach` then ends
  as `SIGPIPE` (exit 141, no note), as a local exec would.

**Session client** is a session header's terminal for an instance whose
helper's daemon doesn't offer `session.attach` (`pty::Terminal::Client`):
the helper's own session client through `<runtime> exec -it` on the
serving host under a host pty, what a local tty exec of the instance
runs, so it is resumable without a root daemon.

- **The exec** is `pty::runtime_exec` of `exec_argv_with(instance, true,
  true, command, host_agent)` with `command` `pty::client_command`: with
  `create`, `exec::session_new_command(id, argv)` (`argv` the header's
  `create.argv`, else the login shell; a live `id` attaches instead),
  without, `exec::session_attach_command(id)`. As the container user, in
  the workspace, with the exec's env, as for a local exec. Spawned and
  relayed as the *Tty fallback* below (`pty::spawn_tty`, `pty::run_tty`),
  without the note.
- **The end** (`pty::client_exit_record`): the client's
  `NO_SESSION_EXIT` / `DETACHED_EXIT` / `VERSION_EXIT` (250 / 251 /
  252) become the `no-session` / `detached` / `version` error record an
  attach ends with, with an empty message: the client printed its note
  into the pty already, so the caller got it as output and
  `pty_client::exit_of` adds none. Any other code or a signal is
  `pty::tty_exit_record`'s `exit`; a program's own 250-252 read as the
  client's, as for a local session exec.
- **Hang-up**: as the *Tty fallback*'s, which kills the runtime's exec
  client only; the session runs on. The session client it leaves in the
  container is displaced by the next attach (`detached` to it, the
  supervisor's takeover), as after a dropped ssh, so the caller's
  reconnect re-dial (attach only) reaches the same program.

**Tty fallback** is a session header's terminal for an instance without
the helper (`pty::Terminal::Tty`): `<runtime> exec -it` on the serving
host under a host pty, not resumable.

- **The exec** is `pty::runtime_exec` of `exec_argv_with(instance, true,
  true, argv, host_agent)` (the local tty exec's argv; `argv` the
  header's `create.argv`, else the login shell), spawned on a fresh host
  pty (`pty::spawn_tty`: portable-pty, 80×24 until the first `resize`, as
  the dashboard's tabs spawn theirs). The session id is unused: nothing
  is resumable. An instance that isn't running is the runtime exec's own
  error, on the terminal.
- **Records** (`pty::run_tty`): first one `stderr` record,
  `this terminal isn't resumable (no helper): a dropped link ends it`
  (`pty::TTY_NOTE`, ending `\r\n`: the caller's terminal is raw by
  then), then the pty's output as `stdout` records; caller → server
  `stdin` into the pty, `resize` onto it (`MasterPty::resize`;
  `stdin-eof` and anything else ignored); once the child exited and the
  pty's output is drained, one `exit` (`pty::tty_exit_record`: its code,
  or its signal, mapped back from portable-pty's `strsignal` name). Then
  the server closes the stream.
- **Hang-up**: the caller closing its end first kills the child
  (portable-pty's `kill`: SIGHUP, then SIGKILL after a grace) and reaps
  it; nothing more is written. The pty's writer is dropped only after
  that: portable-pty's drops type a newline and EOF into the pty, which a
  session client would relay to its program. A lost link is that hang-up
  too, so the caller's reconnect re-dials an attach, answered
  `no-session`.

**Service terminals** are a `PTY` stream into the container of a service
a lent instance uses (`exec --service`, the dashboard's service tabs):
the same tty exec, never a session.

- **The header** has `"service": <name>` and a `create` (`{"argv"?}`,
  required: there are no service sessions) alongside `root` and
  `instance`, without `session` or `pipe` (`pty::Mode::Service`; else
  `bad-request`).
- **The gate** is `pty::gate`'s for the instance (it scopes the
  service), then `pty::service_container`: the config read from the
  instance's own config root, the service one its sandbox uses, and the
  container named on the serving host by the service's scope
  (`port::service_container_for`, as the forwards name it:
  `isolated_service_container` by the instance's id, or the global
  `service_container`), never by the caller. Not used by it, or no such
  service: `not-found`.
- **The exec** is `pty::runtime_exec` of a `pty::Target::Service`:
  `<runtime> exec -i -t <container>` and the command, else the login
  shell (the dashboard's local service tab's argv), under a host pty;
  records and hang-up as the *Tty fallback*'s, without the note.

`sessions.list` / `sessions.rm` ([api](../../reference/api.md#sessions))
are quick calls, admitted on the `Peer` table with the instance rule
above; the session list and removal go through the helper's
`session.ls` / `session.rm`.

**The caller's end** (`fleet::pty_client`) is a CLI process on the
calling host, not its daemon: a tty `exec` on the machine
([machines](machines.md#the-cli-clirs), `cli::dials`), or the
dashboard tab that runs one. Each dial (`pty_client::dial`) connects to
the machine's `fleet-<name>.sock` in this user's socket dir for `PTY`
(absent: the link is down), sends the header (`pty_client::header`: the root and
exact name resolution found there, the session id, `create` on the first
dial only), puts the terminal in raw mode (crossterm's, restored by a
guard on every return and an unwinding panic) and relays
(`pty_client::attach`, the terminal injected): the size at once and
whenever it changes, looked at every `pty_client::SIZE_POLL` (200 ms) as
the helper's own session client does rather than on `SIGWINCH`; stdin as
`stdin` records (polled, so the relay stops without a byte to read),
its EOF `stdin-eof`; `stdout` records to stdout until the end record,
then the stream is closed. The end becomes the exit code an ssh dial
would give (`pty_client::exit_of`), so the CLI's `Reconnect` and the
dashboard's `Redial` apply unchanged: `exit` its code (`128 + n` for a
signal; 255 as 254 under `--reserve-255`); `no-session` 250, `detached`
251, `version` 252 (`cli::NO_SESSION_EXIT`, `DETACHED_EXIT`,
`VERSION_EXIT`) with the helper's note after `devsbd session: ` (none
for an empty message: a *Session client*'s note came as output);
`lost`, a stream that ends without an end record, and an absent socket
255; the other refusals (`bad-request`, `denied`, `not-found`,
`not-running`, `unsupported`, `failed`) `pty_client::REFUSED_EXIT` (1)
with `error: <message> (<code>)`, which no loop retries.

A service dial (`pty_client::Mode::Service`, `exec --service` on the
machine: `cli::service_mode`) is a session dial's terminal (raw mode,
size) with the service header, never re-dialed: its 255 is reported
once. A fallback terminal's note comes as a `stderr` record, written to
stderr as any is.

A pipe-mode dial (`pty_client::Mode::Pipe`, a non-tty `exec`:
`cli::pipe_mode`) is the same dial without the terminal: no raw mode, no
size; stdin read and sent (its EOF `stdin-eof`) only when interactive,
else not read at all (`pty_client::Terminal`'s `input` `None`);
`stdout` records to stdout, `stderr` records to stderr; the same
`exit_of`. It never goes through the reconnect loop: its 255 (a lost
link, or `lost`) is reported once, with its line.

Every stream with a terminal that started (a session, a service terminal
through its instance) is its instance's latest attach on the serving
host, from the stream's peer (a routed stream's proven origin, never its
relay), until it ends (*Last attach*); a refused one isn't, nor a piped
exec (a script's, an agent's: no user at it). The calling CLI holds the
matching record on its own host for the dial's length; a piped one
records nothing there either (`machines::cli::records_attach`), so the
two sides always agree.

### Host terminals

A terminal or an `exec` in an instance [on the
host](../instances/lifecycle.md#terminals-from-elsewhere), while this host's
`member.toml` has a `[[host-terminals]]` grant for the peer's key
(`fleet::grants::holds`, over `Peer::key`: the key its link proved, a routed
stream's its origin's, so neither a relay nor an introducer lends its own).

- **The gate** is `pty::gate`'s, then `host_terminals::check`: `denied` with
  what would allow it, or that nothing does without the OS's sandbox. It
  opens a `pty::Target::OnHost`.
- **The program** is this binary's `exec --from-elsewhere sandboxed`
  (`pty::on_host_exec`), which decides again from the record: under a pty for
  a session, new or attached, its stdio piped for a pipe. Records, exit and
  hang-up are those of the *Tty fallback* and of *Pipe mode*; the session
  outlives the stream.
- **Withdrawal.** `pty::Allowed` follows `member.toml` and `membership.json`
  while the stream runs. Once the grant no longer holds, the `exec` is
  killed, the caller gets `denied`, and the stream is closed.
- `serve.log` gets who and which instance.

### Last attach

Every daemon keeps in memory who attached to what, last
(`serve::attaches::Attaches`, one per daemon): what routes an instance's
`open` records to the member whose user is at it, and what that member
checks before opening one for an instance on another host. Two maps under
one lock:

- **Inbound**, on the instance's host, per instance id: the
  `attaches::Origin` of the latest attach to begin. A `PTY` stream with a
  terminal (`fleet::pty::serve`) is `Origin::Member` of its peer; a local `exec`
  with a TTY (`exec --service` too), a dashboard terminal tab (a
  `devsandbox exec`) and `devsandbox vscode` are `Origin::Here`, through
  `instances.attach` ([api](../../reference/api.md#instancesattach)); a
  non-tty `exec` (a script, cron, an agent) records nothing, so it never
  takes the user's opens. The latest begin wins:
  the same origin as the latest joins it, another replaces it, and an
  older origin's attaches ending later never clobber the newer one's (each
  `attaches::Guard` keeps the epoch it joined). It counts while one of
  its attaches is live or the last ended less than
  `open::OPEN_ATTACH_WINDOW` ago (`Attaches::latest` at the current time):
  past that a member would refuse the instance's opens, so they open
  here. Never pruned: one entry per instance id attached in the daemon's
  life.
- **Outgoing**, on the attaching host, per `(machine, instance)` as the
  CLI named them: live attaches, or when the last one ended
  (`Attaches::attached_out`, within a window: `open::OPEN_ATTACH_WINDOW`,
  10 min). An `instances.attach` with `machine` records one: the CLI's
  `PTY` dials to a machine with a terminal
  (`machines::cli::resolve_and_route`) hold it on a daemon connection of
  its own (`client::attach_hold`), the one that resolved the instance
  dropped first. Entries ended past the window are pruned on each begin.

A record lasts while its guard does: a `PTY` stream's until `serve`
returns, an `instances.attach` until its connection hangs up
(`client::attach_hold` holds one around a local TTY exec; `vscode::launch`
begins and ends one at once, as `code` runs detached). The CLI's calls
are best effort: no daemon start, no handoff (its hello says 0.0.0), a
short wait, silent. Such an attach-only connection holds nothing: it's no
`clients` holder and a drain cuts it without waiting
([role.md](role.md#holders-and-idle-exit)), ending only the record. A
successor daemon starts with no records.

### Opening URLs

A container's `open` record (docs/architecture/helper/bridges.md,
*Opening URLs*) opens where the user is: on the member of the
instance's [last attach](#last-attach). The bridges' opener is
`serve::opens::opener`; per record, on a thread of its own, the instance's
host:

1. **Prepares** it (`open::prepare`): the instance found in `state.toml`
   by id, the profile to send (`open::profile_to_send`: the instance's,
   none when the config no longer allows it, with the drift warning), its
   state key and config root. An authorize URL of a brokered claim the
   instance holds is rewritten here, or refused: never routed, one
   `serve.log` line and a refused `opens.done`
   ([brokered login](../credentials/broker.md#brokered-login)); a placed
   instance's is rewritten or refused by the member that placed it, over
   [`CRED`](#cred)'s `open`, then routed here.
2. **Routes** it (`opens::route` over `Attaches::latest`): nothing
   attached yet (or a member's attach that ended the window ago or more),
   or this host's own attach last → opened here (`open::open_here`); a
   member's `PTY` stream last, live or within the window → `open.deliver`
   to that member (`service::Handle::call_member`: its link, else a
   route).
3. A delivery that fails (the member's refusal, no path to it) is one
   `serve.log` line, `<instance>: cannot deliver <url> to <member>:
   <why>` (the member's text escaped, `open::printable`), a failed `opens.done` here (`open::Outcome::Failed`, the
   receiver's refusal being the call's error), and **nothing opens here**: the user is at that member, so a
   browser on this host would open where nobody looks (or, on a server,
   nowhere).

**`open.deliver {instance, root, url, profile}`**
([api](../../reference/api.md#opendeliver)) carries the instance by its
current name and its config root on the sending host, the URL as the
container gave it (no loopback forward applied; a brokered login's
already rewritten) and the profile *name* (or `null`). The
receiver (`daemon::open_deliver`, `opens::receive`) takes it from a fleet
peer only (a local client is `denied`), under `worker` and `full` alike
(`lent::Gate::Open`; [the trust table](#the-trust-table)), and checks, in
order:

- **Params**, strict (`opens::DeliverParams`, unknown keys refused, a
  `machine` too: under `worker` the table already refuses one): an
  instance name (ASCII `[A-Za-z0-9][A-Za-z0-9_.-]*`, `opens::valid_instance`),
  an absolute root, a URL within the record cap and with no control
  character or whitespace (`open::has_bad_chars`, before the next check,
  whose refusal quotes it), a profile that is a profile name
  (`config::check_profile_name`).
- **Its own attach**, first so a request for an instance never attached
  to spends no limit: `Attaches::attached_out(peer, instance)`: this host
  attached to that instance on that peer, live or ended less than
  `open::OPEN_ATTACH_WINDOW` (10 min) ago, else `denied` (`<peer> asked
  to open <url> for <instance>, which this host hasn't attached to in the
  last 10 min`). This host knows it without asking anyone (it made the
  attach), so no member, whatever its trust, can drive this desktop by
  naming an instance this host's user never reached.
- **The policy again** (`open::decide`, minus the TTL: that was the
  sender's): `http`/`https` only (else `invalid`), a rate limit per
  `(peer, instance)` (`Shared::open_limit`, `open::OPEN_RATE_BURST` per
  `open::OPEN_RATE_REFILL`; spent, `denied`).

Every refusal is logged (escaped, `open::printable`). A taken one answers `{ok: true}` (taken, not
opened) and goes to `open::open_here` on a thread of its own
(`Options::open_here` in tests), its forward target the sender's
instance (`open::ForwardTarget { machine: Some(peer), dir: root,
instance }`). The profile name picks a command in **this host's**
`profiles.toml` only (docs/architecture/instances/profiles.md): the
sender never names a command. Before it opens, the receiver forwards the
URL's loopback ports into the sender's instance: open forwards with a
`machine` (`forwards::OpenRequest::machine`), bound on this host and
tunnelled over the link to the sender
([forwards](forwards.md#open-forwards)), so a dev server or an OAuth
callback on the container's localhost is reached from this host's
browser. What `open::open_here` makes of it (opened, or failed: no
display, the URL's own port not forwarded, no opener) is an `opens.done` on **this** host, the instance
named `<peer>/<instance>`: the user is here
(docs/architecture/helper/bridges.md, *What the user sees*). A refusal
isn't one here; the sender reports it.

### TUNNEL

A port forward's bridge into a lent instance over the link, every remote
forward's ([forwards](forwards.md#remote-bridges)): each `TUNNEL` stream
a link peer (the caller) opens is served by
`fleet::tunnel::serve` on a thread of its own
(`Shared::serve_channel`).

- **The request** is the caller's first line (within 30 s, at most 64 KiB,
  read byte by byte: `tunnel::read_request`), `tunnel::Request` as JSON:
  `{"root": <abs config root>, "instance"?: <name>, "service"?: <name>,
  "port": <n>}`: an instance, a service or both; the instance as
  `resolve_instance` takes a name (exact name or id, then sandbox or
  folder basename; ambiguous refuses).
- **The gate**: `root` confined as an `API` request's is
  (`tunnel::confine`, `lent::confine_path` over the link's `lent::Reach`,
  read per stream: under the fleet root or an own root under `worker`, any
  root under `full`; it must exist). The route is resolved over
  `tunnel::scoped` state only: the lent instances whose config root is
  under `root`, so neither the
  instance name nor a service's via-instance pick (`port::plan`) can land
  on any other instance. A service must be one such an instance uses, the
  named one when there is one (`tunnel::check_service`,
  `port::uses_service`), so the injection fallback only reaches a service
  container of that root's project (a `global` one too, which the
  [worker policy](#worker-policy) denies unless allowed); `denied`
  refusals are logged.
- **The answer** is the route (`commands::tunnel::resolve` over `port::resolver_in`, the state
  loader injected), written as one `commands::tunnel::Header` line
  (`Header::of`): the route, or `{"error"}` for any refusal, after which
  the stream closes. After a route the server runs `bridge::bridge_command`
  into its container with the stream itself as stdin and stdout (its
  fds, `Stdio::from`), its stderr line by line in the daemon's log, so
  the bridge's handshake and mux follow the header on the stream. The
  bridge is killed and reaped once the caller closes the stream (watched
  with `daemon::hung_up`), or the stream closes when the bridge exits.

**The caller's end** is the forward engine's opener
(`commands::tunnel::remote_opener` with `tunnel::Via::Fleet`), in the
calling host's daemon (`forwards::via`, per spawn, for every registered machine)
or a foreground `devsandbox port` (`port::port_remote`).
Each open connects to the machine's `fleet-<name>.sock` in the socket
dir for `TUNNEL` (absent: `its fleet link isn't up (…)`), writes the request,
reads the header (`read_header`, up to 10 s, `stop` checked meanwhile)
and attaches the bridge to the stream (`bridge::attach` over a
`bridge::Transport::Stream`: killing it shuts the stream down, and a
stream that ends is a bridge that's done, as a dead child is), so the
engine's self-healing re-opens a new stream as it respawns any bridge. Each
TCP connection is then a `Connect` on that bridge's mux, inside the
`TUNNEL` stream.

### ENDPOINT

One [endpoint](client-server.md#endpoint-streams) of an instance this
host runs, opened over the link: each `ENDPOINT` stream (12,
`caps::ENDPOINT`, the bit the helper's bridge uses for the same channel)
a link peer opens, on a link or as a routed stream's inner channel, is
served by `fleet::endpoint::serve` on a `serve-endpoint` thread of its own
(`Shared::serve_channel`). Without a helper client the stream gets
`endpoint::refuse` instead: its request read, then one `internal` answer
(`this daemon runs no bridges`, the local `endpoint.open`'s), so the
origin learns why; the origin's own route socket answers the same way,
`failed` with why, when no path to the member opens
(`Shared::serve_routed`).

- **The request** is the origin's first line (within 30 s, at most
  64 KiB, read byte by byte so the endpoint's bytes that follow stay
  unread: `endpoint::read_request`), `endpoint::Request` as JSON:
  `{"instance": <exact name or id>, "name": <endpoint>, "start"?: <bool,
  default true>}`, unknown fields refused (`invalid`).
- **The gate** (`endpoint::gate`) finds the instance by exact name, else
  by `instance_id`, among `lent::lent_instances` of the link's
  `lent::Reach` (read per stream: under `worker` the fleet root's and the
  own roots' instances, any under `full`), as a [PTY](#pty)'s; there is no
  root in the request, since names and ids are unique in this host's
  `state.toml` and the lent set already confines by root. An instance
  absent or not lent is the same `not-found`. The endpoint and the
  helper's request then come from `endpoint_open::target`, the local
  `endpoint.open`'s resolution (`no-endpoint`, the exec context of a
  command endpoint).
- **The wake**: `endpoint::serve` opens through the `open` the daemon
  injects (`Shared::serve_channel`: `daemon::open_woken`, the local
  `endpoint.open`'s), so a stopped instance (no bridge) is woken as a
  local one is ([client-server.md](client-server.md#endpoint-streams)):
  started with this host's env (`Shared::peer_env`) from its recorded
  root unless the request's `start` is false (then `not-running`), the
  answer held until its bridge is up within `endpoint_open::BRIDGE_WAIT`.
  The start is this host's own whatever the peer's trust: the gate
  already found the instance lent. The origin's hang-up (its stream
  readable at EOF, `daemon::hung_up`: it sends nothing before the answer)
  ends the wait: no answer, the stream closed, `fleet: endpoint <name> of
  <instance> for <peer>: the origin left before its answer` logged. A
  drain on this host ends a pending wake the same way (`Shared::draining`,
  checked before the probe), the start left to the successor.
- **The caller** is `Caller::User`, written by this daemon: a socket
  endpoint that takes the line gets `caller.line()` before any of the
  origin's bytes (`Endpoint::writes_caller_line`), a command endpoint
  gets `user` in its request; nothing the origin sends is taken as the
  caller.
- **The answer** is one line, `{"ok":true}` or `{"error":{"code",
  "message"}}` (`endpoint::answer_line`, read back by
  `endpoint::parse_answer`) with `endpoint.open`'s codes (`invalid`,
  `not-found`, `no-endpoint`, `not-running`, `unsupported`, `failed`,
  `internal`; the helper's refusals mapped by `endpoint_open::refusal`). After `ok` the
  stream is spliced to the endpoint (`endpoint_open::splice`) until both
  directions end; after an error it closes, so the origin sends nothing
  past its request before reading the answer. The open logs
  `fleet: endpoint <name> of <instance> for <peer>, caller user`, a
  refusal `fleet: refused endpoint <name> of <instance> for <peer>: <why>`.
- **The origin** is the user's daemon, on a local client's
  `endpoint.open {machine}` (`daemon::open_remote`,
  [client-server.md](client-server.md#endpoint-streams)): it dials
  `fleet::route::connect` for `ENDPOINT` (the member's link socket, else
  its route socket), writes the request and nothing more until the answer
  (`endpoint::read_answer`, byte by byte, a hang-up of its client checked
  between ticks), relays a refusal with its code (`endpoint::relayed`;
  a stream closed before any answer byte is `failed`,
  `endpoint::unanswered`, saying the member may not serve `ENDPOINT` or
  its link or daemon went down: an un-advertised channel and a dying
  link look the same from here) and on `ok` splices the stream to its
  client.

### AGENT

A member's ssh agent on another member it grants agent to: an ssh
machine's `AGENT` semantics ([machines](machines.md#agent)). While L
grants K agent, by K's member key (`member.toml`'s `[[agent]]`,
`fleet::grants`: it follows the log's rotations of that key and ends
with its revocation), every instance on K reaches L's
agent, not only placed ones, whichever end dialed and whatever the path
between them ([machine agent relay](decisions.md#machine-agent-relay)). Streams go K → L (`channel::AGENT`,
flowing): K, the instances' host, opens them; L, the granting member,
answers. Nothing reaches an agent implicitly: L's agent goes where L
granted it, K's never comes along.

**The status byte.** Every `AGENT` stream starts with one byte from the
granting end: `agent::SERVING` (1), then the relay to its agent, or
`agent::NOT_SERVING` (0), then the close (`agent::status_of`; no byte,
another one or a wait over 5 s is a failure).

**The relaying end** (`fleet::agent::serve`, over an `agent::Opener`):
once its opener is up it probes the granting end every `agent::PROBE`
(2 s): an `AGENT` stream (`Opener::open`) whose status byte it reads,
then closes. While that end serves it keeps its socket bound, as an
opener binds its socket (`link::Socket`: a temp name renamed over the
path, 0600, the newest wins); on `NOT_SERVING` or a failure it unbinds
it (`agent::decide`, pure: bind when serving and unbound, unbind when
bound and anything else). Each connection to the socket becomes one
`AGENT` stream on a thread of its own: past a `SERVING` byte relayed
both ways on two threads, each direction's end passed on as a
half-close; any other answer closes the client and unbinds the socket at
once. When it stops (its opener goes down, or its owner says it's over)
the socket is unlinked if it is still its own. Two kinds run on K:

- **`agent-link-<L>.sock`**, when L dials K: a thread of
  `commands::fleet_link::run_peer`, `fleet-link --peer L`'s own, over its
  link's outlet (`link::Outlet`), started once the link's `Hello`s are
  through with a dialer that advertised `caps::AGENT`
  (`endpoint::link_agent_socket`); it ends with the link. Its probe
  period is `PeerOptions::agent_probe`.
- **`agent-route-<L>.sock`**, for any other L
  (`endpoint::route_agent_socket`): the daemon's `fleet::agent_routes`.
  For each member whose link report in K's graph lists K among its agent
  grantees (`graph::Report::agent`), still resolving to the
  key that signed it, and that isn't an inbound neighbor here (one that
  dials K has the agent-link above), the `serve-agent-routes` thread runs
  one `serve-agent-route` loop (`agent_routes::wanted`, pure, over the
  graph, the log and `machines::inbound::Neighbors`). Its opener,
  `agent::ToMember`, opens each stream with `fleet::route::connect`: K's
  `fleet-<L>.sock` when K dials L (L's `fleet-link --peer K` serves
  `AGENT`, handing each stream to L's daemon with `link.attach`), else
  its `route-<L>.sock`, a [routed stream](#routed-streams) end to end
  with L. The set is reconciled on every graph change and link change
  (the poke the route sockets take); a member that drops out has its
  loop told to stop, and its socket goes as the loop returns. The
  daemon stops them all, sockets unlinked, before its route sockets and
  links at shutdown, and sweeps a dead daemon's `agent-route-*.sock` at
  start. The probe period is `daemon::Options::agent_probe`. A report
  only says whom to probe: L checks its grant on every stream.

Named `agent-*.sock`, each is one of the relayed agents' sockets
`bridge::host_agent` tries (`endpoint::agent_sockets`, newest first,
each probed with a connect), so K's bridges reach L's agent as they
reach a machine's relayed one, and only while it leads somewhere: with
no grant for K on L, or no way to L, there is no socket to pick, and K's
own agent is the fallback. A verb a `Peer` connection runs gets
`agent-link-<peer>.sock` as `SSH_AUTH_SOCK` while it answers
(`Peer::agent`, [the trust table](#the-trust-table)).

**The granting end**: every link end serves `AGENT` (the dialer's table
and `fleet-link --peer`'s, so `caps::AGENT` is always advertised), and a
routed stream carries it ([routed streams](#routed-streams)); each
stream goes to `Shared::serve_channel` (`dialer::Open`, `link.attach`,
`Shared::serve_route`), which answers it with `fleet::agent::answer` on
a thread of its own. `answer` writes `NOT_SERVING` without an agent
path; else `SERVING`, and once the far end's first bytes come (a probe
sends none and closes, so it never dials the agent) a connection to that
path, spliced. The path is `daemon::agent_for`, read per stream: the
daemon's own `bridge::host_agent` (the agents clients reported
included; `daemon::Options::host_agent` in tests) while this host's
`member.toml` grants the peer's name the key the peer proved
(`lent::Peer::key`: on a link, the link's proof; on a routed stream, its
origin's, never a relay's; `fleet::grants::granted` against the
membership log beside it), else none: no proven key, no log or no grant
is none. So `machine set <K> --agent on|off` binds or unbinds K's socket
within about `PROBE`, on the live link or route. `AGENT` streams aren't
logged one by one at either end (they are mostly probes).

### CRED

A placed instance's worker asking its placer, the member where the user
and the credentials are, about that placement. Each `CRED` stream (13, `caps::CRED`, flowing) is one request: every
link end serves it (the dialer's table and `fleet-link --peer`'s), and a
routed stream carries it ([routed streams](#routed-streams)); each goes
to `Shared::serve_channel` (`dialer::Open`, `link.attach {channel:
"cred"}`, `Shared::serve_route`), which serves it with
`fleet::cred::serve` on a `serve-cred` thread of its own.

- **The request** is the opener's first line (each read within
  `cred::WAIT`, 30 s, an idle bound), `cred::Request` as JSON: `{"op": <name>, "placement": <the id
  the placer minted>, …}`, the op's own fields beside those two
  (`Request::fields`).
- **The answer** is one line, `cred::Answer`: `{"ok": true}`, then the
  op's own bytes, or `{"ok": false, "why": <reason>}`, then the close; a
  refusal for a passing state of the answering end (`call`, `lfs`,
  `open` and `wait` before its broker is up) adds `"retry": true` (`Answer::retryable`), so
  the opener may send it again.
  Each line is at most `cred::LINE_LIMIT` (64 KiB, newline included),
  read byte by byte (`cred::read_line`) so the bytes after it stay
  unread. A refusal drains what the opener sent past its request (up to
  `cred::DRAIN_LIMIT`, 1 MiB, each read within `WAIT`) before the close, since a
  link stream closed with bytes unread is reset, the answer with it.
- **The fields** of each op, beside `op` and `placement` on the request
  line, and what follows the answering end's `{"ok": true}`:

  | op | request fields | after `{"ok": true}` |
  |---|---|---|
  | `wire` | `wiring::WireRequest`: `claims` (one `WireClaim` per kind: `kind`; `features`, in order, more than one only for a built-in; `claim`, the canonical pinned claim; `phantom`; `minted`, token kind → phantom; `files`, the phantom file templates filled from a login, each an `instance::Template` as its feature declares it: `feature`, `path` relative to the container's home, `template`), `home` (the container's, which phantom file paths are under), `instance` (its name on the worker, shown with a version it leaves pending), `lfs` (the LFS listener port, when a claim has `lfs`) | one `wiring::WireAnswer` line: `claims` (per claim of the request, in its order, a `ClaimAnswer`: `kind`, `state` (`instance::ClaimState`, as `state`'s; the worker records a claim the answer leaves out, or every claim when it can't ask, as `none`), `why` it was answered `none`, `minted` (the request's plus those its filled files name), `files` (granted only: `{path, content}`, `path` absolute in the container)), `notes` (`warning:` / `note:` lines for the run's output), `refused` (`{credential, why}`: the credential that must approve the claim's version there; the run is refused) |
  | `state` | `cred_state::StateLength`: `length`, then that many bytes of `cred_state::StateRequest`: `claims` (kind → `granted` when a credential resolves for the placement's profile there with the claim's version approved, else `none`), `access` (kind → the placer's `access` entry), `minted` (kind → token kind → phantom) | nothing |
  | `call` | `cred_call::CallFields`: `upstream`, the host the call goes to | the relayed HTTP exchange, or a WebSocket session after a `101` |
  | `lfs` | `cred_call::LfsFields`: `port`, the LFS listener the stream came in on | the relayed HTTP exchange |
  | `wait` | `cred_call::WaitFields`: `id` (the permission request's, `R-…`), `timeout` (seconds, at most `control::MAX_WAIT`) | ping lines, then one control response |
  | `open` | `cred_call::OpenFields`: `url`, on a claim's authorize endpoint | one `cred_call::OpenAnswer` line: `url`, to open where the user is, rewritten for a brokered login |
- **Identity.** The answering end trusts only the member key the stream
  proved, `lent::Peer::key` (on a link, the link's proof; on a routed
  stream, its origin's, never a relay's), and hands it to the op's
  handler with the request and the stream. `cred::dispatch` (pure)
  refuses, in order, a stream without a proven key (`no proven member
  key`), a request that doesn't read or parse (why it didn't, a line
  over the cap included), an `op` that isn't a `cred::Op` (`wire`,
  `state`, `call`, `open`, `lfs`, `wait`: `unknown op`) and an op
  without a handler in the `cred::Handlers` it serves with (`not
  served`); each refusal is logged (`fleet: refused a CRED <op> from
  <peer>: <why>`). The daemon's `Handlers` serves every op (below).
- **The opener**: `cred::open` reaches the member through
  `fleet::route::connect` for `CRED` (its link socket, else its route
  socket), `cred::request` writes the request (refusing one over the cap
  itself) and reads the answer, each read and write within `WAIT`. A member's route
  socket that opens no path answers the request itself
  (`Shared::serve_routed`: `cred::refuse`, the path failures as `why`).
- **`wire`** (`fleet::wiring`): a placed instance's `run` on the worker
  (`commands::run::claims::wire_placed`) sends the member that placed it
  (`fleet::packages::placer_of`) its claims, `wiring::WireRequest`: per
  claim (`WireClaim`) its kind, features, canonical pinned claim, the
  phantom and minted phantoms `instance::plan` made or kept (a `rebuild`'s
  prior ones), and the phantom file templates filled from a login
  (`instance::login_files`: none under a shared mount), plus the
  container's home, the instance's name there and the LFS listener port
  when a claim has `lfs`. The placer (`wiring::serve`, `wiring::answer`)
  refuses, with `ok: false`, a request that doesn't parse, a placement
  id it didn't mint or whose entry's `machine` isn't the stream's proven
  key in the membership log (`wiring::authorize`), and a sandbox whose
  config, features (`claims::found_at`, fetching one not cached) or
  claims (`instance::select`) don't resolve at the entry's root, or
  whose credential check fails; each refusal and each claim answered
  `none` with why is logged, the reason `escape_debug`-escaped.
  - **Its own config decides** (`wiring::matched`): each claim sent is
    answered `none` with why (`ClaimAnswer::why`) unless the sandbox's
    features there wire a claim of that kind that isn't base-URL, with
    the same canonical claim (for a built-in, the one this devsandbox
    ships), the same features, and only phantom file templates one of
    them writes; a claim pinning `lfs` also needs the request's LFS
    listener. Its phantom and minted phantoms must be minted for that
    claim (`instance::minted_by` over `instance::phantom_head`, its
    declared prefix passing `claim::check_prefix`), minted only for
    `wiring::MINTED_KINDS` (`refresh_token`, `id_token`, `client_id`), and in use by no
    other claim: another placement's (`Entry::claims`), a local
    instance's (`state.toml`) or another of the request's. A kind sent
    twice is `none` the second time. So the claims checked, recorded
    pending and kept are always ones the placer parsed itself
    (`claim::parse`, through the features' metadata).
  - **The check** is `claims::check_credentials_for`, against its own
    home for the entry's sandbox and profile, as a local `run`: a
    built-in's version recorded approved, a feature claim's unapproved
    version recorded pending with its origin (`home::Origin`: the entry's
    `machine` and id, the instance's name, the entry's once settled) and
    the wiring refused in the answer line (`WireAnswer::refused`: the
    credential and why), and so is one past the credential's cap of
    versions pending from wirings (`home::MAX_WIRED_PENDING`). Its notes
    are worded for the placed sandbox: no credential is "no `<kind>`
    credential on `<placer>`", and a phantom file not filled is "isn't
    written" (`instance::Rendered::unwritten`), naming no login the
    sandbox could do itself.
  - **The answer**: it keeps every accepted claim on the entry
    (`Entry::claims`: kind, features, built-in or not, version, the
    canonical claim it parsed, phantoms; `Entry::lfs`) and answers, after `{"ok": true}`, one
    `wiring::WireAnswer` line: per claim (`ClaimAnswer`) `granted` when a
    credential resolves for the profile, else `none`, its minted
    phantoms, and for a granted one its files filled from the login it
    holds (`instance::render_files` over `Held::Login` and its own
    templates, phantoms only), plus its `warning:`/`note:` lines. The
    entry is written before the answer is, its `Entry::sent` cleared so
    a `state` follows (below): an answer the worker never reads leaves
    the entry with the claims and the worker with its own phantoms, all
    `none`, until the worker sends the request again.
  - **The worker** reads the answer within `wiring::ANSWER_WAIT` (2 min,
    a first fetch of the features included), writes its lines into the
    run's output, warns for each claim answered `none` with why, wires
    every claim as a local instance's either way, takes a granted
    claim's filled files for the paths it sent, and keeps each claim's
    state (`InstanceClaim::state`). An unapproved version refuses the run
    (`claims::Refused`), naming `devsandbox access approve <credential>`
    on the placing member; anything else that fails (no link, a timeout,
    an `ok: false`) wires each claim `none` with a warning, and the run
    goes on, its record marked to be sent again (`Instance::resend`,
    `instance::Resend`: the container's home, the files' owner and the
    templates it sent, per kind; `wiring::resend_of`).
- **The re-send** (`fleet::cred_sync`): the worker's daemon sends the
  `wire` request again for each instance marked so, its claims and
  phantoms from the record (`wiring::resend_request`), until one is
  answered: a placer it can't reach (no link nor route, a stream cut
  before the answer) is asked again on the next pass, the first failure
  logged; an `ok: false` or an unapproved version ends it with a log
  line (the latter naming `devsandbox access approve <credential>` on
  the placer, then a `rebuild`), every claim staying `none`. An answer
  replaces the record's claims as at `run` (`wiring::apply`: each
  claim's state and minted phantoms, its login-filled files replaced by
  the granted ones' for the paths sent), applied only while the record
  is the one sent from (same `instance_id`, same `resend`). Each granted
  file is written into the running container now, one by one
  (`cred_sync::write_in`: `devsbd phantom-write`, `brokerfile::WRITE_VERB`,
  exec'd as the file's owner, so devsbd replaces only its own phantom
  file), each outcome logged (`cred_sync::write_outcome`: its
  `brokerfile::SKIPPED_EXIT` is "left as is: it holds other content");
  a container not running gets them from the helper at its next start,
  from the broker file. A placed `rebuild` wires anew: `instance::plan`
  keeps the prior record's phantoms, which `wire` sends.
- **`state`** (`fleet::cred_state`): the placer's daemon sends each
  placement it settled (an entry with claims and an instance name)
  `cred_state::StateRequest`: each kept claim's minted phantoms
  (`Entry::claims`' `minted`, a brokered login there adding its own), each kept claim `granted` while
  `home::resolve` finds a credential for the entry's profile (and
  `access.<kind>.credential`) whose approved versions hold the claim's
  (`cred_state::claim_states`), else `none`, and the sandbox's `access`
  table from its own config at the entry's root. The request line
  carries only its length (`cred_state::StateLength`); the state follows
  as that many bytes of JSON (`cred::request_with`), at most
  `cred_state::BYTES_LIMIT` (4 MiB), as an `access` table has no bound
  of its own: a bigger one is never sent, nor read. It sends one when the
  state's digest (`cred_state::digest`, SHA-256 of its JSON) isn't the
  entry's `sent`, and records it there once taken
  (`cred_state::mark_sent`): so after each `wire`, and after a `devsandbox
  login`, a brokered login relayed there, an `access revoke` or approve, or an edit of the
  sandbox's `access` that moves a state or the table. The worker
  (`cred_state::take`) refuses a request that doesn't parse, an id no
  instance here carries (`Instance::placement`) and a key that isn't, in
  the membership log, the member the instance's fleet root names
  (`packages::placer`); else it sets each claim's `InstanceClaim::state`
  (a kind the request leaves out is `none`), adopts each named claim's
  minted phantoms (`MINTED_KINDS` only; changed ones drop the claim's
  files filled from a login, as a local login does) and
  `Instance::placer_access`, which the broker reads in place of its
  copy's `access` ([broker](../credentials/broker.md)), and answers
  `{"ok": true}`. Until one arrives the record's states and its copy's
  table stand. A `rebuild` keeps the table and the states a push left on
  its record, the same placement's (`run::save_record`,
  `instance::keep_placer_state`), so one landing mid-rebuild isn't lost;
  one from before the rebuild's `wire` gives way to the push that
  follows every `wire`.
- **`call`** (`fleet::cred_call`): one request of a placed instance to
  an upstream of its claims: a brokered login's, to an auth upstream, or
  a call carrying a `granted` claim's phantom
  ([broker](../credentials/broker.md#placed-instances)). The worker's
  broker (`cred_call::relay`, the member by `packages::placer`) sends
  `cred_call::CallFields` (the upstream) on the request line and, once
  answered `{"ok": true}`, the request itself: its head
  (`broker::placed::head`), then its body streamed under its framing
  (`broker::placed::send_body`), after the placer's `100 Continue` when
  the tool asked for one, and half-closes its end; the HTTP answer
  follows on the stream until the placer closes it. A WebSocket
  handshake has no body and no half-close: after the placer's `101` the
  stream carries the session both ways, opaque bytes, until either end
  closes it ([broker](../credentials/broker.md#websockets)). It holds at most
  `placed::MAX_RELAYS_PER_INSTANCE` such streams per instance, and each
  end gives the body `placed::BODY_DEADLINE` of reading in all. The placer
  (`cred_call::serve_call`, `cred_call::call`) refuses, with `ok: false`,
  a request that doesn't parse, an entry
  `wiring::authorize` refuses (the stream's proven key must be the
  entry's `machine`'s, the id one it minted) or that isn't settled yet
  (`cred_call::authorize`: no instance name), an upstream that isn't an
  upstream of an intercept claim the entry keeps (`cred_call::claim_upstream`),
  and, retryable (`cred_call::NO_BROKER`), a daemon whose broker isn't up
  (the CRED stream came before the daemon built it, or it builds none);
  the worker answers a retryable one as a placer down, `503` with
  `Retry-After`. Else it answers `{"ok": true}` and its
  broker serves the request (`Service::serve_placed`) against the
  placement (`cred_call::Placed`: the caller `<machine>/<instance>` with
  the id as `instance_id`, records of every settled placement with
  claims, `cred_call::record`, and a login's minted phantoms written to
  the entry's claim, `Placed::mint`, its agent client
  `Placed::remember_client`). The worker reads no more than one
  answer per stream.
- **`lfs`** (`fleet::cred_call`): one request on a placed instance's LFS
  listener, whose handles the placer keeps
  ([git](../credentials/git.md#lfs)). The worker's broker sends
  `cred_call::LfsFields` (the listener's port) and the request as for
  `call`, under the same per-instance cap, its body given
  `placed::LFS_BODY_DEADLINE` (2 h) of reading in all and
  `placed::PLACER_WAIT` per read on each end. The placer
  (`cred_call::serve_lfs`, `cred_call::lfs`) refuses what `call` refuses
  (but the upstream) and a port that isn't the entry's `lfs` (the one
  `wire` sent), and its broker serves the request
  (`Service::serve_placed`) from its LFS store against the same
  placement records.
- **`wait`** (`fleet::cred_call`): a placed instance's `devsbd access
  wait` ([broker](../credentials/broker.md#permission-requests)). The
  worker's bridge (its `access-wait` handler for a record with
  `Instance::placement`, `cred_call::wait_on_placer`) checks the control
  request (`asks::wait_params`) and sends `cred_call::WaitFields` (the
  request id, the timeout capped at `control::MAX_WAIT`). The placer
  (`cred_call::serve_wait`, `cred_call::wait`) refuses what `call`
  refuses (but the upstream), a bad request id and, retryable, a
  placement already holding `cred_call::MAX_WAITS_PER_PLACEMENT` (8)
  waits (`Service::wait_slot`), else answers `{"ok": true}` and runs `asks::serve_wait` with the placement id as the
  instance's: its ping lines, then one control response, each write
  within `control::FOLLOW_SILENCE`. The worker passes the pings to the
  container as they come and the response once decoded
  (`cred_call::relay_wait`, each read within `FOLLOW_SILENCE`); a placer
  it can't reach, a retryable refusal, or a stream that ends before a
  response that decodes is a `no-host` response naming the member (exit
  75 in the container), any other refusal `denied` (77) with why, and a
  record naming no placer (`packages::placer`) `failed` (1).
- **`open`** (`fleet::cred_call`): a placed instance's URL on one of its
  claims' authorize endpoints, from the worker's opener
  (`cred_call::open_on_placer`, through `open::prepare`), as
  `cred_call::OpenFields` (the URL). The placer (`cred_call::serve_open`)
  refuses what `call` refuses (but the upstream), a URL over the open
  record's cap or with a control character, a URL on no authorize
  endpoint of the entry's claims (`logins::on_authorize`), and a URL its
  brokered login refuses (`open::broker_login` over the entry's claims: a malformed
  authorize URL, a `browserRefused` endpoint), the reason as `why`; else
  the flow is recorded in its broker's `Logins` under the placement id
  and it answers, after `{"ok": true}`, one `cred_call::OpenAnswer` line:
  the URL to open. The worker refuses one still on an authorize
  endpoint of its claims that is the URL it sent, keeps its
  `code_challenge`, or keeps a loopback callback when it isn't on the
  endpoint of a client registered per login, whose rewrite keeps the
  agent's callback (`open::login_url`, `logins::on_registered`), and routes any other as any open
  ([Opening URLs](#opening-urls)); an `ok: false` or a placer it can't
  reach refuses the open with why.
- **The `serve-cred-sync` thread** (`cred_sync::CredSync`, in every
  daemon with a `member.toml`) runs both: a pass at start, every
  `cred_sync::EVERY` (5 s) and on a poke from the link graph moving (a
  link up or down, `Published::on_change`). The placer side tracks each
  settled placement on its own (`cred_sync::Tracked`): it loads its
  config and recomputes its state only when its inputs moved
  (`cred_sync::inputs`: `credentials.toml`'s stamp, its config files'
  (`config::candidates`), its entry), so a config that doesn't resolve
  is logged once per change. A worker that refuses the state, or a
  state over the limit, waits for the next change; one it can't reach
  gets the same state again after a backoff (`cred_sync::backoff`: 5 s
  doubling to `cred_sync::MAX_BACKOFF`, 5 min), at once on a poke, the
  first failure logged. It runs off the host poll, as a request may wait
  `cred::WAIT` and a re-sent wiring's answer `wiring::ANSWER_WAIT`. The
  stop is checked between placements and instances, and shuts down the
  stream in flight (`cred_sync::Ctl::open`); the drop waits
  `cred_sync::JOIN_WAIT` (3 s) for the thread, then leaves it, logged.

### Worker policy

What a config under a fleet root may ask of the host beyond containers
that see only what was lent (`src/worker_policy.rs`). Denied by default;
every item but `isolation = "none"`, always refused
([why](../instances/decisions.md#no-container)), has an allowance in
`member.toml`'s `[allow]`, set on this
host only (`devsandbox machine allow`, `member.set {allow}`, or by hand;
`machine add` on another host calls this host's `member.set {allow}` over
its ssh session, a local client here,
[machines.md](machines.md#devsandbox-machine-addlssetupgradeunlinkrmcontrol-planependingapprovedenykeytrustrootsallow)),
and none of it applies under `trust = "full"` ([Trust](#trust)), where a
`run` with `placement` still refuses `isolation = "none"`
(`run::host::check_asked_here`).

- **Under the policy by path.** A config dir whose canonical path is
  under `<data>/devsandbox/fleet/` (`fleet_root_of`: symlinks count where
  they point) is under the policy of its fleet root, the first component
  below `fleet/`, whatever process runs it: a peer's verb
  subprocess or a local CLI pointed at the dir. No flag carries it: each
  check point calls `Policy::for_dir` (the data dir from `$XDG_DATA_HOME` /
  `$HOME`, as `state.toml`'s) itself, and reads `trust` and `[allow]` off
  `member.toml` next to `state.toml` (`load_member`: those only, so it is
  read without `serve`; one that doesn't parse fails the verb). Under
  `full`, `Policy::detect` answers no policy, and a signed config's copy
  (`mesh/tree/`, [Config versions](#approvals-and-pushes)) is outside
  `fleet/`, so none applies to it either.
- **The final argv is the authority.** `Policy::check_run` checks the
  `run` argv of every container right before it reaches the runtime: the
  sandbox's in `commands::run::run_container` (after features, identity,
  caches and mounts are merged in) and every service's in
  `commands::services::ensure_service`, which `run`, `rebuild`, `start` and
  `services rebuild` all create service containers through. Only the flags
  devsandbox writes pass (`-d`, `--name`, `--label`, `-w`, `--init`,
  `--restart`, `-e`, `--user`, `-p`, `--network-alias`, `-v`, `--mount`,
  `--network`, `--userns`, `--security-opt`, `--privileged`, `--runtime`
  with `runsc` or `devsandbox-gvisor`, `--gpus all`
  and `--device nvidia.com/gpu=all`, both needing `gpus`), so anything
  else (`--cap-add`, any other `--gpus` or `--device`, `--pid`, `--ipc`,
  `--volumes-from`, a combined `-it`) is refused with no allowance, as are a `-p` whose host
  side isn't bound to loopback (`127.0.0.1:` / `[::1]:`; `publish`
  permits it), `--userns` other than `keep-id…`, `--security-opt` other than devsandbox's own seccomp
  profile (`seccomp-*.json` in the data dir), `--runtime` other than
  those two names (gVisor needs no allowance, as it only adds isolation) and networks other than
  devsandbox's (`devsandbox-net-…`; `host` needs `host-network`). The
  first positional is the image; what follows is its command.
  `Policy::check_build` checks a sandbox's or service's `build` argv
  (`commands::run::image::base_image_for`, `services::service_image`):
  the dockerfile and the context resolve under the fleet root, `--network
  host` needs `host-network`, and flags `build.options` could add beyond
  `--pull`, `--no-cache`, `-q`, `--platform`, `--progress` (`--secret`,
  `--ssh`, `--build-context`, …) are refused.
- **Binds** (`check_bind`, `-v` with a path source and `--mount
  type=bind`): the source is resolved as the host would (its deepest
  existing ancestor canonicalized, a `..` in the rest refused) and must be
  under the fleet root or a `binds` entry. A runtime socket (named
  `docker.sock`, `podman.sock`, `containerd.sock`, one of
  `runtime_sockets`' paths, `DOCKER_HOST`'s and `CONTAINER_HOST`'s
  included, or a dir holding one) needs `runtime-socket`. A path through
  a config root's `shared-volumes/` (`${sharedVolumes}` mounts, caches,
  the shell history) or `shared-files/` needs no allowance: like any
  other source it need only resolve under the fleet root. A dangling or
  looping symlink on the way doesn't resolve (`resolve`) and is refused.
  Neither dir travels in a root's tar (`code::ROOT_SKIPS`), but a
  placement of an unchanged root reuses its `roots/<hash>/` tree
  (`code::unpack_root`), so they keep what earlier instances wrote there,
  and `tar::extract` doesn't skip them: a peer's tar may pre-fill them,
  its symlinks only ones that stay inside the root (`tar::check_link`).
  Named and anonymous volumes and `tmpfs` pass; `--mount` keys beyond the
  ones devsandbox writes (`volume-opt`, which can bind a host path) and
  other mount types are refused.
- **Host-side guards.** A container writes `shared-volumes/` and its
  worktree, so it can plant symlinks there between runs; under the
  policy nothing on the host follows them out of the fleet root.
  `commands::run::mounts::guard_create` runs `check_path` on every path
  devsandbox creates before the argv check (a cache's dir, the shell
  history's dir and file, a feature's `${sharedVolumes}` source;
  `resolve_mounts` checks the config's binds before it creates them).
  `worktree-link` and the worktree include copy don't run at all
  (`materialize`, one warning from `worktree::worker_skip_warning`; the
  link store isn't made nor mounted): they move and link files through
  those paths, and a placed repo has no gitignored files to share. `gc`'s
  shell history and cache reaping (`services::gc_shell_history`,
  `services::gc_caches`) never follows a symlink, policy or not.
- **Before anything is done**: `Policy::check_config`, from `run` (right
  after the sandbox resolves, before the runtime is called or the
  instance recorded) and again at the top of `materialize` (so `rebuild`
  too), refuses `initializeCommand` (it runs on the host), `dispatcher`,
  `inbox`, `privileged`, a required GPU, the sandbox's or a listed
  service's (`gpus`; an optional one runs without, with a warning:
  `commands::run::gpu::gpu_decision`), `global`
  services, and local features
  whose folder, or any file in it, resolves outside the fleet root (they
  are copied into the image's build context). `folder` and `folders`
  hosts are checked (`check_path`) before their worktrees are made, and
  `resolve_mounts` checks the config's `mounts` before it creates any
  bind source. Any `${localEnv:NAME}` (or `${localEnv:NAME:default}`) in
  the merged sandbox table (`Config::resolved_table`: templates, keys
  included) or its services' tables is refused unless `local-env` lists
  that exact name.
- **`${localEnv:…}` never expands unchecked.** `config::resolve_var`, the
  one place `${…}` variables are expanded, asks `local_env_allowed` over
  the context's `configDir`: under a fleet root a name `local-env` doesn't
  list (or a policy that can't be read) stays verbatim, so what no config
  check saw (a control plane's `run --branch`) gets nothing of this host's env.
- **Services' `ports` publish on loopback.** Under the policy
  `services::ensure_service` writes a spec without a host address
  (`5432`, `8080:80`) as `127.0.0.1::5432` / `127.0.0.1:8080:80`
  (`loopback_publish`) before choosing host ports, so a placed service
  with ports works by default; one the config binds elsewhere
  (`0.0.0.0:…`) needs `publish`. `dispatcher` and `inbox` are checked on every control
  request too (`commands::dispatch::policy_gate`), since a config may gain
  them after its instance exists.
- **The refusal** (`Refusal`) names the item and its allowance:
  `refused by this machine's worker policy: privileged (allow with
  privileged = true under [allow] in member.toml)`; an item no allowance
  covers ends `(no member.toml allowance permits it)`.

| `[allow]` key | permits |
|---|---|
| `privileged` | `--privileged` (the sandbox's or a feature's) |
| `runtime-socket` | a bind of a runtime socket or a dir holding one |
| `host-network` | `--network host` on `run` or `build` |
| `global-services` | `scope = "global"` services |
| `dispatcher` | `dispatcher` and its control ops |
| `inbox` | `inbox = true` and its control ops |
| `initialize-command` | `initializeCommand` |
| `publish` | a published port (`-p`) beyond loopback |
| `gpus` | `hostRequirements.gpu`: every NVIDIA GPU (`--gpus all`, `--device nvidia.com/gpu=all`) |
| `local-env = ["NAME", …]` | `${localEnv:NAME}` for exactly these names |
| `binds = ["/abs", …]` | host paths outside the fleet root (and under them) for binds, build files and contexts, `folder`s and local features |

The booleans default to `false`, the lists to empty; an unset allowance is
left out of the file `member::update` writes. `binds` entries must be
absolute (`Allow::check`, part of `member::check`).
