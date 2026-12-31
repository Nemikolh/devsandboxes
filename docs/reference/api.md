# The devsandbox API

Every method and notification `devsandbox serve` answers on its socket,
for the dashboard, the CLI and external clients (editor extensions, GUIs,
the npm package). Read it when calling the API or changing a wire shape;
how clients use it: [client-server.md](../architecture/daemon/client-server.md).

Code: `src/serve/proto.rs` (envelope, `PROTOCOL`, `MAX_LINE`),
`src/serve/daemon.rs` (`handle`, `hello`, `subscribe`, `watch_root`,
`shutdown`, `machine` routing), `src/serve/api.rs` (`call`: every other
method), `src/inbox/wire.rs` (Inbox views, `ApiError`, `decide_*`),
`src/serve/verbs.rs` (verbs), `src/serve/helper.rs` (`helper.call`),
`src/serve/endpoint_open.rs` (`endpoint.open`),
`src/serve/forwards.rs` (`forwards.*`),
`src/broker/asks.rs` (`access.*`), `src/commands/access.rs`
(`claim_decide`: `access.claimDecide`; `list_at`, `Credential`:
`access.ls`; `revoke_answer_at`: `access.revoke`),
`src/serve/machines/api.rs` (`machines.*`), `src/serve/machines/forward.rs`
(`QUICK`, federation), `src/serve/fleet/member.rs` (`member.*`),
`src/serve/fleet/membership_api.rs` (`membership.*`),
`src/serve/fleet/reports.rs` (`graph.get`, `fleet.report|graph`),
`src/serve/relay.rs` (`api --stdio`),
`npm/devsandboxes/index.js` + `index.d.ts` (Node client; `src/serve/dts.rs`
checks the typings against the wire structs).

## Index

| group | methods | `machine`? |
|---|---|---|
| connection | `hello`, `subscribe`, `unsubscribe`, `shutdown`, `link.attach`, `links.inbound` (internal) | no |
| Inbox | `inbox.threads.list`, `inbox.thread.get\|markRead\|act\|reply\|done\|reopen`, `inbox.form.saveDraft\|submit`, `inbox.notify.dismiss\|markRead` | no |
| instances | `instances.list\|resolve\|cancel\|procs\|buildLog\|signal\|rename\|setProfile\|done` | yes |
| | `instances.watch\|unwatch` | no (`machines: true` federates) |
| | `instances.attach` (local only) | its own (never forwarded) |
| logins | `logins.listen` (local only) | no |
| sessions | `sessions.list\|rm` | yes |
| containers, config | `containers.logs\|inspect\|list\|stats`, `sandboxes.list\|get`, `services.get`, `config.findings\|migrate\|ack` | yes |
| | `roots.list` | no |
| bridges, forwards | `bridges.ensure`, `helper.call`, `forwards.list\|add\|rm` | no |
| endpoints | `endpoint.open` (local clients only) | its own (a fleet `ENDPOINT` stream, never forwarded) |
| access | `access.pending\|decide\|claimDecide\|ls\|revoke` (local only) | no |
| web | `web.status\|start\|stop`, `webPairing.open\|wait\|pending\|decide`, `webDevices.list\|rename\|set\|revoke\|verify` (local only) | no |
| verbs | `run`, `rebuild`, `start`, `stop`, `rm`, `services.rebuild`, `gc` | yes (own `API` stream) |
| machines | `machines.probe\|add\|list\|get\|rm`, `member.get\|set`, `membership.get\|adopt\|sign\|propose\|pending\|approve\|deny\|rotate\|controlPlane`, `graph.get`, `capacity.get`, `code.haves`, `instances.fetch` and `open.deliver` (peers only), `mesh.folders`, `placements.fetch` (local only) | no (`placements.fetch` names the machine it fetches from) |

