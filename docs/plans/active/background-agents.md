# Background agents

Status: agreed; phases 1 (local endpoints), 1b (any agent) and 2
(endpoints over the fleet) shipped, phase 3 next. Phase 1
lives in [client-server](../../architecture/daemon/client-server.md)
(*Endpoint streams*), the API reference's *Endpoints*, the helper's
[protocol](../../architecture/helper/protocol.md) (*Endpoints*) and
[images-and-features](../../architecture/instances/images-and-features.md).
Any agent: zidane (a socket server of its own), Codex (`codex app-server
--listen unix://PATH`, WebSocket over the socket), Claude Code (stdio
only, `claude -p --input-format stream-json --output-format stream-json
--verbose`; without `--verbose` it exits 1), hence phase 1b. Running an agent in the sandbox needs
the broker's provider claims
([providers](../../architecture/credentials/providers.md): an agent in the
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

1. The caller is the user: a local client of the daemon, or a member
   whose reach lends the instance, as for a `PTY`
   ([Endpoints over the fleet](../../architecture/daemon/decisions.md#endpoints-over-the-fleet)).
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

1. Model credentials through the broker
   ([providers](../../architecture/credentials/providers.md)): an agent in the sandbox has nothing else to log in with.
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

Shipped: `"caller": "none"` socket endpoints, command endpoints (a stdio
agent spawned per stream as the instance's user with `exec`'s env, behind
`caps::ENDPOINT_COMMAND`) and `devsandbox endpoint --listen <path>`. They
live in images-and-features, client-server (*Endpoint streams*), the
helper's protocol and in-container docs, the API reference's *Endpoints*,
and the decisions *Endpoint caller line* (daemon) and *Command endpoints*
(helper).

Outside this repo, after 1b: the `codex` feature (`codex app-server
--listen unix:///run/codex/app.sock`, `caller: none`), a `claude-code`
feature (a command endpoint), zidane's endpoint once its server exists.

### Phase 2: endpoints over the fleet

Shipped: `ENDPOINT` as a fleet link channel and a routed stream's inner
channel, served by the instance's host (gated like a `PTY`, the caller
line its own, a stopped instance woken), opened by the user's daemon on
`endpoint.open {machine}` and by `devsandbox endpoint
<machine>/<instance> <name>`. It lives in fleet
([ENDPOINT](../../architecture/daemon/fleet.md#endpoint)),
client-server (*Endpoint streams*), the API reference's *Endpoints*, and
the daemon decisions
[Endpoints over the fleet](../../architecture/daemon/decisions.md#endpoints-over-the-fleet)
and *Endpoint caller line*. Parked: a machine endpoint's stream ends
when a drain stops the link it rides ([status](../../status.md)).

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
