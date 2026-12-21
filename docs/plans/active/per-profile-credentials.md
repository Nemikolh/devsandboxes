# Per-profile credentials: one name, one secret per profile

Status: agreed, in progress.

## Problem

A credential (`credentials.toml` entry) holds one secret, granted to the
profiles in `profiles` (unset: all). Two accounts of one kind (a work and
a personal Claude subscription) need two credentials with distinct
names, made by hand, and a sandbox's `/login` can't make the second:
the broker's login target (`broker::policy::exchange`) is the credential
the instance resolves (`home::resolve`), else a new one named after the
kind, refused when that name exists and isn't granted to the instance's
profile. Worse, with `profiles` unset the work credential is granted to
every profile, so a `/login` from a personal instance targets it and
replaces the work token (the login request says so; a person must deny
it).

## Idea

A credential holds a **shared secret** (its bare name, reaching the
profiles in `profiles`, as today) and any number of **profile secrets**,
each spelled `<credential>@<profile>` (`anthropic@personal`), reaching
only that profile and shadowing the shared one there. A login for a
profile writes the secret only that profile reaches, so it lands on the
right profile by itself and never touches a secret another profile
reaches through `profiles` or `for`.

`@` is outside both the credential name grammar (`credentials::check_name`)
and the profile one (`config::check_profile_name`), so the spelling
parses totally and serves as the secret's key everywhere a credential
name is keyed today: the file store, the `Renewer`, expiry notices, the
GitHub and org fence caches (`github::Via`, `orgs::Via`, which hold
account-dependent answers), ask keys (`asks::AskKey::credential`) and
the `access.log` `credential` field.

## Rules

**Resolution** (a call, a refresh, `run`, the git guard, `CRED`'s
claim state), for an instance on profile P:

1. `access.<kind>.credential = N`: N's `N@P` if it has one, else N's
   shared secret (named, so `profiles` isn't checked, as today).
2. Else, most specific first: the entries of the kind holding a `@P`
   secret; if none, those whose `profiles` grant P. Two at the same
   level refuse as today, naming `access.<kind>.credential`.
3. A profile-less instance (a config with no `[profiles.*]`) only ever
   resolves shared secrets.

**A login for P** (a sandbox's brokered code exchange, or
`devsandbox login N@P`) writes the secret only P uses:

1. What P resolves to, when no other known profile uses it: `N@P`, or
   N's shared secret when its grant reaches P, every known profile but
   P that its grant reaches holds its own `for` secret and no
   profile-less instance uses it (`profiles` unset). The **known
   profiles** are those of the instances in `state.toml`, the ones
   picked for a sandbox before (`State::last_profile`), those of this
   host's placements holding claims, N's own `profiles` and `for` keys,
   and P, plus a config's `[profiles.*]`: the instance's own for a
   sandbox's login (a placed instance's login runs on its placer, so
   the placer's config; none when it can't be read), the one `run`
   would find from here for `devsandbox login` and `access revoke`. So
   `profiles = ["P"]` replaces in place, and so does a single-profile
   host's shared secret with `profiles` unset. Replaced (the login
   request says what it replaces, as today). A config naming N
   (`access.<kind>.credential`) takes its shared secret on any
   profile, past `profiles`, so replacing it changes it for those
   instances too; the request says so as a replace.
2. Else, when an entry resolved (another known profile, or a
   profile-less instance, uses the shared secret): a new `N@P` on it.
   This is the user's case: the work `anthropic` keeps its token,
   `anthropic@personal` is added.
3. Nothing resolved: N is `access.<kind>.credential`, else the kind. N
   exists with another kind: refused, as today. N exists, same kind, not
   reaching P: a new `N@P` (today's "exists and isn't granted" refusal
   goes). N absent: a new entry N with `profiles = ["P"]` and the shared
   secret, the exact file a new credential gets today.

A refresh (`grant_type=refresh_token`) keeps targeting what P resolves
to: the exchange's `Action` carries both the refresh target and the
login target, since policy decides before the body says which grant it
is. A profile-less login replaces the resolved shared secret, else makes
a new entry with `profiles` unset (today).

