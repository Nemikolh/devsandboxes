# Verbs as requests

`run`, `rebuild`, `start`, `stop`, `rm`, `service rebuild` and `gc` are
API methods: the CLI and the dashboard send them to the daemon, which runs
each as a subprocess and streams it back (`gc` only from the CLI, for
`--machine m gc`: below). Read this before changing how a verb
is launched, cancelled or survives a daemon exit.

Code: `src/serve/verbs.rs` (`is_verb`, `*Params`, `parse`, `argv`,
`serve`, `Runner`, `InFlight`, `Tracker`), `src/serve/verbs_client.rs`
(`from_command`, `run`, `prepare`, `send`, `in_process`, `lost`,
`caller_env`), `src/serve/daemon.rs` (dispatch, `draining`, the start's
`InFlight::adopt`), `src/serve/api.rs` (`instances_cancel`),
`src/commands/run/cancel.rs`, `src/main.rs` (`--in-process`). Wire shapes:
[api.md](../../reference/api.md#verbs).

## Why a subprocess

The daemon turns typed params into an argv (`argv`: `--in-process -C
<root> <verb> --flag=value … -- <target>`; the target always goes in, so
no pick prompt can come up, and `--flag=value` and `--` keep a value
starting with `-` a value) and spawns this binary, re-resolved per spawn
(`exe::devsandbox`) so verbs run an upgraded binary
([why a subprocess](decisions.md#verbs-as-subprocesses)). `--in-process` makes the child take `main`'s local arms and
never lazy-start a daemon (`client::set_in_process`) or route to a machine.
A `run` gets `--no-host`, which refuses a sandbox with `isolation = "none"`
([who may](../instances/lifecycle.md#on-the-host)), unless the connection is
this user's own command line or dashboard
(`daemon::own_command_line`) and the run doesn't ask for `place`. A `stop`
or `start` gets it by the same rule: it then leaves such instances alone.

The child gets:

- the request's `env` and nothing of the daemon's (`${localEnv:…}`,
  `SSH_AUTH_SOCK`, `GIT_*` must be the caller's); `env` is required;
- its own process group (a cancel reaches docker and git under it, and
  nothing aimed at the daemon's group reaches it), null stdin (no prompt
  can block), `GIT_TERMINAL_PROMPT=0`;
- stdout/stderr to spool files `<data-dir>/devsandbox/logs/verbs/<pid>.out|.err`
  (0600: verb output can carry secrets), not pipes: a daemon exiting
  mid-verb would EPIPE a pipe, and `stop`/`rm` have no build-log tee to
  fall back on ([why](decisions.md#verbs-as-subprocesses)). Until the pid
  is known they are
  `.<daemon-pid>-<seq>.out|.err.tmp`, the daemon's pid keeping a draining
  daemon's and its successor's apart. The files are removed once the exit
  is reported; an unreadable spool loses output, not the verb;
- in `DEVSANDBOX_DEPS_FILE`, the path of a third file beside those,
  `.<daemon-pid>-<seq>.deps.tmp` ([below](#what-a-refused-verb-needs));
- for `run`/`rebuild`/`start`, an optional `tty` size its build log tees
  through (coloured output, docker's TTY progress).

## The request loop

`verbs::serve` runs on the connection's thread until the answer: it copies
new spool bytes into `output` notifications (`stream`, `data`; UTF-8 kept
whole across reads), re-reads `state.toml` every 250 ms for `progress`
(`instance`, `phase`: every instance whose `progress.pid` is the child's,
`Tracker`), and reaps the child. Notifications carry the request's id as
`request`. The answer is `{instance, exit: 0}`; a non-zero
exit is error `failed` with `data {exit, instance}` and the message from
the child's last `Error:` line plus its `Caused by:` chain (else its last
non-empty stderr line). `rm` with `ask` answers `confirm` with the
branch question, having removed nothing; `run` with `ask` (`run
--fail-on-ask`, exit 3) answers `approve` naming the credential and claim
version it found unapproved (`claims::parse_unapproved` of the message),
rolled back.

### What a refused verb needs

A verb refused for something devsandbox can install
([missing-deps](../instances/missing-deps.md)) writes the list to the file
of `DEVSANDBOX_DEPS_FILE` (`deps::report`), and the answer is the error
`missing-deps` with `data {exit, instance, deps}`. The child takes the
variable out of its env first, so nothing it starts has it, and honours it
only with `--in-process`. It never creates the file: one whose daemon is
gone is gone too. The daemon reads through the handle it opened, at a
non-zero exit, and takes a whole list of known names or nothing
(`deps::read_report`); anything else is an ordinary `failed`.

An empty list means the checks passed: it is what a detached `start` is
answered on.

## Detach and hang-up

- **Detached verbs** (`run`, `rebuild`, `start` with `detach`) answer
  early (`{instance, detached: true, record?}`): `run` and a one-instance
  `rebuild` once an instance's `progress.pid` is the child's, a
  one-instance `start` once its checks passed, `start --all` and
  `rebuild --all` right after the spawn (`DetachAt`). The verb runs on.
- **Held verbs** (`stop`, `rm`, `services.rebuild`, `gc`) always answer at the
  exit; `detach` only means a hang-up doesn't cancel them.
- **Hang-up** before the answer SIGINTs the group (the verb rolls back;
  the child leads its group and isn't reaped yet, so its pid can't have
  been reused), unless `detach`, or the client merely stopped reading for
  the write timeout (a paused `run | less`: not cancelled, but the
  connection is cut, as a timed-out write may have left half a line), or
  the daemon is draining (its read-side shutdown looks the same;
  `Shared::draining` tells them apart). `Peer::notify` writes a
  notification whole, an error meaning the client is gone; a pipelined
  request pending on the socket is not a hang-up.

The dashboard sends `run`/`rebuild`/`start` detached and
`stop`/`rm`/`services.rebuild` with `detach` (a quit mustn't interrupt
them), each on its own connection. The CLI sends `detach` only for `-d`.

## Cancel

`instances.cancel {instance}` SIGINTs the instance's in-flight
`run`/`rebuild` by its recorded `progress.pid` (`cancel::cancel_instance`),
whoever started it. The CLI's Ctrl-C sends it on a second connection so
the rollback still streams; with nothing to name yet (or refused) it hangs
up instead. A second Ctrl-C kills the CLI (a hang-up too). Exit after a
cancel is 130.

## Surviving the daemon: spool and adoption

Verbs in flight don't hold the drain and aren't cancelled by it. A client
streaming one sees the connection end without an answer (`Streamed::Lost`):
the CLI says the verb keeps running and, for a build with a known
instance, follows its build log and exits by its phase (`lost`).

The successor, holding the start lock, sweeps the spool dir before serving
(`InFlight::adopt`; with the lock held no predecessor is still draining,
so every file is a leftover or a live orphan): a live pid's files make it
*adopted* (a `verbs` holder, polled with `kill(0)` every accept tick,
never waited on), a dead one's files and dead daemons' temp files go.
Adopted verbs can still be cancelled by `instances.cancel`, but nobody
streams their output.

## The CLI side

`verbs_client::from_command` picks the verbs that go to the daemon
(`run` with the dispatcher's hidden `--env`/`--dispatcher` and `rm
--fail-on-ask` stay local). `gc` is one only with `--machine`
(`CliVerb::Gc`, on any machine): one request per config root there
(`machines::cli::config_roots` of each registered root, as its `ls`),
each after its `==> m:<root>` line, answered under the machine's `full`
trust only. Several requests (a machine's roots) go one after the other:
the first failure's exit is the exit, and a Ctrl-C or a lost daemon stops
the rest. A local `gc` runs in the CLI's process. Sent as a verb, `gc`
has no TTY: without `force` its shell-history prompt answers no, so those
files stay. Every prompt happens on the user's TTY before the send, since
the child has no stdin: sandbox and location picks and example config
(`sandboxes.list`; `member.get` for whether `auto` is a location),
instance pick (`instances.resolve`; a missing name was already picked in
`main`, `commands::target`), the identity prompt (below), rm's branch
question (`ask` → `confirm` → resend). A `rebuild` that may
[move an instance](../instances/rebuild-and-drift.md#moving-to-another-runtime)
(`rebuild::may_move`: the config pins another runtime than the recorded one),
from a TTY, here and not `-d`, isn't sent: it runs in the CLI's process,
which can ask before a service's data goes. Any other sender's is refused
where it would ask. Two
questions can't come first. One is a claim version the run's credential hasn't
approved, known once the features image is built. A `run` here (not a
machine's, not `--json`, `-d` or `--place`) on a TTY is sent with `ask`;
an `approve` answer gets the version's review and the question "Approve
this claim for `<credential>`?" (`access::ask_approve`, as `access
approve` shows it), and
the run is resent, once per credential (`with_answers`); a no is `run`'s
refusal. The other is [what is missing](../instances/missing-deps.md#the-offer):
a verb for this host answered `missing-deps` is sent again once it is
installed. The request env is the CLI's whole env (`caller_env`, non-UTF-8 vars dropped), with its colour decision set in it (`style::forward`): the verb writes to spool files, never a terminal.

While the request streams, `output` is printed as it comes (a closed
pipe such as `| head` loses output, not the verb). `-d`, and rm's `ask`
round, hold it back instead (`Streaming::held`) so stdout is the instance
name alone (`NAME=$(devsandbox run -d web)`): a detached answer prints
only the daemon's own `note:` stderr lines (`held_notes`), a `confirm`
drops it (a resend follows), anything else replays it. A remote or placed
`run` prints its instance name qualified (`m/web-2`) so it pastes into the
next command; its stdout therefore goes out a line late (`Streaming::pending`),
the name being the last line, known for sure only at the answer. `run
--json`'s stdout is the record, unchanged. The first Ctrl-C with a name
cancels by `instances.cancel` on a second connection; it hangs up
instead when no daemon answers or the instance isn't building (`start`,
`stop` and `rm` record no builder; the hang-up SIGINTs their group just the
same). A daemon lost before the answer (handoff, crash) leaves the verb
running orphaned: a local build with a known instance is followed through
its build log and exits by its phase (`settled`), anything else can't be
watched, and a machine's verb can't be followed from here (its build log is
there). `stop`, `rm`, `service rebuild` and `gc` never send `detach`, so
Ctrl-C cancels them.

No daemon reachable, or one too old for verbs: one `warning:` line and the
verb runs in the CLI's process as `--in-process` (`Done::InProcess`); `-d`
refuses instead (`detach_needs_daemon` in `main.rs`). A verb aimed at a
machine has no fallback.

### The identity prompt

A config written for root in the container breaks under `identity =
"host"` (`config_identity`, the findings). Once `prepare` knows the
target of `run`/`start`/`rebuild` (the sandbox from `run_target`, an
instance's from `instances.resolve`'s `sandbox`, every sandbox of the root
for `--all`, every root of the machine for `--all --machine`), it calls
`config.findings {root}` where the target lives (with `machine` for a
machine's) and keeps the un-acked findings of those sandboxes
(`verbs_client::identity::prompt`). If any, on a TTY and not under `run
--json`, one prompt lists each one's edit line (or "fix by hand") per
config file (the file in bold) and asks `Update these to work under
identity = "host"?` with Update (`u`), Continue as is (`c`, "don't ask
again") and Skip this time (`s`), Skip preselected and a cancel's answer
(`identity::choices`, through `Ui`'s `ask`, `ask::select` outside the
tests):

- Update: `config.migrate {root, ids, fileHash}` with the findings that have
  an edit, then `updated devsandboxes.toml (N edits); now drifted: a, b →
  devsandbox rebuild <name>`. A `conflict` (the file changed meanwhile)
  stops the verb, to be re-run; `unsupported` (YAML) prints the edits to
  make by hand; any other error is a `warning:`. A file none of whose
  findings has an edit gets `<file>: nothing to update automatically;
  fix the entries above by hand` instead, and no `config.migrate`;
- Continue as is: `config.ack`, but a root user in a TOML config, which
  `config.migrate {keep}` keeps in the file as `identity = "image"`;
- Skip this time: nothing.

The verb is then sent, on the config as it now is. Nothing here blocks a
verb otherwise: a root whose findings can't be read is left out. The
dashboard asks the same through modals, over the same fns
([../dashboard/tabs-and-actions.md](../dashboard/tabs-and-actions.md#identity-modals)).

With no daemon the same prompt runs before the in-process verb, its calls
answered in this process by the API's own table (`identity::local_call`:
`serve::api::call`, `state.toml` at `State::path`). What it asks about is
what's known before the verb's own prompts (`identity::local_asks`): `run`
with a sandbox named, the sandboxes an instance name can mean, the root
for `--all`.

Everywhere else `run` and `rebuild` print one `warning:` line on stderr
from `run::materialize` when un-acked findings apply to the sandbox
(`config_identity::warning`): off a TTY, `run --json` (stdout untouched),
the dispatcher's `--in-process` subprocesses, autostart, and after a
skipped prompt too. Autostart runs in the daemon when it starts (`serve::host`),
before any prompt could be shown: it mostly starts existing containers,
which keep the model they were created with until rebuilt.

## Other `--in-process` callers

The dispatcher's child ops (`commands::dispatch`) run `devsandbox
--in-process -C <root> …` subprocesses, logged, from inside the daemon.

## Verbs on a machine

A verb request carrying `machine` runs over a fresh `API` stream on the
machine's link for the request's life, ids rewritten, with no spool here; it's a `verbs` holder
while it runs, and a drain cuts it like a hang-up (cancelled there unless
`detach`). → [machines.md](machines.md)

## A placed `run`

A `run` request without `machine` or `here` is placed first
(`daemon.rs` `placed_run`, `fleet::placed`): on a control plane, when a connected
machine (ssh or inbound) scores above this host, the sandbox's code moves there and
the request goes on as a machine verb would (`remote_verb`, `root`
rewritten to the machine's copy, `here` set), its `progress` and answer
tagged with the machine (`placed::Tagged`, `placed::tag_answer`) so the
CLI prints the name qualified and sends its Ctrl-C there. Otherwise it is
the local verb above, maybe after a `note:` line. Only a control plane places, so
elsewhere this is one check and nothing more; on a control plane with no machine
connected, one check of the machines' state. → [fleet.md](fleet.md#placement)

Limitations: [status.md](../../status.md#daemon)
