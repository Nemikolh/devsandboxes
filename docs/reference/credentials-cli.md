# `devsandbox login` and `devsandbox access`

Store a credential's secret on this host, list, approve and revoke the
claim versions it serves, and the two files that keep them. Read when changing these
commands or the home's files; what a claim and its version are is
[claims](../architecture/credentials/claims.md). Unix only (the files take `serve::locked_file`'s
write discipline). Local only: both run on the host whose credentials
they are, never on a machine (`--machine` refuses them); in-process, but
for permission requests, which are the local daemon's (*Permission
requests*).

Code: `src/main.rs` (`Command::Login`, `AccessCommand`),
`src/commands/login.rs` (`login_at`, `secret_profile`,
`legacy_profile`, `unpicked_shared`, `known_profiles`, `kept_note`,
`login_profile`, `check_flags_fit`, `pick`, `pending_one`, `choose`,
`obtain`, `create_url`, `check_request`, `read_check`, `check_token`, `Flows`, `Term`, `Stdio`, `styled`, `EchoOff`, `approve_or_refuse`, `approved`), `src/commands/access.rs` (`approve_at`, `ask_approve`, `show_origin`, `review_pending`, `review_tree`, `pending_review_text`, `claim_decide`, `confirm_revoke`,
`pick_pending`, `approve_route`, `deny_route`, `pending_text`, `decide_with`, `list_at`, `uses`, `render`, `fences`, `render_fences`, `revoke_at`, `pick_any`,
`revoke_answer_at`, `forget_at`), `src/credentials/home.rs` (`Entry`, `Rule`, `Source`, `Version`, `Origin`,
`record_pending_from`, `MAX_WIRED_PENDING`, `TooManyPending`, `update`), `src/credentials/answers.rs` (`Answers`,
`Remembered`, `lookup`, `forget_instance`), `src/credentials/store.rs` (`Store`,
`Record`, `OAuthToken`, `Secret`), `src/credentials/oauth/` (the OAuth
logins: [login](../architecture/credentials/login.md)), `src/credentials/review.rs` (`View`, `View::fold`, `diff`, `Diff`, `Diff::fold`),
`src/credentials/mod.rs` (`check_name`), `src/broker/audit.rs` (`Audit`,
`Line`).

```
devsandbox login <credential>[@<profile>] [--shared] [--feature <ref>] [--kind <kind>]
                 [--profile <p>]... [--yes] [--method paste|device|browser] [--client-id <id>]
                 [--owner <user|org>] [--broad] [--org <slug>]...
devsandbox access approve <credential> [--version <v>] [--yes]
devsandbox access approve <request> [--for once|instance|always]
devsandbox access deny <request>
devsandbox access pending [--json]
devsandbox access ls [<credential>] [--json]
devsandbox access revoke <credential>[@<profile>] [--shared] [--version <v>] [--yes]
devsandbox access revoke <request>
devsandbox access forget <folder> <repo>
```

## Names and kinds

A credential has a name (`sentry-work`, `check_name`:
`[a-z0-9][a-z0-9_-]*`, optionally after `mcp:`, at most 64 bytes) and
serves one claim kind (`sentry`, `claim::check_kind`:
`[a-z][a-z0-9-]*`, optionally after `mcp:`, at most 32 bytes). The
`mcp:` namespace is devsandbox's built-in MCP claims' (`mcp:linear`); a
feature's claim in it is refused, and a name in it must be of an `mcp:`
kind (`check_name_of`; `linear-acme` of kind `mcp:linear` is fine,
`mcp:work` of kind `sentry` isn't). Names and kinds are keys in the
home's files and a config, never a path or an env var: TOML quotes an
`mcp:` key (`toml_key`), `[sandbox.web.access."mcp:linear"]`,
`["mcp:linear"]` in `credentials.toml`, and the broker's hints print it
so. A feature's claim and
a config's `access.<kind>` name the kind; `credentials.toml` and
`access.<kind>.credential` name the credential, so one host can hold one
credential per Sentry org, each granted to its own profiles. A built-in
claim's kind (`anthropic`, `chatgpt`, `mcp:linear`, `mcp:notion`,
`mcp:sentry`, `mcp:cloudflare`, `mcp:intercom`, `mcp:intercom-eu`,
`mcp:paypal`, `mcp:stripe`, `mcp:atlassian`,
[providers](../architecture/credentials/providers.md))
may be the credential's name too: `devsandbox login anthropic` logs in to
that claim, `devsandbox login anthropic-work --kind anthropic` to the
same claim under another name.

## `login`

The claim to approve (`login_at`):

- `--feature <ref>`: the claims in that feature's metadata
  (`features::resolve`; an OCI ref, or a local folder written as a config
  writes one, `./…`, `../…`, `/…`, resolved against the current dir).
  `pick` takes the claim of `--kind`, else the feature's only one, else
  the one whose kind is the credential's name; else it refuses, listing
  the kinds. A feature wiring a built-in claim gives the built-in.
- Without it, `--kind`, else the existing credential's kind, else the
  credential's name, naming a built-in claim (`builtin::by_kind`) gives
  the built-in this devsandbox ships (so a re-login of `claude`, an
  `anthropic` credential, records the shipped version after an upgrade),
  unless the credential exists with another kind.
- Else (`pending_one`): the credential's one pending version.
  Several pending: refused, naming `--feature` and `access approve
  --version`. None pending but one approved: no claim to approve (a
  re-login). No such credential, or one with no version at all: refused,
  naming `--feature`.