**Per secret vs per credential**: a secret's own state is per secret
(its store record, `expires_at`, `broken`); everything about the claim
or the grant stays on the credential and is shared by its secrets
(`kind`, `approved`, `pending`, `rules` with their optional `profile`
filter, `max`, `as`, `broad`, `orgs`).

## Formats

```toml
[anthropic]
kind = "anthropic"
profiles = ["work"]             # where the shared secret reaches
expires_at = "…"                # the shared secret's, as today

[anthropic.for.personal]        # present exactly when the store holds `anthropic@personal`
expires_at = "…"
[anthropic.for.personal.broken]
at = "…"
reason = "…"
```

The store keys its records by secret key: `[secret."anthropic@personal"]`.
`credentials.toml` records a profile secret's presence so resolution
reads only the home, as it does today; `home::store_login` writes both
under the home's lock, as it does the entry and the record now. A `for`
key is checked as a profile name; a record keyed `N@P` without its
`for.P` table (or the reverse) is listed by `access ls` as such, never
resolved.

## CLI

- `devsandbox login N@P`: a login for P, by the rules above.
- `devsandbox login N --shared`: writes N's shared secret, a
  property of the secret named at login as `--broad` is. It reaches the
  profiles N's `profiles` grants; a new credential gets `profiles`
  unset, so every profile. Profiles holding their own `@P` keep it, and
  the login says which. Refused with `N@P`.
- `devsandbox login N`, with neither: the profile is asked. The known
  profiles are the `[profiles.*]` of the config `run` would find from
  here (`-C` included), the profiles of the instances in `state.toml`,
  the ones picked for a sandbox before, and N's own `profiles` and
  `for` keys.
  - None known: the shared secret, as with `--shared` (a host
    without profiles has nothing to pick).
  - One, P: N's `N@P` when it has one (replaced), else N's shared
    secret as today (replaced, or a new credential with `profiles`
    unset), with no note. A login for P would add `N@P` next to a
    shared secret with `profiles` unset, so every single-profile user's
    `devsandbox login gh` (scripted ones included) would stop replacing
    `gh` and leave it stale.
  - Several: on a terminal, a pick (`docs/architecture/cli-prompts.md`)
    of each profile, then "shared". Esc or Ctrl-C ends the login
    with nothing changed, and `--yes` doesn't pick. Off a terminal it is
    refused, naming `devsandbox login N@<p>` for each profile and
    `--shared`, as `run` and `rebuild` refuse an ambiguous
    instance (bridged for now: *Migration* 2).
  `login --profile` goes once the bridges end (*Migration* 1).
- `devsandbox access ls [N]`: each credential lists its secrets (the
  shared one with its reach, then each `@P`), each with its own state
  and the instances using it (`access::uses` resolves per instance).
- `devsandbox access revoke N@P` drops the secret only P uses, as a
  login for P writes it: `N@P` (its record, then its `for.P` table)
  when N holds one, else N's shared secret when no other known profile
  uses it (as `--shared` would), else refused naming N's
  secrets. `revoke N --shared` drops the shared secret
  and keeps the profile secrets. `revoke N` names the whole credential,
  as today. When N holds more than one secret, the terminal's
  confirmation becomes a pick: Cancel (preselected), the whole
  credential (every secret, its approvals and rules), or one secret.
  Off a terminal, `--yes` revokes the whole credential, as today; without
  it the refusal names each secret's spelling. `--version` takes the
  bare name only.
- Every hint naming a login names the secret: `devsandbox login
  anthropic@personal`.

## Login requests

