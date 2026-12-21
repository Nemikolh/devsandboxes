# Per-profile credentials: removing the transition bridges

Status: agreed, waiting a few releases.

Per-profile secrets (`<credential>@<profile>`,
[secrets per profile](../../architecture/credentials/decisions.md#secrets-per-profile))
shipped with bridges so the few existing users weren't broken on
upgrade. They stay a few releases; the release that removes them is
picked when the time comes and announced in `CHANGELOG.md` one release
ahead. Each lives in a named place, so the removal is a deletion.

## The bridges

1. **`devsandbox login --profile`** (`commands::login::legacy_profile`):
   warns, naming `N@P`. On a new credential it sets `profiles` with the
   shared secret; on an existing one, one `--profile P` is read as
   `N@P`. Removal: drop the flag from `Command::Login` and
   `login::Args`, and `legacy_profile` with its call.
2. **A bare `devsandbox login N` off a terminal with several known
   profiles** (`commands::login::unpicked_shared`): writes N's shared
   secret with a warning. Removal: refuse instead, naming
   `devsandbox login N@<p>` for each profile and `--shared`.
3. **`access ls --json`'s per-credential fields**
   (`commands::access::ls_json_legacy`, `LsJsonLegacy`): `token`,
   `broken` and `expires` (the shared secret's), `instances` and
   `answers` (all its secrets') beside `secrets`. Removal: drop them,
   `secrets` carrying everything.
4. **The upgrade note** (`commands::run::claims::profile_secrets_upgrade_note`
   and `_at`, called from `commands::run::materialize`, its marker
   `State::profile_secrets_upgrade_noted`): once per credential whose
   shared secret serves several known profiles. Removal: drop the
   functions, the call and the `State` field (`State` takes unknown
   keys, so a `state.toml` still holding it keeps parsing).

## Not bridged

A downgrade after a profile secret exists: an older binary refuses a
`credentials.toml` with a `for` table. The changelog says to run
`devsandbox access revoke N@P` first.

## Removal checklist

- The code above, its tests, and the tests that pin the bridges'
  warnings (`commands::login` tests naming `--profile` or the
  off-terminal warning, `commands::access` legacy JSON assertions,
  `commands::run::claims` note tests).
- `docs/reference/credentials-cli.md` (*`login`*, *`access ls`*),
  `skills/devsandbox-cli/SKILL.md`, the `--profile` help in
  `src/main.rs`, `docs/architecture/instances/profiles.md`
  (*Credentials*), `docs/architecture/credentials/decisions.md`
  (*Secrets per profile* if it mentions them).
- `CHANGELOG.md`: the removal under *Changed*.
- `docs/status.md`: the *Planned* line; then delete this plan.
