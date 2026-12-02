# Background agents

Status: agreed; phase 1 (local endpoints) shipped, phase 1b next, then
phase 2. Phase 1
lives in [client-server](../../architecture/daemon/client-server.md)
(*Endpoint streams*), the API reference's *Endpoints*, the helper's
[protocol](../../architecture/helper/protocol.md) (*Endpoints*) and
[images-and-features](../../architecture/instances/images-and-features.md).
Any agent: zidane (a socket server of its own), Codex (`codex app-server
--listen unix://PATH`, WebSocket over the socket), Claude Code (stdio
only, `claude -p` stream-json), hence phase 1b. Running an agent in the sandbox needs
[agent-credentials](../explore/agent-credentials.md) (an agent in the
sandbox has no model key); endpoints need [helper-rpc](helper-rpc.md)'s
host-opened channels and the fleet's routed streams ([fleet](fleet.md),
[Routed streams](../../architecture/daemon/decisions.md#routed-streams)).

## Goal

- The agent runs in its instance, on whichever fleet member runs that
  instance, and keeps running with the user's laptop closed.
- The user drives it from zidane's GUI (desktop, web, phone), which is
  only a client: no agent loop, no model key and no other session's
  transcript on the machine the user sits at.
- What reaches an agent is authorized by devsandbox (member identity,
  trust, profiles, the sandbox's config), never by the agent or by
  zidane's own pairing.
- Between the GUI's host and the agent's, every machine in between sees
  ciphertext: relays and the control plane.
- An agent can read another agent's sessions only when devsandbox allows
  it, and never across profiles.

## Why not what exists

**zidane on the host, the container for commands** (the devsandboxes
extension today, `Tahul/zidane:extensions/devsandboxes`): the agent loop,
the part prompt injection steers, runs outside the container with the
user's model keys, `gh`, ssh-agent and every session's transcript; its file
tools are bounded by zidane's rules, not by the container. It also lives as
long as the laptop does, and its `files: 'host'` reads the worktree
directly, which stops working once the instance is on another machine.

**A zidane server on an always-on box**: zidane's machines (`local@<server>`)
are a second fleet with their own pairing and placement, beside
devsandbox's member identity, trust (`[allow]`), signed config and
placement; a server placing agents itself bypasses all of them. One
server process holds every session in one store, so a session read by
any client paired to it, or by an injected session in the same process,
has no wall but zidane's own checks. And profiles don't exist there:
"never across profiles" can only be enforced by the party that knows each
instance's profile and isn't the agent, which is devsandbox's daemon.

## Shape

### One headless zidane per instance

A feature (the zidane feature's next major) runs zidane's headless server
in the instance, under `devsbd`'s supervision like a helper session
([Exec sessions](../../architecture/helper/decisions.md#exec-sessions)).
It listens on nothing a network can reach: `devsbd` is its only peer, over
a socket only `devsbd` and it can open. It authenticates no one: whatever
reaches it came through devsandbox's checks. Its sessions, transcripts and
files are the instance's (its per-instance volume), so the GUI's file
panel and diffs read through it, and `files: 'host'` goes away.

### Instance endpoints

A feature declares an endpoint (`customizations.devsandbox.endpoints`, a
name and the in-container socket). The daemon offers it to clients:

- **Local clients** (zidane's GUI on the machine running the daemon) over
  the daemon's API socket, as the dashboard reaches an instance today.
- **Other members' clients** over the fleet: a routed stream whose
  destination is the instance's host, its inner channel the endpoint.

Unlike a port forward (TCP to loopback, anyone who can connect is in), an
endpoint stream is authorized per stream by the daemon: the caller's
member identity and trust, the instance's profile, the sandbox's config.

### End to end between the two hosts

An endpoint stream is a routed stream, so [routed streams](../../architecture/daemon/decisions.md#routed-streams)' session already
seals it between the client's daemon and the instance's host
(`Shared::serve_routed`, `Shared::serve_route`; with
[mtls-links](mtls-links.md), the inner TLS session that plan
gives routed streams). The destination daemon then hands it to `devsbd`
over the helper bridge, which is local to that host.

No relay and no control plane can read, change, inject into or replay
the stream. The instance's host sees it in the clear, and that costs
nothing: it runs the container, so it controls the runtime and can read
the agent's memory and files anyway. Whom you let run an agent is
answered by `worker` trust and `[allow]`, not by encryption.

The client end is the user's own daemon (the GUI connects to it locally)
or, later, the GUI itself with a client key of its own.

### Who may open an endpoint

The daemon decides before it splices, from what it knows itself:

1. The caller is the user: a local client of the daemon, or a member at
   `full` trust whose user attached to the instance (the same notion as
   [Profile choice](../../architecture/instances/decisions.md#profile-choice)'s
   attaches).
2. Or the caller is another instance (an agent reading sessions, below).
   Its identity is the helper bridge it came in on, never anything it
   says about itself.

### An agent reading other sessions

A reads B's sessions through B's endpoint. A's `devsbd` asks A's host
(a `CONTROL` request, the caller known from the bridge) to open B's
endpoint; the host checks, then splices. The stream's header, written by
devsandbox, names the caller `instance:<A>` instead of `user`, so B's
zidane serves it read-only. devsandbox keeps no session index of its
own: listing sessions is zidane's protocol.


- **Never across profiles.** A and B in different profiles: refused,
  whatever any config says, like the broker's never-routes. An instance in
  no profile reads none and is read by none.
- **Within one profile, only by opt-in.** A and B both in `work`: refused
  unless A's sandbox config names B's sandbox (or `*`) in a list of its
  own, like `dispatcher.spawn`. Not under `access`, whose keys are
  credential kinds (`claim::check_kind`); proposed
  `read-agents = ["web", "*"]`, named in phase 3.
- Read-only: the grant is to list and read transcripts, never to post into
  another session or drive its agent.

### Lifetime

devsandbox never stops an instance for being idle; an agent's instance
runs until someone stops it (zidane's devsandboxes extension stops one
after its own idle limit, which a background agent turns off). A client
opening an endpoint on a stopped instance starts it (the daemon's
`start`).

## Primitives devsandbox needs

1. Model credentials through the broker ([agent-credentials](../explore/agent-credentials.md)
   step 1): an agent in the sandbox has nothing else to log in with.
2. Instance endpoints, declared by features, served by the daemon locally
   and over routed streams, authorized per stream.
3. Caller identity for in-sandbox requests (the bridge's instance) as an
   authorization input, and the profile wall in the daemon.
4. An endpoint open waking a stopped instance.

zidane's side: a headless server that trusts its one local socket, and a
GUI that lists instances' agents (`ps --json` or the daemon's API) and
connects through the endpoint instead of through its own pairing.

## Rollout

### Phase 1: local endpoints

1. **Endpoints in feature metadata.** `customizations.devsandbox.endpoints`
   (`{ "<name>": { "socket": "/abs/path" } }`, names
   `[a-z0-9][a-z0-9-]*`, unique across an instance's features), parsed in
   `FeatureMetadata::parse` beside credentials and updates, recorded on
   `state::Instance` at `run` and kept by `rebuild`; `InstanceRow::endpoints`
   (names only) in the snapshot and the npm typings.
2. **The helper's `ENDPOINT` channel.** A host-opened flowing channel and
   cap bit (additive, [additive protocol](../../architecture/helper/decisions.md#additive-protocol)); its header is the socket path from the
   host's record; `devsbd` dials it and splices, or answers a refusal.
3. **`endpoint.open { instance, name }`** on the daemon API: local
   clients of the daemon's own user, the connection handed off to the
   stream like `link.attach`; errors `no-endpoint`, `not-running`, no
   bridge or cap. devsandbox writes the first line the endpoint reads,
   `{"caller":"user"}`.
4. **`devsandbox endpoint <instance> <name>`**: stdin/stdout piped to
   the endpoint, a transport any client can spawn.
5. **Wake on open**: a stopped instance is started first, unless the
   caller asks not to.

### Phase 1b: endpoints for any agent

Codex's socket expects an HTTP upgrade as its first bytes, so a caller
line breaks it; Claude Code has no socket; Codex's client connects to a
`unix://PATH`, not to a spawned process. Each step one commit.

1. **A socket endpoint without the caller line.** `"caller": "line"`
   (default) or `"none"` on the declaration (`endpoints::RawEndpoint`,
   `Endpoint`, `src/endpoints.rs`; `features.rs` `metadata_reads_endpoints`),
   recorded on `state::Instance::endpoints`. The line is written in
   `serve/daemon.rs` `OpenWake::open` (`endpoint.write_all(caller.line()…)`),
   reached through `endpoint_open::resolve`'s `Target.endpoint`: skip it
   for `none`. Host only, no protocol change. A `none` endpoint can't
   tell callers apart, so phase 3 refuses any caller but `user` there.
   Docs: `images-and-features.md`, `client-server.md` *Endpoint streams*,
   api.md *Endpoints*, `npm/devsandboxes/index.d.ts` (`endpoint.open`'s
   doc).
2. **Command endpoints.** `{ "command": ["/abs/bin", …] }`, exclusive
   with `socket`: `devsbd` spawns the command per open as the instance's
   `remote_user` (`state::Instance::remote_user`), stdin and stdout the
   stream, the caller in `DEVSANDBOX_CALLER` instead of a line; the child
   gets EOF on its stdin at the stream's half-close and is killed (TERM,
   then KILL after a grace) when the stream ends. The `ENDPOINT` request
   (`src/devsbd/endpoint.rs` `Request`) gains `command`, `user`, `caller`
   behind a new cap bit (`caps::ENDPOINT_COMMAND`, in `DAEMON_CAPS` and
   `OWN_CAPS`, checked beside `caps::ENDPOINT` in
   `HelperClient::open_endpoint`): [additive protocol](../../architecture/helper/decisions.md#additive-protocol).
   Spawning reuses `rpc_runs` `lookup` / `switch_user` / `reap` and its
   env (`HOME`, `USER`); a helper not running as root runs it only as its
   own user, else refuses (as `broker.rs` does). Opens count against the
   bridge's handler cap. Docs: protocol.md *Endpoints*, in-container.md
   *Endpoints*, helper `decisions.md` (the new cap), images-and-features,
   api.md.
3. **`devsandbox endpoint --listen <path>`.** A local unix socket on the
   client's host, one `endpoint.open` per accepted connection, spliced
   like `commands::endpoint::pipe`; bound the way `fleet::link::Socket`
   binds (temp file then rename, 0600, removed on exit only while still
   its own); a cap on concurrent connections. Then `codex --remote
   unix://<path>` works unchanged. Docs: `skills/devsandbox-cli/SKILL.md`,
   the api reference's *Endpoints* paragraph on `devsandbox endpoint`.

Outside this repo, after 1b: the `codex` feature (`codex app-server
--listen unix:///run/codex/app.sock`, `caller: none`), a `claude-code`
feature (a command endpoint), zidane's endpoint once its server exists.

### Phase 2: endpoints over the fleet

`ENDPOINT` as a routed stream's inner channel (`lent::Channel`,
`route::channel_byte` / `channel_of`, `Header::check`, a
`Shared::serve_channel` arm, link caps), gated like `PTY`
(`fleet::pty::gate`); `devsandbox endpoint <machine>/<instance> <name>`.

### Phase 3: agent to agent

A new `CONTROL` op (`commands::dispatch`): the profile wall first (the
two instances' profiles differ, or either has none: denied, before any
config is read), then A's opt-in list, then B's endpoint opened with
caller `instance:<A>`; B on another member after phase 2.

## Open questions

- **The client end.** The user's daemon is enough for a GUI on a member;
  zidane's web and phone apps on a non-member need a client key and a way
  to enroll it (join tokens, [explore](../explore/join-tokens.md)).
- **One endpoint channel or many.** zidane's protocol multiplexes its own
  streams; whether endpoints are one byte stream each or carry
  sub-streams is the endpoint's business, or the mux's.
- **Background work for stdio-only agents.** A command endpoint's child
  lives as long as its stream, so Claude Code's agent stops when the
  client goes: a turn in flight is cut, sessions resume from disk
  (`--resume`). Keeping it running needs a supervised process under
  `devsbd` that a stream attaches to, which a single-client stdio
  protocol can't share between two clients.