One pending per target secret, not per credential: two profiles may log
in at once once the credential exists (with none yet, both target the
same new credential and the second waits as pending). The request (`asks::LoginAsk`, the popup, `access pending`,
the dashboard's rendering) names the profile whose
secret it writes and whether it adds one (`adds profile personal's
secret to credential anthropic; profile work keeps its own`).
`access approve <request> --name` still names a new credential only; it
is refused on an added profile secret, as on a replace. Wire:
`AccessLogin` gains `profile` (`null`: the shared secret), mirrored in
`npm/devsandboxes/index.d.ts`.

## What changes

- `credentials::home`: `Entry::for_` (serde `for`), `resolve` returning
  the secret key with the entry, a `login_target` shared by the broker
  and `login`, `store_login`, `mark_broken`, `clear_broken`,
  `set_expires_at` by secret key; `credentials` gets the key type.
- `credentials::store`: removing a credential removes its `@` records;
  `credentials::tokens::replaced` reads the secret's own state.
- `broker::policy` (calls and `exchange`), `broker::serve` (the login's
  store, expiry and broken marks), `broker::exchange` (popup wording),
  `broker::asks`, `credentials::oauth::refresh` (keys only).
- `commands::login`, `commands::access`, `src/main.rs`.
- `commands::run::claims` (`held_in` and the checks, pending versions
  still recorded on the credential), `git_guard`, `serve::fleet::cred_state`
  and `serve::fleet::wiring` (a placed instance resolves on its placer
  with the placement's profile: same rules, no protocol change).
- `serve` wire (`AccessLogin`), the TUI's login request view (`web/`
  shows no access requests).
- Docs: `docs/reference/credentials-cli.md` (`login`, `access`, both
  files), `docs/architecture/credentials/broker.md` (Policy steps 2 and
  5, Brokered login, Device login), `docs/architecture/instances/profiles.md`,
  a *Secrets per profile* entry in `docs/architecture/credentials/decisions.md`
  (and *Login requests* updated), `skills/devsandbox-cli/SKILL.md`,
  `skills/config-toml-spec/SKILL.md` (`access.credential`), the site's
  `architecture/secrets.mdx`, `docs/profiles.mdx` and `lib/agent-prompts.ts`.

Not new, worth a line in `docs/status.md` if not there yet: phantom files
are rendered from the resolved secret at `run` and `rebuild`, so after
`devsandbox profile` switches an instance to a profile with its own
secret, a phantom file shows the old account's id claims until a
rebuild, while its calls use the new secret at once. A profile renamed
or dropped from the config leaves its `@P` secrets unused until revoked.

## Migration

The small user base must not break on upgrade. Each item below is
short-lived: `docs/status.md` lists it under in progress with the
release that drops it, and the code lives in named places
(`commands::login::legacy_profile` for item 1,
`commands::login::unpicked_shared` for item 2,
`commands::access::ls_json_legacy` for item 3,
`commands::run::claims::profile_secrets_upgrade_note` and
`State::profile_secrets_upgrade_noted` for item 4) so the removal is a
deletion.

Compatible by design, nothing to migrate:

- An existing `credentials.toml` and store mean the same: every entry
  is a shared secret under its bare name, reaching its `profiles`. No
  `for` table, no `@` key until a login needs one.
- A hand-made pair per profile (`[anthropic] profiles = ["work"]`,
  `[claude-personal] profiles = ["personal"]`, the workaround suggested
  before this plan) keeps resolving as it does: each shared secret
  reaches only its profile, so rule 1 of a login replaces it in place.
  Folding such a pair into one credential isn't done: it would rename
  a credential that configs' `access.<kind>.credential` may name.
- `access.log` lines, open asks (`AskKey`) and `CRED` keep the bare
  name for every existing secret; only new profile secrets read `N@P`.

What would break, and the bridge:

1. **`login --profile`** stays while the bridges last, with a
   `warning:` naming the new spelling. On a new credential it keeps its
   meaning: `profiles` set, with the shared secret. For one profile that
   is what `login N@P` does; for several, what `--shared` does
   after editing `profiles`. On an existing credential, where it's
   refused today, one `--profile P` is read as `N@P`.
2. **A bare `login N` off a terminal** with several known profiles
   keeps today's meaning while the bridges last: the shared secret, an
   existing credential's `profiles` untouched, a new one's unset. It
   prints a `warning:` naming `N@P` and `--shared`, and is refused
   once the bridges end. Scripts piping a token in keep working until
   then.
3. **`access ls --json`** only gains fields: each credential's existing
   ones stay, `token`, `broken` and `expires` describing its shared
   secret and `instances` and `answers` covering all its secrets, and
   a `secrets` array is added. The reshaped document waits for the
   removal release.
4. **A sandbox re-login that now adds `N@P`** instead of replacing a
   shared secret reaching several profiles: the login request says
   it plainly ("adds profile `personal`'s secret: `anthropic` keeps its
   token for profile `work`"), and the first `run` after the upgrade
   prints one `note:` per credential whose shared secret serves two or
   more known profiles (the run's config's declared ones counted), or
   one and a profile-less instance, explaining the new rule, recorded
   in `state.toml` so it shows once. `CHANGELOG.md` gets a note (asked
   for here, against the usual pre-1.0 rule).
5. **Downgrades**: an older binary refuses a `credentials.toml` with a
   `for` table (`deny_unknown_fields`). Not bridged (old binaries
   can't learn); `for` is written only when a login needs it, and the
   changelog note says a downgrade after one needs
   `devsandbox access revoke N@P` first.

The bridges last a few releases. The release that removes them is
picked when the time comes and announced in `CHANGELOG.md` one release
ahead. It removes the `--profile` alias, the bare off-terminal login's
old meaning, the legacy JSON fields, the upgrade note and its
`state.toml` marker, and the status line.

## Rollout

One commit each. A bridge ships with the behavior it softens, so no
commit leaves scripts broken.

1. Data model: the key type, `home` (`for`, resolution,
   `store_login`, marks by key), the store, every caller taking the key
   for secrets and the name for entries; tests of the resolution matrix,
   and that an untouched pre-upgrade `credentials.toml` and store
   resolve as before.
2. Broker: the login target (`home::login_target`), policy, serve,
   asks, refresh, the login request wire field, d.ts, the TUI view;
   tests of the login-target matrix, a personal login next to a shared
   work secret, a refresh after it, two profiles' logins pending at
   once, a single-profile re-login replacing in place.
3. `login N@P`, `--shared`, the profile pick, with *Migration* 1
   and 2.
4. `access ls`/`revoke` per secret, with *Migration* 3.
5. The upgrade note (*Migration* 4), `CHANGELOG.md` (4 and 5), the
   remaining docs, skills and site.
6. A few releases later: remove the bridges.

`access.<kind>.credential = "N@P"` is already refused: `config.rs`
checks it with `credentials::check_name`, which takes no `@`. Step 1
only words the refusal for that case.

## Decisions

- **Spelling**: `N@P` on the CLI and in every hint, one spelling
  copied from a log line into a command; `login --profile` survives
  only as a bridge. A bare `N` on `login` and `access revoke` asks on
  a terminal and refuses off one when it's ambiguous.
- **`--shared`** names the shared secret at login, as `--broad`
  names a broad token.
- **Bridges** last a few releases.
- **Precedence**: a profile secret of one credential beats another
  credential's shared grant, rather than both being refused as
  ambiguous.
- **Shared on the credential**: `broad` and `orgs` stay per credential,
  not per secret, so two accounts reaching different Sentry orgs need
  two credentials.
- **`access.<kind>.credential = "N@P"`** is refused: the config names a
  credential, and the profile picks its secret.

## Rejected

- Auto-named credentials (`anthropic-personal` on a collision): the
  names multiply, each approves claim versions on its own, and a config
  can't name "the anthropic one" for every profile.
- Dropping the shared secret and `profiles` for profile secrets only:
  one token reaching several profiles would need a login per profile,
  and every existing `credentials.toml` breaks for no gain.
- Approvals per secret: a claim version is about the claim, not the
  account behind it.
- Letting the login request's answer pick the profile: the instance's
  profile is the only one the person can check; any other would let a
  sandbox plant an account for profiles it isn't in.
