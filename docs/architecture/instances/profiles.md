# Profiles

Named collections of sandboxes: a config declares profiles under
`[profiles.*]`, and each sandbox lists the ones its instances may be in.
Each instance is in one of its sandbox's profiles, chosen at `run` and
switched by the user later.
Read before touching profile declaration, membership or an instance's
profile. Field reference:
[config-toml-spec](../../../skills/config-toml-spec/SKILL.md).

Code: `src/config.rs` (`Config::profiles`, `Profile`, `check_profile_name`,
`Config::validate`, `SandboxProperties::profiles`, `Config::resolve_sandbox`,
`Config::allowed_profiles`, `sandbox_hash`); `src/state.rs`
(`Instance::profile`, `State::last_profile`,
`State::profile_secrets_upgrade_noted`), `src/commands/run/profile.rs`
(`choose_profile`, `profile_note`), `src/commands/run/mod.rs` (`run`,
`materialize`, `RunExtras::profile`), `src/commands/run/claims.rs`
(`profile_secrets_upgrade_note`), `src/credentials/home.rs` (`resolve`,
`Entry::for_`, `Known`), `src/commands/login.rs` (`known_at`),
`src/commands/profile.rs`
(`profile`, `set_profile_at`, `Refused`, `profile_line`, `show_lines`),
`src/serve/api.rs` (`instances_set_profile`, `ProfileSet`),
`src/serve/daemon.rs` (`placed_run`; `profile::choose_at`, `remember`),
`src/serve/machines/cli/calls.rs` (`Use::Profile`), `src/commands/dispatch.rs`
(`handle_with`, `ensure_args`); shown by `src/snapshot.rs`
(`InstanceRow::profile`, `profile_disallowed`, `SandboxRow::profiles`,
`allowed_now`),
`src/commands/ps.rs` (`table_of`),
`src/commands/inspect.rs` (`profile_line`) and `src/tui/ui.rs`
(`instance_tree_row`, `profile_detail_line`); switched in the dashboard by
`src/tui/app/actions.rs` (`switch_profile`, `profile_switch`),
`src/tui/app/view.rs` (`Confirmed::Profile`, `profile_lines`),
`src/tui/spec.rs` (`profile`, `ArgValue::Profile`) and `src/tui/daemon.rs`
(`Cmd::SetProfile`, `set_profile_call`); used to open URLs by
`src/open.rs` (`HostProfile`, `parse_profiles`, `load_profiles`,
`open_argv`, `profile_to_send`, `prepare`, `open_here`) and
`src/serve/opens.rs` (`DeliverParams`, `receive`).

## Declaration

`Config::profiles` maps each `[profiles.<name>]` table to a `Profile`. The
struct has no fields and `deny_unknown_fields`, so any key inside a
profile table is a parse error. `Config::validate`, run by both
`Config::parse` and `Config::parse_yaml`, checks every name with
`check_profile_name`: `[a-z0-9][a-z0-9_.-]*`, safe as a TOML bare key,
a path segment and a container-name part. A bad name or key fails the
whole file, so every command that loads the config reports it.

## Membership

`SandboxProperties::profiles` is the sandbox's `profiles` array, in
preference order. It goes through `extends` like any array
(`deep_merge` concatenates, base first), so a template that sets it acts as
the collection and a sandbox can add to it. `resolve_sandbox` then drops
repeated names, keeping each one's first position, and fails on a name with
no `[profiles.<name>]` (including when the config declares none). Like
`forwardPorts`, this check runs whenever a sandbox resolves, not at load.