The claim, `--kind`, the built-in lookup, the pending version and the
approvals are the credential's, named by `<credential>` without its
`@<profile>`. Which of its secrets the login writes
([decisions](../architecture/credentials/decisions.md#secrets-per-profile)),
decided once the kind is known (`secret_profile`, then
`home::login_target`):

- `<credential>@<profile>`: a login for that profile, the secret only
  it uses (`home::login_target`). Its own `@<profile>` secret is
  replaced, and so is the shared secret when its `profiles` grant the
  profile and no other known profile (below, `known_profiles`) uses
  it: every other one the credential's `profiles` grants holds its own
  `@` secret and, with `profiles` unset, no instance in `state.toml`
  nor placement holding claims is profile-less. Else a new
  `@<profile>` secret is added (its `for.<profile>` table); no such
  credential makes it, with `profiles = ["<profile>"]` and the shared
  secret. The profile is checked as a profile name, not against any
  config: login works anywhere.
- `--shared`: the shared secret, reaching what `profiles` grants
  (a new credential: `profiles` unset, every profile). Refused with
  `@<profile>`.
- Neither: the known profiles decide (`known_profiles` over
  `known_at`: the `[profiles.*]` of the config in the dir `-C` names,
  one that doesn't load counting none, the profiles of the instances in
  `state.toml`, the ones picked for a sandbox before (`state.toml`'s
  `last_profile`), those of this host's placements holding claims
  (`placements.json`, `home::Known::of_host`; unreadable, none), and
  the credential's own `profiles` and `for` keys). None known: the
  shared secret, as `--shared`. One, `<p>`: the credential's
  `<credential>@<p>` when it has one (replaced), else its shared secret
  (replaced, or a new credential with `profiles` unset), with no note.
  Several, on a terminal: ``Log in `<credential>` for``, a pick of each
  profile (sorted, the secret's spelling as hint) then `shared`,
  the first preselected; `--yes` doesn't pick, and Esc or Ctrl-C ends
  the login: `no profile picked: nothing changed`. Several off a
  terminal (`unpicked_shared`): the shared secret (an existing
  credential's `profiles` untouched, a new one's unset), with a
  `warning:` naming `devsandbox login <credential>@<p>` for each and
  `--shared`, and that a future release refuses it.
- `--profile <p>` (repeatable, `legacy_profile`), with a `warning:`
  naming `<credential>@<p>`: on a new credential, its `profiles` with
  the shared secret; on an existing one, a single `--profile <p>` is
  read as `<credential>@<p>`, several are refused (edit `profiles` in
  the file). Refused with `@<profile>`, and with `--shared`,
  naming `profiles` in the file as where the shared secret's profiles
  are set.

A login writing the shared secret of a credential whose profiles hold
their own says so (`kept_note`): ``note: profile personal keeps its own
secret (`anthropic@personal`)``. The profile is decided after the flag
checks that need only the claim (`--broad`, `--org`, and with
`--method` the method, `--client-id` and `--owner`:
`check_flags_fit`) and before the claim is approved: it picks the token
page's text and the browser pages open in.

An existing credential keeps its kind (another kind is refused) and its
grant: `--broad` on one that isn't broad is refused, or a login without
`--broad` on one that is (edit `broad` in the file), and `--org` (edit
`orgs` in the file). A claim version already approved for the
credential is not asked about again. A built-in claim is never asked
about, and no review is shown: it is devsandbox's own, so its version
is recorded approved with the secret (`home::record_builtin`), on or
off a terminal, `--yes` or not.

Before reading the secret, a built-in claim's `note` is shown
(`anthropic`: pasted, only `claude setup-token`'s token lasts, a year,
inference only, and a `claude /login` access token expires within hours;
a login Claude Code runs in a sandbox is brokered and renewed by the
home; a Claude subscription token's terms allow it only in
Claude Code; `chatgpt`: the login is ChatGPT's device code sign-in, the
one `codex login --device-auth` makes, a login Codex runs in a sandbox
is brokered, and either is renewed by the home; not part of the claim's version). A pasted value shaped like
a phantom (`instance::looks_like_phantom`, a JWT by its signature
segment: a built-in's phantom prefix;
exactly a phantom some instance holds in `state.toml`, a minted refresh
or id phantom or phantom client included; or exactly a
minted shape, the `--feature` claim's `phantom.prefix` or `dsbx_<kind>_`
(an `mcp:` kind's `:` written `_`) then 24 base62 characters; a real token sharing a feature's prefix, as
Sentry's `sntrys_` org tokens do, passes) is refused as a sandbox's placeholder,
before the claim's `tokens.accept` check (`anthropic`: `sk-ant-oat`, so
an `sk-ant-api…` key is refused).

`--broad` makes a broad credential: one whose token may be of the
claim's `tokens.broad` prefixes (the github claim's `gho_`, gh's own
OAuth app's), which reach every repo the account can access. The broker
still refuses writes outside an instance's repo fence, GraphQL answers
come back with every private repo outside it `null`, and REST search,
notifications and received events with its items removed. Counts
(`totalCount`, search counts) still count what the fence hides, and a
secret gist is still read by its id. Refused when the claim declares no `tokens.broad`.

`--org <slug>` (repeatable) names an org a new credential reaches, for a
claim with an org fence (its `orgs` field): stored as the entry's
`orgs`. Each is one segment of letters, digits, `_` and `-`, not all
digits (that's an id, and the fence names orgs by slug), deduped
case-insensitively, the first spelling kept (`org_slugs`). Refused when
the claim (the version being approved, else the latest approved) has no
`orgs`. A login of such a claim leaving the credential with no `orgs`
is stored anyway, with a note that its org routes are refused until
`orgs` is set (`no_orgs_note`); `access approve` (and `run`'s question)
shows the same note when the version it approves brings the fence.

The login method is one of the claim's `login` (`choose`, over the
version being approved, else the latest approved): `--method` names one
the claim lists, else the first the claim lists of, on a terminal,
`device`, `browser`, `paste`, and off one `paste`, `device`, `browser`;
`browser` only where a browser opens (a display and an opener,
`open::has_display`, `open::open_argv`), since its redirect lands on
this host's loopback, and a `device` or `browser` login whose claim has
no `clientId` (and, for `browser`, no `registerUrl`) only with
`--client-id` (`needs_client_id`; named by
`--method` without it, refused), while `--client-id` skips the logins
that take none (`takes_no_client_id`: `paste`, `openai-device`), picked
only when no other is usable, or named by `--method`, then refused. A claim's own order isn't kept: its version sorts
the list. A claim's `device` or `browser` login marked `broad` yields a
broad token: only `--broad` uses it, and `--broad` takes no other
method but `paste` (so `gh auth token | devsandbox login gh --broad
--method paste --yes` works); a claim may list a method twice, broad
and not. A login's `scope` (OAuth scopes, space-separated) is sent as
the device code request's or the authorize page's `scope`. A built-in's
`openai-device` login (`chatgpt`'s) is `--method device` too, and takes
no `--client-id` (refused: it logs in as the claim's client). `github-app-manifest` is refused as not yet, and a claim with
no `login` (no `inject` slot) has no secret to log in. All of this is
checked before anything is asked.

On a terminal with no `--method`, when more than one method works here
(`offered`: those rules, less all but a paste with a token page with
`--owner`), the user picks it
(`pick_method`): ``Log in `<secret>` by`` (the secret the login
writes, `<credential>` or `<credential>@<profile>`), a pick of `device` (`d`, "enter
a code on the provider's page"), `browser` (`b`, "sign in in this host's
browser") and `paste` (`p`, `paste <hint>` with the claim's paste
`hint`, else "paste a token"), in the terminal order above, the method
picked otherwise preselected. `--yes` approves, it doesn't pick: the
question is still asked. Esc or Ctrl-C ends the login: `no login method
picked: nothing changed`. Off a terminal, or with one method, nothing
is asked.

`--client-id` logs in to that OAuth app instead of the claim's (an app
the home owns: a GitHub App you made), and is required when the claim
names none and registers none; refused with `paste`. A `browser` login
with `registerUrl` registers its own client at each login
([login](../architecture/credentials/login.md#browser)) unless
`--client-id` is given, which skips the registration. It goes into
the token record, never the claim, so it changes no claim version.

`--owner` names the user or org a paste login's token page prefills as
the token's resource owner (`target_name`); refused unless the chosen
login is a paste with `create`.

A claim version is approved after its review, the version as a tree
(`View::fold`): ``claim `<kind>` (<mode>)`` with its short version, the
upstreams (inline when one, else listed; each marked `(private)`,
`(auth)` or `(private, auth)` as pinned, an auth upstream's `pass`
routes after a `;`: `platform.claude.com (auth; pass GET /v1/oauth/hello)`;
the diff shows a changed mark or `pass` as the upstream's old line
removed and its new one added), `scopes` with each scope's route count, its routes under it,
and `never` (red) with every route no ask or rule opens. `scopes` and
`never` start folded, showing their first two lines and `… N more`. On
a terminal the question is a pick (docs/architecture/cli-prompts.md):
Approve (`a`) or Refuse (`r`), Refuse preselected; Esc or Ctrl-C
refuses too. Tab or ↑ past the first answer moves into the tree, where
→ opens a node and ← closes it. Answered, the tree stays in scrollback
folded to one line per section, then `? <question> › <answer>`. When it
can't draw in place (stderr not a terminal, `TERM=dumb`), the tree
prints unfolded but for each scope's routes (its count shows) and the
answer is read as a number or hotkey (empty: Refuse).
`--yes` approves unasked and off a terminal without it the login is
refused; both print the tree first, the same way.

On stderr, a line starting `warning:` or `note:` has that word styled,
the token page's URL is bold and `approved claim version …` styled as
success (`styled`), as is the final line on stdout, each when its
stream takes colour ([colour output](../architecture/decisions.md#colour-output)).

Then, in order: a new version's review and the question
(`approve_or_refuse`); for a new credential with `--broad`, a warning of
what it reaches and the same kind of question, with no review (a re-login
of a broad one isn't asked: its reach was agreed when it was made); the
method question, so a refused claim is never asked it; the secret
(`obtain`), by:

- `paste`: from stdin (`Stdio::secret`: on a terminal, after the claim's
  paste `hint` as ``? Paste <hint> for `<secret>`:``, else ``? Paste
  the `<secret>` secret:`` (styled as a question), with echo off
  (`EchoOff`, termios `ECHO` cleared, line
  editing kept); else all of stdin, so `login x < file` works), trimmed,
  empty refused. Stored as a static token. When the claim's paste login
  has a `create` page (not with `--broad`: the page makes a narrow token) (`{"url": …, "permissions": bool}`; https, no query
  or fragment) and stdin is a terminal, it first shows that page and opens
  it (`oauth::openable`, through `Flows.open`), prefilled by `create_url`:
  `name` `devsandbox <credential>` (cut to GitHub's 40 characters),
  `description` naming the credential and the profiles the secret
  reaches (a profile secret's one, else the entry's `profiles` but
  those holding their own secret, else a new entry's; none: every
  profile), `target_name`
  from `--owner`, and with `permissions` each permission of the granted
  scopes (the claim's within the entry's `max`; a new credential: all) as
  `<permission>=<level>`, at the highest level any of them asks. No
  `expires_in`: GitHub's default. The text asks to select the
  repositories and, with `--owner`, to check the resource owner (GitHub's
  page can show the org yet create the token under the user).
- `device`: the device flow; it prints the provider's page and code (and
  opens the page where a browser opens) and waits until the code is
  entered and approved, denied, or expired. `chatgpt`'s is OpenAI's
  device login: ``Open https://auth.openai.com/codex/device and enter
  the code <code> (it expires in 15 min); waiting…``, then a record
  renewed in JSON, as Codex's own login
  ([login](../architecture/credentials/login.md#openais-device-login)).
  A wait past 15 minutes ends the login (`the login wasn't approved
  within 15 minutes`), and Ctrl-C ends it too; either way nothing is
  written.
- `browser`: the authorization code with PKCE; it prints and opens the
  provider's authorize page and waits up to 5 minutes for the redirect.

Every page opens in the browser of the profile the secret reaches when
it reaches exactly one (`login_profile` over the same profiles as the
token page's text; through `Flows.for_profile`): that profile's `open`
command in `profiles.toml`
([profiles](../architecture/instances/profiles.md#on-the-opening-host)),
else the system opener. Several or every profile, a profile the file
doesn't map, or an unreadable file (a warning): the system opener
([login](../architecture/credentials/login.md#where-pages-open)).

A claim whose `tokens.accept` lists prefixes takes only a secret one of
them starts (`tokens::check_accepted`), pasted or an OAuth login's
access token, and a broad credential one of `tokens.broad` too; any
other is refused before anything is written, naming the accepted
prefixes and the secret's own (up to its first `_`, when short). A
secret of a `tokens.broad` prefix is refused from a credential that
isn't broad, even when `accept` is empty, naming `--broad`. The github
claim accepts fine-grained PATs (`github_pat_…`) and GitHub App user
tokens (`ghu_…`), and gh's own OAuth token (`gho_…`) from a broad
credential only; a classic PAT (`ghp_…`) is refused.

The claim's `tokens` and `login` fields `login` reads (validated by
`claim::parse`; a change is a new version, shown by `access approve`):

- `tokens.accept`, `tokens.broad`: up to 8 prefixes each (letters,
  digits, `_`, `-`, at most 32), sorted; no prefix of one list starts
  or is started by one of the other.
- `login[]`: `{"method": "paste", "hint"?, "create"?}`,
  `{"method": "device", "clientId"?, "deviceUrl", "tokenUrl", "scope"?,
  "broad"?}`, `{"method": "browser", "clientId"?, "authorizeUrl",
  "tokenUrl", "registerUrl"?, "scope"?, "resource"?, "metadata"?,
  "broad"?}`,
  `{"method": "github-app-manifest"}`, and, a built-in's only, `{"method": "openai-device", "page"}`: it needs
  the claim's `brokered.device`, its `page` (the sign-in page shown) is
  https on one of the claim's `auth` upstreams with no query or fragment,
  and it isn't listed with a narrow `device` login.
  A method once, or twice as a broad and a narrow one; a `broad` login
  needs `tokens.broad`; `scope` is RFC 6749 scope tokens separated by
  single spaces; `resource` (RFC 8707) an https URL with no fragment;
  `registerUrl` (RFC 7591's registration endpoint) an https URL, never
  with `clientId`; `metadata` (the server's RFC 9728 protected resource
  metadata, which the login checks still names the pinned endpoints:
  [login](../architecture/credentials/login.md#browser)) an https URL,
  only with `resource`.

An accepted secret is then checked (`check_token`) when the claim has a
`check` route: that `GET`/`HEAD` on the claim's first upstream (as
the claim lists them: their order is pinned), the secret in the claim's first `inject` slot, as the
broker calls it (`check_request`), over `Flows.http` (the private
address override only for a `private` upstream). The answer
(`read_check`):

- 401: refused, `the token was refused by <host> (401)`, nothing
  written. Only a 401, as the broker's own check reads it: a 403 may be
  a rate limit or an org policy, not a bad token.
- 2xx: the claim's `checkShows` field of the JSON body (a top-level
  string, e.g. GitHub's `login`) is whose the token is; the claim's
  `tokens.expiry` header (`tokens::captured`) is a pasted secret's
  `expires_at` (an OAuth record keeps its own expiry).
- Anything else, or no answer (offline, a 403, a 5xx): a warning, the secret
  stored unchecked.

Then each `--org` is checked with the secret (`check_org`): the claim's
`orgs.resolve` for its slug (`orgs::resolve_path`), sent as the check is
(`credentialed`: first upstream, first slot, `Flows.http`), whether or
not the claim has a `check`. The answer (`read_org`):

- 2xx naming an id in the claim's `orgs.id` field (`orgs::parse_id`):
  reachable.
- 403 or 404: `org <slug> isn't reachable with this token (<status>)`,
  nothing written.
- 401: refused, as the check's 401.
- Anything else (no answer, a 5xx, a 2xx naming no id): a warning, the
  org stored unchecked.

The record goes into the store first (an approved claim with no secret
serves nothing), under the secret's key (`<credential>` or
`<credential>@<profile>`), replacing any earlier one whole; then the
entry (created with the target's `profiles` and `--org`s as `orgs`), an
added secret's `for.<profile>` table, and the approved version into
`credentials.toml` (`home::store_login`). A re-login touches the record
only, but for clearing the secret's `broken` and setting its
`expires_at` to the check's (else unset). It prints ``logged in
`<secret>` (<kind>)`` with `as <whose>` when the check showed it
(escaped, `open::printable`), then `: profile secret added` for an
added one, or ``, for profile `<p>` only`` for a new credential whose
`profiles` is that one profile, then the approved version, or `:
secret replaced`.

## `access approve`

`approve_at`: the credential's pending version (`pick_pending`: `--version`
as a unique prefix, else the only one; none or several refused), shown
(`review_pending`) as its diff against the latest approved version
(`review::diff`, as a tree by `Diff::fold`: upstreams `+` green / `-`
red, routes added and removed per scope, `(new)` and `(dropped)` scopes
folded and edited ones open, `never` routes `+`/`-`, open, and `also
changed:` naming every other pinned field that differs, `mode`, `inject`,
`login`, `checkShows`, `refusal`, `other`, `tokens`, a kept scope's `permissions` and a login's `create`
page or `scope`, `login.<method>.create` and `login.<method>.scope`
(a broad login's method read `<method>.broad`), among them), or its
review as `login` shows it when none is approved. Same question as
`login`; the final line is green on a terminal. A version a placed
sandbox left pending says so first (`show_origin`: "claim version
<short> was asked by `<instance>` on `<member>` (placement <id>)").
Approval moves the version from `pending` to the end of `approved`,
without its origin; older approved versions stay (instances pinned to
them keep working). The secret is untouched. Claim versions are the
credential's, shared by its secrets: a `<credential>@<profile>` is
refused, naming `devsandbox access approve <credential>`.

The Inbox offers each pending version too: the daemon mirrors it as an
ask thread from `devsandbox` (`` `<credential>` has a new claim version
to approve (<kind>) ``) whose message is what this command prints off a
terminal, the origin line then the review tree
(`pending_review_text`), and whose answers are approve and drop
([inbox model](../architecture/inbox/model.md#threads)). The dashboard
sends them through the daemon's `access.claimDecide` (`claim_decide`):
approve is this command's approval past its question, the same
``approved claim version <short> for `<credential>` `` line and no-orgs
note; drop is `access revoke <credential> --version <v>` on a pending
version (``dropped pending claim version <short> of `<credential>` ``),
and an approved one is refused there, its drop staying this CLI's. The
thread closes once the version leaves `pending`, however it left: by
the Inbox, this command or `revoke`.

### At `run`

A built-in claim's version (`credentials::builtin`, [providers](../architecture/credentials/providers.md))
is devsandbox's own: `run` records it approved for its credential on
its own (`home::record_builtin`), never pending, and never asks.

A `run` whose feature brings a claim version its credential hasn't
approved records it pending, then on a TTY shows the same review and
asks "Approve this claim for `<credential>`?" (`ask_approve`, the same
pick): Approve approves it as above and the run goes on (through the
daemon: the run is rolled back and resent, docs/architecture/daemon/verbs.md,
*The CLI side*); Refuse or a cancel refuses the run, naming `devsandbox access approve
<credential>`, then try again. Off a TTY, with `--json` or `-d`, from the
dashboard, and for `rebuild` or a machine's run, it refuses without
asking. A refused `run` is rolled back, so trying again is another `run`
under the same name; a refused `rebuild` keeps its instance as `failed`,
and its refusal names `devsandbox rebuild <instance>` instead.

## Permission requests

A call an `ask` holds raises a request in the daemon
([broker](../architecture/credentials/broker.md#permission-requests));
these three are clients of its `access.*` methods
([API](api.md#access)), connecting as `devsandbox machine` does (the
lazy start included).

`access pending` (`pending_text`) lists the unanswered requests, oldest
first, or `no pending requests`:

```
ID              INSTANCE  CREDENTIAL  SCOPE        REPO  CALL                   AGE  HELD
R-7Q2M9XK4TB0D  web-1     gh          pr.write     o/r   POST /repos/o/r/pulls  now  yes
R-3JX8W1PZ6N2C  api       sentry      issues.read  -     GET /api/0/issues/     2m   no
```

`REPO` is `-` for a scope with no repo fence; a presence request's
`CALL` ends with its target, `DELETE /repos/o/r/git/refs/tags/v1
(presence: refs/tags/v1)`; a login request's `SCOPE` is `login` and its
`CALL` names the account and whether the credential is new or what its
stored secret is, as the home read it, `login as alice@example.com
(Acme) (new)` or `(replaces a pasted token, expires
2027-06-01T00:00:00Z)`; a claim naming no account (an MCP server's)
reads its kind instead, `` `mcp:linear` login (new) ``. What it replaces is one of `a pasted token`,
`a pasted token, expires|expired <at>`, `a login, renewable`, `a login,
renewable until <at>`, `a login, its refresh token expired <at>`, `a
login, expires|expired <at>`, `a login, no expiry` or `unknown (cannot
read the store: <why>)` (`<at>` RFC 3339 UTC); a credential with no
secret stored reads `(fills an empty credential)`. A login on a
profile's secret (its `CREDENTIAL` `<credential>@<profile>`) names
the profile: `(adds profile personal's secret, its other secrets
stay)` when it adds one to an existing credential, whose shared secret
and other profiles' secrets are untouched, `(profile personal's
secret, replaces a login, renewable)` when it replaces that profile's
own; `HELD` says
whether a call waits on it now (`yes (N calls)` for several); `no`: its hold ended, and
only a late answer is left. `--json` prints `{"schema", "data":
{"requests": [request…]}}`, each request as the API's.

`access approve <request>` and `access deny <request>` (`decide_with`):
a request id (`asks::is_request_id`) as the positional makes `approve`
answer that request (`approve_route`): `--for` once (the default),
`instance` or `always`, as `access.decide` takes them; `--version` with a
request is refused, and so is `--for` with a credential; `--name
<credential>` names the credential a login request on a new credential
creates (default: the one it lists), checked as `login` checks names
(the daemon also refuses an existing credential's name, or another open
login request's target), with `--for once` only, refused with a
credential, and refused on a login that adds a profile's secret to an
existing credential ("request R-… adds profile `personal`'s secret to
credential `anthropic`: `--name` is only for a new credential"), as on
one that replaces a secret; `--yes` changes
nothing for a request, which isn't asked about (the user named it). `deny`
takes a request id only (`deny_route`), refusing anything else with a
pointer to `access revoke <credential> --version`. Both first show the
request as listed, then answer it; `--for always` on a presence request
is refused there, unsent ("request R-… is a presence request: answer it
`--for once` or `--for instance`, never always"), and so are `--for
instance|always` on a login request and `--name` on any request but a
login on a new credential:

```
request R-7Q2M9XK4TB0D: `web-1` (sandbox web) asks `gh` pr.write on o/r for POST /repos/o/r/pulls
approved R-7Q2M9XK4TB0D for this instance: `web-1` `gh` pr.write on o/r, until its `rm` (`devsandbox access revoke R-7Q2M9XK4TB0D` drops it)
```

The other answers print "approved R-… once: `web-1` `gh` pr.write on
o/r" (with no call held: "(no call waits on it: the instance's next
matching call within 5 minutes takes it)" appended), "approved R-…
always: a rule on `gh` lets sandbox web's pr.write on o/r through
(`devsandbox access revoke R-…` drops it)", "denied R-…: `web-1` `gh`
pr.write on o/r, kept until `devsandbox access revoke R-…`". A presence
request's scope reads `git.push on o/r for refs/tags/v1`. A login
request shows as "request R-…: `web-1` (sandbox web) logs in credential
`claude` (anthropic, new) as alice@example.com (Acme)" (or "(anthropic,
replaces a pasted token, expires …)"), then its note ("note: …") if the
claim has one; confirmed, "confirmed login R-…: `web-1` creates
credential `claude-work` as alice@example.com (Acme)" (or "replaces
credential `claude`'s token (a pasted token, expires …), as …": the
stored record is overwritten and the old token isn't revoked; "fills
credential `claude`, which held no token, as …" for one with no secret).
A login on a profile's secret shows the credential's own name, "logs
in credential `anthropic` (anthropic, adds profile personal's secret,
its other secrets stay) as …"; confirmed, "confirmed login R-…:
`web-1` adds profile `personal`'s secret to credential `anthropic` as
…", or for a replace "replaces credential `anthropic@personal`'s token
(…), as …".
A claim naming no account (an MCP server's) drops "as <account>" from
the request and reads "from its `<kind>` login" in its place once
answered.
A confirmed login whose credential changed while the request was
pending (a host `login`, a refresh) still prints the confirmed line, but
the daemon stores nothing and refuses the sandbox's login: "the login
wasn't stored, its tokens dropped: credential `claude` changed while the
login request was pending (it held …, now …): nothing stored, log in
again". Denied,
"denied login R-…: `web-1` as alice@example.com (Acme), nothing stored". A
request not listed, or answered between the listing and the answer
(`not-found`): "no pending request `R-…` (answered already, or
expired)".

## `access ls`

`list_at`: every credential in `credentials.toml` (or the one named),
by name, those of an `mcp:` kind after the others (`listing_order`),
never a secret. Each lists its secrets (`credential`,
`secret_row`): the shared one under the bare name, then each
profile's (`<credential>@<profile>`), those with a `for` table and
those the store holds a record for (`listed_profiles`,
`Store::profiles_of`). A credential holding no profile secret shows
its shared secret's lines among its own:

```
sentry-work: sentry, source file
  token     static
  profiles  work
  max       every scope
  approved  3f2a1b4c5d6e (unused), 9c1d0e2f3a4b (latest)
  pending   77ab01cd23ef
  expires   warning: in 9 days (2026-12-01T10:00:00Z): `devsandbox login sentry-work` replaces it
  instances
    web-1  9c1d0e2f3a4b  approved
    api    77ab01cd23ef  not approved
    old    3f2a1b4c5d6e  approved  (may take another credential: cannot read its config: …)
  rules
    releases.write, sandbox web  (R-7Q2M9XK4TB0D)
    issues.read, profile work  (by hand)
  answers
    web-1  other  this instance  R-3JX8W1PZ6N2C  2026-11-23T10:00:00Z
    api    other  deny  R-K5D0V9HQ2M7S  2026-11-23T10:05:00Z
```

One holding profile secrets shows its own lines, then a `secret` block
per secret with that secret's lines:

```
anthropic: anthropic, source file
  profiles  every profile
  max       every scope
  approved  3f2a1b4c5d6e (latest)
  secret    anthropic: reaches every profile but personal
    token     static
    instances
      work-1  3f2a1b4c5d6e  approved
  secret    anthropic@personal
    token     none stored: `devsandbox login anthropic@personal`
    instances
      home-1  3f2a1b4c5d6e  approved
```

The credential's lines:

- `profiles`, `max` (unset: every profile, every scope), then
  `members`, `approvers`, `delegate`, `as` when set, and `broad` for a
  broad credential.
- `orgs`: the credential's orgs when set; `none (org routes refused)`
  when unset and its latest approved claim has an org fence.
- `approved` (in approval order) and `pending` claim versions, by
  `Version::short`. The last approved is `latest`; a version that isn't
  and that no instance here pins, through any of its secrets, is
  `unused` (`access revoke --version` drops it).
- `rules`: the credential's `rules`, each its scope (`on <repo>` when
  set), the fields it sets and the request that wrote it, or `by hand`.

A `secret` block's head: the shared secret's reach (`reach`,
`reach_text`), the profiles its `profiles` grants (unset: every
profile) less those holding their own secret (`every profile but
personal`, `work; personal holds its own`); a record with no `for`
table, which resolution never reaches, says so. Each secret's lines:

- `token`: the store's record kind (`token`): `static`; `oauth` with
  the access token's expiry (`expires` / `expired`, or `no expiry`),
  whether it has a refresh token and until when, and the granted
  `scope`; `none stored` (no record: `devsandbox login`); `unreadable`
  with the store's error, which never holds its content.
- `broken`: why the secret is marked broken, when it is (the entry's
  `broken` for the shared secret, its `for` table's for a profile's).
- `expires`: when the secret stops working, when known
  (`tokens::ends_at`): an OAuth record's refresh token's expiry (its
  access token renews until then; a record without a refresh token has
  none here), else a pasted secret's `expires_at`
  (`Entry::expires_of`). `in N days` and the date, prefixed
  `warning:` with a pointer to `devsandbox login` within 14 days
  (`tokens::WARN_DAYS`) or once past.
- `instances`: those in `state.toml` with a claim that resolves to the
  secret (`uses`): the claim's kind, the instance's config's
  `access.<kind>.credential` (its config root and sandbox loaded now) and
  its profile through `home::resolve`, as the broker does per call. Each
  shows the claim version it pinned at `run` and whether that version is
  approved for this credential. An instance whose config doesn't load, or
  whose claim `home::resolve` refuses (two credentials granted), is shown
  under every credential of its kind, on the secret its profile would
  take there (`secret_of`), with the reason, and counts as pinning its
  version.
- `answers`: the answers `access.json` keeps on the secret: instance
  (its name when answered), scope (`on <repo>`, `for <target>` for a
  presence answer, escaped), `this instance` or `deny`, the request id
  and when.

A pointer to `devsandbox login` names the secret (`login_spelling`):
`<credential>@<profile>` for a profile's, `<credential> --shared`
for a shared secret beside profile secrets, else the bare name.

Without a credential named, the GitHub repo fences follow (`fences`,
[fence](../architecture/credentials/fence.md)): each folder in
`State::folder_remotes`, its recorded `owner/repo`s (or `none`, with why
its remotes couldn't be read), and the instances on it, an instance whose
snapshot (`Instance::github_repos`) still differs from the records marked
`(until its next start)`:

```
GitHub repo fences (each folder's remotes at its first run):
  /home/u/app  org/app, up/app
    instances  app-1, app-2 (until its next start)
```

`--json` prints the same as `{"schema", "data": {"credentials":
[credential…], "fences": [{"folder", "repos", "unread"?, "instances":
[{"instance", "stale"}]}]}}`, each credential
`{"name", "kind", "source", "profiles", "max", "members"?,
"approvers"?, "delegate"?, "as"?, "broad", "orgs", "org_fence", "approved": [{"version", "latest",
"unused"}], "pending": […], "rules": [{"scope", "repo"?, "sandbox"?, "profile"?,
"id"?}], "secrets": [secret…], "token", "broken", "expires"?,
"instances", "answers"}`, each secret `{"key", "profile", "reach"?:
{"profiles", "except"}, "untracked"?, "token": {"type": "static" |
"oauth" | "missing" | "unreadable", …}, "broken", "expires"?: {"at",
"days", "expired", "warn"}, "instances": [{"instance", "version",
"approved", "unknown"?}], "answers": [<an `access.json` entry>]}`
(`profile` `null` and `reach` for the shared secret: `profiles` the
profiles it reaches, `null` for every one, `except` those holding
their own; `untracked`: a record with no `for` table). A
credential's `token`, `broken` and `expires` are its shared secret's,
its `instances` and `answers` those of all its secrets
(`ls_json_legacy`, `LsJsonCredential`). Full version hashes; `oauth` carries `expires_at`,
`refresh_expires_at`, `refreshable`, `scope`; `expires.at` is unix
seconds; `org_fence`: the latest approved claim has an `orgs` field.

The daemon's `access.ls` answers the same credentials, without the
fences and those shared-secret fields
([api](api.md#accessls)); the dashboard's Credentials tab shows them as
a tree, credential → secrets → rules and kept answers
([tabs](../architecture/dashboard/tabs-and-actions.md#tabs)).

## `access revoke`

`revoke_at`, after showing what goes and asking (`confirm_revoke`: Revoke
(`r`), or Drop (`d`) for a version, against Keep (`k`), preselected; a
cancel keeps; `--yes` revokes; off a terminal without `--yes`, refused):

- `<credential>` alone: the credential's records (its shared secret and
  each profile's, `Store::remove_credential`) leave the store, then its
  entry leaves `credentials.toml` (the secrets first: a failure in
  between leaves an entry that serves nothing). Shown first: the
  instances that lose it (`access ls`'s, unknown ones as perhaps). On a
  credential holding more than one secret (`held`: its shared record,
  its `for` tables and its `@` records), each secret is shown with the
  instances taking it (the shared secret too when instances take it
  with no record) and what dropping it alone drops, and the question
  is a pick instead (`pick_revoke`): Cancel (preselected), Whole
  credential (every secret, its approvals and rules), or one secret
  held, by its key, revoked as below without asking again. Off a
  terminal `--yes` revokes the whole credential; without it the
  refusal names each secret's spelling (`devsandbox access revoke <credential>@<profile>`,
  `devsandbox access revoke <credential> --shared`) and `--yes`.
- `<credential>@<profile>`: that secret's record leaves the store, then
  its `for.<profile>` table leaves the entry (`drop_secret`), with
  what was approved for that account (`approvals_of`): the rules on
  the credential with that `profile` and a request `id` (an *always*
  answer's; hand-written ones stay) and the answers `access.json`
  keeps on that secret. The rest of the credential stays. With no such
  secret, it names the secret a login for that profile writes
  (`only_profiles_shared`): the credential's shared secret when the
  store holds it, its `profiles` grant the profile, no profile-less
  instance uses it (`profiles` unset) and no other known profile uses
  it: those of an instance in `state.toml`, picked for a sandbox
  before, of this host's placements holding claims, of the config
  `run` would find from here (`-C` included) and of the credential's
  own `profiles` (`commands::login::known_at`, the same set as at
  login); then it is revoked as `--shared` revokes it, after a
  line saying so (`` `github@work` is `github`'s shared secret: no
  other profile here uses it ``). Else refused, naming the secrets the
  credential holds. Shown first: those approvals and the instances
  that lose it, each with what it falls back to (`taking`: its claim
  resolved again without that secret, so the credential's shared
  secret when it reaches the profile, another credential, or nothing;
  a secret with no record is said to hold none).
- Records leave the store inside the update of `credentials.toml`,
  under its lock, as a login writes them.
- `<credential> --shared`: the shared secret's record leaves the
  store, then the entry's `expires_at` and `broken`; the entry, its
  approvals, rules and profile secrets stay. Refused when the store
  holds no shared record. Its instances keep resolving to the
  credential, with no token, and are shown as such.
- Every OAuth record removed counts: its token stays valid at the
  provider until it expires, since no claim declares a revocation
  endpoint (`oauth_note`: "its OAuth token stays valid …" for one,
  naming each when several).
- With `--version` (`pick_any`: a unique prefix of an approved or pending
  version): that version leaves the entry. For an approved one it names
  the instances pinning it, which get the not-approved refusal on their
  next call, and which version becomes the latest approved (or that none
  is left). Claim versions are the credential's: `--version` with
  `@<profile>` or `--shared` is refused.
- A request id (`R-` and 12 Crockford base32 characters,
  `asks::is_request_id`; never a credential name, which has no
  uppercase letter), `revoke_answer_at`: drops the answer that request
  left, its entry in `access.json`, else its rule in
  `credentials.toml`, without asking (its calls are just asked again):
  "dropped the deny answer of request R-… (`gh` pr.write on o/r for
  instance `web-1`): its calls are asked again", "dropped the rule of
  request R-… on `gh` (pr.write on o/r, sandbox web): its calls are
  asked again". None left: "no rule or kept answer from request R-… on
  this host". `--version` or `--shared` with a request id is refused.
  The dashboard's Credentials tab does the same with `d` on a rule or
  kept answer row, after a confirm, through the daemon's
  `access.revoke` ([api](api.md#accessrevoke)), which takes request ids
  only.

## `access forget`

`forget_at`: drops `<repo>` (`owner/repo` or a GitHub URL of it,
normalized as the fence is: `fence::repo_arg`) from the GitHub fence
recorded for `<folder>` (canonicalized; a folder since moved or deleted
is named as recorded). Narrow only: nothing re-adds it, since the record
is never re-read; `access.github.repos` in the config adds repos. A
folder with no record, or a repo not in its fence (the fence is listed),
is refused. The instances on that folder, named in the output, keep
their snapshot until their next `start` or `rebuild`.

The `access` commands but the request ones work on the files directly,
in-process; no API method reaches them.

## `credentials.toml`

Next to `state.toml` (`home::path`, `daemon_config::CREDENTIALS`), read and
written under `credentials.lock` (`home::update` over
`serve::locked_file::update`; a failed update writes nothing). One table
per credential, unknown keys refused:

```toml
[sentry-work]
kind = "sentry"
source = "file"               # the only source; "keyring" and "op://…" refused as not yet
profiles = ["work"]           # unset: every profile
max = ["releases.write"]      # unset: every scope of the claim (the broker's grant check)
members = []                  # these three: parsed, read by nothing
approvers = []
delegate = []
as = ["user"]                 # the token kinds it offers, "user" | "app"; unset: ["user"]
broad = true                  # takes the claim's `tokens.broad` too (`login --broad`); unset: false
orgs = ["acme"]               # the orgs, by slug, a claim with an `orgs` field may reach; unset: none
expires_at = "2026-12-01T10:00:00Z"   # a pasted secret's expiry, as the upstream reported it

[[sentry-work.approved]]      # approval order: the last is the latest
version = "3f2a…"             # sha256 of `claim`, as `Claim::version`
claim = '{"kind":"sentry","claim":{…}}'   # `Claim::canonical`

[[sentry-work.pending]]       # `home::record_pending_from`
version = "…"
claim = '…'

[sentry-work.pending.origin]  # set only by a placed sandbox's wiring (`home::Origin`)
member = "box"                # the member the sandbox runs on, by this host's name for it
placement = "P-0123456789AB"  # the placement id this host minted
instance = "web-2"            # the instance's name there

[sentry-work.broken]          # `Entry::broken`, set by the broker, cleared by `login`
at = "2026-11-21T10:00:00Z"   # when first marked, RFC 3339 UTC
reason = "its refresh was refused: invalid_grant (…)"

[sentry-work.for.oss]         # `Entry::for_`: profile `oss`'s own secret, `sentry-work@oss` in the store
expires_at = "2027-01-15T08:00:00Z"   # that secret's, as the entry's is the shared one's

[sentry-work.for.oss.broken]  # that secret's mark, as `[sentry-work.broken]` is the shared one's
at = "2026-11-22T10:00:00Z"
reason = "its `check` route `GET /api/0/` answered 401"

[[sentry-work.rules]]         # an asked scope allowed without asking: an *always* answer
scope = "releases.write"
repo = "o/r"                  # these four optional; each set one must equal the call's
sandbox = "web"               # the instance's sandbox
id = "R-7Q2M9XK4TB0D"         # the request it answered, for `access revoke`

[[sentry-work.rules]]         # hand-written: no `id`
scope = "issues.read"
profile = "work"              # the instance's profile
```

`claim` is the canonical pinned claim (no container-side wiring), the copy
the broker enforces. At load (`Entry::check`, `Version::check`) every
version is re-hashed and must match its `version`, and its claim's kind
must be the entry's: a hand edit to a claim can't approve content nobody
was shown. `record_pending_from` takes canonical JSON (re-hashed here) for an
existing credential, and skips a version already approved or pending;
`run` calls it for a feature's claim whose credential hasn't approved its
version, and so does a placed sandbox's wiring on the member that placed
it ([fleet](../architecture/daemon/fleet.md#cred)), with the version's
origin: a credential takes at most `home::MAX_WIRED_PENDING` (4) versions
pending with an origin, past which it records none and refuses
(`home::TooManyPending`, naming `access ls <credential>`), then refuses
([images and features](../architecture/instances/images-and-features.md#credential-claims)).
A built-in claim's version goes straight to `approved` instead
(`home::record_builtin`, through `Entry::approve`, a no-op when it is
there already), so the list keeps every built-in version an instance
ran with.
A credential holds a shared secret (the store's record under its bare
name, reaching the profiles `profiles` grants) and a secret per profile
in `for` (`ProfileSecret`), keyed by profile name: `[<name>.for.<profile>]`
is present exactly when the store holds `<name>@<profile>`, and holds
that secret's own `expires_at` and `broken`, which the entry's fields
hold for the shared secret. A profile secret reaches only its profile and
shadows the shared one there. Everything else (`kind`, `approved`,
`pending`, `rules`, `max`, `as`, `broad`, `orgs`) is the credential's,
shared by its secrets. A `for` key must be a profile name.

`home::resolve` picks the secret a claim takes (`home::Resolved`: the
credential's name, its entry and the `credentials::SecretKey`, `<name>`
or `<name>@<profile>`): the credential `access.<kind>.credential` names,
its `for.<profile>` secret if it has one, else its shared one when its
`profiles` grant the instance's profile, else none; else, for
an instance on a profile, the one credential of that kind with a
`for.<profile>` secret, else the one whose `profiles` grant the profile,
with its shared secret. Two at the same level refuse, naming
`access.<kind>.credential`. An instance without a profile only ever
takes shared secrets.

`as` applies to a credential whose claim declares token kinds
(`tokens.as`, the github claim's `["app", "user"]`); for any other it is
ignored, and a config's `access.<kind>.as` is refused at `run`, since it
would change nothing. At `run` (`tokens::pick`) the config's
`access.<kind>.as` picks within the credential's `as`, else `user` when
offered, else `app`: a config only narrows, so a kind the credential
doesn't offer, or the claim doesn't declare, refuses the run. `app`
(installation tokens) is refused as not supported yet.

`broad` is set by the `login --broad` that creates the credential and
only read by `login` (which token it takes, and that the flag matches);
the broker serves whatever the store holds, so turning it off by hand
takes effect at the next login.

`orgs` applies to a credential whose claim has an `orgs` field (an org
fence over one path variable, sentry's `{org}`): the orgs, by slug, its
routes may name, an org matched by its slug (case-insensitively) or its
id. A config's `access.<kind>.orgs` narrows it, never widens it. Unset:
no route holding the variable is reachable. Set by `login --org`, else
by hand, as the rest of the grant (`Entry::orgs`).

`rules` (`Entry::rules`, `Rule::matches`) let an asked scope through
without a permission request: a rule matches a call of its `scope` when
each field it sets equals the call's, `repo` (`owner/name`, the repo a
fenced claim's call names) case-insensitively, `sandbox` the instance's
sandbox name, `profile` its profile. An *always* answer appends one with
the request's scope, repo, sandbox and id, and its profile when the
request was on a profile secret (`<name>@<profile>`: the person approved
that account, not the credential's others)
([broker](../architecture/credentials/broker.md#permission-requests));
an `id` must be a request id, a `profile` a profile name. A deny kept in
`access.json` beats a rule. No rule answers a presence call
([broker](../architecture/credentials/broker.md#presence)).

`expires_at` (RFC 3339, UTC) is written by `login`, from its token
check, and by the broker: on an injected call with a pasted secret,
the response's header the claim's `tokens.expiry` names (GitHub's
`github-authentication-token-expiration`, `2026-12-01 10:00:00 UTC` or
with a numeric offset, `tokens::parse_expiry`) is recorded when it
differs, on the secret the call injected (`home::set_expires_at`).
Within 7 days of a secret's end (`tokens::NOTICE_DAYS`) the broker's
injected calls also raise a desktop notice
(the broker's popups' path, `Service::with_notify`), at most once per secret key per
UTC day (`tokens::Notices`, in the daemon's memory: a restarted daemon
may repeat it that day).

## The file store

`credentials-store.toml` beside `member.key`
(`daemon_config::CREDENTIAL_STORE`), one record per secret key
(`Record`, a `[secret.<name>]` table for a credential's shared
secret, `[secret."<name>@<profile>"]` for a profile's, unknown keys
refused), for `source = "file"`:

```toml
[secret.sentry-work]          # pasted
type = "static"
token = "sntrys_…"

[secret.github]               # an OAuth login (`OAuthToken`)
type = "oauth"
access_token = "ghu_…"
refresh_token = "ghr_…"       # these four optional: as the provider sent them (a `gho_`: none but `scope`)
expires_at = 1795000000       # unix seconds
refresh_expires_at = 1810000000
scope = "…"
resource = "https://…"        # optional: a browser login's `resource`, sent again at refresh
token_url = "https://github.com/login/oauth/access_token"
client_id = "Iv1.…"           # the claim's, `--client-id`'s, or the one registered at the login
client_secret = "…"           # optional: a registered client's secret, when its server issued one
body = "json"                 # optional: the refresh's encoding, a form when absent (a brokered login and an `openai-device` one store their claim's)
```

The broker injects the static token, or the access token, renewed with
the refresh token when due (`oauth::refresh::Renewer`, under the store's
lock: `Store::renew`;
[broker](../architecture/credentials/broker.md#renewal)). `Store::put`
/ `get` / `remove_credential` (a credential's records, its `@` ones
included) read and write it under `credentials-store.lock`, each write
to a temp file created 0600 and renamed
(`serve::locked_file::write_atomic_mode`),
so no secret is ever on disk with wider permissions. A store readable by
group or others is refused (read and write), and a parse error names the
file, never its content. `Secret` has no `Display` and a blank `Debug`.

## `access.json`

Next to `state.toml` (`answers::path`, `daemon_config::ACCESS`), read
and written under `access.lock` (`answers::update` over
`serve::locked_file::update`): the *this instance* and deny answers of
permission requests, one per instance, credential, scope, repo and, for
a presence request, route and target (a later answer replaces it). Written by the daemon's `asks::Registry`, by
`rm` (`answers::forget_instance` drops the instance's) and by `access
revoke <request>`; read by the broker per call.

```json
{
  "version": 1,
  "answers": [
    {
      "id": "R-3JX8W1PZ6N2C",
      "instance_id": "…",
      "instance": "web-1",
      "credential": "github-work",
      "scope": "pr.write",
      "repo": "o/r",
      "answer": "instance",
      "at": "2026-11-23T10:00:00Z"
    }
  ]
}
```

`answer` is `instance` or `deny`; `repo` only for a fenced claim's
scope; `presence` only for a presence request's, `{"route": "DELETE
/repos/o/r/git/refs/tags/v1", "target": "refs/tags/v1"}` (`asks::PresenceAt`);
`instance` is the name when answered, for display; `at` RFC 3339 UTC. Another `version` fails the file, as do unknown keys.

## `asks.json`

Next to `access.json` (`open_asks::path`, `daemon_config::ASKS`),
0600, written under `asks.lock` (`open_asks::update`, a temp file
created 0600 and renamed): the permission requests still open and the
late `once` grants not yet taken, so a daemon's restart or upgrade keeps
them; never a login request, which stays in the daemon's memory. Written by the daemon's `asks::Registry` on every open, join,
answer and grant, each write dropping what expired (a grant is taken
only while it is still in the file); read once, when the daemon starts. After a restart the request keeps its id: `access
pending` lists it, `access approve|deny <request>` answers it, a retry
of the call joins it, and `devsbd access wait <request>` (which a
draining daemon answers `pending`, exit 4) waits on it again.

```json
{
  "version": 1,
  "requests": [
    {
      "id": "R-3JX8W1PZ6N2C",
      "instance": "web-1",
      "sandbox": "web",
      "key": { "instance_id": "…", "credential": "github-work", "scope": "pr.write", "repo": "o/r" },
      "kind": "github",
      "method": "POST",
      "route": "/repos/o/r/pulls",
      "opened": 1795000000,
      "held_until_ms": 1795000120000
    }
  ],
  "grants": [
    { "id": "R-7QK2M9V4T1BD", "key": { "instance_id": "…", "credential": "github-work", "scope": "issues.write" }, "until_ms": 1795000420000 }
  ]
}
```

`key` is the request's `AskKey` (`repo` and `presence` as in
`access.json`); `opened` is unix seconds, `held_until_ms` and
`until_ms` unix milliseconds. A request is dropped `LATE_GRANT` (5 min)
past `held_until_ms`, a grant at `until_ms`. Another `version` or an
unknown key fails the file: the daemon logs it and starts with no open
requests, and its next write replaces the file.

## `replaced.json`

Next to `access.json` (`replaced::path`, `daemon_config::REPLACED`),
written under `replaced.lock` (`replaced::update`, a temp file renamed):
each claim kind the broker replaced a sandbox's own token for, per
instance and incarnation, recorded the first time such a call went
upstream injected. No token, no header, and no entry for a placement's
call injected on the member that placed it. `run`, `rebuild` and
`start` read it to warn, for each kind wired on the instance and still
granted to it:

```text
warning: web-1 still holds its own login from before the host's (mcp:linear): devsandbox uses the host's, but the sandbox's token stays valid until you revoke it (Linear: Settings → Security & access → Authorized applications, then Revoke access); deleting the agent's token file doesn't revoke it
```

`rm` drops the instance's entries, `gc` those of instances gone; a
rebuild keeps them.

```json
{
  "version": 1,
  "replaced": [
    { "instance_id": "…", "incarnation": "…", "kind": "mcp:linear" }
  ]
}
```

Another `version` or an unknown key fails the file: `run`, `rebuild` and
`start` warn that it can't be read (when a granted claim has `bare`
routes), and the next write (the broker's, `rm`'s or `gc`'s) replaces
it, its entries lost, saying so in the daemon's log or as a warning.

Both credential files, their locks, `access.json`, `asks.json`, `replaced.json` and the member CA's
`member-ca.key` and `member-ca.toml` ([member CA](../architecture/credentials/ca.md)), and the web dashboard's `web-devices.json` ([web devices](../architecture/web/devices.md)) are refused as bind and build sources in every container,
like `member.key` (`key_guard`, `daemon_config::credential_files`;
[fleet](../architecture/daemon/fleet.md), *Key at rest*).

## `access.log`

The broker's audit log, next to `state.toml` (`broker::audit::Audit`,
0600): one JSON object per line, one line per request a broker listener
carried, rotated to `access.log.1` (replacing it) once the next line would
take the file past 10 MiB. Never a token or a phantom.

```json
{"time":"2026-11-21T10:00:00Z","instance":"web-1","instance_id":"web-1",
 "incarnation":"…","kind":"sentry","credential":"sentry-work","method":"GET",
 "route":"/api/0/organizations/acme/releases/","scope":"releases.read",
 "verdict":"allow","reason":null,"status":200,"phantom":"own"}
```

| field | holds |
|---|---|
| `time` | RFC 3339, UTC, seconds |
| `instance`, `instance_id` | the bridge's instance (state key, persistent id); on the member that placed an instance, for its relayed logins and calls, `<machine>/<instance>` and the placement id |
| `incarnation` | the instance's, when its record has one |
| `kind`, `credential`, `scope` | as far as policy got (`null` before); `credential` is the secret key, `<name>@<profile>` for a profile secret |
| `method`, `route` | the request's, the path before injection, query dropped; empty for an intercepted connection closed before any request |
| `verdict` | `allow` (injected), `uninjected`, `outside` (sent stripped, outside the repo fence), `refused`, `pending` (held, unanswered, or past the instance's cap of open requests), `denied`, `leak`, `error`, `relayed` (a placed instance's login, or call carrying a `granted` claim's phantom, bare or replaced, answered by the member that placed it) |
| `reason` | a refusal's or failure's one line; a skipped `rewrite` |
| `status` | what the tool got (the upstream's, or the broker's own); `0` when an intercepted connection was closed unanswered (not intercepted, no TLS, a failed handshake), or a refused push's pack couldn't be drained; `101` for a switched WebSocket, written when it opens |
| `phantom` | whose phantom the call carried: `own`, `other-claim`, `foreign`; `bare` for a call to a claim's `bare` route sending none of its slots, decided as carrying its own; `replaced` for one sending its slot with anything but its phantom, decided as a bare one, the slot's value replaced on injection; `null` for none |
| `refreshed` | `true` when the call renewed the credential's token; absent otherwise |
| `request` | the permission request (`R-…`) the call was held on, or the one a refusal names (past the cap, a kept deny); absent otherwise |
| `decided` | how the call's last hold ended: `once`, `instance`, `always`, `deny`, `deny-once` (a scope or presence request denied from its desktop popup, for that request only; a login denied there logs `deny`), `timeout`, `drain` (released by a draining daemon); absent for a call never held |
| `refs` | a push's refs its presence asks named (`refs/tags/v1`), in the order asked; absent otherwise |
| `ms`, `bytes` | a `packages` line's: milliseconds from its request's head to its answer's end, and the bytes sent back to the tool; absent otherwise |

How calls are decided: [broker](../architecture/credentials/broker.md).
