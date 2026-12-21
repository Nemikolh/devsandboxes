# Per-profile credentials: one name, one secret per profile

Status: explored, not agreed.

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
profile writes the secret only that profile uses, so it lands on the
right profile by itself and never touches another profile's.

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

1. What P resolves to, when nothing else uses it: `N@P`, or N's shared
   secret when `profiles = ["P"]`. Replaced (the login request says what
   it replaces, as today).
2. Else, when an entry resolved (the shared secret reaches other
   profiles too): a new `N@P` on it. This is the user's case: the work
   `anthropic` keeps its token, `anthropic@personal` is added.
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
  `login --profile` goes: on a new credential it set `profiles`, which
  `login N@P` now does for one profile; several profiles sharing one
  secret are an edit of `profiles`.
- `devsandbox access ls [N]`: each credential lists its secrets (the
  shared one with its reach, then each `@P`), each with its own state
  and the instances using it (`access::uses` resolves per instance).
- `devsandbox access revoke N@P`: drops that secret (record, then its
  `for.P` table). `revoke N` drops the credential with every secret,
  listing them first. `--version` takes the bare name only.
- Every hint naming a login names the secret: `devsandbox login
  anthropic@personal`.

## Login requests

One pending per target secret, not per credential: two profiles may log
in at once. The request (`asks::LoginAsk`, the popup, `access pending`,
the dashboard's and web page's renderings) names the profile whose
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
- `serve` wire (`AccessLogin`), the TUI's and `web/`'s login request
  views.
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

## Rollout

1. Data model: the key type, `home` (`for`, resolution, login target,
   `store_login`, marks by key), the store; unit tests of the resolution
   and login-target matrix.
2. Broker: policy, serve, asks, refresh, the login request wire field,
   d.ts, TUI and web views; tests of a personal login next to a shared
   work secret, a refresh after it, two profiles' logins pending at once.
3. Host side: `login N@P`, `access ls`/`revoke`, `run`, git guard, fleet.
4. Docs, skills, site.

## Decisions to confirm

- **Spelling**: `N@P` on the CLI and in every hint, `login --profile`
  removed (recommended: one spelling, copied from a log line into a
  command). Alternative: keep `login --profile P` and add
  `access revoke --profile`, showing `N@P` only in logs.
- **Precedence**: a profile secret of one credential beats another
  credential's shared grant (recommended), rather than refusing both as
  ambiguous.
- **Shared on the credential**: `broad` and `orgs` per credential
  (recommended for now) rather than per secret; two accounts reaching
  different Sentry orgs then need two credentials.
- **`access.<kind>.credential = "N@P"`**: refused (recommended: the
  config names a credential, the profile picks its secret), rather than
  pinning one profile's secret for every profile of the sandbox.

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