`Config::allowed_profiles` is a resolved sandbox's set: its `profiles` if
set, else every declared profile in name order (the `BTreeMap`'s), empty
when the config declares none.

## Per instance

`Instance::profile` in `state.toml` is the instance's profile; `None` when
its sandbox allowed none at creation. `State::last_profile` maps project id
(`services::project_id`) and sandbox to the profile last chosen with
`run --profile` or switched to ([Switching](#switching)). `rm` never prunes it, so it outlives the sandbox's last
instance.

`run` chooses with `profile::choose` (`choose_profile`, over
`Config::allowed_profiles`, and `profile_note`), before any work: a `--profile` must be in the allowed set (else the run
fails, naming the set, or saying the sandbox has no profiles); without
one, the sandbox's `last_profile` while it is still allowed, else the first
allowed; nothing when nothing is allowed. Never a prompt. When more than
one profile was allowed, `run` prints `profile: <p> (--profile to choose)`
on stderr (`profile: <p>` after a `--profile`; `profile_note`). The choice
goes on the provisional record, and a user's `--profile` sets
`last_profile` in that same `State::update`.

`run` hands `materialize` the chosen profile as `RunExtras::profile`;
`rebuild` passes none, so `materialize` keeps the recorded one, like
`dispatcher`. A recorded profile isn't re-checked: an instance whose
profile its sandbox no longer allows keeps it, flagged where it is shown
([Shown](#shown)).

`--profile` reaches `run` from the CLI and from the API's `run` verb
(`RunParams::profile`, [verbs](../daemon/verbs.md)), local, forwarded to a
machine or placed; the dashboard's `run` passes none. A placed run's
profile is chosen on the placer, the host the user typed at, by the same
rule over its own `last_profile` (`profile::choose_at`, called by the
daemon's `placed_run`): the placer prints the note, a typed `--profile`
sets its `last_profile`, and the placement record keeps the choice
([fleet](../daemon/fleet.md#in-the-run-verb)). The worker gets it as
`--profile`, with `--placement`, and checks it against its copy of the
config like any `--profile`, printing no note and setting no
`last_profile` of its own. No control request
(`devsbd` `ctl.rs`, `commands::dispatch`'s `Request`) carries a profile, so a
container can never choose one, nor switch one ([Switching](#switching)).

A dispatcher's new child inherits the dispatcher instance's recorded
profile: `handle_with`'s `ensure` passes it as `--profile` (`ensure_args`),
and refuses (`denied`) when the child's sandbox doesn't allow it rather
than falling back. A profile-less dispatcher passes none, so its child
gets the default rule. An inherited `--profile` doesn't set
`last_profile`: it isn't the user's choice. Existing children (`start`,
`rebuild`) keep their own.

## Switching

`profile::set_profile_at` switches an instance, named by its exact state
key (no sandbox/folder resolution, like `rename`), in one locked
`State::update_at`: the record is read inside the update, so the check
judges the record it writes. It refuses (`Refused`) an unknown name, an
instance mid-`run`/`rebuild` (`commands::in_flight`: its final save would
put the old profile back), and a profile not in the sandbox's allowed set,
read from the instance's own `Instance::config_dir` as that config is now
(`run --profile`'s wording: the allowed ones, or that the sandbox has no
profiles). When the set can't be told (no recorded root, an unreadable
config, a sandbox no longer in it) it refuses too, saying which. Then it
sets `Instance::profile` and the sandbox's `last_profile` (under
`Instance::project`), so the next `run` defaults to it. Nothing restarts:
the container doesn't know its profile; the next URL it opens uses the new
one ([On the opening host](#on-the-opening-host)).

- **API**: `instances.setProfile {instance, profile}`
  (`api::instances_set_profile`), `not-found` / `invalid` from `Refused`,
  answering `{instance, profile}`
  ([api.md](../../reference/api.md#instancessetprofile)). No `root`: the
  recorded `config_dir` is the instance's root.
- **CLI**: `devsandbox profile <instance> <profile>` switches and prints
  `profile <instance>: <profile>` (`profile_line`); without `<profile>` it
  prints that line for the current one (`(none)`, flagged as `ps` flags
  it) and `allowed: …` (`show_lines`). It runs in the CLI process, like
  `rename`.
- **On a machine**: `<machine>/<instance>` routes as `rename` does
  (`machines::cli`): the switch is the quick call `instances.setProfile`
  over the machine's link, under its trust like `instances.rename`
  ([fleet](../daemon/fleet.md)); the show form reads one
  `instances.list` of the instance's root: its row for the profile and
  flag, the same listing's sandbox row (`SandboxRow::profiles`, the one of
  the instance's root; `calls.rs` `allowed_of`) for `allowed: …`.
- **Dashboard**: `P` on an instance row switches within its sandbox row's
  `profiles` (a machine's instance: that machine's sandbox row,
  `remote::instance_sandbox`): with two allowed, straight to the other
  one (the first when the current is neither); with more, a picker
  listing them, the current one marked; with none other, a status line.
  `:profile <instance> <profile>` does the same, its second argument
  completing that set. Both send `instances.setProfile` on the daemon
  worker's connection (`machine` for a remote row); the answer is a status
  line (`<instance>: profile <p>`), the row follows with the next push
  ([tabs-and-actions](../dashboard/tabs-and-actions.md#one-key-actions-and-the-pending-queue)).
- **Only the user**: nothing a container sends reaches it; no control
  request names a profile.

## Credentials

An instance's profile picks which secret of a credential it uses
(`credentials::home::resolve`,
[why](../credentials/decisions.md#secrets-per-profile)). A credential
holds a shared secret, under its bare name, reaching the profiles in
its `profiles` (unset: every profile), and any number of profile
secrets, `<credential>@<profile>` (a
`[<credential>.for.<profile>]` table in `credentials.toml`), each
reaching only its profile and shadowing the shared one there. For an
instance on profile P, a credential the config names
(`access.<kind>.credential`) gives its `@P` secret when it has one,
else its shared one when its `profiles` grant P, else none; otherwise the credentials of the kind holding an
`@P` secret come first, then those whose `profiles` grant P. A
profile-less instance only ever resolves shared secrets.
`access.<kind>.credential = "N@P"` is refused: the config names a
credential, the profile picks its secret.

Every call, refresh and claim check resolves when it happens, from the
instance's `Instance::profile`, so a switch ([Switching](#switching))
moves the instance's calls onto the new profile's secret at once. A
phantom file filled from a login (`credentials::instance::render_files`)
is rendered at `run` and `rebuild` only, so it keeps the old secret's
account until a rebuild.

A login for P writes the secret only P uses, judged over the **known
profiles** (`credentials::home::Known`): those of the instances in
`state.toml`, the ones picked for a sandbox before
(`State::last_profile`), those of this host's placements holding
claims (`placements.json`; `Known::of_host`), the credential's own
`profiles` and `for` keys, and a config's `[profiles.*]`. For a
sandbox's login that config is its instance's
(`broker::policy::Sources::declared_profiles`): a placed instance's
login runs on its placer, whose record of it carries the placement's
root, so the placer's config; none when it can't be read. For
`devsandbox login` and `devsandbox access revoke` it is the one `run`
would find from here, `-C` included (`commands::login::known_at`). A
login replaces `<credential>@P`, or the shared secret when its grant
reaches P, every other known profile its grant reaches holds its own
secret and no profile-less instance uses it; else it adds
`<credential>@P` ([broker](../credentials/broker.md#policy), step 2;
[credentials-cli](../../reference/credentials-cli.md#login)). So a
single-profile host keeps re-logging its shared secret in place, while
a profile declared or in use later still inherits a shared secret with
`profiles` unset. `devsandbox access revoke <credential>@P` names the
same secret.

`run` and `rebuild` (`materialize`) print a `note:` once per
credential whose shared secret serves two or more known profiles (the
config's declared ones counted) without their own secret, or one and a
profile-less instance, explaining that a sandbox's login on a profile
now adds a profile secret where the shared one serves others, and that
`devsandbox login N --shared` replaces the shared one
(`claims::profile_secrets_upgrade_note`). The credentials noted are
kept in `State::profile_secrets_upgrade_noted`, written in the state's
locked update, which writes nothing when none is noted; an unreadable
`credentials.toml` or `state.toml` skips the note and never fails the
run.

## Shown

`snapshot::profile_disallowed` is the one rule: an instance's profile is
flagged when its sandbox's `Config::allowed_profiles`, as the config reads
now, lacks it (including when the config declares no profiles any more).
When the allowed set can't be told (the sandbox doesn't resolve, or is
gone from the config) nothing is flagged. A flagged instance keeps its
profile; nothing moves it.

- **Snapshots** (`instances.list`, `instances.watch`'s pushes,
  `ps --json`): `InstanceRow::profile` and `profile_disallowed`.
  Each `SandboxRow` carries its allowed set (`profiles`, filled by
  `sandbox_rows` while it resolves the sandbox; empty when it doesn't
  resolve), and `snapshot::join` takes it from the row into its
  `SandboxFacts`. A row that didn't resolve isn't in `SandboxFacts`, so
  its instances stay unflagged.
- **`ps`**: the snapshot's rows (`table_of`). The table grows a PROFILE
  column only when some row has a profile; a flagged one reads
  `<p> (not allowed)`.
- **`inspect`**: after the browser sandbox line, on stderr,
  `profile: <p>`, with ` (no longer allowed by the config)` when flagged
  (`profile_line`); nothing for an instance without one.
- **Dashboard**: the instance's tree row shows `[<p>]` after its name,
  dim, yellow when flagged; Detail has a `profile: <p>` line, which says
  `(not allowed by the config any more)` in yellow when flagged. The
  dashboard reads the row's fields; it loads no config.

## On the opening host

What a profile does on a host is that host's own `profiles.toml`, next to
`state.toml` (`open::profiles_path`): one `[<profile>]` table per profile,
with `open`, the command that opens a URL in it, a non-empty array of
strings; the URL is appended as its last argument. Any other key, or a
top-level key, is a parse error (`open::HostProfile` has
`deny_unknown_fields`; `open::parse_profiles`).

```toml
[work]
open = ["google-chrome", "--profile-directory=Profile 2"]

[personal]
open = ["firefox"]
```

An open is decided in two halves, which may be on two hosts
([fleet.md](../daemon/fleet.md#opening-urls)). On the instance's host
`open::prepare` reads `state.toml` on every open, finds the instance by
`instance_id` (a rename doesn't lose it) and picks the profile name to send
(`open::profile_to_send`): its `profile`, or none when `profile_disallowed`
flags it (its sandbox's allowed set loaded with `snapshot::allowed_now`),
with a `serve.log` warning (`<instance>: profile `<p>` no longer allowed by
the config; opening <url> with the default opener`). On the opening host
`open::open_here` reads its own `profiles.toml` (`open::load_profiles`) on
every open, so an edit applies without a daemon restart, and opens with the
named profile's `open` (`open::open_argv`). A missing file is no profiles;
an unreadable or invalid one is a `serve.log` line and counts as none. No
profile or one the file doesn't map: the host's opener (`xdg-open`, `open`
on macOS).
The display rule is the same for every command
([bridges.md](../helper/bridges.md#opening-urls-kind-open)).

`devsandbox login` is the other opener on a host: its pages open with
`open::open_argv` too, for the profile of the secret it writes (a
profile secret's own, or the one profile the shared secret reaches, but
those holding their own secret), the file read once per login and an
unreadable one a warning on the terminal
([login](../credentials/login.md#where-pages-open)).

Commands only ever come from the opening host's own `profiles.toml`, never
from a config: only a profile's name comes from `state.toml`, and only that
name crosses machines (`open.deliver`'s `profile`, checked as a profile name
and mapped by the receiver alone)
([why](decisions.md#profile-choice)).

## Drift

`sandbox_hash` strips `profiles`: membership never changes the container,
so editing it is not drift ([config.md](../config.md#hashing)).
