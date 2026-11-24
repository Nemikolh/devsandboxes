# Background agents

Status: explored, not agreed. zidane first, any agent with a headless
server after. Needs [agent-credentials](agent-credentials.md) (an agent in
the sandbox has no model key), [helper-rpc](../active/helper-rpc.md)
(host → `devsbd` requests) and the fleet's routed streams
([fleet](../active/fleet.md),
[ADR 0046](../../decisions/0046-routed-streams-are-end-to-end-sessions.md)).

## Goal

- The agent runs in its instance, on whichever fleet member runs that
  instance, and keeps running with the user's laptop closed.
- The user drives it from zidane's GUI (desktop, web, phone), which is
  only a client: no agent loop, no model key and no other session's
  transcript on the machine the user sits at.
- What reaches an agent is authorized by devsandbox (member identity,
  trust, profiles, the sandbox's config), never by the agent or by
  zidane's own pairing.
- Between the GUI and the agent, every host on the path sees ciphertext:
  relays, the control plane, the user's own daemon and the worker's.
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
([ADR 0054](../../decisions/0054-interactive-execs-are-helper-sessions-ended-only-on-purpose.md)).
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

### End to end into `devsbd`

ADR 0046's sessions end at the two daemons (`Shared::serve_routed`,
`Shared::serve_route`): the destination daemon and the helper bridge see
the plaintext. An endpoint stream moves the far end into the container:

- **`devsbd` gets an instance key.** Generated in the container at helper
  install, kept in the per-instance state the helper owns; the host learns
  only its public half. The instance's host signs `(instance id, member,
  instance public key)` with its member key, and that attestation travels
  with the instance in the snapshot, so a client can check it against the
  membership log as it checks any member.
- **The same handshake, a different end.** The client's side runs
  `route::origin_side` as today; the destination daemon splices the stream
  onto the helper bridge unread and `devsbd` runs `route::dest_side` with
  the instance key, under a domain of its own (not `devsandbox/route/v2`),
  so a member's proof and an instance's never stand in for each other.
  (With [mtls-links](../active/mtls-links.md) this becomes the inner TLS
  session that plan gives routed streams, ended in `devsbd`.)
- **The client end** is the user's own daemon (where the GUI connects
  locally) or, later, the GUI itself holding a client key of its own.

What it buys: no relay, no control plane and no daemon on the path can
read, change, inject into or replay the stream, the worker's daemon
included. What it can't buy: the member that runs the container controls
its runtime, so a malicious worker can still read the container's memory
and files. End to end protects the path, not the box the agent runs on;
`worker` trust and `[allow]` remain the answer to whom you let run it.

### Who may open an endpoint

The daemon decides before it splices, from what it knows itself:

1. The caller is the user: a local client of the daemon, or a member at
   `full` trust whose user attached to the instance (the same notion as
   [ADR 0048](../../decisions/0048-a-profile-is-the-users-choice-and-only-its-name-crosses-machines.md)'s
   attaches).
2. Or the caller is another instance (an agent reading sessions, below).
   Its identity is the helper bridge it came in on, never anything it
   says about itself.

### An agent reading other sessions

A request from instance A for instance B's sessions goes `devsbd` (A) →
A's daemon, which knows the caller from the bridge, → B's host, which
checks, then splices to B's zidane, which serves only its own sessions:

- **Never across profiles.** A and B in different profiles: refused,
  whatever any config says, like the broker's never-routes. An instance in
  no profile reads none and is read by none.
- **Within one profile**: see the open question below.
- Read-only: the grant is to list and read transcripts, never to post into
  another session or drive its agent.

### Lifetime

An instance with a running agent session holds off idle stops, and a
client opening an endpoint on a stopped instance starts it (the daemon's
`start`), so "background" survives both directions.

## Primitives devsandbox needs

1. Model credentials through the broker ([agent-credentials](agent-credentials.md)
   step 1): an agent in the sandbox has nothing else to log in with.
2. Instance endpoints, declared by features, served by the daemon locally
   and over routed streams, authorized per stream.
3. An instance key in `devsbd` with its host's attestation, and the routed
   session's far end in `devsbd`.
4. Caller identity for in-sandbox requests (the bridge's instance) as an
   authorization input, and the profile wall in the daemon.
5. An agent-session index per instance (for the GUI to list, and for the
   read grant to name), maybe on helper sessions' `session.ls`.
6. Agent activity holding off idle stops; an endpoint open waking a stopped
   instance.

zidane's side: a headless server that trusts its one local socket, and a
GUI that lists instances' agents (`ps --json` or the daemon's API) and
connects through the endpoint instead of through its own pairing.

## Open questions

- **Reads within one profile.** Two instances both in `work`: may A read
  B's sessions by default, or only when A's sandbox config grants it (an
  `access.sessions`-style entry naming sandboxes or `*`)? Default-deny with
  an opt-in is the safer starting point.
- **The client end.** The user's daemon is enough for a GUI on a member;
  zidane's web and phone apps on a non-member need a client key and a way
  to enroll it (join tokens, [explore](join-tokens.md)).
- **One endpoint channel or many.** zidane's protocol multiplexes its own
  streams; whether endpoints are one byte stream each or carry
  sub-streams is the endpoint's business, or the mux's.
- **Instance key rotation** at rebuild (a new container, the same
  instance) and its revocation at `rm`.
