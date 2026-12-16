# Background agents

Status: agreed; instance endpoints, local and over the fleet, shipped:
[client-server](../../architecture/daemon/client-server.md#endpoint-streams),
[fleet](../../architecture/daemon/fleet.md#endpoint), the API
reference's [Endpoints](../../reference/api.md#endpoints), the helper's
[protocol](../../architecture/helper/protocol.md) (*Endpoints*),
[images-and-features](../../architecture/instances/images-and-features.md)
and the decisions
[Agents behind instance endpoints](../../architecture/daemon/decisions.md#agents-behind-instance-endpoints),
[Endpoint caller line](../../architecture/daemon/decisions.md#endpoint-caller-line),
[Endpoints over the fleet](../../architecture/daemon/decisions.md#endpoints-over-the-fleet)
and [Command endpoints](../../architecture/helper/decisions.md#command-endpoints).
Next: phase 3, an agent reading another agent's sessions.

## Goal

- An agent can read another agent's sessions only when devsandbox allows
  it, and never across profiles.
- The user drives an agent from zidane's GUI (desktop, web, phone), which
  is only a client: no agent loop, no model key and no other session's
  transcript on the machine the user sits at.

## An agent reading other sessions

A reads B's sessions through B's endpoint. A's `devsbd` asks A's host
(a `CONTROL` request, the caller known from the bridge it came in on,
never anything A says about itself) to open B's endpoint; the host
checks, then splices. The stream's caller, written by devsandbox, is
`instance:<A>` instead of `user`, so B's zidane serves it read-only.
devsandbox keeps no session index of its own: listing sessions is
zidane's protocol.

- **Never across profiles.** A and B in different profiles: refused,
  whatever any config says, like the broker's never-routes. An instance in
  no profile reads none and is read by none.
- **Within one profile, only by opt-in.** A and B both in `work`: refused
  unless A's sandbox config names B's sandbox (or `*`) in a list of its
  own, like `dispatcher.spawn`. Not under `access`, whose keys are
  credential kinds (`claim::check_kind`); proposed
  `read-agents = ["web", "*"]`.
- Read-only: the grant is to list and read transcripts, never to post into
  another session or drive its agent.

## Outside this repo

- zidane's next major runs its headless server in the instance, under
  `devsbd`'s supervision like a helper session
  ([Exec sessions](../../architecture/helper/decisions.md#exec-sessions)),
  listening only on a socket `devsbd` and it can open, authenticating no
  one. Its sessions, transcripts and files are the instance's (its
  per-instance volume), so the GUI's file panel and diffs read through
  it, and `files: 'host'` goes away. Its GUI lists instances' agents
  (`ps --json` or the daemon's API) and connects through the endpoint
  instead of its own pairing.
- The `codex` feature (`codex app-server --listen
  unix:///run/codex/app.sock`, `caller: none`) and a `claude-code`
  feature (a command endpoint).
- zidane's devsandboxes extension stops an instance after its own idle
  limit; a background agent turns that off.

## Rollout

### Phase 3: agent to agent

A new `CONTROL` op (`commands::dispatch`): the profile wall first (the
two instances' profiles differ, or either has none: denied, before any
config is read), then A's opt-in list (`read-agents`), then B's endpoint
opened with caller `instance:<A>`, B on this host or another member.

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
  protocol can't share between two clients
  (`run.attach`, [explored](../explore/helper-rpc-methods.md#interactive-and-untracked-processes)).