Notifications: `inbox.changed`, `inbox.shown`, `instances.changed`,
`instances.snapshot`, `forwards.changed`, `forwards.status`,
`opens.done`, `roots.changed`, `access.changed`, `web.changed`, `webPairing.changed`,
`webDevices.changed`, `closing` (*Notifications*); `output`, `progress` (a verb's, *Verbs*);
`helper.record` (a `helper.call`'s).

## Transport

A unix socket, `serve.sock` in the daemon's socket dir, mode 0600; the
daemon starts on demand. Paths, lazy start, permissions and the version
handoff: [role.md](../architecture/daemon/role.md). **Whoever can connect can act as the user** on
every sandbox, like `docker.sock`; there is no other access control.
Clients that can only spawn a process use the relay instead (*Relay*
below); the npm package does.

## Framing

JSON lines: one UTF-8 JSON object per `\n`-terminated line, both ways. A
line longer than 1 MiB answers `invalid` (`request line too long`, no
`id`) and closes the connection. Blank lines are skipped. Three shapes:

```
→ {"id":1,"method":"inbox.threads.list","params":{"view":"needs-you"}}     request
← {"id":1,"result":[…]}                                                    response
← {"id":2,"error":{"code":"not-found","message":"no thread 7"}}            error response
← {"method":"inbox.changed","params":{"generation":3}}                     notification
```

- `id` is a client-chosen unsigned integer, echoed on the response.
  Requests are answered in order, one at a time per connection.
- `params` may be omitted when a method takes none (it counts as `{}`).
  Unknown params fields are ignored.
- A line with a `method` and no `id` is a notification; it can arrive
  between a request and its response.
- A line that isn't a request answers `invalid` with no `id`.

## Hello

Send it first:

```
→ {"id":0,"method":"hello","params":{"version":"0.6.0","build":1767225600,"client":"api:my-ext"}}
← {"id":0,"result":{"version":"0.6.0","build":1767225600,"protocol":1}}
```

| param | |
|---|---|
| `version` | the client's devsandbox semver; external clients send the version they were built against |
| `build` | optional; the devsandbox binary's mtime (unix secs), for dev builds |
| `client` | who's calling: `tui`, `cli`, `api:<name>`. Logged, and recorded in the store on the user's feed items (`tui` and `cli` as is, any other name as `api:<name>`) for the user's audit; never shown to owners |
| `force` | optional, internal (not in the npm typings): `true` hands off whatever the client's version, honored only from a local client of the daemon's own uid; a fleet member's after installing its control plane's version ([fleet](../architecture/daemon/fleet.md#versions)) |

Result: the daemon's `version` and `build`, the API `protocol` number, and
`"handoff": true` when the client's version is newer than the daemon's: the
daemon is then exiting, and the client should start (or wait for) a new one
([role.md](../architecture/daemon/role.md#version-handoff)). The daemon
doesn't enforce the hello: a connection that skips it is served, its user
ops recorded as client `api`. An external client that isn't a
devsandbox binary should send a version no newer than the installed one.

## Stability

`protocol` is `1`. Within one protocol number changes are additive only:
new methods, new optional params, new result fields, new error codes, new
notifications. Clients must ignore fields and notifications they don't
know. A breaking change bumps `protocol`; check it after the hello.

## Errors

`{"id":n,"error":{"code":"…","message":"…"}}`. `message` is for humans;
match on `code`. Some codes add a `data` object (`failed`, `missing-deps`: *Verbs*); it's
absent otherwise (`confirm` included; `approve`: *Verbs*).

| code | |
|---|---|
| `not-found` | the thread, action, directory, instance, sandbox, service, forward, machine, pending permission request, web device or pending pairing request named doesn't exist |
| `invalid` | bad params (missing, wrong type, unknown value), an op that makes no sense for its target, a `machine` on a method that doesn't take one, or a `machine` that isn't a non-empty string |
| `unknown-method` | no such method on this daemon |
| `denied` | the target refuses it (an archived thread is read-only; a thread that takes no replies), or a remote caller's trust doesn't reach it (*Remote callers*) |
| `closed-form` | the form was already submitted, or withdrawn by its owner |
| `conflict` | what the request was based on changed meanwhile: a config file edited since its findings were read (`config.migrate`) |
| `unsupported` | valid, but this target can't do it: a YAML config isn't rewritten (`config.migrate`); the message says what to do instead |
| `no-endpoint` | the instance declares no endpoint of that name; the message lists the ones it declares (*Endpoints*) |
| `not-running` | the instance isn't running, or its helper didn't come up once woken: no live bridge to its helper (*Endpoints*) |
| `bind-failed` | a forward's host port couldn't be bound (in use, privileged, an address not on this host) |
| `failed` | a verb exited non-zero; `data`: `{"exit": n, "instance": name \| null}` (*Verbs*). Also a machine that couldn't be reached: ssh failed, the hello failed or the protocols differ, the link is `unreachable` (*Machines*) |
| `missing-deps` | a verb was refused, having made nothing, for want of something `devsandbox install deps` can install on the host it runs on; `data`: `failed`'s plus `"deps": [name, …]` (*Verbs*) |
| `confirm` | an `rm` sent with `ask: true` needs an answer; `message` is the question, nothing was removed (*Verbs*) |
| `busy` | a limit on how often it may be asked was reached, or the daemon is restarting: a `webPairing.open` past its bounds or during a drain (*Web devices*); the message says in how many seconds to retry |
| `approve` | a `run` sent with `ask: true` reached a claim version its credential hasn't approved; `data`: `{"credential", "version"}` (short), recorded pending, the run rolled back (*Verbs*) |
| `internal` | the daemon failed (store unreadable, …); logged in `serve.log` |

### Remote callers

A remote caller's connection is served with this member's trust table
([fleet.md](../architecture/daemon/fleet.md#the-trust-table)), read from
its `member.toml` per request: a link peer's channel streams (those the
daemon answers in-process on the links it dials, and those after
`link.attach`, below). `member.*`, `membership.*`, `graph.*`, `link.*`, `links.*`, `placements.*`, `access.*`, `credentials.*`, `logins.*`, `web.*`, `webPairing.*`, `webDevices.*`, `instances.attach` and `endpoint.open` are
`denied` under either trust, as are a `subscribe` to the `access` or `web` topic and a hello's handoff. Under `trust = "worker"` (the
default) the caller may call `hello`, `subscribe` / `unsubscribe`
(`instances` and `roots` only), `instances.watch` / `unwatch`, the quick calls (the
`machine`-taking methods in the index but the verbs), `capacity.get`,
`code.haves`, `mesh.folders` (its `root` confined like a verb's), `instances.fetch` (an instance under the caller's fleet root only), `roots.list`, `open.deliver` (its `root` the caller's, never confined; under either trust its own check gates it) and the verbs but `gc` (`all` only while every instance here
is in reach; `gc` is host maintenance, `full` only), never with `machine` or `machines: true` but an `instances.watch`'s (a member watching its control plane, which only the control plane serves); every `root` / `dir`
must be under this member's fleet root for the caller (a control plane's, a fleet member's) or exactly one of its
own roots (`roots.list`'s, `member.toml`'s `roots` among them), every named
instance or container one of theirs; `config.migrate` / `config.ack`
only under the fleet root; answers and pushed snapshots are cut to those
roots' instances. Anything else is `denied`, naming `devsandbox machine
trust full` (run on this member) as what opens it. Under `full` the
caller has the API a local client has.

`fleet.*` goes by the member key the caller's link proved (over a routed
stream, its origin's, never the relay's), under either
trust, never by the table (*`fleet.*`*): `fleet.leave` and `fleet.forget`
only from the control plane of this host's membership log (its name and its key
there, never the name alone) and only after a revoke in that log,
`fleet.rm` and `fleet.place` only on the control plane (the log's control plane is this host)
and from a member of the log (its name and key), `fleet.rm` of itself or
of a revoked member, `fleet.place` from a held introduction's too;
`fleet.propose` only on the authority, from a member of the log;
`fleet.sync` and `fleet.graph` from a member or an introduced one;
`fleet.report` only on the control plane, from a member of the log or a held
introduction's (name and key). Anything else, a local
client, a peer that proved no key and an introduced (capped) member's
`fleet.rm` or `fleet.propose` included, is `denied`.

### `link.attach`

Internal (not in the npm typings): the first line of a connection that
carries one of a link's channel streams (a `fleet-link --peer` sends it,
[fleet.md](../architecture/daemon/fleet.md#peer-links)). From then on that
connection is a remote caller's (*Remote callers*); there is no way back.

| params | result | errors |
|---|---|---|
| `{"peer": name, "channel": "api" \| "pty" \| "tunnel" \| "transfer" \| "agent" \| "route" \| "endpoint" \| "cred", "key": "ed25519:<hex>", "introduced_by"?: name}`: `peer` 1 to 255 bytes, a machine name (letters, digits, `.`, `_`, `-`, not starting with `.` or `-`), logged; `channel` required; `key` required, the member key the link proved for the peer; `introduced_by` its introducer when it's held as an introduction (capped), else absent or `null` | `{"ok": true, "trust": "worker" \| "full"}`, this member's trust at the time | `denied` (a remote caller's connection already, a second attach included, or a connection of another uid), `invalid` (a bad `peer`, a missing or bad `channel` or `key`, a bad `introduced_by`; bytes past the attach line already sent, or a subscribed connection, for a channel other than `api`), `failed` (no data dir for the fleet root) |

The caller is link peer `peer`, which proved `key`: its fleet root is
`fleet/<peer>/` in the data dir (created by the attach), its `fleet.*`
calls are admitted by `key` (*Remote callers*), and its verbs run with
the daemon's own env, whatever they send, `SSH_AUTH_SOCK` the peer's
relayed agent (`agent-link-<peer>.sock`) while that answers.

- `api`: the connection goes on as an API connection, the trust table's,
  its first byte after the answer the client's (no sentinel on a link
  stream).
- `pty`, `tunnel`, `transfer`, `agent`, `endpoint`: once the answer is out the
  connection stops being JSON lines; its bytes are that channel's stream,
  as on a fleet link ([fleet.md](../architecture/daemon/fleet.md)):
  `pty` a session attach or exec (needs the host side's helper client,
  else the stream closes), `tunnel` a forward's bridge, each into an
  instance the trust table reaches; `transfer` one transfer into the fleet
  root; `agent` this host's ssh agent (a `1` byte, then the relay) while
  this host's `member.toml` grants it to `peer` at `key` (its `[[agent]]`
  grant for `peer`, followed through the membership log's rotations, and
  `key` `peer`'s current key there), else a `0` byte and the close;
  `endpoint` one endpoint of an instance the trust table lends
  (`fleet::endpoint::serve`, gating the instance on the peer's reach;
  without the host side's helper client it answers `internal`, this
  daemon runs no bridges; [fleet.md](../architecture/daemon/fleet.md#endpoint)).
- `route`: once the answer is out the bytes are a routed stream from
  `peer` ([fleet.md](../architecture/daemon/fleet.md#routed-streams)),
  relayed toward its next hop or, for this host, served on its inner
  channel as a stream of its proven origin's, under the trust table for
  the origin.

The client sends nothing after the attach line until it has read the
answer: bytes the daemon already holds past the line refuse the attach
(`invalid`) rather than being lost.

### `links.inbound`

Internal (`devsandbox fleet-link --peer`'s; not in the npm typings): a
link that machine `peer` dialed to this host is up
([fleet.md](../architecture/daemon/fleet.md#peer-links)), for as long as
this connection is open. While it is, `peer` is an inbound neighbor
(`machines.list`, below); the newest announce of a name wins, so an older
connection closing doesn't remove a newer one's.

| params | result | errors |
|---|---|---|
| `{"peer": name, "version": hello, "control_plane"?: bool, "behind_here"?: why, "behind"?: why}`: `peer` a machine name; `version` the dialer's link `Hello` (`<semver> <git> <published\|dev> <os>/<arch> <control_plane\|member> <control-plane name\|-> <sha256 prefix\|-> <dev\|nodev>`); `control_plane` (default `false`) whether it said it's the control plane (on the fleet's authority, its platform word then decides whether this host's dev build is pinned, [fleet: Versions](../architecture/daemon/fleet.md#versions)); `behind_here` / `behind` (default `null`) why this host / `peer` is behind the fleet's pinned build, as the `fleet-link`'s decision on the link says: `machines.list`'s and the federated snapshot's `behind_here` / `behind` for `peer` while its link is connected | `{"ok": true}`; then the daemon holds a link to `peer` over `fleet-<peer>.sock`, whose `roots.list` gives `peer`'s roots. When this host's control plane changes the daemon sends `links.cycle` (no params) on this connection: the `fleet-link` ends the link | `denied` (a remote caller's connection or another uid's; or `machines.toml` has an entry named `peer`, any kind: the message names it), `invalid` (a bad name, a missing param), `failed` (no machines registry), `internal` (`machines.toml` doesn't read) |

## Inbox threads

Every `inbox.thread.*` method names its thread one of two ways:

- `{"thread": 12}`: the store id, from any summary. Stable for the
  thread's life.
- `{"owner": "bab-disp", "key": "pr-6900"}`: an owner thread (`devsbd
  thread put`) by its owner, the instance name or `instance_id`, and its key. The id is tried
  first; a name that named several instances over time (removed instances
  keep theirs on archived threads) picks the live thread, then the most
  recently changed. Notification threads aren't addressable this way.

Giving both, or neither, is `invalid`; no match is `not-found`.

### Thread summary

What `inbox.threads.list` returns per thread, and the top of
`inbox.thread.get`:

| field | |
|---|---|
| `id` | store id (u64) |
| `owner` | owner's `instance_id`; `host:` on an ask thread no instance makes (a pairing request, a pending claim version) |
| `owner_name` | owner's instance name when it last wrote; `devsandbox` for `host:` |
| `key` | thread key, or `null` (an unkeyed notification) |
| `kind` | `thread` (`devsbd thread put`), `notify` (`devsbd notify` records), `guard` (the host asking about an item the git guard set aside, or the one per instance counting the items past 10 that wait) or `ask` (the host asking for a registry, `ask` says which: a permission request, key its `R-…` id, owner the requesting instance; a web pairing request, key its `P-…` id, owner `host:`; or a credential's pending claim version, key `<credential>:<version>` (the full hash), owner `host:`); a guard or ask thread is addressed by id and answered on the host only |
| `state` | `needs-you` \| `active` \| `done`; `null` on a notification |
| `status` | the owner's status line, or `null` |
| `title` | a thread's, guard or ask thread's title; a notification's newest message, first line |
| `level` | a notification's newest level (`info` \| `warn` \| `error`), else `null` |
| `unread` | |
| `archived` | the owner was removed: read-only history |
| `needs_you` | in the `needs-you` view (what badges count) |
| `changed_at` | unix secs of the last change |
| `ask` | an `ask` thread's question, by `type`: `{"type": "access", "answers": "scope" \| "presence" \| "login"}` (which answers it takes: once, this instance, always or deny; no always; once or deny), `{"type": "pairing"}` (approve, with the code the device shows, or deny), or `{"type": "claim", "credential", "version"}` (approve or drop; `version` the full hash); `null` on every other kind |

### `inbox.threads.list`

Params: `{"view": "needs-you" | "active" | "done" | "all"}`, default `all`.
Result: an array of summaries, last change first. The views are the
dashboard's, by the same code (`src/inbox/view.rs`):

- `needs-you`: live threads in state `needs-you`, plus unread notifications.
- `active` / `done`: live threads in that state.
- `all`: everything, archived threads and read notifications included.

Errors: `invalid` (unknown view).

### `inbox.thread.get`

Params: a thread address. Result: the summary's fields plus

| field | |
|---|---|
| `link` | `http(s)` link (a notification's: its newest record's), or `null` |
| `child` | the key, among the owner's dispatcher children, of the child it's about (host actions target it), or `null`: the thread is about the owner itself |
| `compose` | `{"placeholder": …, "hint": …}` when it takes replies, else `null`; `hint` is one line saying what sending does now |
| `actions` | `[{"id","label","done","host","sends_event"}]`: `host` is the host verb (`vscode`, `terminal`, `logs`, `forward`, `open`, `rm`, `guard`: a guard thread's `keep`/`dismiss`, `access`: an ask thread's `once`/`instance`/`always`/`deny`, answered with [`access.decide`](#accessdecide), `pairing`: a pairing ask thread's `approve`/`deny`, answered with [`webPairing.decide`](#webpairingdecide), or `claim`: a claim ask thread's `approve`/`drop`, answered with [`access.claimDecide`](#accessclaimdecide)) or `null`; `sends_event: false` means host-only |
| `feed` | an owner thread's feed, oldest first (first-insert order); see *Feed items* |
| `notes` | a notification's records, newest first: `[{"id","level","msg","link","at"}]` |
| `events_pending` | events the owner hasn't acked yet |

Errors: `invalid`, `not-found`.

#### Feed items

Each item has `type`, `seq` (arrival order across the whole Inbox) and `at`
(unix secs of first insert), plus:

| `type` | fields | |
|---|---|---|
| `message` | `id`, `blocks`, `edited`, `withdrawn` | from the owner (`devsbd thread send`); `blocks`, by `type`: `{"type":"markdown","text"}` (on a `guard` or `ask` thread, plain text the host wrote from sandbox- and feature-written values: shown verbatim, never rendered as markdown), or `{"type":"fields","items":[{"label","value"}]}` (a key/value list, in order; clients show aligned `label  value` rows), or `{"type":"form",…}` (see *Forms*). `edited`: replaced in place since first sent; `withdrawn`: the owner took it back |
| `reply` | `text` | the user's reply |
| `submission` | `message`, `form`, `answers` | the user submitted form `form` of message `message`: every question's answer (see *Forms*). Clients show the answers here, with the outcome that follows, not only under the older message |
| `action` | `action`, `label` | the user pressed an action (its id, its label then) |
| `marker` | `marker`, `from`, `to` | one line: `done` / `reopen` by the user (`from`/`to` `null`), or the owner's `state` / `status` change (`from` → `to`, a status may be `null`), `gone`: a guard thread's set-aside item no longer exists, or `expired`: an ask thread's question ended unanswered (`from`/`to` `null`). Consecutive status changes collapse into one marker |

A put that changes only other header fields (title, link, actions,
`compose`) adds nothing to the feed. The store also records which client
made each user item; the API and owners' events never carry it.

### Mutations

Each answers `{"ok": true}`, is one locked store write, and enqueues the
event the dashboard would (the owner pulls it with `devsbd events`, or gets
it at once on `devsbd events --follow`).

| method | params | does | errors |
|---|---|---|---|
| `inbox.thread.markRead` | address | mark read | `not-found` |
| `inbox.thread.act` | address + `"action": "<id>"` | press an owner's action: an `action` event (a `done: true` action also sets the thread done) | `not-found` (thread or action), `invalid` (host-only action, notification, guard or ask thread), `denied` (archived) |
| `inbox.thread.reply` | address + `"text": "…"` | a `reply` event; trimmed, cut at 2000 chars | `not-found`, `invalid` (empty, notification, guard or ask thread), `denied` (archived, takes no replies) |
| `inbox.thread.done` | address | set done (a `done` event); already done: nothing | `not-found`, `invalid` (notification, guard or ask thread), `denied` (archived) |
| `inbox.thread.reopen` | address | reopen a done thread (a `reopen` event); not done: nothing | `not-found`, `invalid` (notification, guard or ask thread), `denied` (archived) |
| `inbox.form.saveDraft` | address + `"message": "<id>"`, `"answers": {…}` | merge `answers` (any subset of the questions) into the form's draft; no event | `not-found` (thread, message, or no form on it), `closed-form`, `invalid` (unknown question, wrong type, bad value; one bad answer refuses all), `denied` (archived) |
| `inbox.form.submit` | address + `"message": "<id>"`, `"answers": {…}` | submit the form: `answers` over the draft over the defaults, one `submit` event with every answer | as `saveDraft`, and `invalid` listing the required questions left unanswered |
| `inbox.notify.dismiss` | `{"thread": id}`, or `{"all": true}` | remove one notification thread, or every one | `not-found`, `invalid` (an owner thread, or `all` with a thread) |
| `inbox.notify.markRead` | `{"thread": id}`, or `{"all": true}` | mark one notification thread read, or every one (owner threads are untouched) | `not-found`, `invalid` (an owner thread, or `all` with a thread) |

### Forms

A message block `{"type":"form", …}`:

| field | |
|---|---|
| `id` | the form's id |
| `title` | or `null` |
| `submit` | the submit button's label |
| `questions` | by `type`, each with `id`, `label` (inline markdown), `context` (markdown or `null`), `required`, `under` and `when` (a follow-up, below; `null` otherwise): `{"type":"choice","options":[{"id","label","description"}],"multiple","default"}` (`default`: an option id, ids when `multiple`, or `null`), `{"type":"text","placeholder","default","multiline","max"}` (`max` in bytes), `{"type":"confirm","yes","no","default"}` (`yes`/`no`: labels or `null`) |
| `state` | `open` \| `submitted` \| `withdrawn` (the owner withdrew the message, or re-sent it without the form) |
| `draft` | the saved answers (`inbox.form.saveDraft`) of a form not submitted (a withdrawn one keeps its draft), `{}` once submitted |
| `answers` | once submitted, every question's answer; `null` before |

Answers are keyed by question id: a choice takes an option id, a
`multiple` choice an array of ids, a text question a string (at most `max`
bytes), a confirm `true`/`false`. A submission's answers have every
question, defaults filled in: unanswered optional text is `""`, an
unanswered `multiple` choice `[]`, an unanswered optional choice or
confirm `null`. A required question needs an answer (text: not blank;
`multiple`: at least one id). A form is submitted once; a submitted form
is frozen, whatever its owner re-sends.

A question with `under` follows up that (earlier, top-level) question:
show it under its parent, unnumbered. With `when` too (the parent is a
choice) it applies only while the parent's answer (given, else draft, else
default) picks that option: otherwise hide it; it is never required then,
and the submission has it `null` whatever was given or drafted for it
(`saveDraft` still keeps its draft). Without `when` it always applies.

Host verbs (`vscode`, `terminal`, …) run in the client that shows the
button; the API doesn't run them, and refuses a host-only action. An action
with both a host verb and an event (`notify: true`, `done: true`) sends only
its event through `act`. Marking a thread done through the API doesn't mark
its child instance done. A guard thread takes no user op: the error names
`devsandbox guard keep <id>` and `devsandbox guard dismiss <id>`, which
answer it on the host (as the dashboard's buttons do); for the overflow
thread, which counts the items past 10 that wait, it says the next
command on a terminal asks about each and names `devsandbox guard ls`.
An ask thread takes none either: the error names `devsandbox access
approve <id>` and `devsandbox access deny <id>`, for a pairing request
`devsandbox web approve <code>` and `devsandbox web deny <id>`, for a
pending claim version `devsandbox access approve <credential> --version
<short>` and `devsandbox access revoke <credential> --version <short>`;
[`access.decide`](#accessdecide), [`webPairing.decide`](#webpairingdecide)
or [`access.claimDecide`](#accessclaimdecide) answers it, and the thread
closes once the request or version leaves the pending list.

## Instances

### `instances.list`

Params: `{"dir": "/abs/path/to/config-root", "depth": "full"}`, `dir`
the directory `-C` would take. Absolute: the daemon's cwd is `/`. Result:
the `ps --json` snapshot's `data` (every instance, not only the
running ones), without the
envelope: the API versions itself through `protocol`; plus a top-level
`thread_children`.

`depth` (optional) is how much of the container runtime it asks, cheapest
first:

| `depth` | adds | cost |
|---|---|---|
| `disk` | state + config only; every container status is `{"state": "unknown"}`, no drift, cpu/mem or runtime `version` | no runtime call |
| `listing` | container statuses, drift, each runtime's `version` | tens of ms |
| `full` (absent) | `cpu`/`mem` | about 1.5 s on docker (a stats sample) |

The result's top-level `depth` says how far it went (`disk`, `listing`,
`full`): the asked one, `disk` on a host with no runtime.

`runtimes` lists the container runtimes in use, the default one first, then
those instances are recorded on: `[{"name": "docker", "installed": true,
"version": "27.3.1", "error": null}]`, `name` being `docker`, `podman` or
`apple`. They are asked in parallel. One that is down, slow or not
installed has an `error` (in the snapshot's `error` too), and its
containers are `unknown`, or in a watched root's pushes their last known
status, never `missing`. An instance made with `isolation = "none"` has no
container: its `container` and `runtime` are `null` and its status `host`,
or `missing` when its folder is gone; `os_sandbox`, on these rows only, is
whether it is in the OS's sandbox; `activity` says how many `sessions`
and `runs` it has, absent when none; `ports` is what its `port-env` gave it,
`{"PORT": 3001}`, absent when nothing (`run --json` has it too); what needs a container answers an
error for it. Each other instance row says its `runtime`, and a
service's `containers` are `[name, status, runtime]`: an isolated one has
one per instance using it, a global one, one per runtime those are on (the
default's when none uses it), all of the same name.

Each instance row carries `profile` (absent when it has none) and
`profile_disallowed` (`true` when its sandbox no longer allows that
profile; `false` when the sandbox doesn't resolve)
([profiles](../architecture/instances/profiles.md#shown)); each sandbox
row carries `profiles`, the profiles its instances may be in, in
preference order (absent when the config declares none or the sandbox
doesn't resolve).

Every instance, sandbox and service row carries `root`, the config root
it's from (`null` for an instance older than that record), and
`mesh_root`, the name the membership log signs that root under
([Signed configs](../architecture/daemon/decisions.md#signed-configs)):
on the authority the name `mesh/roots.toml` binds to it, on a member the
signed copy the root is exactly (`fleet::mesh::root_id`). Absent for an
unsigned root, and in a local `ps --json` (the daemon tags rows,
`InstancesList::of`). A federated snapshot's rows also carry `machine`
(*Federated snapshots*).

`thread_children` maps each dispatcher's `instance_id` to its children by
thread key, `{"<owner id>": {"<key>": "<instance name>"}}`: the child a
thread's `child` key names, as the control ops resolve it (a key ambiguous
across sandboxes is left out). `{}` when there are none or the state
doesn't read (the snapshot's `error` says why). Not in `ps --json`.

On a host with none of its `runtimes` installed (no binary on `PATH`: a
driver) any `depth` is `disk` and nothing is asked of a runtime;
each entry is `"installed": false` with a `null` `error`
([host-poll.md](../architecture/daemon/host-poll.md#a-host-with-no-runtime)).

Errors: `invalid` (missing or relative `dir`, unknown `depth`), `not-found`
(no such directory).

Each call collects anew (uncached): it's for the CLI and scripts. A client
that shows a root continuously watches it instead (`instances.watch`), so
any number of dashboards cost the runtime one poll.

### `instances.watch` / `instances.unwatch`

Params: `{"dir": "/abs/path/to/config-root"}`. Result: `{"ok": true}`.
Connection-level, like `subscribe`: while this connection is open and
watches `dir`, the daemon pushes `instances.snapshot` for it (see
*Notifications*). Watching needs a `subscribe` to `instances` first, since
the pushes are notifications; unsubscribing from `instances` drops every
watch, and so does hanging up. A client re-watches after a reconnect.

While at least one connection watches a root, the daemon's container poll
runs every 2 s (otherwise on container events and a timer, see
`instances.changed`) and joins every watched root against its
one listing of each runtime in use; stats (`cpu`/`mem`) are asked at most every 7 s, and at once
for a root that hasn't had them yet. A snapshot between stats passes
carries each running container's last `cpu`/`mem` over and says `depth`
`full` like a stats pass: a push's `depth` is how complete it is (`disk`:
statuses `unknown`; `listing`: statuses, no `cpu`/`mem` yet; `full`:
both), what a one-shot reader like `ps` waits on. With nothing watched,
nothing is collected.

The first snapshot comes at once: the cached one when another watcher
keeps the root fresh, else one at `disk` depth (no runtime call), then a
`listing` one on the poll's next pass and a `full` one after its stats. A
`state.toml` change (a phase, a new instance) re-polls within 0.5 s.
Watching a root twice is one watch; `instances.unwatch` of a root not
watched is fine.

With `"machines": true` every push for `dir` is federated: merged with
every machine's rows (registered or inbound), plus a top-level `machines`, and the
machine links stay up while such a watch lasts (*Machines*, *Federated
snapshots*). Re-watching with another `machines` switches the variant.
From a remote caller (a link peer) it is served only by the fleet's control plane
(else `denied`), and the push never has that peer's own rows nor its
`machines` entry; other machines' rows stay, whatever the trust (this
host's own rows are cut as for any of its pushes).

Every push from the poll carries this host's `capacity` at the top level
(the same in every root's; the first `disk`-depth push of a new watch has
none), and each `machines` entry its machine's, from that machine's last
push (`null` before one carried it):

#### Capacity

```json
{"runtimes": [{"name": "docker", "default": true}, {"name": "podman", "default": false}],
 "cpus": 8, "mem_total": 34359738368, "mem_available": 21474836480,
 "disk_free": 128849018880, "disk_total": 536870912000, "running": 3,
 "caps": {"cpus": null, "mem": 17179869184, "disk": null, "instances": 4},
 "gpu": {"count": 1, "lent": false}}
```

Sizes in bytes; `null` is unknown. `cpus` and `mem_total` are the
runtime's (`docker info` `NCPU` / `MemTotal`, podman's `host.cpus` /
`host.memTotal`; a VM-backed engine's VM), asked at most once a minute.
`mem_available` (`/proc/meminfo` `MemAvailable`) and `disk_free` /
`disk_total` (the filesystem of the runtime's data root) only for a
native Linux engine, else `null`. `running`: instances whose container
runs. `caps`: `member.toml`'s `[caps]` soft caps (`null` when none is set): never enforced, over one is
a note ([fleet.md](../architecture/daemon/fleet.md#capacity)). `runtimes`:
the container runtimes installed, the default one (where a sandbox without a
`runtime` goes) first and marked `default`; the other fields are that one's,
so without it they are unknown, `running` 0 and the caps kept. Empty is a
driver, never placed on. `gpu`: the runtime can give a container every NVIDIA GPU
(`null`: none usable, or unknown; absent reads as `null`); `count` its
`/dev/nvidia<N>` nodes, for a native Linux engine only (else `null`),
`lent` whether placed work may use it there (`member.toml`'s `[allow]
gpus = true`, or `trust = "full"`).

Errors: `invalid` (missing or relative `dir`; watch without the
`instances` subscription), `not-found` (watch of a missing directory;
unwatch only needs `dir` absolute).

### `instances.resolve`

Params: `{"name": "<name>"}`, as the CLI's `<name>` takes it. Result:
`{"matches": ["web", "web-2"], "found": [{"name": "web", "machine":
null, "root": "/home/me/.devsandboxes", "sandbox": "web"}, …]}`, sorted: an exact instance
name or id if any matches, else every instance of that sandbox or folder
basename. Two or more is the caller's to pick from (the CLI prompts on its
TTY), not an error; then it sends the chosen name to a verb. `found` is
`matches` again, in order, with where each lives: the unqualified name,
its machine (`null`: this host), its config root there (`null` for
instances older than that record) and its sandbox (what the CLI's
identity prompt asks `config.findings` about).

`"machines": true` asks this host and every machine, registered or inbound (*Machines*,
*Federated calls*).

Errors: `not-found` (nothing matches), `invalid` (no `name`).

### `instances.cancel`

Params: `{"instance": "<name>"}`, an exact instance name (resolve first).
SIGINTs the process recorded as building it (its process group, else the
pid alone), whoever started it; `run` then rolls back, `rebuild` records the
instance failed. Read fresh from `state.toml`,
and only while the instance is in flight, so a recycled pid isn't
signalled. Result: `{"ok": true, "pid": n}`, before the verb has stopped:
its own request answers once it has.

Errors: `not-found` (no such instance), `invalid` (not building any more:
ready, failed, or its process is gone), `internal` (the signal failed).

### `instances.procs`

Params: `{"instances": ["web", "api-2"]}`, exact instance names. Result:
an object keyed by each name, its container (from `state.toml`) listed
then:

```json
{
  "web": {
    "processes": [{"pid": "1", "ppid": "0", "args": "sleep infinity"}],
    "signalable": true,
    "runs": [{"id": "1790000000-a1b2", "state": "exited 4", "started": "2026-09-21T14:13:20Z", "argv": "sh -c make"}],
    "sessions": [{"id": "1790000001-c3d4", "state": "running", "attached": false, "started": "2026-09-21T14:13:21Z", "argv": "bash -l"}]
  },
  "api-2": {"error": "not running"}
}
```

`processes` is `ps -eo pid,ppid,args` in the container, strings as printed
(the runtime's `top` fallback's aren't guaranteed numeric).
`signalable`: the pids are the container's own; `false` when the image has
no `ps` and the runtime's host-side `top` listed it instead (host pids,
which can't be signalled from inside). `runs` are the helper's tracked runs
(`devsbd run ls`), oldest first: `state` is `running`,
`lost`, `exited <code>` or `killed <signal>`; `[]` without a helper that
tracks runs. `sessions` are the helper's sessions (`devsbd session ls`,
what `devsandbox exec` runs in), oldest first: `state` as a run's,
`attached` whether a client is; absent without a helper that has
sessions.
An instance that isn't in `state.toml`, isn't running, or
whose listing failed is an `{"error": "…"}` entry, never a failed call.
Up to three `exec`s per instance (`ps`, `run ls`, `session ls`): seconds
on a busy machine.

For an instance with `isolation = "none"`, `processes` are those of its
sessions and runs, with this host's pids, and `runs` the `exec`s without a
terminal and lifecycle commands with something still running, always
`running`. Only this user's own command line and dashboard get it; anyone
else gets an `error` entry.

Errors: `invalid` (no `instances`), `internal` (`state.toml` doesn't
read).

### `instances.buildLog`

Params: `{"instance": "<name or id>", "lines": 500, "ansi": false}`: an
exact instance name or `instance_id`; `lines` optional (500, at most
10000); `ansi` optional (false). Result: the end of its build log
(`devsandbox logs --build`),
`{"text": "…", "cut": false}`, `cut` when earlier lines were left out;
`null` when it has none yet. A cancelled `run` drops its record, so its
log is then `not-found`.

A log written through a pty (its header's `# tty <cols>x<rows>` line, see
*Verbs* `tty`) is replayed through a terminal emulator at that size, so
progress displays that redraw in place come out as their final state. Its
lines are plain text, or with `ansi` carry SGR escapes (`ESC[…m`: colours,
bold, …) and no other escapes. A log written through pipes is its lines as
they are (a `\r` redraw keeps its last state), whatever `ansi` says.

With `"offset": <n>` (bytes; `lines` and `ansi` then don't apply) the
result is the log's bytes from there instead, what `logs --build
--follow` on a machine prints as they come:
`{"text": "…", "next": <n>, "tty": false, "complete": false}`, at most
128 KiB (`build_log::PAGE_BYTES`) of them as UTF-8 text (invalid bytes as
U+FFFD; a character the page or a write in progress cuts is left for the
next page, `build_log::page_text`), `next` the offset after them, `tty`
for a pty log, `complete` once nothing comes after: `next` is the log's
end and the instance wasn't in flight before the read. A follow asks
from `0`, then from each `next` until a page is `complete`; `null` as
above. An offset past the end is an empty page.

Errors: `not-found` (no such instance), `invalid` (no `instance`, a
negative `lines` or `offset`, a non-boolean `ansi`), `internal` (the log or
`state.toml` doesn't read).

### `instances.signal`

Params: `{"instance": "<name>", "pid": "42", "signal": "TERM"}`: an exact
instance name, a pid of its container (from `instances.procs`, when
`signalable`) as a string of digits, `signal` `TERM` or `KILL`. Runs the
runtime's `kill` in the instance's container (from `state.toml`). Result:
`{"ok": true}` once `kill` succeeded, not once the process is gone. With
`isolation = "none"`, only a pid `instances.procs` lists is signalled, and
only for this user's own command line and dashboard (`unsupported` for
others).

Errors: `invalid` (another signal, a pid that isn't a positive number, a
missing param), `not-found` (no such instance), `internal` (the runtime's
`kill` failed: no such process, the container isn't running).

### `instances.rename`

Params: `{"instance": "<name>", "newName": "<name>"}`, an exact instance
name. Moves its `state.toml` key, as `devsandbox rename`: the container,
worktree and instance id keep theirs. Result: `{"instance": "<new name>"}`,
trimmed.

Errors: `not-found` (no such instance), `invalid` (a new name `commands::check_instance_name`
refuses, as `run --name` does: empty, longer than 200 bytes, not
`[A-Za-z0-9][A-Za-z0-9_.-]*`, holding `..` or ending in `.` or
`.lock`; a `/` is refused as the `<machine>/<instance>` form; the same name, one already taken, or the instance is still
being built by a `run`/`rebuild`), each with the CLI's message;
`internal` (`state.toml` doesn't read or write).

### `instances.setProfile`

Params: `{"instance": "<name>", "profile": "<profile>"}`, an exact
instance name. Switches its profile, as `devsandbox profile <instance>
<profile>`, checked against what its sandbox allows in its own config root
(the one recorded on the instance, so no `root` param) as that config is
now; also makes it the sandbox's last profile, `run`'s default
([profiles.md](../architecture/instances/profiles.md#switching)). Nothing
restarts. Result: `{"instance": "<name>", "profile": "<profile>"}`.

Errors: `not-found` (no such instance), `invalid` (a missing param, a
profile the sandbox doesn't allow, naming the allowed ones, a sandbox with
no profiles, an allowed set that can't be told: no recorded config root,
an unreadable config, a sandbox no longer in it, each saying which; or the
instance is still being built by a `run`/`rebuild`), each with the CLI's
message; `internal` (`state.toml` doesn't read or write).

### `instances.done`

Params: `{"instance": "<name>", "done": true}`, an exact instance name.
Sets (`true`) or clears its done flag, as `devsandbox done|undone`;
idempotent (an instance already done keeps its original time). Result:
`{"instance": "<name>", "done": true}`, the flag as it now is. With
`machine` and `done: true`, an instance this host placed there
(`placements.json`) is fetched back first, as `placements.fetch` does,
best effort: a fetch-back that fails adds `"warning": "cannot fetch
<machine>/<instance> back: <why>"` to the machine's answer, the flag set
anyway ([fleet.md](../architecture/daemon/fleet.md#moving-code),
*Fetch-back*).

Errors: `not-found` (no such instance), `invalid` (a missing param),
`internal` (`state.toml` doesn't read or write).

### `instances.attach`

Params: `{"instance": "<name or id>", "machine"?: "<machine>"}`, no
other field. This user's client attaches to the instance for as long as
the connection stays open, and the daemon records it in memory
(`serve::attaches`, [fleet.md](../architecture/daemon/fleet.md#last-attach)):

- without `machine`, `instance` is this host's (an exact name or instance
  id in `state.toml`), and its latest attach is from here;
- with `machine`, it is that machine's instance, as the CLI named it there,
  and the record is this host's own attach to it.

The CLI holds one, on a connection of its own, around a TTY `exec`
(`exec --service` too; a non-tty `exec` records nothing), a `PTY` dial
to a machine with a terminal (not a piped one), and `devsandbox vscode`
(opened and closed at once); best effort, never starting a daemon. A
connection whose only requests are `hello` and `instances.attach`
doesn't hold the daemon: no idle holder, and a drain cuts it without
waiting. A hang-up, a drain included, ends the record. A link peer's attach is its `PTY` stream, so the method
is for local clients of this user only, never forwarded. Result:
`{"ok": true}`.

Errors: `denied` (a link peer, or another user), `not-found` (no such
instance here), `invalid` (bad params), `internal` (`state.toml` doesn't
read).

### `logins.listen`

No params. The loopback port on which this daemon proxies the logins of
instances with no container, bound now if it wasn't
([host.md](../architecture/credentials/host.md#the-listener)). The `exec`
of such an instance calls it. The port alone gives nothing: each connection
needs its instance's password. For this user's local clients only, never
forwarded. Result: `{"port": 49731}`.

Errors: `denied` (a link peer, or another user), `internal` (this daemon
brokers no credential, is stopping, or can't listen).

## Sessions

An instance's resumable sessions (`devsandbox exec`'s, and a fleet link's
`PTY` streams', docs/architecture/daemon/fleet.md), through its helper's
`session.*` RPC methods (`serve::api::helper_rpc`). The instance is an
exact name, else an instance id, whose config root is under `root`
(canonicalized), and must have the helper. The helper's `session.*`
methods are root only: an instance whose helper daemon isn't root
(`containerUser`), or an older helper, answers `unsupported`.

An instance with `isolation = "none"` has no helper: devsandbox answers
itself, in the same shape, to this user's own command line and dashboard. A
machine or a paired device with the [host terminals
permission](../architecture/instances/lifecycle.md#terminals-from-elsewhere)
gets the same for one in the OS's sandbox: a machine by its link's key, a
device by its token in `device`, which only the web server sends. Else
`denied`, the message saying what would allow it, or `unsupported` for
another client of the API.

Errors of both: `invalid` (a missing param, a relative `root`),
`not-found` (no directory `root`; no such instance in it; no live bridge
to it: not running), `unsupported` (no helper, a helper without RPC, or
one not offering the method), `failed` (the helper's `error`, as
`<method>: <code>: <message>`, or the call broke), `internal`
(`state.toml` doesn't read).

### `sessions.list`

Params: `{"root": "/abs/config/root", "instance": "<name or id>",
"device"?: "<token>"}`. Result: `{"sessions": ["<line>", …]}`, the helper's `session ls` lines
(`<id> <state> <attached|detached|-> <started> <argv…>`), oldest first.

### `sessions.rm`

Params: `{"root": …, "instance": …, "id": "<session id>", "device"?: …}`. Ends
session `id` as `devsbd session rm` does (SIGHUP to its command's group,
SIGKILL if it's still there after a grace period). Result: `{"ok":
true}`. Also `invalid` for an id not in a session id's shape
(`<unix secs:010>-<4 hex>`).

## Containers

Only devsandbox's own containers (names starting `devsandbox-`, instances
and services alike): the API is no generic runtime proxy. A runtime error
is `internal` with the runtime's message, a missing container included:
the runtimes' messages don't tell it apart from a runtime that's down
reliably enough for `not-found`. A global service's name may be on two
runtimes: the answer is about a running container, the default runtime's
first.

### `containers.logs`

Params: `{"container": "devsandbox-web", "lines": 50}`, `lines` optional
(50, at most 10000). Result: `{"text": "…"}`, its last lines of stdout
and stderr.

Errors: `invalid` (no `container`, not a `devsandbox-` one, a negative
`lines`), `internal` (the runtime failed).

### `containers.inspect`

Params: `{"container": "devsandbox-web"}`. Result: the runtime's inspect
JSON, parsed (docker and podman: an array of one object; Apple's
`container`: its own shape).

Errors: `invalid` (as `containers.logs`), `internal` (the runtime failed,
or its output isn't JSON).

## Sandboxes

### `sandboxes.list`

Params: `{"root": "/abs/path/to/config-root"}`. Result: the config's
sandboxes, sorted by name: `[{"name": "web", "root": "/abs/…"}, …]`
(objects, so fields can be added; `root` is the canonical root). A root
without a config file has none: `[]`. `"machines": true` adds every
machine's (*Machines*, *Federated calls*). `"on_host": true` marks one that
says `isolation = "none"`.

Errors: `invalid` (missing or relative `root`, or a config that doesn't
load: the message says why), `not-found` (no such directory).

### `sandboxes.get`

Params: `{"root": "/abs/path/to/config-root", "name": "web"}`. Result:
the sandbox's config as TOML text, what the dashboard's config view shows:

```json
{"original": "extends = [\"base\"]\n…", "resolved": "image = \"alpine\"\n…", "hash": "…"}
```

`original` is `[sandbox.<name>]` as written, `extends` included;
`resolved` the table merged with what it `extends` (the drift check's
input) and `hash` its config hash. A sandbox that doesn't merge (an
`extends` naming no template, a cycle) still answers: `resolved` says why,
`hash` is `""`.

Errors: `invalid` (as `sandboxes.list`, or no `name`), `not-found` (no
such directory, or no such sandbox: a root without a config file has
none).

### `services.get`

Params: `{"root": "/abs/path/to/config-root", "name": "db"}`. Result:
`{"original": "…"}`, `[services.<name>]` as TOML text (services don't
`extends`, so it's also what runs).

Errors: as `sandboxes.get`, `not-found` for no such service.

## Config

A config's identity findings: what breaks under `identity = "host"`
(`/root` mount targets, env values and paths, a root user), the rewrite
that fixes them, and the acks that silence them
([config.md](../architecture/config.md), *Identity findings*). Code:
`src/config_identity/ops.rs`. The daemon writes the user's config file
here ([role.md](../architecture/daemon/role.md), *Files are the truth*).

### `config.findings`

Params: `{"root": "/abs/path/to/config-root", "sandbox"?: "web"}`.
Result:

```json
{"file": "/abs/…/devsandboxes.toml", "format": "toml", "fileHash": "…",
 "findings": [{"id": "…", "table": "sandbox.web", "kind": "root-target",
   "key": "mounts", "value": "source=/a,target=/root/.a",
   "edit": "sandbox.web: mounts entry \"…\" -> \"…\"", "sandboxes": ["web"], "acked": false}]}
```

`format` is `toml` or `yaml`; `fileHash` is what `config.migrate` takes
back. Each finding: `table` (`template.<name>` | `sandbox.<name>`) is
where it's written, `kind` one of `root-target`, `root-env`, `root-path`,
`root-user`, `edit` the update as a line for a person (`null`: fixed by
hand), `sandboxes` those it applies to (empty: a template no sandbox
uses), `acked` whether the user chose to continue as is. With `sandbox`,
only the findings applying to it.

Errors: `invalid` (as `sandboxes.list`), `not-found` (no such directory,
no config file, no such `sandbox`).

### `config.migrate`

Params: `{"root": "/abs/…", "ids"?: ["…"], "keep"?: ["…"], "fileHash": "…"}`.
Rewrites the config file in place, comments and layout kept: the findings
`ids` (absent: every one with an edit, but `keep`'s), and for the
`root-user` findings in `keep`, "continue as is" (`identity = "image"` in
their table). Result: `{"edits": 2, "drifted": ["web", "web-2"]}`, the
findings fixed (0 wrote nothing) and this root's instances whose config
hash the rewrite changed (they drift: `devsandbox rebuild <name>`).

Errors: `conflict` (the file's hash isn't `fileHash`), `unsupported` (a
YAML config; the message lists the edits to make by hand), `invalid` (as
`config.findings`, an id that isn't a current finding, a `keep` that
isn't a `root-user`, an id in both), `not-found` (as `config.findings`),
`internal` (the write failed; the message names a `.bak` left behind),
`denied` (`root` is a signed config's copy under the data dir's
`mesh/tree/`, or inside one: edit the config on the fleet's authority).
The hash is checked first, so a YAML config changed since `fileHash` is
`conflict`, not `unsupported`.

### `config.ack`

Params: `{"root": "/abs/…", "ids": ["…"]}`. Records "continue as is" for
those findings in `state.toml` (`identity_acks`, by the root's project
id), and drops acked ids no longer among the root's findings. Result:
`{"acked": ["…"]}`, every acked id of the root, sorted.

Errors: `invalid` (as `config.findings`, or an id that isn't a current
finding), `not-found` (as `config.findings`).

## Bridges

### `bridges.ensure`

Params: `{"instance": "<name>", "agent": "/abs/path" | null, "wait": <seconds>}`.
`instance` is the instance name (its `state.toml` key); `agent` is the
caller's `$SSH_AUTH_SOCK`, optional. The daemon records `agent` as its
preferred host agent (the most recently reported live one wins; up to 8 are
kept, the daemon's own `$SSH_AUTH_SOCK` last), then reconciles that
instance's bridge at once instead of on its next poll: one is spawned if
missing, a dead one is respawned. Whether the instance gets a bridge at all
is the daemon's usual rule (running, helper installed; relays the agent in
relay mode). What `exec`, `start`, `run` and the dashboard's terminals send
before they inject `SSH_AUTH_SOCK`
([host-poll.md](../architecture/daemon/host-poll.md#bridges)).

Without `wait`, the result is `{"ok": true}` as soon as that's queued, not
when the bridge is up; ssh in the container waits up to 1 s for it
([helper/ssh-agent.md](../architecture/helper/ssh-agent.md)).

With `wait` (seconds, a number ≥ 0, capped at 15), the answer comes once
that reconcile has run and the instance's bridge has finished its handshake
(it's then routing agent streams), or once `wait` runs out:

```
← {"id":4,"result":{"ok":true,"ready":true,"error":null}}
← {"id":5,"result":{"ok":true,"ready":false,"error":"helper in devsandbox-web is outdated (protocol 3, need 4): restart the instance"}}
```

`error` says why it isn't ready: the handshake failure (a helper version
mismatch, `helper handshake timed out`, …), the bridge `exec` not starting,
no bridge for the instance (not running, no helper), or the wait running out
(the daemon not reaching it, or a handshake still going). `run` and `start`
send `"wait": 12` before their lifecycle commands, which may `git clone` over
ssh right away.

Errors: `not-found` (no such instance; nothing is recorded), `invalid`
(missing `instance`, relative or empty `agent`, negative or non-numeric
`wait`), `internal` (`state.toml` doesn't read, or a daemon without a
host side).

### `helper.call`

Internal (devsandbox's own clients; not in the npm typings): one RPC call
into an instance's in-container daemon over its bridge
([helper/bridges.md](../architecture/helper/bridges.md#host--container-requests),
[helper/protocol.md](../architecture/helper/protocol.md#rpc)).

Params: `{"instance": "<name>", "method": "<rpc method>", "params": {…}}`.
`instance` is the instance name (its `state.toml` key); `params` is
optional and must fit the RPC JSON subset: integers only, arrays of
strings only, objects nested at most 3 deep. `meta.caller` is the
connection's client (`cli`, `tui`, `api:<name>`).

The request holds its connection like a verb: nothing else is read from it
meanwhile, and a hang-up (queued or mid-call) cancels the call. The call
waits its turn behind the instance's other calls (16 at a time). Meanwhile,
on that connection only:

| notification | params | when |
|---|---|---|
| `helper.record` | `{"request": id, "record": "stdout" \| "stderr" \| "event", "data": …}` | the daemon sent output (`data` a string, UTF-8 lossy) or an event (`data` its object) |

Result: the call's last record, one key:

```
← {"id":6,"result":{"result":{"methods":["rpc.methods@1"]}}}
← {"id":7,"result":{"error":{"code":"unknown-method","message":"no method `x`"}}}
← {"id":8,"result":{"exit":0}}          or {"signal": 9}
```

An RPC `error` record is a result, not an API error: the call went
through. The call, and its `serve.log` line, are done before the result
goes out. Errors: `invalid` (missing or empty `instance` or `method`,
`params` outside the subset, a `machine`), `not-found` (no such instance,
or no live bridge to it: not running, no helper, handshake not done),
`unsupported` (its helper has no RPC: restart the instance), `failed` (the
stream couldn't open, or ended without a last record: the message says
why), `internal` (`state.toml` doesn't read, or a daemon without a host
side).

## Endpoints

An instance's endpoints are the in-container unix sockets, or the
commands spawned per stream, its features declare
(`customizations.devsandbox.endpoints`), each by name;
`instances.list` rows list the names (`endpoints`). The daemon reaches
one over the instance's bridge
([client-server.md](../architecture/daemon/client-server.md#endpoint-streams)).
A client that can only spawn a process uses `devsandbox endpoint
[<machine>/]<instance> <name>` instead: it makes the open and pipes its stdin and
stdout to the stream. A client that can only connect to a unix socket
uses `devsandbox endpoint --listen <path> <instance> <name>`: it listens
at `<path>` and makes one open per accepted connection.

### `endpoint.open`

Params: `{"instance": "<name or id>", "name": "<endpoint>", "start":
true}`, no other field. `instance` is an exact name or instance id in
`state.toml`, as for `instances.attach`. `start` (default `true`) wakes an
instance with no live bridge: its container stopped, the daemon runs the
`start` verb on it (from its recorded config root, with the daemon's env;
an already running container is never started again), then waits up to
60 s for its helper's bridge and opens the endpoint. The request is held
meanwhile, with no notifications: the start's output stays in its build
log and `serve.log`. A client hanging up during the wake drops the open;
the start runs to its end. `start: false` answers `not-running` instead.
For this user's local clients only.

With `"machine": "<member>"` the instance is that fleet member's (exact
name or id there; this host's `state.toml` is not read): the daemon opens
an `ENDPOINT` stream to it over its link, direct else routed
([fleet.md](../architecture/daemon/fleet.md#endpoint)), and the member
answers it if it lends the instance to this host, as for a `PTY`. The
member writes the caller line. A stopped instance there is woken as a
local one is (by the member, with its own env, unless `start: false`),
the answer held meanwhile. A client hanging up while the member's answer
is pending drops the open (the member's wake drops it too; a start runs
to its end). Its refusals come back with
their codes, the message prefixed `<machine>: `.

Result: `{"ok": true}`, and from then on the connection is no longer JSON
lines: its bytes are the endpoint socket's, both ways. The first line the
endpoint reads is devsandbox's, never the client's:

```
{"caller":"user"}
```

so the endpoint's server can trust it; the client's bytes follow. An
endpoint declared with `"caller": "none"` gets no such line: the
client's bytes are the first it reads. A command endpoint gets none
either: its bytes are the command's stdin and stdout, the caller in its
`DEVSANDBOX_CALLER` env (`user`), its other env what `devsandbox exec`
gives a command; the client's EOF closes its stdin, and
the stream ends when the command exits. Send
nothing after the request line until its answer is read: bytes the daemon
already holds past it refuse the open. Either side's EOF reaches the
other as a half-close (`shutdown(SHUT_WR)`); a side that is gone (a read
or write fails) ends both directions; the stream ends once both have. A
failed open leaves the connection an API one. The open and each refusal
are logged in `serve.log` (instance, endpoint, caller).

Errors: `denied` (a link peer, or another user), `invalid` (bad or
missing params, `machine` not a machine name; bytes past the request
line already sent, or a subscribed connection), `unsupported` (the
instance's helper has no endpoints, or no command endpoints for a
command endpoint: restart the instance), `not-found` (no such instance,
or with `machine` none the member lends), `no-endpoint` (the
instance declares no endpoint `name`: the message lists the ones it
declares), `not-running` (no live bridge to the instance: with `start:
false`, not running, no helper, or its handshake isn't done; woken, its
helper didn't come up within 60 s), `failed` (the wake's start failed, its
message given; or the helper couldn't reach the socket, nobody listening
on it included, or couldn't spawn the command, or the stream failed to
open: the message says why; with `machine`, `<machine>: unreachable:
…` when no link or route to it is up, `<machine>: …` when the member's
answer is missing or malformed, and `` `<machine>` closed the endpoint
stream unanswered: … `` when the stream closes before any answer byte (a
member whose devsandbox doesn't serve endpoints, or its link or daemon
gone before answering); a code this daemon doesn't know, as `failed` with the code
in the message), `internal` (`state.toml` doesn't read, or a daemon
without a host side).

## Forwards

Port forwards ([forwards.md](../architecture/daemon/forwards.md)) live in the daemon: ad-hoc ones
added here, and every running instance's configured `forwardPorts`, which
the daemon starts and stops itself for every config root recorded in
`state.toml`, following its container poll. They outlive the client
that added them and keep the daemon alive (*Holders*).
A daemon exit (idle or handoff) closes them all; the successor restarts the
configured ones on their saved host ports (`state.toml`) and the ad-hoc ones
on theirs (`<data-dir>/devsandbox/forwards.toml`, new ids). A forward into
a machine's instance or service (`forwards.add` with `machine`) is bound
here too, ad-hoc only: a machine's `forwardPorts` are never mirrored. The
foreground `devsandbox port` command doesn't use the daemon, and its
forwards aren't listed here.

### Forward row

| field | |
|---|---|
| `id` | daemon-wide id (u64), what `forwards.rm` takes; not reused within a daemon's life |
| `dir` | the canonical config root; with `machine`, the config root on that machine |
| `local` | the bound host address, e.g. `127.0.0.1:3000` |
| `target` | route label, e.g. `api:3000` or `db:5432 (via instance api)`; empty until the route first resolves. A remote forward's is `<machine>/<label>` (`box/web:3000`), the request's own `<machine>/<instance or service>:<port>` until the machine first answers |
| `process` | the listening process (`node (pid 412)`), or `null` |
| `state` | `active`, `connecting`, or `error: <reason>` |
| `conns` | open connections |
| `configured` | from a sandbox's `forwardPorts`, not `forwards.add` |
| `open` | an open forward: made by the opener for a URL's loopback port, never saved, stopped when idle or when its instance stops (one with `machine`: when idle or when the machine goes) |
| `machine` | the machine whose instance or service it reaches; absent for this host's |

### `forwards.list`

Params: `{"dir": "/abs/config-root", "machines": true}`, both optional.
Result: this host's rows of that config root (canonicalized), or of every
root without `dir`, plus with `machines` every forward into a machine
(whatever `dir`), by `id`.

Errors: `invalid` (relative `dir`).

### `forwards.add`

Params: `{"dir": "/abs/config-root", "instance": "<name>", "service":
"<svc>", "address": "<ip>", "spec": "[host:]port"}`, the inputs of
`devsandbox port`: `instance` (resolved like the CLI's instance argument,
but never prompting: a name that matches several instances is
`not-found`), `service` (forward one of its services
instead), or both; `address` defaults to `127.0.0.1`. `spec` `3000` binds
host port 3000 or the next free one up; `8080:3000` exactly 8080.

With `"machine": "<name>"` (a registered machine, or an inbound one
while it's up, its forwards dropped when it goes; empty is none) the
forward reaches that machine's instance or service but still binds here:
the daemon serves the call itself (*The `machine` param*). `dir` is then
the config root on the machine (absolute, taken as is) and `instance` the
name there (the client's `instances.resolve` answer); each bridge is a
`TUNNEL` stream over the machine's link, whose far end resolves both
([forwards.md](../architecture/daemon/forwards.md), *Remote bridges*).

Result: `{"id": 4, "local": "127.0.0.1:3000", "target": "api:3000"}` once
the listener is bound; the route resolves on (re)connect, so a missing
container shows up later as the row's `state`. `target` this early is
usually the request's own `<instance or service>:<port>`.

The forward is saved in `<data-dir>/devsandbox/forwards.toml` with the host
port it bound (an automatic one too), so later daemons recreate it on that
port (on a free one near it if it's taken by then) until `forwards.rm`.

Errors: `invalid` (relative `dir`, neither `instance` nor `service`, a bad
`spec` or `address`), `not-found` (no such directory or instance; with
`machine`: ``no machine named `box` (devsandbox machine ls)``; a remote
instance that doesn't resolve is the row's `state` instead), `bind-failed`
(`"port 8080: address in use"`).

### `forwards.rm`

Params: `{"id": 4}`. Stops the forward (closing its listener and its
connections); an ad-hoc one is also removed from `forwards.toml`, so no
later daemon restores it. Result: `{"ok": true, "local": "127.0.0.1:3000",
"configured": false}`. A configured forward stays stopped until its owner
stops and runs again (an instance; for a `global` service's port, every
running instance that declares it).

Errors: `not-found` (no forward `id`; another client may have stopped it).

## Access

Permission requests ([broker.md](../architecture/credentials/broker.md#permission-requests)):
a sandbox's credential call that policy asks about is held while a
request waits here for an answer. Local clients only (*Remote callers*).
Open requests are kept in `asks.json` (login requests aside: memory
only), so a restarted daemon still lists and answers them; the answers they leave live in `access.json`
and `credentials.toml`.

### Access request

| field | |
|---|---|
| `id` | `R-` and 12 Crockford base32 characters, what `access.decide` takes |
| `instance`, `instance_id`, `sandbox` | the calling instance (its `state.toml` key and id) and its sandbox |
| `credential`, `kind`, `scope` | what the call needs: the credential, its kind (`github`), the claim's scope |
| `repo` | the repo the call names (lowercase `owner/name`) for a repo-fenced scope, else `null` |
| `method`, `route` | the call's HTTP method and path (query dropped) |
| `presence` | a presence request's target (the tag or ref the call acts on, an id resolved by the home), else `null`: answered `once`, `instance` or `deny` only |
| `login` | a login request's `{"account", "new", "profile", "note", "replaces"}` (whose tokens they are, as the provider names them, `null` when the claim names no account field, as an MCP server's; no credential by that name yet; the profile whose secret it writes, `credential` then `<name>@<profile>`, or `null` for the shared secret; the claim's terms note or `null`; what confirming it overwrites, as the home's store and `credentials.toml` describe it, `<at>` RFC 3339 UTC: `a pasted token`, `a pasted token, expires\|expired <at>`, `a login, renewable`, `a login, renewable until <at>`, `a login, its refresh token expired <at>`, `a login, expires\|expired <at>`, `a login, no expiry`, `nothing stored` or `unknown (cannot read the store: <why>)`, `null` when `new` and for a profile's secret added to an existing credential, `new` `false`, whose other secrets stay; a confirmed login whose credential reads otherwise by then is refused, nothing stored), else `null`: `scope` is `login`, answered `once` or `deny` only, and gone when its hold ends |
| `opened_at` | unix seconds |
| `held` | a call waits on it now; `false`: its hold ended, and it waits only for a late answer (5 min) |
| `waiting` | calls held on it now (a retry joins the request) |

`repo`, `method`, `route` and `presence` come from the sandbox's call,
`login`'s `account` from the provider's answer to it: their control
characters and whitespace but a space are escaped (`\n`, `\u{1b}`), and
`login`'s `note` and `replaces` too.

### `access.pending`

Params: none. Result: `{"requests": [request, …]}`, the unanswered
requests, oldest first: those with a call held and, for 5 min past
their hold, those without.

### `access.decide`

Params: `{"request": "R-…", "answer": "once" | "instance" | "always" |
"deny", "name"?: "<credential>"}`: once (the held calls, or with none the instance's next
matching call), this instance (until its `rm`), always (a rule on the
credential for the sandbox; never for a presence request), deny (kept,
until `devsandbox access revoke`). A login request takes `once` or
`deny` only, keeps neither, and `name` (a credential name, as `login`
checks them) picks the credential to create with `once` when its
`login.new` is set. The answer is written before the held
calls wake. Result: `{"request": request}` as it stood when answered.

Errors: `invalid` (an unknown `answer`, `always` to a presence
request, `instance` or `always` to a login request, or a `name` that
isn't a valid credential name, is an existing credential or another open
login request's target, can't be checked against `credentials.toml`, or
goes with another answer or request: it stays pending), `not-found` (``no pending
request `R-…` ``: answered meanwhile, past its late window, or never
raised), `internal` (the answer couldn't be written: the request stays
pending).

### `access.claimDecide`

A credential's pending claim version, as `credentials.toml` keeps it
(the claim ask thread's `ask`). Params: `{"credential": "<name>",
"version": "<full hash>", "answer": "approve" | "drop"}`: approve moves
the version to the end of `approved`, as `devsandbox access approve
<credential> --version <v>` does once its review is accepted; drop
deletes it from `pending`, as `devsandbox access revoke <credential>
--version <v>` does (a sandbox that asks for it again records it pending
again). Result: `{"line", "note"}`: `line` what was done, as the CLI
says it (``approved claim version <short> for `<credential>` ``,
``dropped pending claim version <short> of `<credential>` ``), `note` the no-orgs
note `access approve` prints when the version fences org routes and the
credential names no orgs, else `null`. The daemon checks
`credentials.toml`'s stamp right after, so the claim ask thread closes
at once.

Errors: `invalid` (an unknown `answer`), `not-found` (no such
credential, or no pending version with that exact hash: approved or
dropped meanwhile, or never recorded), `conflict` (drop of a version
that is approved: dropping an approved version, which instances may pin,
stays the CLI's `access revoke --version`), `internal`
(`credentials.toml` doesn't read or write).

### `access.ls`

This host's credentials, as `devsandbox access ls --json` lists them
([credentials-cli.md](credentials-cli.md#access-ls)): what
`credentials.toml`, the store and `state.toml` hold, never a secret's
value. Params: `{"credential"?: "<name>"}`, that one only. Result:
`{"credentials": [credential, …]}`, sorted by name, each `{name, kind,
source, profiles, max, members?, approvers?, delegate?, as?, broad,
orgs, org_fence, approved, pending, rules, secrets}` as the CLI's JSON
has it: `approved`/`pending` `{version, latest, unused}`, `rules` the
credential's (`id` the request an always answer came from, absent for
one written by hand), `secrets` the shared one first then each
profile's, `{key, profile, reach?, untracked?, token, broken, expires?,
instances, answers}` (`token` `{"type": "static" | "oauth" | "missing"
| "unreadable", …}`, `expires` `{at, days, expired, warn}` as of the
call, `instances` `{instance, version, approved, unknown?}` the
instances here taking it, `unknown` why their config doesn't load,
`answers` the answers kept for it in `access.json`). The daemon reads
each instance's config as the CLI does to tell which credential it
takes. The CLI's folders' GitHub fences and the fields it keeps on each
credential for its shared secret (`token`, `broken`, `expires`,
`instances`, `answers`) aren't part of it. Rule repos, instance names
and presence targets are as configs and sandboxes wrote them: a client
prints them as plain text.

Errors: `not-found` (``no credential `<name>` in <path>``), `internal`
(`credentials.toml`, `access.json` or `state.toml` doesn't read).

### `access.revoke`

Params: `{"request": "R-…"}`. Drops the rule (in `credentials.toml`)
or the kept answer (in `access.json`) that permission request left, as
`devsandbox access revoke <request>` does: its calls are asked again.
Result: `{"line"}`, what was dropped as the CLI says it (``dropped the
rule of request <id> on `<credential>` (<fields>): its calls are asked
again``, ``dropped the deny|this-instance answer of request <id> …``),
control characters escaped. The daemon checks the files' stamps right
after, so `access.changed` goes out at once.

Errors: `invalid` (anything but a request id: revoking a credential, a
secret or a claim version stays the CLI's `access revoke`),
`not-found` (``no rule or kept answer from request <id> on this
host``), `internal` (a file doesn't read or write).

## Web server

The web dashboard's server, `devsandbox serve-web`, run by the daemon as
its child ([server](../architecture/web/server.md#supervision)). Local
clients only (*Remote callers*).

### Web status

| field | |
|---|---|
| `enabled` | the daemon wants it running (`[web] enabled`), restarting it when it dies |
| `running` | listening: it printed its address line |
| `pid` | its process while there is one, else `null` |
| `port` | the port it listens on (or would) |
| `reaches` | the reaches that are on, in the order `local` (`127.0.0.1`), `network` (the LAN address only) and `tailscale` (a tailnet node of its own, `devsandbox-<machine>`), any combination, a listener each: the wanted run's, or, stopped, those a start without `reaches` would use (the saved ones, else the default: `tailscale` when this build has the Tailscale sidecar and its node has logged in before, else `local`) |
| `choices` | every reach a start can turn on: `{reach, on, available, why, address}`, `on` when it is in `reaches`, `why` saying why it isn't available, `address` the one a device opens (`local`: `http://127.0.0.1:<port>/`; `network`: the LAN address's, `null` without one; `tailscale`: `https://<the node's DNS name>/` once the node is ready, else `null`). `tailscale` is listed only when this build has the Tailscale sidecar and shows the last state its node reported: `why` `log in at <url>` while it waits for its one-time login (open the URL to add it to the tailnet), `connecting to the tailnet`, or, unavailable, HTTPS certificates off in the tailnet; `null` when idle or ready. Each change is a `web.changed` |
| `urls` | the address of each reach in `reaches` that has one now: `http://127.0.0.1:<port>/` for `local`, the LAN address's for `network`, if any, and for `tailscale` `https://<the node's DNS name>/` once the running node is ready |
| `error` | why the last run ended or couldn't start (its last stderr line and exit, e.g. the port in use, or the Tailscale sidecar exiting), else `null` |
| `restarts` | runs started again after one ended, since the last `web.start` |

### `web.status`

Params: none. Result: the web status.

### `web.start`

Params: `{"port"?: n, "reaches"?: ["local"|"network"|"tailscale", …]}`,
any combination, duplicates and order ignored. Without `reaches`, the
saved `[web] reach`, else the default: `tailscale` when this build has
the Tailscale sidecar and its node has logged in before, else `local`.
Writes `[web] enabled = true` and the reaches it uses to
`daemon.config.toml` (with `port` when given; the rest of the file
kept), then runs the server on the saved `port` with those reaches:
started, or restarted when it runs on another port or set or isn't
running; with `tailscale`, whatever its node's state, which the status
then shows. Result: the web status (usually not `running` yet). Errors:
`invalid` (`port` 0, an unknown reach, the message naming the accepted
ones, an empty `reaches`), `internal` (the file can't be read or
written; `tailscale` in a build without the Tailscale sidecar, before
the file is written: never a fallback to another reach).

### `web.stop`

Params: none. Writes `[web] enabled = false` and stops the server.
Result: the web status.

## Web devices

The browsers paired with the web dashboard and the requests by which a
new one pairs ([devices](../architecture/web/devices.md)): a device
opens a request and shows its 6-digit code; typing that code here
approves it, and the request's secret, held by that browser alone,
fetches the device's token. Local clients only (*Remote callers*).
Paired devices live in `web-devices.json`; requests in memory only, so a
restarted daemon has none.

### Web device

| field | |
|---|---|
| `id` | `D-` and 12 Crockford base32 characters |
| `name` | from the browser's User-Agent, or as renamed |
| `paired`, `last_seen` | unix seconds; `last_seen` is written at most hourly |

Never the token or its hash.

### `webPairing.open`

Params: `{"name": "iPhone · Safari", "address": "192.168.1.23"}`, the
device's name and where it connected from. Result: `{"id": "P-…",
"code": "482913", "secret": "<64 hex>"}`. The secret goes to the
requesting browser only; the code is what it shows. Raises a desktop
notification naming the device and its address, never the code, and
the daemon mirrors the pending request as an Inbox ask thread (*Inbox
threads*). A request expires 5 min after it opened.

Errors: `invalid` (an empty name, one over 64 characters or holding a
control or invisible formatting character), `busy` (5 requests already
open, 2 from this address, or one opened from this address within 10 s,
even if it ended since: `retry in <n>s`; or the daemon is exiting:
`the daemon is restarting: retry in 1s`).

### `webPairing.wait`

Params: `{"id": "P-…", "secret": "…", "timeoutMs"?: n}`. Waits up to
`timeoutMs` (default and cap 25 s) for the request to end. Result:
`{"state": "approved", "token": "<64 hex>", "device": "D-…"}`, or
`{"state": "denied" | "expired" | "pending" | "unknown"}`: `pending`,
not decided yet, call again; `unknown`, no such request for this
secret (a wrong secret and an unknown id answer alike) or its outcome
already answered. A daemon that starts exiting answers every wait
`pending` at once. Each outcome is answered once, and kept 60 s for its
waiter. The token, the device's cookie, appears in `approved` only.

### `webPairing.pending`

Params: none. Result: `{"requests": [{"id": "P-…", "name": "…",
"address": "…", "age": n}, …]}`, the open requests, oldest first;
`age` in seconds. Never a code or a secret.

### `webPairing.decide`

Params: `{"id"?: "P-…", "code"?: "482913", "deny"?: true}`. Approving
takes the `code` the device shows, with `id` or alone (the pending
request with that code); denying takes `deny: true` and `id` or
`code`. An approval pairs the device. Result: `{"request": "P-…",
"approved": true, "device": device}` (`device` absent on a denial).

Errors: `invalid` (an approval without `code`, a denial without `id`
or `code`, or `the code doesn't match`: the request stays pending),
`not-found` (no pending request by that id or code: decided, expired
or never opened), `internal` (the device couldn't be stored: the
request stays pending).

### `webDevices.list`

Params: none. Result: `{"devices": [device, …]}`, in pairing order.

### `webDevices.rename`

Params: `{"id": "D-…", "name": "…"}`. Result: the device as renamed.
Errors: `not-found` (no such device), `invalid` (a name as
`webPairing.open` refuses it).

### `webDevices.set`

Params: `{"id": "D-…", "host_terminals": true | false}`: whether the device
may open terminals in this host's instances without a container, in the OS's
sandbox only. Off hangs up what it has open. Result: the device. Errors:
`denied` for any caller but this host's command line, `not-found`.

### `webDevices.revoke`

Params: `{"id": "D-…"}`. Deletes the device: its token lets no one in
any more. Result: `{"ok": true}`. Errors: `not-found`.

### `webDevices.verify`

Params: `{"token": "…"}`. Result: `{"device": "D-…", "host_terminals":
false}`, the device the token belongs to and what `webDevices.set` gave it,
or `{"device": null, "host_terminals": false}`. Writes the device's
`last_seen` when it is over an hour old; no notification.

## Verbs

`run`, `rebuild`, `start`, `stop` and `rm` are methods taking the CLI
verb's flags as params. The daemon runs each as a `devsandbox --in-process
-C <root> <verb> …` subprocess (`src/serve/verbs.rs`): its own process
group, stdin null (every prompt takes its non-TTY default), and the
request's `env` as its whole environment, plus `GIT_TERMINAL_PROMPT=0`:
`${localEnv:…}`, `SSH_AUTH_SOCK`, `GIT_*`, `DEVSANDBOX_RUNTIME`, `PATH`
and `HOME` are the caller's, never the daemon's.

```
→ {"id":1,"method":"run","params":{"root":"/home/me/.devsandboxes","sandbox":"web","branch":"x","env":{…}}}
← {"method":"progress","params":{"request":1,"instance":"web-2","phase":"preparing"}}
← {"method":"output","params":{"request":1,"stream":"stderr","data":"…"}}
← {"id":1,"result":{"instance":"web-2","exit":0}}
```

| method | params (besides `root`, `env`) |
|---|---|
| `run` | `sandbox`, `name?`, `branch?`, `base?`, `profile?`, `json?`, `reprobe?`, `detach?`, `tty?`, `place?`, `placement?`, `ask?` |
| `rebuild` | `instance` \| `all: true`, `force?`, `reprobe?`, `detach?`, `tty?` |
| `start` | `instance` \| `all: true`, `detach?`, `tty?` |
| `stop` | `instance` \| `all: true`, `detach?` |
| `rm` | `instance`, `deleteBranch?` (`true` deletes, `false` keeps, absent: merged or gone branches go, local work stays), `force?`, `ask?`, `detach?` |
| `services.rebuild` | `name` (a service of the config root), `detach?` |
| `gc` | `force?`, `detach?` |

`profile` is the CLI's `--profile`: the new instance's profile, one the
sandbox allows (else the run fails); absent, the profile last chosen for
the sandbox while still allowed, else its first
([profiles](../architecture/instances/profiles.md#per-instance)).

`reprobe` is the CLI's `--reprobe`: the runtime's identity mode is probed
again on the daemon's host instead of read from its cache
([runtimes](../architecture/runtimes.md#mode-detection)).

**Placement** (`run` with `"place": true`, the CLI's `--place`, not with
`machine`): without it `run` always runs here, asking no one. With it, on
a fleet control plane with a machine
connected, `run` goes where placement scores best, this host or a machine
([fleet](../architecture/daemon/fleet.md#placement)). On a member the
control plane places it (`fleet.place`) among the member, the control plane and the
machines both link to; with no answer from the control plane it runs here, its
output starting ``note: the control plane `<control-plane>` is unreachable (<why>): running
here`` ([fleet](../architecture/daemon/fleet.md#a-members-run)). Placed on a machine,
the sandbox's config root and folders move there first, then the request
is forwarded as with `machine`, in the worker's copy of the root; its
output starts with a `stderr` line `placed on <worker> (<reasons>)` (and
`warning: <worker>: over cap: …` lines), and its `progress`, its result
and its detached answer carry `"machine": "<worker>"`. A sandbox that
can't move runs here, its output starting `note: not placed on <worker>:
<why>; running here`; a move that fails is the error `failed` (`data.exit`
`null`), nothing runs. The request a worker gets carries no `place`, so
it is never placed again. It carries `placement`, the id this host
minted for the placement, and `profile`, the one this host chose by the
rule above over its own last choices (a `profile` the sandbox doesn't
allow is the error `failed`, before anything moves). A `run` with a
`placement` from a local client is `denied`: only a placing member's
daemon sends one, over its link, and only into its own fleet root on the
worker (else `denied`); a link peer's `run` with `place` is `denied`.
A `run` with a `placement` whose `root` isn't under the data dir's
`fleet/` (a fleet root), or whose id isn't `P-` and 12 Crockford base32
characters, fails.

**A signed config's copy** (`root` under the data dir's `mesh/tree/`, a
fleet member's copy of a config the authority signed;
[fleet](../architecture/daemon/fleet.md#approvals-and-pushes), *Config
versions*): a `run`, `rebuild`, `start` or `services.rebuild` there is `denied` unless the
copy is the log's latest version for its name: ``config root `<name>`
has no signed version here yet``, ``config root `<name>` v<N> isn't here
yet`` (a newer version not pulled yet), ``config root `<name>` isn't the
signed config (v<N>): its copy was changed here``, ``config root
`<name>` isn't the signed config (v<N>): `<path>` was added to its copy
here`` (an unlisted file or a `.git` in a bundled build context or local
feature), a root inside a copy, not the copy, or anything else under
`mesh/` (``… is in the store of signed configs, not a config root``).
`stop` and `rm` aren't checked.

**Config signing** (on a fleet member, from a local client;
[fleet](../architecture/daemon/fleet.md#approvals-and-pushes), *Config
versions*): a `run`, `rebuild` or `start` output starts with `stderr`
lines saying what signing did: ``note: signed config `<name>` v<N>``
and, per machine the push missed, ``note: `<machine>` not reached,
config `<name>` v<N> not sent: <why>`` or ``note: `<machine>` doesn't
have config `<name>` v<N>: <why>`` (it answered, its install failed);
``note: config `<name>` v<N> re-sent`` then the same lines when an
unchanged root re-sends to machines the last push missed;
``note: config `<name>` not signed: <why>``,
or, once per root per daemon on a member that isn't the authority, for
a root that isn't a signed config (a local root that isn't its copy
under `mesh/tree/`; with `machine`, a root whose name isn't a config in
this host's log),
``note: config `<name>` not signed: the fleet's authority is
`<authority>`, not this host, and configs here aren't signed``.

**Signed folders** (on the fleet's authority, a `run` from a local
client with `machine`, its `root`'s name bound here;
[fleet](../architecture/daemon/fleet.md#approvals-and-pushes), *Config
versions*): before the run is forwarded, the folders `mesh.folders`
there answers `missing` or `landed` are sent from this host's
checkouts, each said in a `stderr` line ``note: sent `<config>`
(<branch>) to <machine>``; a `user` one ``note: `<config>` on <machine>
is a checkout devsandbox didn't land: left as it is``, an `unsupported`
one ``note: `<config>` isn't sent to <machine>: <why>``. A folder that
can't be sent fails the run, nothing forwarded: `failed` (`exit` and
`instance` `null`), ``cannot bring `<config>` to <machine>: <why>``.

`services.rebuild` runs `devsandbox service rebuild <name>`: no instance
verb, so its answer's (and `failed`'s) `instance` is always `null`, no
`progress` comes, and `ask` doesn't apply.

`gc` runs `devsandbox gc [--force]` at the root: the root's unused
services and networks, orphaned shell history, per-instance caches and
per-instance bind dirs, and the host's dangling agent links. No instance
verb either (`instance` always `null`). Nothing can answer its per-entry
shell-history, cache and bind-dir prompts, so without `force` those are
kept. A remote caller needs the
member's `full` trust (*Remote callers*).

`root` is the absolute config root (`-C`); `env` an object of strings,
required. `instance` is resolved as the CLI's `<name>` is, but an
ambiguous one fails (nothing prompts).

Errors before anything runs: `invalid` (bad params, a relative `root`,
`instance` and `all` both or neither, a `tty` side out of range, an `env`
key that is empty or holds `=` or NUL, a value holding NUL), `not-found`
(`root` isn't a directory), `internal` (the subprocess didn't spawn).

The request holds its connection until the verb exits; nothing else is
read from it meanwhile (a pipelined request waits its turn). Meanwhile, on
that connection only (no `subscribe`):

| notification | params | when |
|---|---|---|
| `output` | `{"request": id, "stream": "stdout" \| "stderr", "data": "…"}` | the verb wrote; `data` is UTF-8 (lossy), chunked as read, in order per stream. `run` with `json` writes its document on `stdout` |
| `progress` | `{"request": id, "instance": "<name>", "phase": "…"}` | an instance the verb is materializing changed phase (`state.toml`, read every 0.25 s): `preparing`, `building`, `creating`, a lifecycle step, or `failed` |

Result: `{"instance": name | null, "exit": 0}`. `instance` is the one the
verb recorded its progress on, else (`run`) the one instance it added,
else the one the request named (`null` for `all`, or a name that doesn't
resolve). A non-zero exit is the error `failed`, its `message` the verb's
last `Error:` line (causes joined with `: `), else its last non-empty
stderr line, else `` `devsandbox <verb>` exited with <n> ``; `data.exit`
the exit code (128 + the signal when killed).

**What a host lacks**: a sandbox whose `isolation` needs something
devsandbox could install is refused with `missing-deps` instead of
`failed`. `data.deps` lists it, from a fixed set: `gvisor-docker`,
`gvisor-podman`, `bubblewrap`, `bubblewrap-profile` (its AppArmor
profile). There is no method to install them: it needs a terminal on that
host. A client that offers it asks its user, runs `devsandbox install deps`
there and resends. Never install here for an answer about another
`machine`.

**`rm`'s question**: without `deleteBranch`, `rm` asks before deleting a
branch with commits not on its remote, and off a TTY (as here) keeps it.
With `"ask": true` it answers the error `confirm` instead, `message` the
question, having removed nothing; the client asks its user and resends with
`deleteBranch` set. Without `ask`, the non-TTY default applies.

**`rm` with its runtime down**: `failed`, having removed nothing, unless
`force`, which drops the instance and leaves its container there. An
instance whose `run` failed while preparing never had a container and is
removed without `force`.

**`run`'s claim approval**: a feature's claim version the credential
hasn't approved is recorded pending and refuses the run. With `"ask":
true` it answers the error `approve` instead, `message` what isn't
approved, `data` the credential and the version's first 12 characters,
the run rolled back (nothing left, its name free again); the client shows
the pending version's review, approves it in `credentials.toml` and
resends. Without `ask`, `failed`, the instance kept failed.

**`rm` of a placed instance**: an `rm` with `machine` naming an instance
this host placed there (`placements.json`) fetches it back first, as
`placements.fetch` does, its lines (`fetched <machine>/<instance> into
…`, the refs) streamed as `stderr` output before the forwarded `rm`'s;
every attempt does, an `ask` round's too. A fetch-back that fails (or a
`placements.json` that doesn't load) answers `failed`, `message`
`` cannot fetch <machine>/<instance> back, so it isn't removed: <why>
(`devsandbox fetch <machine>/<instance>` retries; `rm --force` removes it
without) ``, `data` `{"exit": null, "instance": null}`, and nothing is
forwarded. `force` skips the fetch-back (a `not fetching
<machine>/<instance> back (--force)` line). An `rm` answered `ok` drops
the placement.

**Detach** (`run`, `rebuild`, `start`): `"detach": true` answers early,
`{"instance": name | null, "detached": true}`, while the verb runs on:
for `run` and a single `rebuild` once an instance records the verb's
process as its builder (plus `"record"`, the `run --json` record without
its envelope, for `run` with `json`), for a single `start` once its
checks passed, just before the container starts, and for `all` right after
the spawn. A verb that exits first answers as usual. No notifications follow
the answer; the client may hang up or send more requests.

The held verbs (`stop`, `rm`, `services.rebuild`, `gc`) take `detach` too, but
never answer early: the answer (`confirm` included) still comes at the
exit. For them `"detach": true` only means a hang-up before the answer
leaves the verb running instead of cancelling it. The dashboard sends it
on every verb, so quitting it never interrupts a `stop` or `rm`; the CLI
never does (Ctrl-C cancels).

**`tty`** (`run`, `rebuild`, `start`): `{"cols": n, "rows": n}`, each
side 1 to 1000 (else `invalid`), runs the verb's commands on a pty of that
size, as on a terminal: coloured output, docker build's TTY progress. The
pty is the verb process's own (its build log's tee, `src/build_log.rs`),
passed to it as `DEVSANDBOX_TTY=<cols>x<rows>` (an `env` entry of that
name is dropped either way), so a daemon exit doesn't hang it up. Both
streams then come as `stdout`, as a terminal shows them (`\r\n` line ends,
escapes); `stderr` carries only what the verb writes outside its build log
(before the log opens, after it closes: `main`'s `Error:`). The
build log records the size (`# tty <cols>x<rows>`). The dashboard sends
its terminal's width (rows capped at 40); the CLI its terminal's size when
stdout and stderr are one, never for `run --json`. Absent: pipes, plain
output.

**Hang-up = cancel**: a client that hangs up before the answer gets its
verb SIGINTed, process group included; `run` and `rebuild` then roll back
or record the instance failed. Not a `detach`
request: its verb runs on whenever the client leaves (cancel it with
`instances.cancel` once it's registered). A client that
stops reading for 5 s is disconnected as usual, but its verb runs on (a
paused pager isn't a cancel). So does a daemon exit (idle, handoff,
`shutdown`): the connection closes without an answer, the verb runs on.

The verb's stdout and stderr are spooled in
`<data-dir>/devsandbox/logs/verbs/<pid>.out|.err` while it runs (removed
once it's reaped); `run`, `rebuild` and `start` also write the instance's
build log, as from the CLI. A verb a daemon left running at its exit is
adopted by the next daemon through those files
([verbs.md](../architecture/daemon/verbs.md#surviving-the-daemon-spool-and-adoption)): it holds that daemon until it exits, unstreamed.

## Machines

Remote hosts whose daemons this one talks to over ssh
([machines.md](../architecture/daemon/machines.md)).
The registry is `<data-dir>/devsandbox/machines.toml`, next to
`state.toml`, written only by `machines.add` / `machines.set` /
`machines.unlink` / `machines.rm`, and by `fleet.leave` / `fleet.forget`
from the control plane (*`fleet.*`*):

```toml
[machine.my-server]
target = "me@my-server"            # what ssh takes, or ssh://[user@]host[:port]
roots = ["/home/me/.devsandboxes"] # config roots there, canonical
command = "~/bin/devsandbox"       # optional: the remote devsandbox, shell text
```

Grants aren't the registry's: they're `member.toml`'s `[[agent]]` and
`[[host-terminals]]` (`machines.set`); an older file's `agent` key is ignored.

An entry with `offered = true` (an older build's fleet worker) fails the
file, naming it: delete it by hand. A machine's `kind` is `ssh` (a
registry entry: it has a `target`, this host dials it) or `inbound` (a
host whose link to this one it dialed, `machine add <this host>` there;
never in the registry, a machine here while that link is up). On either
kind the CLI's commands are quick calls, verbs
and `PTY` streams over the machine's link, see
[machines](../architecture/daemon/machines.md#the-cli-clirs).

A machine name is `[A-Za-z0-9._-]+`, not starting with `.` or `-` (never
`/` or `@`, so the CLI's `my-server/web-2` and `@/web-2` are unambiguous).
The API never parses a qualified name: requests carry `machine`.

**Transport.** This daemon holds one link to each ssh machine: `ssh -T -o
BatchMode=yes [-p N] -- <host> 'exec "$SHELL" -lc "exec <command>
fleet-link --peer <this host>"'`, `<this host>` its member name
(`member.toml`'s `name`, else the hostname's first label), in the
user's login shell there. It is a fleet [peer link](../architecture/daemon/fleet.md#peer-links):
`fleet-link` hands every stream to the machine's daemon with
`link.attach {peer, channel, key, introduced_by}` (who the link proved),
so the machine's trust applies to
everything sent over it (*Remote callers*), and this host binds
`fleet-<name>.sock` and its siblings, each connection one stream there.
The link's `API` streams are what this daemon talks to the machine over
(the held connection, a fresh one per forwarded verb); a verb that way
runs with the machine daemon's own env. `BatchMode`: the daemon has no
TTY, so ssh fails instead of prompting. No `-A`: the machine opens
`AGENT` streams over the link, which this daemon answers with its
preferred host agent (*Bridges*) while this host grants the machine agent
([machines.md](../architecture/daemon/machines.md#agent)). Each hello
says version `0.0.0`, so it never hands off the remote daemon; the
remote's `protocol` must equal ours, a different semver is allowed. Only
`machines.probe` and `machines.add`, before the machine has a link, ssh
to `<command> api --stdio --client machine:<this host> --sentinel` (the
remote's relay, *Relay*: a local client there, under the user's own ssh
login).

**Links.** Every registered machine's link is held while the daemon
runs, an inbound neighbor's while it's up (it is a machine of kind
`inbound` then; gone, its link and rows go): one `serve-machine-<name>`
thread per machine (plus one carrying an
ssh machine's peer link) connects at once and stays connected, whatever
watches. Connected, it subscribes to `instances` and `roots` (asking
`roots.list` again on each `roots.changed`) and, while a connection
watches with `machines: true`, watches each of the machine's roots; the
machine that is this host's control plane (`member.toml`'s `control_plane` naming it) also
has its fleet root for this host (its `roots.list`'s `fleet` row)
watched with `machines: true`, for the machines the control plane sees (*Federated
snapshots*). A
peer link that ends is redialed 1 s, 2 s, … 30 s apart; a failed connect
or a lost connection over a live one is retried the same way (a
forwarded call arriving meanwhile retries at once); the rows stay. A
link's `state`:

| `state` | |
|---|---|
| `idle` | not attempted yet (the link's thread is starting) |
| `connecting` | dialing its link and saying hello |
| `connected` | up; `error` may still name a registered root the machine refused |
| `unreachable` | the last attempt failed or the link was lost; `error` says why (ssh's last stderr, the machine's refusal, a protocol mismatch, `its devsandbox serve is exiting`, a control-plane build being followed: `updated to <build>: handing off`); on a fleet control plane also rows restored from `remotes.json` until the link connects, `error` ending `(rows from <time> UTC)` |

### `roots.list`

On every daemon: this host's config roots, what a machine's link asks it.
Params: `{}`. Result: `[{"root": "/abs", "sandboxes": [{"name": "web"},
…], "error": null}]`: every distinct `config_dir` in `state.toml` plus
`~/.devsandboxes` if it exists, plus each signed config's installed copy
unless this host has no container runtime (a driver lists none: it
couldn't run them), plus `member.toml`'s `roots` (`machine roots add`;
none when `member.toml` doesn't load), canonicalized (a root that's gone
stays as recorded), deduped, sorted; no disk scan. A machine's roots, to
the hosts linked to it, are this listing (`machines.list`). A root that doesn't exist or whose
config doesn't load has `error` set and `sandboxes: []`; the call itself
fails only as `internal`, when `state.toml` doesn't read. To a remote
caller with a fleet root here (a fleet link's `API` stream, *Remote
callers*), that fleet root is listed last (`sandboxes: []`, `error:
null`) unless it's an own root already, and flagged `"fleet": true`
either way (absent on every other row): it is reached besides the own
roots, and it is where that caller's placement moves code to. A row that
is exactly a signed config's copy has `"copy": "<name>"` (the config's
name), `~/.devsandboxes`'s has `"home": true` (both absent otherwise):
what picks a machine's default root (`machines.get`, below).

### `machines.*`

| method | params | result | errors |
|---|---|---|---|
| `machines.probe` | `{"target", "command"?}` (`command`: the machine's devsandbox as shell text, default `devsandbox`) | `{"version", "protocol", "key", "fingerprint", "trust", "allow"}`: the machine's devsandbox and its member key and fingerprint (its `member.get`'s), for the user to confirm; its `trust` and `allow` (its `member.get`'s, as *`member.*`*), what it lends placed work now | `invalid` (bad target, empty `command`), `failed` (ssh, the hello or the protocol) |
| `machines.add` | `{"target", "name"?, "control_plane", "key", "agent"?, "command"?, "allow"?}` (no roots: a machine's are what its own daemon lists; `control_plane` mandatory, `true` to make the machine the control plane of the new fleet (`machine add --control-plane`); `key` mandatory, the machine's key as the user confirmed it (`probe`'s); `agent` default `false`, `true` grants this host's agent to the machine by `key` once it's added (`member.toml`'s `[[agent]]`); `command` as `probe`'s, saved as the machine's; `allow` a `member.set`'s `allow`, checked before the ssh and set on the machine as its own `member.set {allow}` over the probe once every check passed, right after its `member.set {name}`: the user's ssh session, never a link, sets a machine's allowances) | `{"name", "version", "warning", "fleet": {"control_plane", "joined"}, "proposed", "configs", "allow"}`: `name` the machine's member name (its `member.get`'s) unless `name` renamed it as it joined, `warning` set when its semver differs from ours, `fleet` the fleet both ends are in after the add: `control_plane` its control plane's member name, `joined` `target` (the machine joined this host's fleet), `this` (this host joined the machine's), `new` (a fleet of two, this host the control plane, or the machine under `control_plane: true`) or `same` (both were in it: the membership logs exchanged, nothing else written but the entry). Both ends' membership logs are written (*`membership.*`*): a new fleet's signed here, a joining machine's `add` or introduction signed here, this host's signed on the machine (`membership.sign` there); each end's `control_plane` from the log it adopts. `proposed`: when this host, not the authority, introduced the machine, that introduction proposed to the authority over any path (`fleet.propose`, best effort); when the machine, not the authority, introduced this host, that introduction proposed by the machine (`membership.propose` over the probe, best effort, `name` this host's): `{"name", "authority", "id", "error"}`, `id` its id there or `error` why not; `null` otherwise. `configs`: on the fleet's authority, from a local client (never a link peer), this host's `~/.devsandboxes` and `member.toml` `roots` signed as config versions before the links reload (as a `run` there signs its root; the machine installs them at its first link-up), their `note:` lines (``note: signed config `<name>` v<N>``, a push miss, or ``note: config `<name>` not signed: <why>``, never a failed add); `[]` elsewhere or with nothing new to sign. `allow`: the machine's allowances after the add's `allow` (its `member.set`'s answer's `allow`), `null` when none was given | `invalid` (bad target or name, a bad `allow` (as `member.set`'s), a name taken in the registry or the fleet, a `name` that isn't the member name of a machine already in a fleet, empty `command`; no `key`; a name or key the fleet's log knows), `denied` (the machine's key isn't `key`, naming both fingerprints; the name is a live inbound neighbor's; the two ends are in different fleets, naming both control planes; `control_plane: true` with either end in a fleet whose control plane the machine isn't; another fleet's log or a fork; the end letting a host in is capped or in no log; an extra link to an end the log doesn't list), `failed` (as `probe`, or this host without a member name or `member.toml`; an end in a fleet with no membership log: make the fleet again), `internal` (`machines.toml`, `member.toml`, `member.key` or `membership.json` doesn't read or write); a write that fails after an earlier one says what was already written |
| `machines.list` | `{}` | `[{"name", "kind", "target", "roots", "command", "agent", "host_terminals", "state", "error", "version", "capacity", "introduced_by", "via", "exposed_by", "behind", "behind_here"}]`, the registry's by name, then the inbound neighbors up now by name, then the routed machines by name (fleet members with no link of their own here, reached over a route: this host's link graph's members it has a path to, and the machines its control plane's view lists); `kind` `ssh` \| `inbound` \| `routed`, `target` `null` for an inbound or routed one; `state`, `error` and `version` (from the last hello) its held link's, whatever its kind; `agent`, on every kind, whether this host grants its agent to the member now (a `[[agent]]` grant whose key, followed through the log's rotations, is its current key); `host_terminals` the same of its `[[host-terminals]]` grant; `roots`, on an ssh or inbound one, what its last `roots.list` over the link answered, in that order (empty until it has; on a control plane, the ones `remotes.json` restored until then); an inbound one has `command` `null`; `capacity` the machine's [capacity](#capacity) from its last pushed snapshot (`null` before one carried it); `introduced_by` its introducer while this host's membership holds the machine's name as an introduction (capped: it introduces no one), else `null`; a routed one has `command` `null`, `via` the first hop of its first path that starts with a link up here (else the control plane whose view lists it; `null` on every other kind), `state` `connected` while there is such a path, else `unreachable` with `error` saying why, `roots`, `version` and `capacity` as the control plane's view has them; `exposed_by`, on every kind, the chain from the control plane while the machine is `worker` and exposed through another machine as this host's link graph says (each member dials, or reaches a `full` one, the next; its last but one dials it: a shell there `worker` doesn't stop), else `null`; `behind`, while its link is `connected`, why the machine is behind the fleet's pinned build (it can't or won't take it; the link works: [fleet: Versions](../architecture/daemon/fleet.md#versions)), and `behind_here` why this host is, as that link decided, each else `null` (`null` on a routed one) | `internal` (`machines.toml` doesn't parse) |
| `machines.get` | `{"name", "agent"?}` (`agent`: the caller's `SSH_AUTH_SOCK`) | `{"name", "kind", "target", "command", "roots", "default_root", "listed", "agent", "host_terminals"}`, a registered machine's, an inbound or a routed one's: what an ssh command to it needs (no argv on the wire: build it from `target` and `command`; an inbound or routed one has none; `roots` as in `list`; `default_root` the root a command on it with no root given takes: from its last `roots.list`, the one `copy` row (of several, the one named `.devsandboxes`), else the `home` row, else its only root (a routed one: its only root), else `null`, as restored from `remotes.json` on a control plane until it lists; `listed` whether its link has answered `roots.list` since this daemon started (always `true` for a routed one); `agent` and `host_terminals` as in `list`; the caller's `agent` is reported to this daemon for any kind) | `not-found`, `invalid` (`agent` not absolute), `internal` (as `list`) |
| `machines.set` | `{"name", "agent"?, "host_terminals"?}` (at least one) | `{"ok": true}`; `agent: true` grants this host's agent to `name` at the key `name` has in this host's membership log (or a held introduction), for a machine of any kind (registered, inbound, routed), written to `member.toml`'s `[[agent]]` (replacing an earlier grant for `name`); `false` withdraws `name`'s grant (whatever its member's state). `host_terminals` alike, in `[[host-terminals]]`: whether `name` may open terminals in this host's instances without a container, in the OS's sandbox only; this host's command line only; `false` hangs up what it has open. No link changes; a change of `agent` makes this host's link report due at once | `not-found` (neither a member with a key nor a machine), `failed` (a machine with no key to grant by: not in the membership log nor a held introduction, or no log; no `member.toml`), `invalid` (neither), `denied` (`host_terminals` from any caller but this host's command line), `internal` (`member.toml` or `membership.json` doesn't read or write) |
| `machines.unlink` | `{"name"}` | `{"ok": true}`; this host's entry goes, its link stops and its rows go. Nothing on the machine changes: it stays a fleet member | `not-found`, `denied` (an inbound machine: it goes with its link, `machine unlink <this host>` run on it), `internal` (`machines.toml` doesn't read or write) |
| `machines.cycle` | `{"name"}` | `{"ok": true}`; this host's link to ssh machine `name` ends and redials at once, with no backoff (`service::Handle::cycle_one`): `machine upgrade` calls it after copying a new binary there, so the far end's `fleet-link` runs it | `not-found` (no ssh machine by that name here), `denied` (an inbound machine: its link is dialed from there), `failed` (this daemon holds no machine links) |
| `machines.rm` | `{"name"}` | the machine out of the fleet, or this host leaving it when `name` is its own member name (*`fleet.*`*). `{"type": "revoked", "name", "change", "pushed", "unpushed", "removed", "error"}`, on the fleet's authority: `name`'s key revoked (signed here, unless the log already revokes it: a retry), the log pushed (`fleet.sync`) to every machine here, `pushed` those it reached, `unpushed` `[{"name", "error"}]` the rest (they catch up on their next link); then the removal, `removed` as `fleet.rm` answers it, run here on the control plane or the control plane's answer to this host's `fleet.rm` (`null` with `error` saying why when the control plane didn't). `{"type": "proposed", "name", "authority", "id", "error"}`, on another member: the revoke proposed to the authority over any path (`fleet.propose`: its direct link while up, else a route over the link graph), `id` its id there (`devsandbox machine approve <id>` there). `{"type": "left", "name", "control_plane", "removed", "error", "dropped", "proposed"}`: this host left `control_plane`'s fleet (`control_plane` its own name when it was the control plane, alone); `removed` the control plane's answer to its `fleet.rm` (`null` on the control plane, or with the control plane not reached: `error` says why), `dropped` its registry entries, gone with its `control_plane`; `proposed` its own revoke proposed to the authority first, best effort, as above (`null` on the authority) | `not-found` (neither a machine here, nor in the log, nor a routed one), `denied` (the control plane: move the role first, `membership.controlPlane`; the authority; the control plane leaving while it has machines; on the authority, a member only introduced: no key in the log to revoke), `failed` (no path to the authority, naming it and why, or it refused the proposal; this host in no fleet, or in one with no membership log), `internal` |

`probe` and `add` open a connection of their own (a 20 s hello), checking
ssh, the remote devsandbox and the protocol before anything is saved.
`name` defaults to the machine's member name
(its `member.get` on the same connection, with its `control_plane` and
`machines.list`, which the join rule reads, and its `membership.get`:
[fleet](../architecture/daemon/fleet.md), *How a machine joins*). `add`, `unlink` and `rm` reach the links at
once. `agent` is this host's grant of its agent to the member, by key
(`member.toml`'s `[[agent]]`; [machines.md](../architecture/daemon/machines.md#agent)):
listed (also in the federated snapshot's `machines`), it decides whether
the daemon answers the machine's `AGENT` streams with its agent
(*Transport*); `set` changes no link, the next `AGENT` stream is answered
as it says, and a change is in this host's link report at once
(`graph.get`).

`get`'s `agent`, when given, is reported as the caller's agent, like a
verb's `env.SSH_AUTH_SOCK` (*Bridges*): the CLI passes it before running
a command on the machine (its calls and `PTY` streams over the machine's
link), so the agent the machine reaches meanwhile is that terminal's. Adding a machine means trusting it: its socket is as
powerful as `docker.sock`, and with the agent granted your agent is
reachable there.

### `fleet.*`

A removal from the fleet ([fleet](../architecture/daemon/fleet.md), *How
a machine leaves*), a membership change proposed to the authority or
pushed from it ([fleet](../architecture/daemon/fleet.md#approvals-and-pushes)),
a member's `run` placed by the control plane
([fleet](../architecture/daemon/fleet.md#a-members-run)), and the link
reports ([fleet](../architecture/daemon/fleet.md#link-graph)), sent between
members over their links. Admitted by
the key the caller's link proved, against this host's membership log,
not by trust (`lent::admit_fleet`, *Remote callers*); a local client is
`denied` (it uses `machines.rm` / `machines.unlink` / `membership.approve`).

| method | from | params | result | errors |
|---|---|---|---|---|
| `fleet.rm` | a member of the log (name and key), to the control plane, of itself (leaving) or of a member the control plane's log has revoked | `{"name"}` | `{"name", "control_plane", "leave", "error", "forgot", "missed"}`: `leave` `told` (`name` answered `fleet.leave`), `leaving` (`name` asked: it leaves on its own), `unreachable` (`error` says why); `forgot` the other members that answered `fleet.forget` (the control plane's machines and its routed members, each over its link or a route), `missed` `[{"name", "error"}]` those it couldn't reach (no link up nor path, or an error answer). `name` is unlinked on the control plane. Each machine told gets the control plane's log first (`fleet.sync`), so the revoke its `fleet.leave` / `fleet.forget` follows is there | `denied` (not the control plane, not a member of the log by its key, an introduced member, `name` another member the control plane's log doesn't revoke, `name` the control plane), `not-found` (neither one of the control plane's machines nor in its log), `internal` |
| `fleet.place` | a member of the log or a held introduction (name and key), to the control plane | `{"spec": {"sandbox", "config_hash", "build_hash", "gpu", "runtime"}, "capacity", "reachable"}`, sent for a member's `run --place` only: the member's spec (`gpu` `"required"`, `"optional"` or `null`: what the sandbox or one of its services needs of a GPU; `runtime` the one it pins, or `null`), its capacity now (as `capacity.get` answers it), the machines it reaches (a connected link, or a route over the link graph) | `{"on", "machine", "lines"}`: `on` `requester` (the member), `control_plane` or `machine`, among the member, the control plane and the machines the control plane reaches (a connected link, or a route) in `reachable`; `machine` the control plane's name for it (its own member name for `control_plane`); `lines` what the run's output starts with (`placed on <machine> (<reasons>)`, `warning: <machine>: over cap: …`) | `denied` (not the control plane, neither a member nor introduced by its key), `invalid`, `failed` (the control plane has no member name), `internal` |
| `fleet.leave` | the log's control plane (name and key), once this host's log revokes its own key | `{}` | `{"ok": true}`: `control_plane` cleared, `membership.json` removed and every registry entry dropped; the links end once the answer is out | `denied` (not from the log's control plane by its key; no revoke of this host's key in its log), `internal` |
| `fleet.forget` | the log's control plane (name and key), once this host's log revokes `name` | `{"name"}` | `{"ok": true}`: the registry entry for `name` dropped, if any, and `name`'s inbound link ended, if it has one (`links.cycle {"why"}` on its `fleet-link`) | `denied` (not from the log's control plane by its key; no revoke of `name` in its log), `invalid` (no `name`; `name` is this host or the control plane), `internal` |
| `fleet.propose` | a member of the log (name and key; never an introduced one), to the authority (this host's name and key the log's authority's) | `{"op"}`: `{"kind": "revoke", "name"}`, `{"kind": "add", "introduction"}` (a held introduction to promote) `{"kind": "rotate", "name", "old", "new", "by_old"}` (the proposer's own key, countersigned by `old`) or `{"kind": "control_plane", "name"}` (the control-plane role moved to member `name`) | `{"id", "pending": true}`: checked against the log now, queued in `proposals.json` (next to `membership.json`) as `{"id", "from", "op", "at"}`; a pending proposal of the same change (a revoke of the same name, an add of the same name and key, a rotate of the same name to the same key, a control plane of the same name) answers its own id. A new one is shown on the authority's desktop (`<from> proposes to remove <m> from the fleet: devsandbox machine approve <id>`). Nothing is signed until `membership.approve` there. It may come over a routed stream: admitted by the origin's proven key, not the relay's | `denied` (not the authority, not a member by its key, an introduced member), `invalid` (a change that doesn't apply: an unknown member, the authority, the control plane, an introduction that doesn't check; a rotate of another member's key, from a key that isn't the current one, not countersigned by it, or to a key the log knows; a control plane that's the control plane already or not a member of the log), `internal` |
| `fleet.sync` | a member of the log or an introduced one (name and key) | `{"entries", "introductions"?}`: the sender's whole log, as `membership.get`'s `stored` | `{"changed", "head", "install_error"}`: merged as a link's handshake merges (`membership.adopt`'s rules, but a log revoking this host's own key is taken, so the control plane's `fleet.leave` that follows finds it); changed or not, each `config` head of the log not installed here is installed from the sender before the answer (unless the links cycle, below), `install_error` naming each one that didn't install and why (else `null`; a config version's push counts it a miss, a membership change's the machine reached); when it made this host's log newer, `control_plane` followed and the log sent on to every other machine this host holds (`fleet.sync`, not back to the sender), off the request thread, best effort. When it rotated this host's key (listing it under its pending next key, which becomes `member.key`) or moved this host's control plane, the log is sent on before the answer, and every link of this host ends once the answer is out, redialing to prove the new key or say the new control plane (`machines::leave::After::ControlPlane`: the control plane is followed only then, so the links carrying the change aren't cut first) | `denied` (neither a member nor introduced; another fleet's log, a fork, a log that doesn't list this host and doesn't revoke it), `invalid` (a log that doesn't verify), `internal` |
| `fleet.report` | a member of the log or a held introduction (name and key), to the control plane | `{"statement", "report"}`: the sender's own link report (`report` `{"member", "trust", "always_on", "links": [{"peer", "dials", "state", "since_ms"}], "agent": [<member>]}`, `agent` the members it grants its agent to, sorted; `statement` its signed statement of kind `links`, as a membership entry's) | `{"changed"}`: taken into the control plane's graph (`false`: the one held already); when it changed, the control plane floods every report it holds to its other linked machines (`fleet.graph`) | `denied` (not the control plane, neither a member nor introduced by its key), `invalid` (another member's report, or one the graph refuses: older than the one held, another at its version, a key that isn't the member's or is revoked, not signed for this fleet, a link to itself or two to one peer), `failed` (no log) |
| `fleet.graph` | a member of the log or an introduced one (name and key) | `{"reports"?}`: link reports as `fleet.report` carries each (none: a pull) | `{"reports"}`: every report this host holds after taking the carried ones, by member name. Each carried one verifies alone: a refused one (older, forged, revoked) is logged here and skipped. On any member, a change is flooded on to its linked machines (not back to the sender when it alone sent the changes). Sent by each end of a link as it comes up, and by every member's floods | `denied` (neither a member nor introduced), `invalid` (bad params), `failed` (no log) |

Nothing is refused for a member that can't be reached: the answer says
who was. A member removed while unreachable keeps its `control_plane` and its
entries; the revoke reaches it, and the other members, on their next
link's head comparison.

### `member.*`

This host as a fleet member: `member.toml`
([fleet.md](../architecture/daemon/fleet.md#member-member)). The daemon is
its only writer; `[caps]` and `dev-builds` are edited by hand and have
no param. Local only: both are denied on a remote caller's connection
under either trust (*Remote callers*), so `allow` is this host's own
grant, never a peer's or the control plane's to set.

| method | params | result | errors |
|---|---|---|---|
| `member.get` | `{}` | `{"name", "control_plane", "trust", "dev_builds", "roots", "allow", "key", "fingerprint", "next", "exposed_by", "pin_skipped"}`: `next` a pending key rotation's next key as `{"key", "fingerprint"}` (`membership.rotate`), `null` when none is pending; `exposed_by` this host's chain from the control plane while it's `worker` and exposed through another machine (as `machines.list`'s, over this host's link graph; its last but one dials this host), else `null`; `pin_skipped`, on the fleet's authority, why the daemon's last try didn't pin this build (a dev build while the control plane's platform differs or isn't known: [fleet: Versions](../architecture/daemon/fleet.md#versions)) until a pin is signed or none is due, else `null` | `internal` (`member.toml` doesn't parse; `member.key` can't be made, or is malformed or reachable by group or others), `failed` (no data dir) |
| `member.set` | `{"name"?, "trust"?, "roots_add"?, "roots_rm"?, "allow"?}`: each one given is changed | as `member.get`, after the change (`exposed_by` at the new trust) | `invalid` (an unknown param, `control_plane` included, or `trust`, a bad `name`, a relative root; in `allow` an unknown key, a non-boolean allowance, a relative bind, a bad env var name), `failed` (no data dir), `internal` (`member.toml` doesn't read or write; `member.key` as `member.get`) |

- `name`: the name this host goes by in the fleet: the one set, else the
  hostname's first label; `null` when neither is a valid machine name.
  `member.set {name: ""}` clears it. A link this host dials says the new
  name from its next dial.
- `control_plane`: the fleet's control plane: `"self"` on the control plane, else the control plane's member
  name; `null` in no fleet. Not settable: written from the membership
  log this host adopts (`membership.adopt`, `machines.add`), cleared on
  leaving. A change ends every link of this host (both ends redial
  saying the new control plane,
  [fleet.md](../architecture/daemon/fleet.md#control-plane-mode)).
- `trust`: `worker` (the default: a remote caller reaches this host's
  own roots and its fleet root, placed work under the worker policy) or
  `full` (the whole API but `member.*`, `membership.*`, `graph.*`, `link.*`, `links.*` and `placements.*`, no worker policy,
  the control plane's dev builds taken)
  ([fleet.md](../architecture/daemon/fleet.md#trust)).
- `dev_builds`: `member.toml`'s `dev-builds`, as the file says.
- `roots`: config roots shown to the fleet besides those with instances
  here (absolute paths). `roots_add` adds each one not there yet,
  `roots_rm` drops each one named.
- `allow`: the worker policy's allowances, `member.toml`'s `[allow]`
  ([fleet.md](../architecture/daemon/fleet.md#worker-policy)), its keys in
  snake case, all present: `{"privileged", "runtime_socket",
  "host_network", "global_services", "dispatcher", "inbox",
  "initialize_command", "publish", "gpus"}` booleans, `"local_env"` (env
  var names) and `"binds"` (absolute paths). `member.set`'s `allow` is a
  patch: each of those booleans given is set, the rest kept;
  `"binds_add"` (absolute) and `"local_env_add"` (no `:`, `}`, `=` or NUL,
  not empty) add each entry not there yet, `"binds_rm"` and
  `"local_env_rm"` drop each one named. Read at each worker policy check,
  so a change applies from the next one.
- `key`: this member's public key, `ed25519:<64 lowercase hex>`, from
  `member.key` next to `member.toml`, made on the first ask
  ([fleet.md](../architecture/daemon/fleet.md#member-identity)).
- `fingerprint`: the key's, `SHA256:` and 8 groups of 4 lowercase hex
  digits joined by `-` (the first 16 bytes of the sha256 of the raw key).

### `membership.*`

This host's membership log (`membership.json` next to `member.toml`) and
the introductions it holds
([fleet.md](../architecture/daemon/fleet.md#membership-log)). Local only,
as `member.*` (*Remote callers*); `machine add` calls them on the machine
over the add-time probe, a local client there.

| method | params | result | errors |
|---|---|---|---|
| `membership.get` | `{}` | `{"stored", "summary", "next"}`: `next` a pending key rotation's next key (`member.key.next`) as `{"key", "fingerprint"}`, `null` when none is pending; `stored` `{"entries", "introductions"}` as stored (`null` in no fleet's log); `summary` `{"authority", "control_plane", "members": {name: {"key", "fingerprint"}}, "introductions": [{"name", "introducer", "fingerprint"}], "head": {"len", "hash", "genesis"}}` (`null`s, empty, and the empty log's head in no fleet's log) | `internal` (`membership.json` doesn't verify), `failed` (no data dir) |
| `membership.adopt` | `{"entries", "introductions"?}`: a log as `get`'s `stored` | as `get`, after it: with no log here, theirs taken; ours behind, their later entries; the same or ahead, ours kept; their introductions held. `member.toml`'s `control_plane` (and `name`, pinned) written from the log; a control-plane change ends every link of this host. A log listing this host under a pending rotation's next key is taken, and the next key becomes `member.key`: every link of this host ends and redials | `invalid` (a log that doesn't verify, an empty one), `denied` (another fleet's log, a fork, an introduction that conflicts, a log that lists this host's name with neither its key nor a pending next key, as a member or introduced), `failed` (no member name, no data dir), `internal` |
| `membership.pending` | `{}` | `[{"id", "from", "op", "at"}]`: the proposals queued here (on the authority; `[]` elsewhere), oldest first, `op` as `fleet.propose`'s, `at` unix seconds | `internal` (`proposals.json` doesn't read), `failed` (no data dir) |
| `membership.approve` | `{"id"}` | `{"id", "name", "change", "pushed", "unpushed", "removed", "error"}`: the proposal signed with this host's key (checked against the log now), stored through the adopt path, pushed as `machines.rm` on the authority pushes; a revoke's removal run as `machines.rm` typed here runs it (`removed`, `error`: as there; `null` for an add, a rotate, a control plane); a control plane followed here after the push, as `membership.controlPlane` does; then dropped from the queue | `not-found` (no such proposal), `denied` (this host isn't the authority; the change is the control plane's or the authority's revoke), `invalid` (it no longer applies: the message names `membership.deny`), `internal` |
| `membership.deny` | `{"id"}` | `{"ok": true}`: the proposal dropped, nothing signed | `not-found` (no such proposal), `internal` |
| `membership.rotate` | `{}` | this host's key rotated: a next key made (`member.key.next`, 0600; a pending one reused) and countersigned by the key, a `rotate {name, old, new, by_old}` of this host's own key. `{"type": "rotated", "key", "fingerprint", "name", "change", "pushed", "unpushed", "removed": null, "error": null}` on the authority: signed with the old key, stored through the adopt path (the next key becomes `member.key`, `key` and `fingerprint` the new key's), pushed as `machines.rm` on the authority pushes, then every link of this host ends and redials proving the new key. `{"type": "proposed", "key", "fingerprint", "name", "authority", "id", "error": null}` on another member: proposed to the authority over any path (`fleet.propose`, a pending one of the same key answering its id), `key` the next key, this host's once a log listing it is taken (a `fleet.sync`, a link's sync), when every link of this host ends and redials proving it | `denied` (an introduced, capped member: no log key to rotate; not a member by its key), `invalid` (the log refuses the rotate), `failed` (in no fleet's log; no path to the authority, naming it, or it refusing), `internal` (`member.key.next` can't be made) |
| `membership.controlPlane` | `{"name"}`: a member of the log | the fleet's control-plane role moved to `name` (links stay; `name` needn't be reachable, so a dead control plane can be replaced). `{"type": "signed", "name", "change", "pushed", "unpushed", "removed": null, "error": null}` on the authority: a `control_plane` entry signed, stored through the adopt path (`member.toml`'s `control_plane` written), pushed as `machines.rm` on the authority pushes, and only then followed here: every link of this host ends and redials saying the new control plane (cycling first would cut the links carrying the change). Each host the push reaches follows once it has sent the log on and answered (`fleet.sync`); one it misses learns at its next link's proof. `{"type": "proposed", "name", "authority", "id", "error": null}` on another member: proposed to the authority over any path (`fleet.propose`, a pending one of the same name answering its id), approved there with `membership.approve` | `invalid` (`name` is the control plane already, or not a member of the log: an introduced member can't be the control plane), `denied` (this host an introduced, capped member, or not a member by its key), `failed` (in no fleet's log; no path to the authority, naming it, or it refusing), `internal` |
| `membership.sign` | `{"name", "key"}`: a host to let in | `{"entries", "introductions"}`, the whole after it: on the authority an `add` entry appended; on another member of the log an introduction by it held; `name` already in under `key` (added or introduced) is answered unchanged, so a retried add goes through | `denied` (in no fleet's log; this host only introduced: capped), `invalid` (a bad name; a name or key the log or a held introduction has otherwise), `failed`, `internal` |
| `membership.propose` | `{"name"}`: a host this host introduced | `{"name", "authority", "id", "error": null}`: the introduction of `name` this host signed (`membership.sign`) proposed to the authority as an `add` over any path (`fleet.propose`; a pending one of the same change answers its id), approved there with `membership.approve`. `machine add` calls it on the machine over the add-time probe once a `membership.sign` there introduced this host; the introduction a `membership.sign` stores also goes to the signer's links at once, so the authority holds it | `not-found` (no introduction of `name` signed by this host held), `invalid` (this host is the authority; `name` in the log already), `failed` (in no fleet's log; no path to the authority, or it refused, naming it), `internal` |

An entry on the wire is its op's fields, tagged by `op` (`genesis {id,
authority, key, control_plane}`, `add {name, key}`, `revoke {name, key}`, `rotate
{name, old, new, by_old}`, `control_plane {name}`, `config {root, version, hash}`), beside `prev` and `statement`
(`{signer, key, kind, payload_sha256, version, sig}`); an introduction is
`{name, key, introducer, statement}`.

### `graph.get`

Local only, like `membership.*` (`src/serve/fleet/reports.rs`,
[fleet](../architecture/daemon/fleet.md#link-graph)). Params `{}`; answers
`{"reports"}`: the link reports this host holds, one per member, as
`fleet.graph` answers them, pruned against the stored log. In memory
only: a restarted daemon holds its own and what its peers send it.
Errors: `internal` (`membership.json` doesn't verify).

### `capacity.get`

This host's capacity report now, as its snapshots carry it (`Capacity`:
`runtimes`, `cpus`, `mem_total`, `mem_available`, `disk_free`, `disk_total`,
`running`, `caps`, `gpu`; [fleet.md](../architecture/daemon/fleet.md#capacity)),
built on demand: no watched root needed. Params `{}`. On every link
peer's connection: a host asks each machine before it places a `run --place`.

### `code.haves`

What this host has under the caller's fleet root here
([fleet.md](../architecture/daemon/fleet.md#moving-code)), so a placing
host sends only what's missing. Params `{"repos": ["<repo id>", …]}`:
at most 32 repo identities (16 lowercase hex). Answer
`{"roots": ["<hash>", …], "tips": {"<repo id>": ["<commit>", …]}}`
(`CodeHaves`): the config root hashes unpacked there (at most 1024), and
for each asked repo with a cache there its tips (at most 256, newest
first); a repo with no cache is absent. On a link peer's connection
only, under either trust, always about that peer's own fleet root.
Errors: `invalid` (bad `repos`), `denied` (a local client: it has no
fleet root), `internal`.

### `mesh.folders`

The folders of a sandbox of a signed config's copy here, for the
fleet's authority to land before it runs that copy (its `run`'s
*Signed folders*, above)
([fleet.md](../architecture/daemon/fleet.md#approvals-and-pushes)).
Params `{"root": "<path>", "sandbox": "<name>"}`: `root` exactly an
installed copy (`<data>/devsandbox/mesh/tree/<name>`). Answer
`{"folders": [{"config": "../x", "path": "x" | null, "state": "missing" | "landed" | "user" | "unsupported", "repo"?: "<repo id>", "why"?: "<text>"}, …]}`
(`MeshFolders`, each a `MeshFolder`): the sandbox's `folder` first, then
its `folders` values in key order; `config` as written, `path` relative
to `mesh/tree/`, normalized (`null` when it resolves nowhere there);
`landed` (a checkout devsandbox landed, `.git/devsandbox-landed`) with
`repo`, the identity it was landed as; `user` anything else there,
which devsandbox never touches; `unsupported` with `why` (a `${…}`
variable, an absolute path, in the copy itself or another installed
copy, out of `mesh/tree/`, entries nesting, a way there through a
symlink, a file or a checkout). On a link peer's connection (under
`worker` trust its `root` confined like a verb's) and a local client's.
Errors: `invalid` (bad params), `denied` (`root` isn't an installed
copy, or out of the peer's reach), `not-found` (no such sandbox),
`failed` (the copy's config doesn't load, no data dir), `internal`.

### `instances.fetch`

One of this host's instances bundled for the caller, which placed it
(fetch-back, [fleet.md](../architecture/daemon/fleet.md#moving-code)).
Params `{"instance": "<name or id>", "haves": ["<commit>", …]}`
(`haves` optional, at most 256 commit ids: what the caller has). The
instance's `folder` working tree is snapshotted onto
`refs/devsandbox/wip/<instance_id>` (kept on this host), and its branch
(a worktree instance's recorded one, else the checkout's current one)
and that ref are bundled `--not` `haves` into a file under the caller's
fleet root here, which the caller pulls on a `TRANSFER` stream (kind
`fetch-bundle`; removed once pulled). Answer
`{"repo": "<repo id>", "branch": "<b>", "refs": {"refs/heads/<b>": "<commit>",
"refs/devsandbox/wip/<instance_id>": "<commit>"}, "bundle": "<name>" | null}`
(`InstancesFetched`; `bundle` `null` when the caller has every commit).
On a link peer's connection only: under `worker` trust the instance's
recorded config root and `folder` must be under the caller's fleet root
(not one of this host's own roots), under `full` any instance. Errors:
`invalid` (bad params), `not-found` (no such instance, or not in
reach), `denied` (a local client), `failed` (a detached `HEAD`, git).

### `open.deliver`

A URL from an instance on the caller, to open on this host's desktop: the
caller is the instance's host, and this host's user attached to the
instance last ([fleet.md](../architecture/daemon/fleet.md#opening-urls)).
Params `{"instance": "<name there>", "root": "<its config root there>",
"url": "<url>", "profile": "<profile name>" | null}`, no other field
(`opens::DeliverParams`; a `machine` is refused). The URL is the
container's as it gave it; the profile is a name only, mapped by this
host's own `profiles.toml` (none, or unmapped: the system opener). Taken
only when `instance` is an instance name (ASCII
`[A-Za-z0-9][A-Za-z0-9_.-]*`), `url` is `http`/`https` with no control
character or whitespace, within a rate limit per caller and instance,
and this host attached to that instance on the caller (an
`instances.attach` with `machine`) live or less than 10 min ago. Result
`{"ok": true}`: taken, opened on a thread of its own after its loopback
ports are forwarded into the instance on the caller (open forwards with
`machine`; a missing display, the URL's own port not forwarded (then it
isn't opened) or a failed spawn is this host's `serve.log` line). On a
link peer's connection only, under either trust. Errors: `denied` (a
local client; not attached here; the rate limit), `invalid` (bad params,
a bad instance name, control characters, a scheme past `http(s)`),
`failed` (this daemon opens nothing).

### `placements.fetch`

Fetch back an instance this host placed on a machine into the local
checkout it was placed from, as hidden refs (`devsandbox fetch`;
[fleet.md](../architecture/daemon/fleet.md#moving-code)). Params
`{"machine": "<name>", "instance": "<name there>"}` (`machine` may be
left out when exactly one placement has that instance name). The
placement comes from `placements.json` (written when a placed run's
answer named its instance, dropped by an `rm` of it with `machine`),
never from the machine; the daemon asks the
machine's `instances.fetch` with the checkout's tips as `haves`, pulls
the bundle and sets `refs/devsandbox/<machine>/<instance>/heads/<branch>`
and `refs/devsandbox/<machine>/<instance>/wip` there. The user's
branches, index, `HEAD` and working tree aren't touched. Answer
`{"machine", "instance", "folder": "<the local checkout>", "refs": {"<ref>": "<commit>", …},
"fetched": <bundle bytes>}` (`PlacementsFetched`). Local clients only
(`denied` to link peers under either trust). Errors: `invalid`,
`not-found` (this host didn't place it, or a bare name more than one
placement has), `failed` (the machine unreachable or refusing, the pull,
the checkout no longer the repo placed, a name that can't be a ref),
`internal`.

### The `machine` param

A request with `"machine": "<name>"` runs on that machine: the daemon drops
`machine` (and `machines`) from the params, forwards the rest, and answers
with the machine's result or error, code and `data` kept, under the
request's own `id`. `dir`, `root` and instance and container names are the
machine's. Quick calls go over the machine's link, one in flight per
machine, each with 15 s to answer:

`instances.list`, `instances.resolve`, `instances.cancel`,
`instances.procs`, `instances.signal`, `instances.rename`,
`instances.setProfile`, `instances.done`, `instances.buildLog`, `sessions.list`, `sessions.rm`,
`containers.logs`,
`containers.inspect`, `sandboxes.list`, `sandboxes.get`, `services.get`,
and every verb (*Verbs on a machine*).

`forwards.add` with `machine` isn't forwarded: the daemon serves it, binding
the forward on this host (*Forwards*).

Any other method with `machine` is `invalid` ("can't take a machine
yet"), so a client never takes a local answer for a remote one. Errors
added by the forwarding: `not-found` (no such machine), `denied` (a
machine seen only through this host's control plane, *Federated snapshots*: the
message names the control plane; `forwards.add` too), `failed`
(`<machine>: unreachable: <why>`: the connect the call triggered failed,
answered without waiting out the backoff; or `<machine>: <why>`: the link
broke mid-call), `internal` (`<machine>: timed out`: the link is dropped
and reconnects; `<machine>: the link is stopping`; `<machine>: no
answer`). A method the machine lacks is its `unknown-method`.

### Federated calls

`instances.resolve {name, machines: true}` and `sandboxes.list {root,
machines: true}` ask this host and every machine (registered or inbound) in parallel,
each machine given 5 s over its link (connecting it if needed, so the link
is then up for the next 60 s):

- `instances.resolve`: the union, sorted. A machine's matches are
  qualified in `matches` (`my-server/web-2`), a local one isn't; `found`
  gives each one's unqualified `name`, `machine` and `root`. A machine
  answering `not-found` adds nothing; one that doesn't answer (or fails)
  adds nothing either, and if nothing matched anywhere the `not-found`
  message ends `; unreachable: <machine> (<why>), …`.
- `sandboxes.list`: this root's entries, then each machine's registered
  roots' in registry order, tagged `machine` and `root` (the remote root).
  A machine or root that doesn't answer adds nothing; read `machines.list`
  to say why.

With `machine` instead, only that machine is asked, as above.

### Federated snapshots

A watch with `machines: true` (`instances.watch`) gets every
`instances.snapshot` for its root merged: the local rows as they are, then
each machine's instances, sandboxes and services tagged `"machine":
"<name>"` (sandboxes and services also `root`, the remote root they were
read from; an instance keeps its own `root`). Each remote instance appears
once: from its own root's snapshot when that root is listed, else from
the machine's default root's (`machines.get`'s `default_root`; none: its
first root's). `sandbox_count` counts every machine's too;
remote `thread_children` aren't merged. Plus, top-level:

| field | |
|---|---|
| `machines` | every machine (registered, and the inbound neighbors up now), by name, then those seen through this host's control plane: `{"name", "kind", "target", "command", "state", "error", "behind", "behind_here", "version", "runtime", "depth", "agent", "capacity", "via", "exposed_by"}`; `kind` and `target` as `machines.list`'s, `command` the remote devsandbox (`null`: `devsandbox`), `runtime` the `name` of the first installed of its `runtimes` once a snapshot came (`null` when none is), `depth` the shallowest `depth` of its roots' last pushes once every root it listed has pushed (`full` for one with no roots, `null` before), `agent` this host's grant (as `machines.list`'s), `capacity` its [capacity](#capacity) from its last push (`null` before one carried it), `via` `null`, `exposed_by` as `machines.list`'s (this host's graph, on a lifted entry too), `behind` and `behind_here` as `machines.list`'s (a lifted entry's `behind` the control plane's view's while the control plane is connected, its `behind_here` `null`) |

On a fleet member, the machines its control plane sees (the control plane's federated push to
this host's watch of it, this host left out) follow, each one `via` the
control plane's name, its rows tagged with its own name as the control plane tagged them:
`version`, `runtime`, `capacity` as the control plane reports them,
`target` and `command` `null`, `agent` this host's grant (not the control plane's); while the control plane's own link
isn't `connected`, `state` is the control plane's and `error` `through <control-plane>:
<why>`, the rows last known. A machine this host links to itself is
listed once, as its own. Only one hop: the control plane's machines, not what they
see. Their `kind` is `routed`: a request naming one as `machine` (a quick
call, a verb, `forwards.add`) and `machines.get` go to it over a routed
stream, `machines.list` lists it, `machines.set` grants or withdraws its
agent by its key (its routed `AGENT` streams carry this host's agent
while granted).

A machine's rows are last known: they stay while its link is down (in
memory only, so a fresh daemon has none until it connects), and a client
shows them as unreachable while its `state` isn't `connected`. A
reconnect's first remote push, which has no runtime pass yet, keeps the
rows' last status, cpu and mem. A machine's push or state change
re-publishes every federated watcher's root. A watch without `machines`
gets exactly what it got before machines.

### Verbs on a machine

A verb with `machine` (`root` then a path on the machine) goes over an
`API` stream of its own on the machine's link, opened for that request,
so a long build never holds up the link's quick calls. The request minus
`machine` is sent after the hello; the machine runs it with its daemon's
own env (the link's, *Remote callers*), so only `env.SSH_AUTH_SOCK`
matters here: an absolute path is reported to this daemon as an agent,
which the machine's `AGENT` streams are answered with. A machine whose
link is down fails it at once (`failed`, `<machine>: unreachable:
<why>`). The machine's `output` and `progress`
are relayed with `request` rewritten to the local id, and its answer
(`failed`'s `data`, `confirm`, `detached` included) passed through.

- **Hang-up**: the local client leaving closes the stream, which the remote
  daemon sees as its client hanging up: cancelled there unless `detach`.
- **Drain**: a local daemon exit (idle, handoff, `shutdown`) closes it the
  same way, so a non-`detach` remote verb is cancelled, unlike a local verb
  (no spool here to adopt it by). A `detach` verb runs on.
- **Errors**: the stream or its hello failing is `failed` with `data:
  {"exit": null, "instance": null}` and the reason (the link's, when it's
  down); the stream ending before the answer is `failed` (`connection
  lost; the verb may still be running there`).

A forwarded verb holds this daemon while its ssh runs (*Holders*).

## Notifications

### `subscribe` / `unsubscribe`

Params: `{"topics": ["inbox", "instances", "forwards", "opens", "roots", "access", "web"]}`. Result: `{"ok": true}`.
Unknown topics are `invalid`. Notifications are coarse ("something
changed, re-fetch"): subscribe first, then fetch, so nothing falls in
between.

| notification | topic | params | when |
|---|---|---|---|
| `inbox.changed` | `inbox` | `{"generation": n}` | the store changed: through the daemon at once, through other processes (the dashboard, `devsandbox rm`) within 0.5 s. `n` grows per change the daemon saw; compare within one connection only |
| `inbox.shown` | `inbox` | `{"instance": "<name>", "line": "<name>: <text>"}` | a container message the daemon stored is worth a status line (a `devsbd notify`, a thread put that changed something); `line` is the dashboard's status-line text. Latest only: lines that arrive faster than the client reads are dropped |
| `instances.changed` | `instances` | `{}` | the running containers changed (the daemon re-lists on each container event, else every 2 s while a root is watched, 60 s while the runtime's event stream is up, 5 s without one or while a bridge is pending or failed), or `state.toml` did (checked every 0.5 s): a phase moved (a `run`/`rebuild` step, a failure), an instance was created, removed or renamed, marked done or undone |
| `instances.snapshot` | `instances` | `{"dir": "<abs>", "capacity"?, …}`: `instances.list`'s result plus the root and this host's [capacity](#capacity) | a root this connection watches (`instances.watch`) was collected: every poll pass (about every 2 s), changed or not, so its arrival says how fresh it is. Latest only per root |
| `forwards.changed` | `forwards` | `{}` | any forward's row changed (added, stopped, state, process, connections; checked every 0.5 s), in any config root |
| `forwards.status` | `forwards` | `{"line": "…"}` | a one-line status: a configured forward started (`forwarding 127.0.0.1:3000 -> api:3000`) or failed, a connection note (`3000: connection refused`). Latest only, like `inbox.shown` |
| `opens.done` | `opens` | `{"instance": "<name>", "url": "…", "profile": "<p>" \| null, "outcome": "opened" \| "refused" \| "failed", "why": "…" \| null, "line": "…"}` | what became of one URL a container opened ([bridges](../architecture/helper/bridges.md#opening-urls-kind-open)), from the host that knows: the instance's host for a refusal at intake (control characters, scheme, too old, rate limit; `profile` `null`), a brokered login's authorize URL it refused ([broker](../architecture/credentials/broker.md#brokered-login); `profile` `null`) or a failed delivery to a fleet member (the member's refusal included), the opening host when it opened it or couldn't (no display, the URL's own loopback port not forwarded, no opener, a failed spawn). `instance` is `machine/name` for an open delivered from another member; `url` the one opened (rewritten to a forward's port), else the one given; `why` the refusal or failure, or for `opened` the callback ports that couldn't be forwarded (`cannot forward callback port 8085`). `line` is the dashboard's status-line text (`web: opened https://… (work)`, `web: open refused: rate limit (5 per 10s)`, `web: open failed: no display on this host`; a URL past 120 characters is cut there with `…`). Every open is its own: up to the last 8 unwritten are kept |
| `roots.changed` | `roots` | `{}` | what `roots.list` lists here moved (checked every 0.5 s, on a write of `state.toml`, `member.toml` or the signed copies' `installed.toml`, or `~/.devsandboxes` appearing or going): an instance's root recorded or its last instance removed, a root picked or dropped (`machine roots add\|rm`), a signed copy installed. A write that leaves the set as it was isn't one |
| `access.changed` | `access` (local only) | `{}` | what `access.pending` lists changed: a request opened, a call joined or left it (answered, its hold ended), it was answered, or it left past its late window (seen within a container poll, at most 60 s); or `credentials.toml` or `access.json` (the kept answers) changed (its mtime or size, seen within 500 ms, [host poll](../architecture/daemon/host-poll.md)) |
| `web.changed` | `web` (local only) | web status | the web server started, was spawned, began listening, died, or stopped (wanted or not) |
| `webPairing.changed` | `web` (local only) | `{}` | what `webPairing.pending` lists changed: a request opened, was decided, or expired (noticed by the next call on the requests) |
| `webDevices.changed` | `web` (local only) | `{}` | a web device was paired (an approval), renamed, revoked or its host terminals set; a `webDevices.verify` is none |
| `closing` | any | `{"reason": "handoff" \| "idle" \| "shutdown"}` | the daemon is exiting; reconnect (which starts a new one) |

Notifications coalesce: many changes before one is written are one line.
A client that doesn't read its socket for 5 s is disconnected.

## Daemon

### `shutdown`

Params: `{}`. Result: `{"ok": true}`. The daemon stops accepting and
removes `serve.sock` before it answers, then exits the way a handoff does
([role.md](../architecture/daemon/role.md#drain)): subscribers get `closing` with
`"reason": "shutdown"`, idle connections are closed, in-flight requests
finish (up to 5 s), bridges and forwards stop, the start lock goes last.
The next client that connects starts a new daemon. `devsandbox serve
install` sends it so the service manager's daemon can take over
([role.md](../architecture/daemon/role.md#boot-start-serve-install--uninstall)).

## Holders

A connected client keeps the daemon alive
([role.md](../architecture/daemon/role.md#holders-and-idle-exit));
hang up when done. So does every forward, ad-hoc or configured, whether or
not its client is still connected: stop ad-hoc ones with `forwards.rm`. A CLI command holding a relay (`bridges.ensure`) stays
connected for its whole run for that reason. Every verb holds it until
its subprocess is reaped, a detached one too, and one a previous daemon
left running until it exits. A verb forwarded to a machine holds it while
its ssh runs. A machine link doesn't: the clients that want it do (a
federated watcher, the connection waiting on a forwarded call).

## Relay: `devsandbox api --stdio`

For clients that can only spawn a process (editor extensions, Electron
apps) and shouldn't deal with socket paths or start races. Unix only, like
`serve`. `devsandbox api --stdio [--client <name>]`:

1. connects with a hello of its own (lazy start, version handoff: the
   relay is a devsandbox binary like any CLI command), as `--client`
   (default `api`; it shows in `serve.log`),
2. opens a **fresh** connection and relays it: stdin bytes to the socket,
   socket bytes to stdout, flushed per read. It parses nothing, so the
   relayed connection starts with no hello: the client sends its own as its
   first line, and checks `protocol` itself. stdout carries protocol lines
   only; diagnostics (a failed start) go to stderr.

Exit status:

| | |
|---|---|
| 0 | stdin hit EOF: the relay shuts its write half, so the daemon answers what's in flight and hangs up; waited for up to 5 s. Also when stdout is gone |
| 75 | the daemon closed the connection first (it exited: idle, handoff, killed); run the relay again, which starts a new one |
| 1 | it couldn't connect (the daemon didn't start within 5 s; see `serve.log`) |

The relay is a client like any other: it holds the daemon while it runs,
so hang up (close its stdin) when done.

```
$ devsandbox api --stdio
{"id":0,"method":"hello","params":{"version":"0.0.0","client":"api:my-ext"}}
{"id":0,"result":{"build":1767225600,"protocol":1,"version":"0.6.0"}}
```

A client that isn't a devsandbox binary can send `"version": "0.0.0"`: the
relay's own hello already handed off an older daemon.

`--sentinel` (hidden) is for `machine add`'s probe over ssh
(`machines.probe` / `.add`, *Machines*): once connected to the daemon,
the relay writes a newline and the sentinel line `devsandbox-api 1` to
stdout (`relay::write_sentinel`) before any of the daemon's bytes, so
the probe can skip whatever the remote login shell printed before it.
Nothing else changes: the bytes pass as they do without it. A link's
`API` streams carry no sentinel.

## The npm client

`npm/devsandboxes` (`connect()` in `index.js`, typed in `index.d.ts`)
spawns `devsandbox api --stdio --client npm:<name>`, sends the hello
(`client: "npm:<name>"`, version `0.0.0`) and rejects unless `protocol` is
`1`. `api.call(method, params)` resolves with `result` or rejects with a
`DevsandboxApiError` carrying the daemon's `code`; the client adds its own
codes: `closed` (the relay exited: every pending call rejects, `close` is
emitted with the exit code), `protocol`, and `unsupported` (Windows, no
daemon). Notifications are events (`api.on('inbox.changed', …)`, plus
`notification` for every one), after `api.subscribe(topics)`. Typed
namespaces: `api.inbox.*`, `api.instances.list(dir)`, `api.forwards.*`;
relative `dir`s are resolved against the Node process's cwd. No reconnect:
on `close` (75 after a `closing`), `connect()` again. The interfaces in
`index.d.ts` mirror the serde structs; `src/serve/dts.rs` fails the Rust
tests when a wire struct (or a notification's params) and its interface
disagree.


Limitations: [status.md](../status.md#daemon)
