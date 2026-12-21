# OAuth logins

How `devsandbox login` gets a token from a provider when the claim's
`login` lists `device`, `browser` or (a built-in's) `openai-device`, and
what it keeps. Read this before touching a flow or the token record. A paste login (a built-in
claim's, `anthropic`'s, among them) reads the secret only; its checks
are below. The command around them (claim pick, approval, a built-in
claim's login without one, method choice, `--client-id`) and the
store's format: [credentials CLI](../../reference/credentials-cli.md). How the
broker renews what a login stores: [broker](broker.md#renewal).

Code: `src/credentials/oauth/mod.rs` (`Http`, `parse_token_reply`,
`TokenSet`, `OAuthError`, `Ui`, `Clock`, `openable`, `form_encode`,
`pkce_challenge`, `random`), `src/credentials/oauth/device.rs` (`login`,
`parse_authorization`, `Poller`, `poll`), `src/credentials/oauth/browser.rs`
(`login`, `Client`, `register`, `registration`, `parse_registration`,
`authorize_url`, `callback`, `TIMEOUT`),
`src/credentials/oauth/metadata.rs` (`check`, `verify`, `Pinned`,
`issuer`, `lookup_urls`, `check_server`, `echo`, `TIMEOUT`),
`src/credentials/oauth/openai_device.rs` (`login`, `Endpoints`,
`parse_user_code`, `parse_poll`, `poll`, `TIMEOUT`),
`src/credentials/store.rs` (`Record`, `OAuthToken`, `Store::renew`),
`src/commands/login.rs` (`obtain`, `dial`, `create_url`, `check_request`,
`credentialed`, `read_check`, `check_token`, `org_slugs`, `check_org`,
`read_org`, `Flows`, `host_opener`, `login_profile`),
`src/credentials/home.rs` (`store_login`, `Login`, `Expect`,
`Approve`).

## The endpoints

Every call to a provider goes through `Http`, the broker's upstream client
(`broker::upstream::Upstream::from_host`: the host's roots and proxy env)
with the private override off, so each address dialed passes the public
address check: a claim's `deviceUrl` or `tokenUrl` can't reach the home's
LAN or loopback. Requests are posts with `Accept: application/json`
(GitHub answers a form otherwise; both are parsed) and a `User-Agent`,
their bodies forms, but for OpenAI's device login's user-code and poll
calls, which are JSON (its code exchange is a form, as Codex's). Replies
past 64 KiB are refused. `Http::fetch` makes the other calls: the
browser login's metadata `GET`s (below) and the check of a logged-in
token (below), the only one whose address check may let a private
address through, for a claim's `private` upstream.

`parse_token_reply` reads a token endpoint's answer: an `error` field is
an `OAuthError` whatever the status (GitHub answers errors with a 200), a
token only a 2xx with `access_token`, and a `token_type` other than bearer
is refused. `expires_in`, `refresh_token`, `refresh_token_expires_in`
(GitHub's app user tokens: 8 hours, refresh token 6 months) and `scope`
are kept when present. Errors name the status and the provider's error
code and description (control characters escaped), never the body, which
may hold a token.

## Device flow

RFC 8628. `device::login` posts `client_id` (and the login's `scope`,
when the claim gives one) to `deviceUrl`
(`parse_authorization`: `device_code`, `user_code`, `verification_uri`
or Google's `verification_url`, `expires_in`, `interval`), shows the page
and code, and opens the page (`verification_uri_complete` when sent; an
`https` URL without control characters only, `openable`) where a browser
opens. Then
`poll` asks `tokenUrl` with the device code every interval (5 s when the
provider sends none, at least 1 s): `authorization_pending` waits again,
`slow_down` adds 5 s (or takes the provider's `interval` when longer, as
GitHub sends one), `access_denied`, `expired_token` and any other error
end the login, and so does reaching `expires_in` without asking again.
The state between polls is `Poller`, pure; the clock and the sleep are
`Clock`'s, so tests poll without waiting.

## OpenAI's device login

Not RFC 8628, so a login of its own, `openai-device`, built-ins only
(`chatgpt`'s), run exactly as Codex's `codex login --device-auth` (its
`login/src/device_code_auth.rs`). It names only the sign-in `page`; the
endpoints, client id and encodings are the claim's `brokered` ones
(`brokered.device` and `brokered.token`), so the home calls what a
sandbox's brokered login calls. `openai_device::login` posts
`{"client_id"}` as JSON to `brokered.device.usercode`
(`parse_user_code`: `device_auth_id`, `user_code` or its alias
`usercode`, and `interval`, which OpenAI sends as a JSON string and a
number is taken too; 5 s when absent or unreadable, at least 1 s; a 404
is "device code login isn't enabled there"), shows the page and the
code, and opens the page where a browser opens. `poll` posts
`{"device_auth_id", "user_code"}` as JSON to `brokered.device.poll` at
once, then every interval (`parse_poll`): a 403 or 404 is pending, a 2xx
carries the `authorization_code` and the `code_verifier` the provider
made, any other status ends the login (its body unread, as Codex does).
No answer within `TIMEOUT` (15 minutes, the life Codex shows; OpenAI
sends none) ends it. The code is then exchanged at `brokered.token` in
`brokered.body` (a form: `grant_type=authorization_code`, `client_id`,
`code`, `redirect_uri` the `brokered.device.redirectUri`,
`code_verifier`); a refusal names the provider's error code and
description. `Flows.authority` maps each host dialed (`dial`: the host
itself; a local server in tests), so tests run the shipped claim.

## Browser

Authorization code with PKCE `S256` (RFC 7636) and a loopback redirect
(RFC 8252). `browser::login` binds `127.0.0.1:0`, takes its client
(`Client`: `--client-id`'s or the claim's `clientId`, else one it
registers), makes a 32-byte random
`state` and verifier (`random`, base64url), and opens `authorize_url`:
the claim's `authorizeUrl` with `response_type=code`, `client_id`,
`redirect_uri=http://127.0.0.1:<port>/callback`, `state`,
`code_challenge`, `code_challenge_method=S256`, and the login's `scope`
and `resource` (RFC 8707: the https URL of the server the token is
for, no fragment) when the claim gives them. Each request to the
listener (`broker::head::read_head`) goes through `callback`: only a `GET`
of `/callback` whose one `state` is this login's (compared in constant
time) counts; anything else (another path, method or state, a parameter
given twice, no code) gets a 4xx and the wait goes on. A matching `error`
ends the login as denied; a code is exchanged at `tokenUrl` with the
`redirect_uri`, `client_id`, `code_verifier`, the registered client's
`client_secret` when one was issued (`client_secret_post`) and the
`resource` when set; a refusal names the provider's error code and
description with the code, the verifier and the client secret masked.
No callback within `TIMEOUT` (5 minutes) ends it.

A claim whose browser login gives `registerUrl` and no `clientId`
registers a client at each login (RFC 7591, `register`), unless
`--client-id` names one: once the listener is bound and before the
browser opens, it posts JSON to `registerUrl` (`registration`):
`client_name` `devsandbox`, `redirect_uris` the listener's exact
`http://127.0.0.1:<port>/callback`, `grant_types` `authorization_code`
and `refresh_token`, `response_types` `code`,
`token_endpoint_auth_method` `none`, and the login's `scope` when the
claim gives one. `parse_registration` reads the answer: an `error`
field (RFC 7591 §3.2.2) or any status but a 2xx ends the login,
naming the status and the server's error code and description
(control characters escaped), never the body; a 2xx must carry a
`client_id` (non-empty, no whitespace, at most `MAX_CLIENT_ID`, 512
bytes) and may carry a `client_secret`. The login then runs with that
client, and the record keeps both for its refreshes
([decisions](decisions.md#a-client-registered-per-login)).

An MCP server's credential (an `mcp:<server>` claim) comes from either
of two logins, stored alike: `devsandbox login mcp:<server>`, this
browser login on the host; or the agent's own login in a sandbox, on a
claim whose `brokered.register` is set, captured by the broker
([broker](broker.md#brokered-login)): the agent's registration gets a
phantom client, the authorize URL it opens is rewritten to a client
devsandbox registers from the host for the agent's loopback callback,
and its code exchange goes out with that client, its secret, the
host's verifier and the claim's `resource`. Once confirmed on the
home, that login is stored with devsandbox's client, secret and
`resource` as this one is, so the home renews it the same way; the
agent gets phantoms.

A claim whose browser login gives `metadata` (the https URL of its
server's protected resource metadata, RFC 9728, path-scoped as
Sentry, GitHub and Atlassian publish it; only with `resource`) has
the login check, first, that the server still names the pinned
endpoints (`metadata::check`). It reads, with `Accept:
application/json`, no redirect followed and each call bounded by
`metadata::TIMEOUT` (10 s to connect and per read, `Http::within`):
the `metadata` document, whose `resource` must be the claim's, its
first `authorization_servers` entry the issuer; then the issuer's
metadata (`lookup_urls`, which refuses an issuer that isn't https,
scheme in any case, or has a query, a fragment, whitespace or no
host, before any call: RFC 8414's
`https://<host>/.well-known/oauth-authorization-server` with the
issuer's path appended, a trailing `/` dropped, and on a 404 only,
OpenID discovery's `<issuer>/.well-known/openid-configuration`).
`check_server` reads it: `issuer` exactly the issuer,
`authorization_endpoint` the claim's `authorizeUrl`, `token_endpoint`
its `tokenUrl`, `registration_endpoint` its `registerUrl` when the
login registers, and `code_challenge_methods_supported` holding
`S256`.

- A pinned value the server names otherwise (`registration_endpoint`
  or RFC 8414's `code_challenge_methods_supported` absent included, or
  a list without `S256`) ends the login before any registration or
  browser, nothing stored, naming the field, the server's value and
  the pinned one, and saying the claim is out of date: upgrade
  devsandbox.
- A malformed document (a required field absent or of the wrong type,
  an `issuer` other than the one `authorization_servers` names, an
  issuer `lookup_urls` refuses) ends it too, saying the server's
  metadata is malformed.
- An OpenID configuration without `code_challenge_methods_supported`
  (OIDC Discovery doesn't make its absence mean no PKCE) is a warning.
- A document that can't be read (a failed or timed-out call, a status
  but a 2xx, the 404 fallback aside, a body that isn't a JSON object)
  is a warning.

After a warning the login goes on with the pinned endpoints
([decisions](decisions.md#endpoints-pinned-checked-against-the-server)).
Server strings in these messages are escaped (`printable`) and cut to
`MAX_ECHO` (200) characters (`echo`).

## A paste login's token page

Not OAuth, but the same opener: a paste login whose claim names a
`create` page shows it and opens it through `Flows.open` (when
`openable`) before reading the secret on a terminal. `create_url` builds
it, pure, with `form_encode`: the token's name, description, owner and,
with `permissions`, the granted scopes' permissions at their highest
level ([credentials CLI](../../reference/credentials-cli.md#login)).

Before the secret is read, a built-in claim's `note` (`Pinned::note`,
what its provider's tokens last and allow; read from the shipped claim,
never part of its version) is shown. The pasted value is then refused if
it looks like a phantom (`instance::looks_like_phantom`, a JWT judged by
its signature segment, `jwt::marker`): it starts with
a built-in's phantom prefix (`sk-ant-oat01-dsbx_`, which no real token
has), it equals a phantom any instance holds in `state.toml` (any kind,
minted ones included),
or it is exactly a minted phantom's shape, the `--feature` claim's
`phantom.prefix` or the default `dsbx_<kind>_` (`instance::phantom_head`,
an `mcp:` kind's `:` written `_`, as a token holds no `:`) followed by 24 base62
characters and nothing else. A feature's prefix alone never refuses a
value: it mimics the real token's prefix on purpose (sentry-cli's
`sntrys_` is Sentry's org token's), so a
sandbox's placeholder pasted back is never stored as a secret, and must
have one of the claim's `tokens.accept` prefixes
(`tokens::check_accepted`). The `anthropic` claim has no `check` route,
so its token is stored unchecked.

## Where pages open

Every page a login opens (the device page, the authorize page, a paste
login's token page) goes through `Flows.open`, which `login_at` sets
through `Flows.for_profile` once it knows the secret it writes
(`host_opener` on the host), on the mapping container URLs use
([profiles](../instances/profiles.md#on-the-opening-host)):
`open::open_argv` with the secret's profile, so the page lands in the
browser where that profile's account is signed in. The profile
(`login_profile`, pure) is the one the secret reaches when it reaches
exactly one: a profile secret's own, else the existing entry's
`profiles` but those holding their own secret (they don't use the
shared one), else a new entry's; several, or every profile, is none.
`profiles.toml` (`open::load_profiles`) is read only for a profile,
once per login; unreadable or invalid, `login` warns and uses the
system opener, as for a profile the file doesn't map.
`Flows.browser` (whether a browser login is possible here) is whether
that argv exists where a display is (`open::has_display`): a mapped
profile counts as a browser.

## The token check

Whatever the method, an accepted secret is sent once to the claim's
`check` route before anything is stored (`check_token`): the request the
broker makes on a 401 (`check_401`), built by `check_request` (the first
upstream the claim declares, an order its version pins; the first
`inject` slot), sent with `Http::fetch` to the authority
`Flows.authority` maps the host to (the host itself; a local server in
tests). `read_check` reads the answer, pure: only a 401 refuses the
login, as only a 401 marks a credential broken in the broker (a 403 may
be a rate limit or an org policy); a 2xx gives whose the token is (the claim's `checkShows` field)
and a pasted token's expiry (`tokens::captured`); anything else, or a
failed call, is a warning and the secret is stored unchecked, so a home
that is offline can still log in.

## The org check

A new credential's `--org`s (`org_slugs`: one segment, not all digits,
deduped case-insensitively) are for a claim with an org fence
([broker](broker.md#the-org-fence)); a claim without `orgs`, or an
existing credential (its `orgs` are edited in `credentials.toml`),
refuses them. After the token check, each is sent to the claim's
`orgs.resolve` route (`check_org`): the path from `orgs::resolve_path`,
the request from `credentialed` (the check's own builder: first
upstream, first `inject` slot), over `Flows.http` to `Flows.authority`,
so it reaches what the broker's fence later asks for the same slug.
`read_org` reads the answer, pure: a 2xx with an id in `orgs.id`
(`orgs::parse_id`) is reachable; a 403 or 404 refuses the login (the
account isn't in the org, or the token doesn't reach it), nothing
written; a 401 refuses it as the token check does; anything else, or a
failed call, is a warning and the org is stored unchecked. The slugs go
into the new entry's `orgs`. A login of a fenced claim that leaves the
credential with no `orgs` is stored with a note (`no_orgs_note`): the
broker refuses its org routes until `orgs` is set.

## The record

Every flow ends in an `OAuthToken` (`TokenSet::into_record`): the
tokens, `expires_at` and `refresh_expires_at` made absolute in unix
seconds (`expires_at` the earlier of `expires_in` and, for a JWT access
token, its `exp`), the scope granted, an `id_token`'s header and claims when it
is a JWT (`id_claims`, below), and what a refresh needs: `token_url` and the
`client_id` used (`--client-id`'s, else the claim's, else the one a
browser login registered; a claim may name none, leaving the app to
the home, and then `login` requires `--client-id` unless it registers
one), a registered client's `client_secret` when its server issued
one, the browser login's `resource`, both sent again at each
refresh, and the `body` encoding its refresh is posted in (`form`,
the default and not written, for the device and browser logins'
records; an `openai-device` login's is a brokered one's: `brokered.token`,
`clientId` and refresh encoding, `json` for `chatgpt`, so the home
renews it as Codex refreshes). `login` stores it as
`Record::OAuth`, replacing the credential's record whole, and clears the
entry's `broken` mark and `expires_at` (the record carries its own).

Every login, `login`'s and a sandbox's brokered one
([broker](broker.md#brokered-login)), is stored by `home::store_login`:
the version to record checked first (a built-in's must be the shipped
one), then under `credentials.toml`'s lock the entry (`Expect`: a new
credential, as the login found it, must still be absent, a replaced
one still there, else nothing is stored and the login is to be run
again; an existing entry of another kind refuses), then the record is
put in the store, then the entry made
(`login`'s target `profiles`, `--broad` and `--org`; a brokered one's
instance profile) or kept, `broken` cleared, `expires_at` set (a pasted
token's checked expiry, else none), and the claim version recorded
(`Approve`: a feature's approved, a built-in's through
`home::record_builtin`). A refused entry leaves the store as it was. A
brokered login's record is the provider's token set with the claim's
`brokered.token`, `clientId` and refresh encoding as its `body` (the
encoding the home renews it in: `brokered.refreshBody`, else `body`;
`json` for `anthropic` and for `chatgpt`, whose code exchange is a
form), the real refresh token included, and an `id_token` that
is a JWT kept only as its header and claims in JSON text (`id_claims`,
`oauth::id_claims`, TOML-safe whatever the claims hold; a renewal
whose answer carries a JWT `id_token` replaces them, one without keeps
them; the token itself is never stored); the
sandbox's tool gets the instance's phantom and a refresh phantom, whose
refresh grants the broker answers ([broker](broker.md#refresh)). The
broker renews the token with the refresh token ahead of expiry, after a
401 and at such a refresh, storing a rotated refresh token with it
([broker](broker.md#renewal), `oauth::refresh`).

A token with neither `expires_in` nor a refresh token (gh's own OAuth
app's `gho_`, from a claim's `broad` login) is stored with neither: it
is never due (`refresh::due`), and after a 401 there is nothing to renew
(`Renewer::after_401` answers `None`), so the call gets the 401 and the
user logs in again.
