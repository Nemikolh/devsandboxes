# The credential broker

What `devsandbox serve` does with a connection a sandbox opens to one of
its broker listeners, or a `CONNECT` to a host it intercepts: decide, swap
the phantom for the real credential, call the upstream, and send the
answer back with the credential masked.
Read this before touching the broker, its policy, or what a tool sees when
a call is refused. The claims it decides against are
[claims](claims.md); why the bridge is the caller and TLS ends here:
[decisions](decisions.md#the-bridge-is-the-identity). Each host is the
home of its own credentials: its broker serves the instances on it. An
instance placed by another member has its claims wired and checked by
that member over `CRED`, each `granted` or `none`
([images and features](../instances/images-and-features.md#credential-claims)),
and its logins, and its calls needing that member's credential, go to
that member, whose broker serves them
([Placed instances](#placed-instances)); its worker's broker never
injects into its claims.
The provider claims devsandbox ships
(`anthropic`) are in [providers](providers.md). What isn't built yet:
[status](../../status.md#credentials).

Code: `src/broker/serve.rs` (`Service`, `Respond`, `Files`, `pump`),
`src/broker/policy.rs` (`decide`, `admit_intercept`, `admit_connect`,
`Intercepted`, `intercept_claim`,
`Sources`, `Outcome`, `Action`, `Injection`, `Phantom`, `inject`,
`strip`, `fence_of`, `fence_for`, `graphql_scopes`, `check_org`,
`OrgList`, `secrets`, `refresh_holder`), `src/broker/presence.rs` (`reads_body`, `http`,
`mutation`, `reads_push`, `push`, `Named`), `src/broker/receive_pack.rs` (`parse`, `Push`,
`Command::op`, `report`, `response`), `src/broker/github.rs`
(`Fence`, `Live`, `Lookup::release_tag`, `Lookup::ref_name`, `Lookup::pull_head`, `Lookup::parent`), `src/broker/orgs.rs` (`place`, `allowed`, `Lookup`,
`Live`, `Cache`, `Https`), `src/broker/graphql.rs` (`decode`, `parse`,
`Operation`, `inputs`), `src/broker/intercept.rs`
(`server_config`, `fold`, `ALPN`), `src/broker/websocket.rs` (`pump`,
`Tls`, `Plain`, `Side`, `End`), `src/credentials/ca.rs` (`MemberCa`),
`src/broker/logins.rs` (`Logins`, `Flow`, `rewrite`, `Rewrite`,
`FLOW_TTL`, `MAX_FLOWS_PER_INSTANCE`, `DeviceFlow`, `Issued`, `Missing`,
`DEVICE_TTL`, `CODEX_POLL_LIMIT`), `src/broker/device.rs` (`check_code`,
`check_poll`, `poll_body`, `code_answer`, `poll_answer`, `passed`,
`unknown_handle`, `unknown_code`, `full`), `src/credentials/instance.rs`
(`brokered`),
`src/broker/exchange.rs` (`check`, `Checked`, `Grant`, `typed`, `account`,
`answer`, `refreshed`, `refresh_refused`, `provider_error`, `invalid_grant`,
`no_flow`, `MAX_BODY`),
`src/broker/route.rs` (`check_path`, `matches`, `Match`, `scope_of`,
`Matched`, `upgrades`, `var_value`, `git_service`, `is_write`), `src/broker/rewrite.rs`
(`loopback_url`, `location`, `json_fields`, `org_list`, `MAX_REWRITE`),
`src/broker/refusal.rs` (`Refusal`), `src/broker/audit.rs` (`Audit`,
`Line`), `src/broker/head.rs`, `src/broker/body.rs`, `src/broker/guard.rs`,
`src/broker/redact.rs`, `src/broker/upstream/` (`Upstream`, `Upgraded`),
`src/broker/placed.rs` (`head`, `send_body`, `Cut`, `Relay`,
`Unrelayed`, `Placement`, `status_of`), `src/serve/fleet/cred_call.rs`
(`Placed`, `record`, `claim_upstream`, `relay`, `open_on_placer`),
`src/serve/daemon.rs` (`run`, where the broker is built),
`src/credentials/claim.rs` (`from_canonical`, `Pinned::fenced`),
`src/credentials/fence.rs` (`normalize`, `repo_arg`),
`src/credentials/oauth/refresh.rs` (`Renewer`, `refresh`, `due`,
`MARGIN`, `RECENT`), `src/credentials/oauth/mod.rs` (`Http::post_encoded`,
`parse_token_reply`), `src/credentials/home.rs` (`Broken`,
`mark_broken`, `store_login`).

## Where connections come from

Each claimed instance's helper listens on `127.0.0.1:<port>` per upstream
of its claims ([in-container](../helper/in-container.md#broker-listeners))
and carries each connection to the host as an `HTTP_PROXY` stream on its
bridge, with a `ProxyHeader` naming the upstream and the listener port.
The daemon builds one `broker::serve::Service` at start
(`serve::daemon::run`, `Service::from_host`: the user's `state.toml`, the
host's native TLS roots and proxy env, built once; `with_peers` and
`with_relay` given the data dir and socket dir), keeps it for `CRED`'s
`call` and `open` ([Placed instances](#placed-instances)) and hands it
through `serve::host::poll` to `Bridges::spawn_worker`,
so every daemon bridge advertises `caps::HTTP_PROXY` and passes each
stream to `Broker::serve` with its `Caller`, the instance key and
`instance_id` of the bridge that carried it
([bridges](../helper/bridges.md#broker-connections-http_proxy)). The
bridge is the identity: nothing the container sends changes it. A host
with no usable TLS roots still serves the broker; its calls answer `502`
naming why.

An intercepted host comes the same way from the helper's proxy port: a
`CONNECT host:443` to a host its broker file binds is answered `200` by
the helper, and the stream carries `ProxyHeader::Intercept` (the host,
the port) then the tool's raw TLS ([Intercept mode](#intercept-mode)).
The LFS listener's streams carry `ProxyHeader::Lfs` (its port) and are
LFS transfers, not calls: `Service::lfs_request` serves them
([git](git.md#lfs)).

## Per connection

`Service::serve` reads requests until either side closes. Per request
(`Service::request`):

1. `head::read_head`: strict framing; a malformed head gets a refusal
   with `HttpError::status` (400, 431, 505, 417) and the connection
   closes. In intercept mode `head::read_upgradable_head`, which also
   takes a WebSocket handshake ([WebSockets](#websockets)).
2. `guard::refuse_browser` (any `Origin` or `Sec-Fetch-Site`) and
   `guard::check_host` (`Host` must be `127.0.0.1:<listener>`, or in
   intercept mode the `CONNECT` target, port 443 by default): `403`.
3. `state.toml` is read (`State::load_at`); a placed instance's request
   to a claim's auth upstream but a `pass` probe goes to the member that
   placed it from here ([Placed instances](#placed-instances)), and no
   body of a placed instance's claim is read for policy; an LFS batch's body is read
   whole (`batch_body`, at most `route::MAX_LFS_BATCH`, after the `100
   Continue` it asked for; [git](git.md#lfs)), and so is a GraphQL
   request's to a claim with GraphQL routes (`graphql_body`,
   [GraphQL](#graphql)), a presence route's that names its target in
   its body (`presence_body`, [Presence](#presence)) and a fenced
   claim's pull request or fork creation (`policy::reads_placed_body`,
   read the same way: [The repo fence](#the-repo-fence)); a push's
   receive-pack request is read through its command list only, its pack
   left unread (`push_body`, [Presence](#presence)); then
   `policy::decide`.
4. A refusal is answered; an uninjected, injected or outside call is
   forwarded (below), a relayed one sent to the member that placed the
   instance; one `access.log` line either way.

Keep-alive holds both ways per request: the connection stays open when
the request asked for it and its body was read to its end. A refusal
leaves an unread body behind, so it closes the connection unless the
request had none, or it was a push refused in `report-status`, its pack
drained ([Presence](#presence)), or a `POST` to a registered client's
`brokered.token`, whose body is read whole before policy
(`serve::token_body`, [Policy](#policy) step 2), so its policy
refusal, a revocation's included, keeps the connection as the request
asked. `Expect: 100-continue` is answered only
once policy let the call through, or before a body read for policy
(that token route's included: its `100 Continue` is sent and its body
read whatever policy then decides); any other refused one gets the
refusal instead, and the body is never read. A WebSocket handshake's connection is never kept: it is
switched or closed.

A drain (`Broker::drain`, the daemon's lame duck:
[daemon role](../daemon/role.md#drain)) ends keep-alive. A connection
waiting for its next request (`Service::next_request`, which registers
the socket while it waits) has its read side shut and closes; a request
in flight is answered with `Connection: close` (its head marked by
`Service::read_head`, its upstream answer's `Respond::keep` dropped)
unless the answer is already out, and is its connection's last. A
stream's body (SSE, a long upload or download) runs to its end, and so
does a switched WebSocket ([WebSockets](#websockets)). Package
cache connections ([Cache hosts](#cache-hosts)) drain the same way
through their `packages::Turns` (`Lull`): asked before each request after
the first, and whether the one in flight closes.

Nothing is cached but the ids the fences resolve ([fence](fence.md#ids),
[The org fence](#the-org-fence)): `state.toml` per request, and for a call carrying the
phantom `credentials.toml`, the file store and the instance's config
(`Config::load` of `Instance::config_dir`, `resolve_sandbox`), so an edit
to a grant, a secret or `access.<kind>` applies to the next call, no
rebuild. A placed instance's `access` table is the one its placer last
sent over `CRED`'s `state` (`Instance::placer_access`,
[fleet](../daemon/fleet.md#cred)), read in place of its copy's
(`Files::access`, `serve::placer_access`); its copy's until one arrives.

## Policy

`policy::decide` is pure over the instance records, the head and a
`Sources` (the home and the instance's config `access`, read on demand,
only for a call carrying the phantom, a bare or a replaced one, step 4). First refusal answers:

1. **Instance known**: a `state.toml` record under the caller's key with
   the caller's `instance_id`, carrying claims.
2. **Listener or intercepted host**: base URL: `instance::by_port` finds
   the claim listening on the header's port, its upstream must be the one
   the header names, and the claim must be base-URL mode. Intercept:
   `intercept_claim` finds the instance's intercept-mode claim with the
   `CONNECT` host among its upstreams, port 443 only; listeners play no
   part. That claim is "the claim" below, so a phantom of another claim
   (a base-URL claim's included) sent to it is a `leak` at step 4.
   **Auth host**: every request to an upstream the claim marks `auth`
   (`Upstream::auth`, intercept claims only; `policy::is_auth_host`) is
   refused here, phantom or not, before the strict path and the
   phantom's slot are checked: a `400` in OAuth's shape (`oauth`,
   [Refusals](#refusals)) naming `devsandbox login <kind>`, or the
   claim's `browserRefused.hint` when it pins one
   (`policy::auth_host_refusal`, [providers](providers.md#chatgpt)). Another
   claim's or instance's phantom in a slot is still a `leak` (marked in
   the log, the same `400`). One exception is a route the upstream's
   `pass` names (`Upstream::pass`: a `GET` or `HEAD` of a literal path,
   matched by method and path): sent with no query (not even a bare
   `?`) and no body (no `Transfer-Encoding`, no `Content-Length` but
   `0`, read from the head), with a strict path and none of the claim's
   slots holding its own phantom, it goes upstream **uninjected**, as it
   came; with the phantom it is a `leak`, never injected; with a query or
   a body it is refused like any other request there. The serve loop
   reads no body for an auth host before policy, and every refusal it
   answers there itself (a malformed head, the browser and `Host`
   guards) takes OAuth's shape too, whatever the claim's `refusal`. The
   other is a brokered claim's login endpoints: a `POST` with no query
   whose host and path are the claim's `brokered.token`, or its
   `brokered.device` `usercode` or `poll` (`Brokered::endpoint`), is
   `Action::Exchange` for that endpoint ([Brokered
   login](#brokered-login), [Device login](#device-login)), its two
   targets and approved copy resolved here (`policy::exchange`), since
   policy decides before the body says which grant it is. The **refresh
   target** (`Exchange::refresh`) is the secret step 5 resolves, none
   when nothing does. The **login target** (`Exchange::credential`,
   `Exchange::expect`, `home::login_target`) never touches a secret
   another known profile uses, the known profiles being those of the
   instances in `state.toml`, the ones picked for a sandbox before
   (`State::last_profile`), those of this host's placements holding
   claims (`placements.json`, `home::Known::of_host`, through
   `Sources::known`), the `[profiles.*]` the instance's config declares
   (`Sources::declared_profiles`; a placed instance's login runs on its
   placer, whose record of it carries the placement's root as
   `config_dir`, so that is the placer's config; none when the config
   can't be read, never failing the login) and the credential's own
   `profiles` and `for` keys (`home::Known`): the resolved secret when
   it is the instance's profile P's (`<credential>@P`, or a shared
   secret whose grant reaches P, every other known profile its grant
   reaches shadows with its own `for` secret and, its `profiles` unset,
   no profile-less instance uses, or any shared secret for a
   profile-less instance), replaced (`Expect::Replace`,
   `Exchange::replaces`); else, a shared secret another known profile
   or a profile-less instance uses, a new `<credential>@P` on that
   credential (`Expect::Add`). Nothing resolved names `access.<kind>.credential` or else the kind:
   another kind's credential of that name is refused, naming
   `access.<kind>.credential`; one of the kind not granted to P gets a
   new `<name>@P`, and for a profile-less instance is refused, naming
   `profiles` and `access.<kind>.credential`; an absent name is a new
   credential (`Expect::New`) holding the shared secret, its `profiles`
   the instance's profile (`Exchange::profiles`). Several resolving
   refuse as at step 5. The approved copy is step 6's, on the login
   target's credential, a new credential's the built-in this devsandbox
   ships when its version is the instance's (else the same `devsandbox
   rebuild` refusal), and its `brokered` must name the same endpoint.
   These refusals take OAuth's shape. Only those bare `pass` requests
   and the exchange reach an auth host, never with a credential.
   **Auth route**: a call to another upstream of the claim matching one
   of its `authRoutes` (`Upstream::auth_routes`, a built-in's own OAuth
   endpoints on a resource host or on its authorization server's own
   host, not `auth`; `policy::auth_route`, by method and
   path as any route, an encoded `/` in a variable's segment a `400`)
   is decided here too, in OAuth's shape (`policy::on_auth_route`).
   Another claim's or instance's phantom in a slot is a `leak`, and so
   is the claim's own phantom in any of its slots (a minted one
   included), credential or not, each a `400`. On a claim whose client
   is registered per login, a call on its `brokered.register` or
   `brokered.token` path carrying a query (a bare `?` included) is then
   a `400` whatever the grant, no home read (`policy::brokered_route`).
   An agent's logout on such a claim is refused next, whatever the
   grant and whether the instance holds a phantom client, never
   forwarded (`policy::revocation_refused`): a `POST` to its
   `brokered.token` whose body is an RFC 7009 revocation (a form or
   JSON body holding `token` and no `grant_type`,
   `exchange::revocation`; the serve loop reads that body before policy,
   `serve::token_body`, and passes the verdict as `Call::revocation`),
   and any `POST` to a `brokered.revoke` other than its `brokered.token`
   (`policy::revokes_apart`, no body read, a query included). It is a
   `400` with error `unsupported_token_type`, scope `login`, saying an
   agent's logout doesn't revoke the host's `<kind>` login: revoke it
   at the provider (the built-in's `revoke` text, else "in the
   provider's connected apps") or remove the credential on the host,
   naming `devsandbox access revoke <credential>`: the secret
   `home::resolve` finds (`<name>@<profile>` for a profile's), the
   literal `<credential>` when none is found or the home or config
   can't be read, and on the member that placed it for a placed
   instance (this host's home never read).
   Two exceptions follow,
   on such a claim: a `POST` whose URL
   is the instance's copy's `brokered.register` (`policy::registers`)
   is `Action::Register` whatever the grant, scope `login`, no home
   read: the broker answers the registration itself
   ([Brokered login](#brokered-login)); and a `POST` whose URL is its
   `brokered.token` (`policy::exchanges`) is `Action::Exchange` whatever
   the grant, resolved by `policy::exchange` as on an auth host (above),
   its clients (`policy::Exchange::clients`) the phantom client the
   instance's claim holds under `minted` (`instance::CLIENT_ID`) and the
   agent clients its logins named (`InstanceClaim::agent_clients`), none
   held decided all the same (a code exchange's client is the flow's), so
   a refresh carrying the instance's
   refresh phantom reaches the broker's answer and a new login may
   replace the credential once confirmed. Any other body there
   (another grant, or no `grant_type` without being a revocation) is
   refused by `exchange::check`, never forwarded. A placed instance's never
   reaches policy on its worker (the serve loop relays it first), and
   one that would is a `500`. Otherwise it is refused, a `400` naming the route and
   `devsandbox login <kind>`, while a credential is granted: step 5's
   `home::resolve` finds one, or for a placed instance its claim is
   `granted` (naming the login on that member; this host's home is
   never read). It is refused too when that can't be told: the home or
   the config can't be read (`503`), or `resolve` fails (several
   credentials granted, `400`). With none granted (a placed claim
   `none` or with no state yet) it goes upstream **uninjected**, as it
   came, after the strict path (step 3), so a client's own login runs
   as it would without devsandbox. The serve loop treats it as any
   call, never relaying it to a placer as an auth host's login but for
   a registration or a registered client's token exchange
   ([Placed instances](#placed-instances)); its own
   refusals there (a malformed head, the browser and `Host` guards, a
   WebSocket) take the claim's shape, not OAuth's.
3. **Strict path** (`route::check_path`): a dot-segment (`.`, `..`), an
   encoded dot (`%2e` in any case, anywhere) or an empty segment (`//`)
   anywhere in the path is a `400`, for every call, phantom or not, so no
   path an upstream would resolve differently is ever forwarded.
4. **Phantom**, looked for only in inject slots, by the phantom table:
   every claim's phantom and the phantoms minted for it mid-life
   (`InstanceClaim::phantoms`: its `minted` ones, a brokered login's
   refresh phantom). A phantom's own prefix or format never decides; the
   table does, given the value's marker (`jwt::marker`): a compact JWT's
   signature segment (exactly three unpadded base64url segments, header
   and payload JSON objects, nothing verified), any other value itself.
   A JWT phantom (`jwt::phantom`, `jwt::phantom_from`) is the real
   token's header and claims, its own `iat` and `exp` (`nbf` and `jti`
   dropped), and the phantom as the signature segment, so one re-minted
   with another `exp` is the same phantom, and a real JWT, signed by its
   provider, is none. A header slot's value in its `format` (the text
   before `{token}`, an auth scheme, compares case-insensitively), a basic
   slot's password (any username), a query slot's raw value. Any other
   claim's phantom (this instance's other claim: `other-claim`, another
   instance's: `foreign`), minted or not, in any slot of this instance's
   claims is a `leak`; so is the claim's own minted phantom (`own`:
   only its access phantom is ever injected, a refresh phantom never, nor
   passed uninjected). A slot sent twice, or both slots of a two-slot
   claim filled, is a `400`. No phantom of the claim in one of its
   slots: the call goes upstream **uninjected**, as it came; a phantom anywhere else (another
   header, the URL, the body) goes as is, never swapped. The exception
   is a **bare** call (`policy::bare_slot`): one sending none of the
   claim's slots, to a route the instance's copy lists in `bare`
   (`Pinned::bare`, matched as any route, [claims](claims.md#fields)),
   counts as carrying the claim's phantom in its one header slot and
   takes the steps below as a phantom call does, marked `bare`; on an
   injection `policy::inject` adds the header. The leak check above
   runs first, so another claim's or instance's phantom in any slot is
   still a `leak`. On such a route a **replaced** call, its header
   slot sent once with anything but the phantom (the user's own token
   from a login in the sandbox, another auth scheme, a value not in the
   slot's `format`), is decided as a bare one, marked `replaced`; on an
   injection `policy::inject` overwrites the header's value, so the
   sandbox's token never goes upstream while a credential is granted,
   and once sent the kind is recorded for the instance's incarnation
   ([Replaced tokens](#replaced-tokens)).
   Off those routes such a call goes uninjected. An uninjected
   call to an upstream the claim marks `private` gets a bare `401` from
   the broker and is never dialed; a git smart-HTTP call's carries
   `WWW-Authenticate: Basic`, since git's curl sends the credential
   helper's answer only to a challenge. A placed instance's claim
   (`policy::placed`: its record carries a placement id, or the claim a
   state) stops here with its phantom found in a slot, or on a bare or
   replaced call (`policy::on_placer`), such a call under a `none` claim
   (or no state yet) going upstream uninjected as a local one with no
   credential does:
   what follows needs its home, the member that placed it. Under a
   `granted` claim an intercepted call is `Action::Relay`, sent to that
   member, which decides it again ([Placed instances](#placed-instances));
   a base-URL one is refused as not supported yet. Under a `none` claim
   (or no state yet) it is refused, naming `devsandbox login <kind>` on
   that member. This host's home is never read for such a claim
   (`policy::read_sources` answers a `500`, which the exchange's path
   keeps too, though a placed instance's logins never reach policy here).
5. **Credential**: `home::resolve` with `access.<kind>.credential` and
   the instance's profile picks a secret: the named credential's
   `<name>@<profile>` if it has one, else its shared secret when its
   `profiles` grant the profile, else none, refused naming the grant
   and `devsandbox login <name>@<profile>` (an instance without a
   profile: naming the credential's `profiles`); else the
   one credential of the kind holding a secret for the profile (its
   `for.<profile>`), else the one whose `profiles` grant the profile,
   with its shared secret; two at one level refuse, naming
   `access.<kind>.credential`; an instance without a profile only
   takes shared secrets. The secret key (`credentials::SecretKey`,
   `<name>` or `<name>@<profile>`) is what the call injects, renews,
   marks broken, records the expiry of, keys its asks and fence caches
   (`github::Via`, `orgs::Via`) by and logs as `credential`;
   approvals, `rules`, `max` and `orgs` stay the credential's. None
   names `devsandbox login <kind>`, but for a bare or replaced call,
   which then goes upstream **uninjected**, as it came, so a client's
   own login (its `401` relayed as is, then its own token) works
   without one.
6. **Approved version**: the claim's version must be one the credential
   approved (`Entry::approved_claim`), else a refusal naming
   `devsandbox access approve <credential>`. A built-in claim
   (`InstanceClaim::builtin`, however many features wire it,
   [providers](providers.md)) needs no approval: its copy is the recorded
   one, else the built-in this devsandbox ships when its version is the
   instance's; neither is a refusal naming `devsandbox rebuild
   <instance>`, and names no feature. From here on the home's copy
   (`claim::from_canonical`) rules; the instance's only selected it.
7. **Upstream and slot** in that copy.
8. **Route** (`route::scope_of` on the copy, [Route matching](#route-matching)):
   a `never` route is refused always; a route in no scope is `other`:
   asked on a claim without a repo fence, refused on a fenced one (an
   answer couldn't name a repo) or one pinning `other: deny`
   (`Pinned::other`, GraphQL operations included); a path past `{repo}`
   that decodes badly is a `400`.
   `POST /graphql` to a claim with GraphQL routes is decided by its
   operation instead, its mutation inputs placed in the fence here too
   ([GraphQL](#graphql)), each scope it needs then taking step 11; a
   fenced claim's to any upstream but `api.github.com` (when the claim
   has it), or with a query string, is refused first. Any other call of
   a fenced claim serving `api.github.com` with a `callback` query
   parameter (JSONP) is a `400` first ([REST answers](#rest-answers)).
9. **Repo fence**, for a fenced claim ([below](#the-repo-fence)): the
   matched route is placed on a repo or a repository id, repo-less
   (refused to any upstream but `api.github.com` when the claim has
   it), or refused; a repo
   outside the fence goes upstream stripped, or is
   refused for a write; a renamed repo's old name is sent to its current
   one.
10. **Org fence**, for a claim with `orgs` ([below](#the-org-fence)): a
   route holding `orgs.var` must name one of the credential's orgs the
   config allows, by slug or id, else it's refused, reads included.
11. **Scope**: each scope the call needs must be granted (`max`; unset:
   every scope) and requested (`access.<kind>.scopes`; empty: every scope
   of the claim), each refusal naming what to change; `other` takes
   neither, as both name claim scopes. Every refusal comes before any
   ask, so an answer is never followed by one. A scope in
   `access.<kind>.ask` on a repo-less route of a fenced claim is refused
   as never asked. Then, for the asked scopes (in `access.<kind>.ask`,
   or `other`), each by its `asks::AskKey` (instance id, credential,
   scope, and the repo a fenced claim's call names), then for each
   [presence](#presence) target of the call (its key also naming the
   route and target), in this order: a deny kept for it
   (`Sources::remembered`, `access.json`) refuses, checked for every key
   before any is asked; a scope one a rule on the credential allows
   (`Entry::rule_for`; never a presence one), or a *this instance*
   answer kept for it, or `Sources::granted`, goes through; the first
   other is `Action::Ask`: the call is held for a
   [permission request](#permission-requests) and decided again.

The result (`Outcome`) carries the refusal, the injection (credential,
slot, the approved claim, its upstream's `private`), the outside call
(`Action::Outside`: the phantom's slot, the upstream's `private`) or the
ask (`asks::Ask`: its key, the instance and its sandbox, method and route, the claim's
`hold`, else `asks::DEFAULT_HOLD`, 120 s) and the
log context: kind, credential, scope, whose phantom, the instance's
listeners (none in intercept mode), the outside repo and the refusal
shape (the approved copy's once read, else the instance's; git's for any
git smart-HTTP request, `route::git_service`, so git prints the reason;
OAuth's for an auth host's or an auth route's).

### Route matching

A route is a method and a path, optionally one `?name=value` query
constraint (`GET /{repo}/info/refs?service=git-receive-pack`): the
request's query must hold that parameter exactly once with that raw
value; other parameters are ignored, and a route without one ignores the
query. `{var}` takes one non-empty segment and `{repo}` two, `owner/repo`;
a route's literal segments (`claim::check_path`) hold only ASCII letters,
digits and `-._~!a route's literal segments (`claim::check_path`) hold only unreserved
characters, sub-delims, `:` and `@`, never a `%`, a brace (but a whole
`{var}`) or a dot-segment, and compare raw (percent-encoding and case'()*+,;=:@`, never a `%`, a brace (but a whole
`{var}`) or a dot-segment, and compare raw (percent-encoding and case
included): a literal holds no encoding, so an encoded form never matches
it and lands in `other`, never in a wider scope.

`{repo}`'s segments are strict, as `fence::normalize` reads them: owner
`[A-Za-z0-9-]`, repo `[A-Za-z0-9._-]`, so an encoded character there
matches nothing; the match carries them lowercased with `.wiki.git` or
`.git` dropped. Past them `%2F` (any case) is decoded once and the
decoded segments matched against the rest of the route (gh sends
`git/ref/tags%2Fv1`); a double encoding (`%25` and two hex digits) or a
dot-segment or `//` after decoding refuses the call (`Match::Refused`).
Anywhere else (a route without `{repo}`, or a variable before it), a
variable's segment holding an encoded `/` or `\` (`%2F`, `%5C`, any case)
refuses the call too (`route::encoded_slash`): `GET /users/{user}` must
not carry `/users/me%2Fevents` to an upstream that decodes it before
routing.
The request is forwarded exactly as sent, but for a renamed repo's old
name ([The repo fence](#the-repo-fence)).

`never` routes are tried first, then routes with a query constraint, then
the rest, so `info/refs?service=git-receive-pack` is `git.push`'s even if
another scope lists a bare `info/refs`.

### The repo fence

A claim whose `fence` names any route is fenced (`Pinned::fenced`).
`route::scope_of` returns the matched route and what its `{repo}` took;
`attribute` places it:

- the route's `fence` entry names an input (a body field) other than
  `{repo}`, a `/repositories/{id}` route's `{id}` and a fork's
  `organization`: it can't be placed yet and is refused;
- a `/repositories/{id}` route whose `fence` names `{id}`: the id (ASCII
  digits, else a `400`) is checked against the fence's pins;
- it took a repo and the route has a `{basehead}` (`compare`) holding a
  `:`, raw or `%3A`, on either side: refused (`policy::across_forks`),
  reads too, as GitHub compares against the fork `USER:branch` names
  and the fence can't place it;
- it took a repo in the fence and is `POST /repos/{repo}/pulls` on a
  claim serving `api.github.com` (`policy::reads_placed_body`): its body,
  read before policy as a presence route's is (`serve::presence_body`),
  must be a JSON object, its `head` and `head_repo` strings when present
  (else a `400`; `policy::check_pull_body`). A `head` `X:branch` names a
  branch of X's fork in the repo's network (GitHub keeps one per
  account), whose commits and diff the pull request then shows through
  the in-fence repo, so X must own the repo (the name the call used, or
  its current one) or a fence entry, case-insensitively
  (`policy::check_head`), else `403`; a `head` without `:` is the repo's
  own branch. A `head_repo` must be an `owner/name` (else a `400`) placed
  in the fence as a `{repo}` is (`Fence::place_name`), else refused
  naming `access.<kind>.repos`. A pull request's edit can't change its
  head, so `PATCH …/pulls/{number}` is placed by `{repo}` alone;
- it is `POST /repos/{repo}/forks` on a claim serving `api.github.com`
  (`policy::creates_fork`): its body is read the same way (an empty one
  reads as `{}`, forwarded empty), and the route placed by `{repo}`. In
  the fence, the body must be a JSON object (else a `400`) whose
  `organization` is absent or `null` (`policy::check_fork_body`): a fork
  into an organization creates a repository there, so it's refused
  (`403`; not a string: `400`), while one into the credential's own
  account only copies `{repo}`, and later writes to the copy are refused
  as outside the fence. Outside it, refused as any write;
- it took a repo in the fence and is `POST /repos/{repo}/merge-upstream`
  (`policy::merges_upstream`): GitHub merges a branch of the fork's
  parent into the fork, whose routes then read the parent's content, so
  the home looks up the parent of the repository the entry is pinned to
  (`Fence::parent`, [fence](fence.md#ids)), which must be pinned or
  public, else refused naming `access.<kind>.repos`
  (`policy::check_parent`); a repo that isn't a fork passes (GitHub
  answers it), no answer is refused;
- it took a repo: checked against the instance's fence (`fence_for`:
  `fence_of`'s `Instance::github_repos`, the folders' recorded repos
  ([fence](fence.md)), and the config's `access.<kind>.repos`, each
  `owner/repo` or a GitHub URL of it through `fence::repo_arg`, read per
  call), resolved to ids at the home ([fence](fence.md#ids)): an entry's
  old name or its current one is in, and a call naming the old one is
  sent to the current one (`Injection::path`);
- no `{repo}`: repo-less, on to the scope checks (never asked).

A placed repo (the name the call used, or the entry an id is pinned to)
is the repo of the call's ask key.

In the fence the scope checks follow. Outside it the call gets no
credential and is never asked: a write (`route::is_write`: a method but
`GET`/`HEAD`, except git's upload-pack `POST`, and receive-pack's
`info/refs` too; an LFS batch by its body's `operation`, `upload` the
write) is refused naming `access.<kind>.repos`, at `info/refs`
for a push, before git sends anything; a read is `Action::Outside`, sent
upstream with the phantom's slot removed (`policy::strip`: the header, or
the query parameter), its response marked `devsandbox-fence: outside`
(an upstream's own such field dropped). An upstream `401` to it becomes
the broker's `403` naming `access.<kind>.repos` (a search's names none:
[REST lists](#rest-lists)), so git never falls back
to a credential prompt and gh never to its login.

### The org fence

A claim's `orgs` (`claim::Orgs`) fences one path variable, `var`
(Sentry's `{org}`), to the credential's `orgs` in `credentials.toml`
(`Entry::orgs`), narrowed by the config's `access.<kind>.orgs` when it
names any (`orgs::allowed`, case-insensitive). It's independent of the
repo fence and checked after it, on the matched HTTP route only.

A route holding `var` (`route::var_value`: the segment it took, raw, so
an encoded slug matches nothing) is placed by `policy::check_org` over
`orgs::place`:

- a credential naming no orgs refuses it, naming `orgs` of the
  credential in `credentials.toml`;
- an allowed slug in any case is in;
- all ASCII digits is an org id (Sentry's slugs never are; the `sentry`
  CLI names an org by the id in a DSN): in when it's the id of an
  allowed slug. Ids are learned from `orgs.resolve` with `var` replaced
  by each of the credential's slugs (allowed ones first; a slug that
  isn't letters, digits, `_` and `-` is never sent), called with the
  credential in the claim's slot on the call's own upstream (a region
  answers for its orgs), its answer's top-level `orgs.id` field (a
  string or a number). The id the sandbox named is never looked up
  itself. `orgs::Live` caches each answer per (credential, upstream,
  slug) for `github::TTL`, a failure or a non-`200` for
  `github::FAILED_TTL`, which places nothing; `orgs::Https` is the
  transport over the broker's upstream client;
- else it's refused, reads too (Sentry has no anonymous reads to send
  it to instead): an org of the credential's the config leaves out
  names `access.<kind>.orgs`, any other names `orgs` of the credential.

A route that doesn't hold `var` is unfenced. One listed in `orgs.lists`
hands `serve` the allowed slugs and the fields (`Injection::orgs`) for
its answer ([The call](#the-call)).

### GraphQL

A claim with any `graphql query` or `graphql mutation <name>` route
(`Pinned::graphql`; it may then list no HTTP route on `/graphql`) has
every `POST /graphql` body read before policy (`serve::graphql_body`):
at most `graphql::MAX_BODY` (1 MiB) as sent, else a `413` and the
connection closes; a `Content-Encoding` of `gzip` or `deflate` (zlib) is
decoded within the same bound (`graphql::decode`: past it a `413`, one
that doesn't decode, or any other encoding, a `400`). `graphql::parse`
then reads it strictly, each failure a `400`:

- the body is one JSON object (an array is a batch), no object anywhere
  naming a key twice, its fields only `query` (a string), `variables`
  (an object or `null`) and `operationName` (a string or `null`, naming
  the operation);
- the document is exactly one operation, never a subscription, with
  fragments each defined once, every spread defined, none reaching
  itself; no argument, input field or variable given twice; no nesting
  past 64 levels; strings without `\u{…}` escapes or a lone surrogate.

The bytes as sent go upstream, `Content-Encoding` and all (and are what a
401 replays), but under the read fence (below), where the marked copy
goes instead. `policy::graphql_scopes` decides the operation, always from
the document as sent:

- a **query** takes the `graphql query` route's scope, repo-less: it
  passes under the token's own reach and is never asked, so an `ask`
  scope refuses it;
- a **mutation** takes each top-level field's `graphql mutation <name>`
  scope, fragments (spread or inline, whatever their type condition)
  expanded into the top level and aliases ignored; a field in no scope is
  `other`, in `never` refused. On a fenced claim each `fence` input of
  the field (dotted from its arguments, `[]` for each element of a list,
  a single value taken as a list of one: `input.repositoryId`,
  `input.branch.repositoryNameWithOwner`) is read from the arguments,
  variables replaced by their JSON value or the definition's default
  (`graphql::inputs`): an input named `…NameWithOwner` must be an
  `owner/name` in the fence (an entry's old name is refused: the body
  can't be redirected), any other a global id `Fence::place_node`
  places (a pinned repository's node id with no call, else `node(id:)`
  resolves it), or an integer repository id. One outside the fence
  refuses the call naming `access.<kind>.repos` (a mutation is a write,
  never stripped); one that doesn't resolve is `other`, refused. Each
  repo the inputs place is asked for separately (one `Need` per scope
  and repo). A `createPullRequest`'s `input.headRefName` holding `X:` is
  refused unless X owns the repo `input.repositoryId` placed to or a
  fence entry (`policy::check_head`, as REST's `head`: [The repo
  fence](#the-repo-fence)); one that isn't a string is a `400`. An
  `updatePullRequestBranch` pushes to the pull request's head, which can
  be a fork outside the fence while `input.pullRequestId` places the
  base: once placed, the home resolves the pull request's
  `headRepository` (`Lookup::pull_head`), whose id must be pinned
  (`policy::check_pull_head`); another repository, none (a deleted fork)
  or no answer is refused. On a fenced claim a field whose claim lists
  `fence` inputs but holds none of them (each absent or `null`) is
  refused, naming no repository the broker can place: a side-door input
  (a URL, an owner and name) can't skip placement; and one holding an
  input that names its object by URL (`policy::BY_URL`:
  `addSubIssue`'s `input.subIssueUrl`) is refused. A field without a
  `fence` entry is repo-less (never asked); a block
  string, an enum or an object where an input is read is a `400`.

Every scope the fields need must pass step 11; the log line's `scope`
lists them, comma-separated.

`graphql::mark` rewrites a document for the GitHub read fence: from the
same strict parse, it types each selection set (the operation's root
`Query` or `Mutation`, each field's return type in
`github::schema::field_type`, each fragment's or inline fragment's type
condition) and inserts marker text before its closing `}`, every other
byte as sent:

- every selection set: `dsbx__t: __typename`;
- a `Repository`: `dsbx__id: databaseId dsbx__vis: visibility`;
- an object of class `Owned([f, …])` (`github::schema::class_of`):
  `dsbx__<T>__<f>: <f> { … }` along the path, each hop holding
  `dsbx__t` and the next hop's key, the last the owner type's own markers;
- an interface or union: `... on <X> { … }` for each possible type
  needing more than `dsbx__t`, or one `... on <I> { dsbx__<I>__<f>: … }`
  for those an interface `I` covers when all its possible types are
  `Owned([f])` (`RepositoryNode`, `GitObject`).

A marker whose path doesn't resolve through `github::schema` (a field it
lacks, a leaf, or one taking a required argument) is left out, so its
object prunes. The alias names the type the marker is written for:
GraphQL refuses two fields of one response name with different return
types, nullability included, even across fragments on different types,
and `github::schema` keeps no nullability, so only a type's own marker,
always the same text, may meet itself in a merged selection set.
`Query.__schema` and `Query.__type` subtrees aren't marked. It refuses
(the message names what): a name or alias starting with `dsbx__`, a field
`github::schema` doesn't have on its parent type, a type condition naming
no object, interface or union there, a composite field without a
selection set, a leaf with one, and a `Ref.compare` whose `headRef`
(a literal, or a variable resolved from the request's `variables` or
the operation's default) isn't a string or holds a `:`: `USER:branch`
names another fork of the network, whose commits `Comparison` would
place through the in-fence `baseTarget` (`Markers::same_fork`), and a
`Query.search` whose `query` (resolved the same way) isn't a string. It
also reports the response names (alias, else name) of the `__schema` and
`__type` fields selected on `Query` (`Marked::introspection`), and every
`Query.search` field's `query` (`Marked::searches`), wherever in the
document it's selected.

The read fence applies to a `POST /graphql` under a fenced claim, which
only `api.github.com` serves: route matching ignores the host, so policy
refuses one to any other of the claim's upstreams (`uploads.github.com`,
`github.com`), naming the host, and one whose target has a query string
(even a bare `?`) is a `400`, as GitHub might read a document from the
URL. Both come before the fence's lookups, so nothing is dialed.
`serve::graphql_body` marks the decoded body
(`graphql::mark_body`: `query` replaced by the marked document,
re-serialized) before policy, so a document the marker pass refuses is a
`400` before any ask or hold. Policy puts the repository ids the fence's
entries are pinned to on the injection (`Injection::read_fence`,
`github::Fence::pinned_ids`: an entry whose pin doesn't resolve adds
none), and the fence's entries (`Injection::fence_names`). A search
counts every match in `issueCount`, `codeCount` and the others, the
items the prune removes included, and can't go without the credential
as a REST one does, so `serve` refuses (`403`) the call when a search's
`query` isn't scoped to the fence (`github::search::scoped`, as
[REST lists](#rest-lists) reads `q`), before the token is fetched or
anything is sent. `Query.search` is the schema's only search: the other
`query:` arguments filter a connection of one object. The marked body is
what goes upstream, and what a 401 replays:
held, so sent with its own `Content-Length` whatever the tool's framing,
without the tool's `Content-Encoding` and with `Content-Type:
application/json` in place of the tool's (`Target::marked`). An injection
carrying a read fence with no marked body is refused (`500`), never sent
unmarked.

Its answer, whatever the status, is read whole up to `MAX_REWRITE`, masked, then pruned
(`github::prune::prune`): in `data`, each JSON object is decided by its
`dsbx__t` against `github::schema::class_of`, a list's elements each on
their own (a pruned one is `null` in place):

- `Repository`: kept when `dsbx__id` is a pinned id or `dsbx__vis` is
  `PUBLIC`, else `null`;
- `Owned([f, …])`: kept when it holds at least one owner key
  `dsbx__<Y>__<f>` (`Y` the type or an interface it implements) and each
  one holds an object kept by the same rule, followed along the path's
  hops; a `null`, missing or non-object owner prunes;
- `Free`: kept;
- `Denied`, a type `class_of` doesn't place, or an object without
  `dsbx__t`: `null`, but an unmarked value of an introspection response
  name on `Query`, kept as GitHub sent it.

A kept object loses every `dsbx__…` key (owner objects with them) and
its other values are walked; a pruned one isn't. `errors` and
`extensions` stay as sent. When anything was pruned the answer carries
`devsandbox-fence: pruned` and the log line's reason counts the pruned
objects (`pruned N objects outside the repo fence`). A body past
`MAX_REWRITE`, or a `2xx` one that isn't a JSON object, is the broker's
`502` (verdict `refused`); a non-`2xx` that isn't a JSON object (an error
page) passes as sent.

### REST lists

A fenced claim's repo-less route (no `{repo}`, no repository id) is
refused to any upstream but `api.github.com` when `api.github.com` is
one of the claim's, naming the host: route
matching ignores the host, and only there is the answer cut to the
fence. A repo-less `GET` there whose route is in
`github::lists::LISTS` lists objects of any repository, so policy hands
`serve` the list's shape, the fence's pinned ids and its entries
(`Injection::repo_list`). Its `2xx` answer is read the same way, masked,
then cut (`github::lists::filter`): an item is kept when the repository
it names is public, has a pinned id (an item with an id is matched by it
only, so a repository that took an entry's old name isn't in), or, named
without an id, is an entry by name (`fence::normalize`d); it's removed
otherwise, `total_count` left as sent. Where an
item names its repository:

- `/search/repositories`: `items[]` itself; `/search/code`,
  `/search/commits`: `items[].repository`; `/notifications`:
  `[].repository`. Public when it has `private: false` and, if it has a
  `visibility`, that's `public`;
- `/search/issues`: only `items[].repository_url`
  (`https://api.github.com/repos/{owner}/{repo}`), a name;
  `/users/{user}/received_events`: `[].repo` (`id`, `name`), its event's
  `public` ignored (the repository's visibility when the event happened).
  Every repo these name is looked up, the fence's entries included
  (`github::Lookup::visibility`, [fence](fence.md#ids)): kept when the
  answer's `databaseId` is pinned or its `visibility` is `PUBLIC`,
  removed when unresolved, or when the event's `repo.id` isn't the
  answer's (the name is now another repository's). An entry whose pin
  didn't resolve has no id, so its private items are removed.

An item whose repository field is missing or doesn't read is removed.
When anything was removed the answer carries `devsandbox-fence: pruned`
and the log line's reason counts the items (`pruned N items outside the
repo fence`). A body past `MAX_REWRITE`, or one that isn't the JSON
its route answers (an object with an `items` array for search, an
array for the others), is the broker's `502` (verdict `refused`); a
non-`2xx` passes as sent. The claim's other repo-less `GET`s hold no
repository's data and pass whole (`github::lists::NO_REPO_DATA`, a test
failing on one in neither table).

A search's `total_count` and its `Link` header (`rel="last"`'s page,
`rel="next"` at all) count every match, removed items included, so a
search goes with the credential only when every match is the fence's or
public: its `q` keeps it to the fence, or is made to keep it to public
repositories (`github::lists::List::is_search`; `github::search::decide`).
`q` is read
once (`route::query_value`: `+` a space, `%XX` decoded once, the name in
any case or percent-encoded); missing, given twice or as `q[…]`, or not
UTF-8, the call is a `400`. Scoped means at least one `repo:` qualifier,
every `repo:` an entry (`owner/name` as `fence::normalize` reads it,
exactly: no `.git`), and nothing that widens it or that GitHub might
read otherwise:

- `OR`, `AND`, `NOT` as a token, any case (GitHub's issue search takes
  boolean operators, so `repo:fence/x OR is:private` would escape);
- a parenthesis outside quotes; a negated qualifier (`-key:`); `org:`,
  `user:`, `owner:`, `enterprise:` in any case; `repo:` in another case
  than lowercase;
- anything the tokenizer (`github::search::tokens`: tokens split on
  spaces, a double-quoted run one token) doesn't read the one way: a
  backslash, any other whitespace or control character, an unterminated
  quote, a quote anywhere but around a whole token or a qualifier's whole
  value (`repo:"o/r"`), a qualifier key that isn't ASCII letters,
  digits, `_` and `-`; a `;` anywhere in the target (GitHub might split
  the query on it).

Quoted text is text. A scoped search (`Search::Scoped`) takes the path
above (injected, cut, scrubbed) as sent, on every search route. Past
that, a search the tokenizer doesn't read, or holding `OR`, `AND`,
`NOT`, a parenthesis, a negated qualifier, a `repo:` key in another case
or a `repo:` value that isn't exactly an `owner/name`, goes stripped
(`Search::Anonymous`); else, by route:

- `/search/issues`, `/search/repositories`, `/search/commits`: sent with
  the credential and ` is:public` appended to `q` (`Search::Public`; of
  conflicting visibility qualifiers GitHub reads the last), `org:` and
  `user:` allowed. The target is rewritten (`route::with_query_value`):
  the `q` pair's value replaced by the new `q` percent-encoded
  (`policy::percent_encode`, a space `%20`), every other pair as sent;
  it's the `Injection::path` the call is sent to, cut and scrubbed as
  any. Its log line's reason says `search made public-only` (the
  pruned count after it). A `q` naming a visibility (`is:private`,
  `is:internal`, `visibility:`, any case; `-is:` is negated, so already
  stripped) goes stripped.
- `/search/code` (no `is:public` qualifier there): with at least one
  `repo:` and no `org:`, `user:`, `owner:`, `enterprise:`, the `repo:`s
  that aren't entries are looked up (`Search::Code`;
  `github::Fence::visibility`, one batched `github::Lookup::visibility`):
  sent with the credential as is when every one resolves `PUBLIC` or to
  a pinned id (`policy::code_public`), stripped when one is private,
  internal or unresolved. Any other code search goes stripped.

A stripped search is `Action::Outside` (`Context::search`): sent
without the credential, so GitHub answers public results only, marked
`devsandbox-fence: outside`, neither cut nor scrubbed; GitHub's `401` to
it (code search needs a credential) is the broker's `403` saying the
search is neither scoped nor made public-only, naming no repo to add.

### REST answers

A route naming an in-fence `{repo}` still answers other repositories'
objects: an issue timeline's `cross-referenced` events hold the
referencing issue of any repository, a pull's `head.repo` and a run's
`head_repository` a private fork, a `ForkEvent` its `forkee`, a
repository its `parent`, `source` and `template_repository`. So every
REST call of a fenced claim to `api.github.com` (GraphQL aside) carries
the fence's pinned ids (`Injection::scrub`), and its answer, when its
`Content-Type` is JSON (`application/json` or `application/*+json`, any
case, parameters ignored), is read the same way, masked, cut when it's a
list ([REST lists](#rest-lists)), then scrubbed (`github::scrub::scrub`):

- a repository object (any object with a string `full_name`, a boolean
  `private` and an integer `id`) is kept when its `id` is pinned or it's
  public (`private: false` and, if it has one, `visibility: public`),
  else it's `null`;
- any other object whose `repository` is a repository object that's
  `null`ed, or whose `repository_url` names a repository that isn't
  pinned or `PUBLIC` through the visibility lookup
  (`github::Lookup::visibility`, every distinct name of the answer in one
  lookup), is `null`; a `repository_url` that isn't
  `https://api.github.com/repos/{owner}/{repo}`, or doesn't resolve, too;
- a kept object's values are walked; the whole answer may become `null`.

An answer with nothing `null`ed goes as GitHub sent it, byte for byte.
Otherwise it carries `devsandbox-fence: pruned` (once, a list cut
included) and the log line's reason counts both (`pruned 2 items and 1
object outside the repo fence`). A JSON-typed answer past
`MAX_REWRITE`, or a `2xx` one that doesn't parse, is the broker's `502`
(verdict `refused`); a non-`2xx` that doesn't parse passes as sent.

A `2xx` of any other type is refused the same way (`502`, naming the
type) unless the type is raw content (`serve::RAW_TYPES`: GitHub's
`raw`, `diff`, `patch`, `html` and `sha` media types, `v3.` or not,
`text/plain`, `text/html`, `application/octet-stream`, the zip, gzip and
tar types, `image/*`), which is the route's own repository's content and
streams untouched, a file that looks like JSON included; an answer with
no body (`Length::Empty`), or without a `Content-Type` and empty, passes
too. Types compare as `serve::json_type` reads them. GitHub answers
JSONP (`application/javascript`, the JSON wrapped in a call) to any
`GET` with a `callback` parameter, so policy refuses that parameter
(`route::query_names`: any case, its name percent-decoded, anywhere in
the query) on every REST route of a fenced claim serving
`api.github.com`, the stripped ones too (one rule, though no credential
goes there).

### Presence

A claim's `presence` route entries (`claim::Presence::Route`) mark calls
a person approves each time, on each target, even when their scope is
allowed or granted: no config, rule or *always* answer opens them. After the scope
checks (step 11), each `presence` route the call is (`route::is`, so a
route matches whichever scope route matched first) or each mutation
field it names (`presence::mutation`) yields its targets:

- a `{var}` target is the segment the path gave it (`route::var_value`,
  past `{repo}` with `%2F` decoded); on a `git/refs` route it is the full
  ref instead, `refs/` and the route's segments past `git/refs/` with each
  `{var}` filled (`presence::path_ref`: `heads/{prefix}/{branch}` reads
  `refs/heads/a/x`);
- `{release_id}` is the release at the call's own path: the home `GET`s
  that path with the credential (`Lookup::release_tag`, a renamed repo's
  current name used) and takes its `tag_name`;
- any other target of an HTTP route is a body field (`ref`, `tag_name`),
  read as `fence` inputs are (`graphql::json_inputs`): the body of such a
  route, and of a release route, is read whole before policy
  (`presence::reads_body`, `serve::presence_body`): at most
  `presence::MAX_BODY` (1 MiB) else a `413` and the connection closes,
  any `Content-Encoding` a `400`, strict JSON (no key twice) else a
  `400`. The bytes as read go upstream;
- a mutation's target is its input (`input.name`, `graphql::inputs`); one
  whose last step ends in `Id` (`input.refId`) is a `Ref`'s node id, the
  home's `node(id:)` names it (`Lookup::ref_name`: `prefix` and `name`,
  `refs/tags/v1`).

A ref target (a `git/refs` route's, a `createRef`/`updateRef`/`deleteRef`
input, a resolved `refId` included) has an operation: create for `POST`
and `createRef`, update for `PATCH` and `updateRef`, delete for `DELETE`
and `deleteRef`. It is asked only when one of the claim's `ref` entries
(`claim::Presence::Ref`) holds it for that operation
(`presence::ref_asked`: `claim::ref_pattern_matches`, a trailing `*`
taking one or more segments; an empty `on`, every operation); else the
call is no presence call and goes on as any other of its scope. gh's
claim names `refs/tags/*` and, on delete, `refs/heads/*`: tags and ref
deletions are asked whichever route moves them, a branch's creation or
update isn't. A ref target named as sent that isn't a full ref
(`refs/…`) is refused, as it could match no entry. Release targets
aren't ref operations.

A target that's absent, empty, not a string or doesn't resolve refuses
the call, `403`, never passes it unasked: "`<METHOD path>` is a presence
call (always asked), and the broker can't name its target (`<target>`:
<why>)". Lookups go out with the credential on `api.github.com` (the
approved claim must list it) and are never cached. A release is presence
only when it publishes, so gh's draft-then-publish is one ask: `POST
…/releases` unless its body's `draft` is `true`, `PATCH
…/releases/{release_id}` only when it's `false` (`presence::draft_exempt`). Each
target is one `AskKey` with `presence` (`asks::PresenceAt`: the call's
`<METHOD> <path>`, or `graphql mutation <name>`, and the target) and the
call's scope and repo, asked after the call's scope asks; a mutation
naming several repos asks per repo.

A push moves refs too: on a claim with `ref` entries
(`presence::reads_push`), a `POST …/git-receive-pack`'s body is read
before policy through its command list only (`serve::push_body`,
`receive_pack::parse`: after the `100 Continue` it asked for, chunked
framing undone, a `gzip` body decoded on the way, any other
`Content-Encoding` a `400`), the bytes read kept as they came. `parse`
reads `gitprotocol-pack(5)`'s `*shallow (command-list | push-cert)`
through its flush and no further, stricter than receive-pack wherever
the two could read a request differently: shallow lines before the
first command, capabilities on it only, object ids of the negotiated
`object-format` (40 hex digits, 64 under `sha256`), full ref names, at
most `receive_pack::MAX_COMMANDS` (10,000) commands and
`receive_pack::MAX_COMMAND_LIST` (4 MiB); a command list read past
`serve::MAX_PUSH_PREFIX` is a `413`. Each
command is a ref target (`presence::push`: its ref, its operation by
`Command::op`, create, update or delete), asked as a `git/refs` route's
is, under the route `POST <path>`: a tag push and a branch deletion ask,
a branch push doesn't, and a push moving several asked refs asks for each
in turn. Nothing goes upstream while it's held; the pack waits unread on
the connection. Once let through, the upstream gets the bytes kept and
then the rest of the body as it streams in, in the request's own framing
and `Content-Encoding`. The probe git sends before a chunked push (a
lone flush) has no command and passes as any push. The worker of a placed
instance never reads it: the placer does, as its own instance's call
([Placed instances](#placed-instances)).

A push refused once its command list is read (a presence ask denied, run
out or released, a kept deny, a `push-cert`, which is refused, a command
list that doesn't parse, or any refusal policy makes on the request: its
scope, its fence) is answered in `report-status` when the push
negotiated `report-status` or `report-status-v2`
(`serve::Service::refuse_push`): the rest of its body is read and
dropped, at most `serve::MAX_PUSH_DRAIN` (128 MiB), then a `200` of
`application/x-git-receive-pack-result` (`receive_pack::response`) says
`unpack ok` and `ng <ref> <reason>` for every command, the refused ref's
with the refusal's reason and `do` in at most `receive_pack::MAX_REASON`
(400) bytes, the reason cut before the `do`, the others' "another ref
of this push was refused", then a flush (`receive_pack::report`). Under
`side-band` or `side-band-64k` the reason and `do` go whole on channel 2
first, which git prints as `remote: devsandbox: …`, then that status,
its flush included, on channel 1, each split to the band's packet size,
and a closing flush. git prints
`! [remote rejected] <ref> (<reason>)` per ref. One refused ref refuses
the push; a refusal no ask names (a kept deny, a scope) gives every ref
the reason. Past the drain bound, or with no `report-status` negotiated,
the refusal is git's text with its own status (`403`, `400` for a
request that doesn't parse) and the connection closes unless the body
was read to its end. A decided refusal whose pack can't be drained (the tool
hung up, its body cut) answers nothing and still leaves its
`access.log` line, `status` 0. Refusals at `info/refs` (a scope or fence
before git sends anything) stay a `403` with the reason as text.

## The call

`Service::forward` builds the upstream request: `https://<upstream><path>`
(path and query as the tool sent them, a renamed repo's segments
aside), the tool's fields minus those the
upstream client writes itself (`upstream::RESERVED`: `Host`, framing,
`Accept-Encoding`, `Connection`, hop-by-hop, `Expect`) and those the
request's `Connection` names. An injected call gets the secret from the
file store (`Renewer::token`, read per call: the static token, or an
OAuth record's access token, renewed first when due ([Renewal](#renewal));
none stored names `devsandbox login`) and `policy::inject` writes it into
the chosen slot only: the header as its
`format` with the token, `Basic` with the slot's username, or the query
parameter percent-encoded. An outside call has that slot removed instead.
The address check lets private ranges through only for an injected or
outside call whose approved upstream is `private`. `Git-Protocol` (a v2
fetch) passes through like any field the client doesn't reserve. The body
streams from the tool to the upstream as it arrives (`BodyReader` into
`upstream::Body`, its length or chunked as sent), except a renewable
call's (below), which is read whole first when it has a length up to
`MAX_REPLAY` (1 MiB), so a 401 can replay it. One upstream connection per
request. A WebSocket handshake goes with `Upstream::upgrade` instead
([WebSockets](#websockets)).

The upstream client (`broker::upstream`) follows no redirect and asks
`Accept-Encoding: identity`, so the answer can be masked as plain bytes;
a `gzip` or `deflate` answer sent anyway is decoded as it streams and
re-framed chunked (`upstream::response`), and `br` or `zstd` is refused.
The package cache's pass-through requests are the one exception
(`upstream::Request::passthrough`, [package cache](../daemon/package-cache.md#upstream)):
nothing is masked there, so they carry the client's `Accept-Encoding`
and get the answer back as encoded.
The upstream client's idle bound (`upstream::IDLE`, 5 min) is on one
read or write, never the call: a streamed response may run for hours,
and a non-streamed model call may think that long before its first byte.
It dials through the host's proxy env, the proxy as configured (exempt
from the address check: it's the host's own), the target resolved and
checked on the host and the tunnel opened to the checked address, SNI by
name (`upstream::proxy`). The address check (`upstream::addr`) runs on
the addresses dialed, never on a name, so a name resolving public at
policy time and private at dial time gets nothing.

The answer (`Respond::write`): status and fields as received, minus
hop-by-hop ones and those the response's `Connection` names (and
`Content-Encoding` when the client decoded the body). The injected value
is masked (`policy::secrets`: the token, its query form, and its basic
forms for the claim's basic slots) in the reason, every field value and
the body as it streams (`redact::Redactor`, same length, so a passed
`Content-Length` holds; a stream holds back only a tail that could be
the start of a value, so an SSE event isn't kept for the next). In base-URL mode a `Location` to
`https://<upstream>[:443]` whose host has a listener on the instance is
rewritten to `http://127.0.0.1:<port>` with path and query kept
(`rewrite::location`); any other passes as is, as every one does in
intercept mode, where the tool already talks to the real host. The body goes back
`Content-Length` when the upstream framed it so, else chunked (to an
HTTP/1.0 client: until close), flushed per read so a stream goes out as
it comes.

`rewrite` (base-URL mode only, as claims allow it): for an injected call
to a route the approved claim lists, the
body is read whole up to `MAX_REWRITE` (16 MiB), masked, and each named
field (`url`, `regions[].url`: dotted names, `[]` for each element)
holding an absolute URL to a bound upstream is replaced by that
upstream's loopback URL (`rewrite::json_fields`), sent with its new
length. A body that isn't JSON or needs no change goes as it came; one
past the bound passes through unrewritten, noted in the log line. No
shipped claim rewrites (the sentry feature's claim intercepts); the
sentry-cli test fixture's base-URL claim
(`tests/fixtures/features/sentry-cli/`) brings its chunk uploads
(`GET …/chunk-upload/` answering an absolute region URL) and regions list
back through the broker this way.
An injected LFS batch's `200` is read the same way, but its actions are
put behind handles before masking (`lfs::rewrite_batch`, [git](git.md#lfs)):
the header they carry is what goes upstream later.

An injected call to an `orgs.lists` route ([The org fence](#the-org-fence))
with a `2xx` answer, in either mode, has its body read the same way,
masked, then cut to the fence (`rewrite::org_list`): a JSON array keeps
the elements one of whose listed top-level fields holds an allowed slug
(any case), or the id of one, resolved as the fence does only when an
element's fields hold all digits and no slug. A body that isn't a JSON
array, or is past `MAX_REWRITE`, is answered with the broker's `502`
(verdict `refused`) instead, since passed whole it could list every org
the account is in. Any other
status passes unfiltered. A GraphQL answer under the read fence is read
the same way and pruned after masking ([GraphQL](#graphql)), and so is a
repo-less list's `2xx`, cut after masking ([REST lists](#rest-lists)),
and any fenced REST answer typed JSON, scrubbed after that ([REST
answers](#rest-answers)).

An upstream `401` to an injected call never reaches the tool, which would
start its own login. A renewable token not renewed for this call is
renewed (`Renewer::after_401`) and the call replayed with the new one
when its body was held; a body that streamed (chunked, or past
`MAX_REPLAY`) can't be, so the tool gets the broker's `403` saying to send
it again (the token renewed meanwhile). A `401` on a static token, one
just renewed, or the replay is the broker's `403` naming `devsandbox login
<credential>` (`Service::unauthorized`). Before answering it, the broker
calls the claim's `check` route on the same upstream with the token
(`Target::check_401`: a `GET` or `HEAD` with no sandbox input, the slot
filled, no `access.log` line); only a `401` there marks the credential
broken, as the tool shaped every byte of its own call but the slot. A
`401` to an uninjected call passes through.

An upstream `403` to an injected call whose `WWW-Authenticate` holds a
`Bearer` challenge with `error="insufficient_scope"` (RFC 6750 §3, MCP's
step-up; `head::insufficient_scope`) never reaches the tool either: it
is the broker's `403` naming the upstream, the OAuth scope the challenge
asks for (printable, cut to 80 bytes) and `devsandbox login
<credential>`, unread and unchecked. The tool would start its own
step-up login, which for a granted credential meets refused auth routes
and would aim at a login in the sandbox; the scope is the host login's
to widen. The credential isn't marked broken: it works, just not for
that call. The challenges are read leniently (a param or element that
doesn't parse is skipped, a value read lossily), since a missed one
lets the tool's step-up through. Any other `403`, and any `403` to an
uninjected call, passes through.

A failed call is answered with the status `UpstreamError::status` gives
(`403` for a refused address, `502` otherwise, `400` for a malformed
request body), refusal-shaped.

## Intercept mode

`Service::serve` folds the header's host (`intercept::fold`: lowercase,
one trailing dot dropped), then `Service::open_intercept`:

1. **Admitted before any TLS**: `state.toml` is read and
   `policy::admit_connect` must find the claim (`policy::admit_intercept`,
   steps 1 and 2) or, for port 443, a package cache host the caller's
   record lists (`Intercept::caches`; [cache hosts](#cache-hosts)). A
   claim wins a host both name. The helper has already answered `200`,
   so a refusal can't be an HTTP answer: the stream is closed, with an
   `access.log` line (`refused`, `status` 0).
2. **The leaf**: `Service::leaf` loads the member CA
   ([ca](ca.md)) at the first intercepted connection
   (`MemberCa::load_or_create`, kept in the `Service` behind an
   `RwLock`, a failed load retried next time) and asks it for the host's
   leaf. A host the CA doesn't cover yet is added first
   (`MemberCa::ensure_hosts` under the write lock), logged to the daemon
   log: containers trust the reissued cert only once it is installed in
   them again.
3. **The handshake**: a rustls server (`intercept::server_config`) whose
   only certificate is that leaf, answered only for a ClientHello whose
   SNI is the host (`OnlyHost`): no SNI or another name gets no
   certificate and the handshake fails. ALPN offered is `http/1.1` only:
   a client offering `h2` and `http/1.1` gets HTTP/1.1, one offering only
   `h2` fails, one offering none is served HTTP/1.1. A handshake that
   fails on TLS grounds leaves a `refused` line naming why; a client that
   just goes away leaves none.

Then the same request loop as base-URL mode runs over the TLS stream
(`Wire::Tls`): `Host` checked against the host, policy with the claim
matched by host, injection, redaction, and the upstream call to
`https://<host><path>` over the host's own TLS, as in base-URL mode.
`Location` passes as is and `rewrite` isn't applied. A WebSocket
handshake to a route the claim's `websocket` lists is switched
([WebSockets](#websockets)). The connection closes with a TLS
`close_notify`.

An auth host (an upstream marked `auth`: a provider's authorize, token,
device, registration or revoke host) is an upstream like any other here:
on the proxy port, in the member CA's name constraints, admitted and
terminated. Policy then refuses each of its requests
([Policy](#policy), step 2) but its `pass` routes (a client's
connectivity probe), forwarded uninjected, and a brokered claim's code
exchange, which the broker makes itself with the host's verifier (or a
device login's real code and verifier), its device login's user-code
and poll calls, which the broker makes itself with the real handle, or
its refresh with the instance's refresh phantom, which the broker
answers itself ([Brokered login](#brokered-login)), so no other login,
no refresh and no revoke from a sandbox reaches the provider through
the broker.

### WebSockets

A claim opts routes into WebSockets with `websocket`
(`Pinned::websocket`: `GET` routes of its scopes, intercept mode only;
`chatgpt`'s `GET /backend-api/codex/responses`). `head::read_upgradable_head`
takes a WebSocket handshake (`RequestHead::websocket`: an HTTP/1.1 `GET`
with no body and no `Expect`, one `Upgrade` naming only `websocket`,
`upgrade` among its `Connection` tokens, one `Sec-WebSocket-Key` and
one `Sec-WebSocket-Version`) and refuses any other upgrade, as
`head::read_head` refuses every one everywhere else (base-URL mode, the
LFS listener, cache hosts): a `400` `protocol upgrades are not brokered`
(`HttpError::Upgrade`), the connection closed. A handshake to an auth
host, or whose route isn't one the claim's `websocket` lists
(`route::upgrades`: the scope route `route::scope_of` matched), gets
that same refusal before policy.

Any other handshake is a call like any: the guards, `policy::decide`
(scope, ask, injection; a phantom where it shouldn't be is a leak), the
token renewed when due and the real value in the slot. `Service::forward`
sends it with `Upstream::upgrade`: the tool's fields as for any call (so
every `Sec-WebSocket-*` field as sent, a `permessage-deflate` offer
included), `Connection: Upgrade` and `Upgrade: websocket` written by the
upstream client, no body. A `401` is renewed and replayed as any call's.
An answer other than `101` is relayed as any call's (`Respond::write`,
masked) and closes the connection; a `101` naming a protocol other than
`websocket` is a bad response, a `502`. A `101` is answered
(`switching_head`) with its status and fields as received, masked as
any answer's, minus hop-by-hop ones, those the response's `Connection`
names and `Content-Length`, plus `Connection: Upgrade` and `Upgrade:
websocket`. `Service::switched` then writes the call's `access.log`
line (status `101`) and hands both TLS connections to `websocket::pump`.

`websocket::pump` relays bytes, never frames: nothing is parsed,
decompressed, masked or scoped per message. One thread polls both
sockets, nonblocking, and drives each TLS by hand (`websocket::Tls`). A
side is read only once what it sent last was handed to the other's TLS,
so a side that stops reading stops the other being read, and nothing is
held past one 16 KiB chunk per direction and rustls' bounded buffers.
Bytes the broker read past a head (the client's after its handshake,
the upstream's after its `101`) go first. Either side closing
(`close_notify`, an EOF, an error) ends both once what it sent is handed
on. So does the upstream's idle bound (`upstream::Timeouts::idle`, 5
min, a call's bound on one read) passing with no byte either way (a
session where only one side talks stays up), and `websocket::MAX_SESSION`
(1 h) from the switch, however busy the session: policy is decided at
the handshake only, so a change to the claim's grants, an ask, the
instance's `access` or the credential applies at the next handshake, at
most that long later. At the end each live side gets a `close_notify`,
its write side shut, then is read and discarded until it closes, all
within `websocket::CLOSE_GRACE` (5 s), so closing with unread bytes
doesn't reset the tail away. At a drain a session is an
open stream like any other: it runs on, its bridge kept, until it ends
or the lame duck's `LAME_DUCK_MAX` (10 min) cuts it
([daemon role](../daemon/role.md#drain)).

A placed instance's handshake carrying a `granted` claim's phantom goes
to its placer as that route's call ([Placed instances](#placed-instances)),
its `Upgrade` and `Sec-WebSocket-*` fields kept and `Connection: Upgrade`
asked. The placer decides, injects and sends it as above; on the
upstream's `101` its `Service::switched` pumps the upstream's TLS against
the `CRED` stream, plain bytes (`websocket::Plain`). The worker writes
its `access.log` line (`relayed`, status `101`), then the placer's `101`
to the tool as received, and pumps the tool's TLS against the same
`CRED` stream, again `websocket::Plain`, under the same bounds: its
upstream client's idle bound and `MAX_SESSION`. Neither end parses a
frame. The session holds one of the instance's relays
(`placed::Slots`) until it ends; either end closing, the placer going
away included, ends the `CRED` stream and with it the other side, and a
side that stops reading stops the other being read across both pumps
and the link's flow control. Any other answer from the placer is
relayed as any relayed call's and closes the connection.

### Cache hosts

A cache host is a registry host the instance's `caches` binds
([package cache](../daemon/package-cache.md#wiring)) that no intercept
claim takes; an instance with no claim at all has them too. Admitted
that way, its connection goes through the same leaf and handshake, then
`Service::serve_packages` hands the plaintext stream to
`packages::Cache::serve` with the service's upstream client (`Dial`:
the one claims use, through `Fetch`). Neither policy nor phantoms apply
there: the cache injects nothing and keeps only what `keepable` allows.
The `Cache` is one per `Service`, opened at the first cache host's
connection from `daemon_config::package_store` and `[packages] max-gib`
(`Service::packages`); a store that can't be opened is tried again next
time, and meanwhile `packages::pass_through` answers the connection
uncached, each line's `reason` naming why. Each request leaves one
`access.log` line of kind `packages`, its verdict how it was served
(`Served::marker`: `hit`, `stored`, `peer`, `missed`, `passed`). A
placed instance's misses ask the member that placed it first
(`Service::with_peers`, the daemon's `packages::Peers`;
[package cache](../daemon/package-cache.md#fleet)).

## Brokered login

A claim whose pinned `brokered` section (`claim::Brokered`) names a
browser login (`authorize` with its `redirectUri`; `anthropic`,
[providers](providers.md#anthropic)) has its login's front channel go
through the host, when the client opens its URL through the helper's
opener: Claude Code does so through `BROWSER`, which `run` sets to the
opener when the helper is installed (`commands::run::tool_env`) unless
the sandbox sets its own; `run` and `rebuild` warn when the helper is
installed, the instance holds a claim brokering a browser login
(`tool_env::opened_logins`) and the sandbox's `BROWSER` (substituted)
isn't the opener (`tool_env::unbrokered_login`,
[identity](../instances/identity.md#tool-environment)). One naming a
`device` login (`chatgpt`) has the client's device flow brokered
instead, which opens nothing ([Device login](#device-login)); a claim
may name both. Without `BROWSER` and a display it opens nothing and
only prints the URL, whose exchange then has no recorded flow and is
refused.

A claim whose client is registered per login (`brokered.register`)
has its authorize URLs rewritten to devsandbox's own client (below)
and its endpoints are auth routes ([Policy](#policy) step 2); its
registration the broker answers itself with a **phantom client**
(`Action::Register`, `Service::register` over `broker::register`),
nothing sent to the server:

1. **The body**, read whole after the `100 Continue` it asked for, at
   most `exchange::MAX_BODY`; over it, a `Content-Encoding` or a
   `Content-Type` other than `application/json` is a `400` and closes
   the connection.
2. **Checked** (`register::check`) as an RFC 7591 registration of a
   public client with a loopback redirect: a strict JSON object whose
   `redirect_uris` is a non-empty array of `http` URLs on `127.0.0.1`,
   `[::1]` or `localhost` (`register::loopback`: any port and path, no
   userinfo, fragment, backslash, space or non-ASCII byte), else
   `invalid_redirect_uri`; `grant_types`, when given and not empty,
   holding `authorization_code` and nothing but it and
   `refresh_token` (else `authorization_code`, the RFC's default); `response_types`, when given, `["code"]`;
   `token_endpoint_auth_method`, when given, `none`; `client_name`, when
   given, a string. Any other of those is `invalid_client_metadata`,
   each a `400` in OAuth's shape. Metadata it doesn't know is ignored,
   as RFC 7591 has a server do.
3. **The phantom client**: a `client_id` minted with the claim's phantom
   head (`instance::mint_brokered`) and recorded under the claim's
   `minted` as `client_id` (`instance::CLIENT_ID`; `Service::mint_client`:
   one `state.toml` write, or for a placement `Placement::mint`),
   replacing the one an earlier registration minted. As every minted
   phantom it is in the phantom table: in an inject slot it is a
   `leak`, never injected. One that can't be recorded is a `500`.
4. **The answer**: `201` `application/json`, `Cache-Control: no-store`:
   `client_id`, `client_id_issued_at` (now), the accepted
   `redirect_uris` and `grant_types`, `response_types` `["code"]`,
   `token_endpoint_auth_method` `none` and the `client_name` sent
   (`register::answer`). The agent gets no secret. Its `access.log`
   line is `allow`, status `201`, scope `login`.

The instance's host prepares every URL the container
opens (`open::prepare`, [bridges](../helper/bridges.md#opening-urls-kind-open)):
before routing and before any loopback forward, the instance's claims in
`state.toml` (each one's pinned copy, `claim::from_canonical`) that carry
`brokered` are matched (`credentials::instance::brokered`) and the URL is checked
against them (`logins::rewrite`, pure, the host's verifier passed in from
`oauth::random`). First, a claim pinning `browserRefused`
(`credentials::instance::browser_refused`; `chatgpt`) has a URL on, or
near, one of its `authorize` endpoints (matched as below) refused,
naming its hint (`logins::refused_browser`): `` `<kind>`'s browser login
can't be brokered from a sandbox: <hint> ``. Then:

- The URL is on an authorize endpoint when its host (percent-decoded,
  folded as `intercept::fold` does) and its path (percent-decoded) equal
  those of one of the claim's `authorize` URLs; the authority is read
  after any run of `/` and `\` following the scheme, as a browser reads
  it. Any other URL passes unchanged, as does every URL of an instance
  holding no brokered claim. A URL on one of those hosts whose path a
  browser would rewrite (a backslash, a `.` or `..` segment), or that
  equals an authorize path only once case is folded, `//` collapsed, a
  trailing `/` and `;…` segment suffixes dropped, is refused.
- On an authorize endpoint, a URL the client wouldn't make is refused:
  not `https` on its default port, userinfo, a fragment, any parameter
  given twice (keys compared percent-decoded), a missing `client_id`,
  `code_challenge`, `code_challenge_method` or `redirect_uri`, another
  of `open::CALLBACK_KEYS` (`redirect_url`, `callback`), a `client_id`
  other than the claim's (for a client registered per login, the
  agent's client: other than the phantom client the instance's claim
  holds under `minted`, `credentials::instance::phantom_clients`, and
  not a client metadata document's URL, `logins::metadata_client`: an
  `https` URL with a host and a path of more than `/`, no query,
  fragment, userinfo, backslash, `.` or `..` segment, at most
  `logins::MAX_METADATA_CLIENT` (512) printable ASCII bytes, as Codex
  names its client when the server advertises
  `client_id_metadata_document_supported` and never registers), a method
  other than `S256`, a challenge that isn't 43 base64url characters;
  for a client registered per login, a `redirect_uri` that isn't a
  loopback `http` URL (`register::loopback`).
- For a client registered per login, devsandbox's own client is then
  registered at the claim's `brokered.register`, from the host, for the
  URL's exact `redirect_uri` and with its `scope` if any
  (`logins::Register`, the opener's `oauth::browser::register` over
  `oauth::Http::from_host`, bound to `open::REGISTER_TIMEOUT`, 10 s, to
  connect and per read, so a slow server fails well within a placed
  worker's `cred::WAIT`); a failed registration refuses the URL,
  naming the server's error (`printable`). The URL opened is the same
  one with `client_id` replaced by the registered client,
  `code_challenge` by the host's, `resource` by the claim's
  `brokered.resource` (added when absent; with no claim `resource`, the
  URL's is kept), every other byte kept: the `redirect_uri` stays the
  agent's loopback callback, which the opener forwards into the
  container on that same port (`open::forward_loopbacks`; a callback
  forward binds its own port or none, `serve::forwards`, so the redirect
  never differs from the one registered), and the code it delivers is
  useless without the host's verifier. `serve.log` gets `<instance>:
  brokering the `<kind>` login: client_id and code_challenge replaced`.
- Otherwise the URL opened is the same one with `code_challenge` replaced
  by the host's (`oauth::pkce_challenge`) and `redirect_uri` by the
  claim's `redirectUri`, percent-encoded (`policy::percent_encode`);
  every other byte is kept. With no localhost callback left, nothing is
  forwarded into the container, and Claude Code takes the pasted code.
  `serve.log` gets `<instance>: brokering the `<kind>` login:
  code_challenge and redirect_uri replaced`.

A refused URL is never opened: `serve::opens::send` logs `<instance>:
not opening <url>: <why>` and ends it in a `refused` `opens.done`.
A placed instance's URL on one of its claims' authorize endpoints, or
near one, is rewritten or refused by the member that placed it instead
([Placed instances](#placed-instances)).

This guards the client's own login, not a hostile one: a sandbox that
opens a redirector or a look-alike host ending on the provider's
authorize page, or prints such a URL, gets a code bound to its own
challenge. `devsandbox login <kind>` keeps the front channel off the
sandbox.

Each rewrite records a `logins::Flow` (the instance id, the claim kind,
the sandbox's challenge, the host's verifier and, for a client
registered per login, `logins::Client`: the agent's client id the URL
named, the registered client id and
secret, the `redirect_uri` and the `resource` the URL carries) in the daemon's one
`logins::Logins`, made in `serve::daemon` and shared with the `Service`
(`Service::from_host`). A flow lives `FLOW_TTL` (10 minutes), at most
`MAX_FLOWS_PER_INSTANCE` (4) per instance (the oldest dropped, the same
challenge opened again replacing its flow), is taken once
(`Logins::take`, by instance, kind and challenge; another instance's
flow is never returned) and is kept in memory only.

The token exchange is the claim's `brokered.token`, intercepted
(`Action::Exchange`, [Policy](#policy) step 2), served by
`Service::exchange` and `Service::redeem` over `broker::exchange`:

1. **The body**, read whole after the `100 Continue` it asked for, at
   most `exchange::MAX_BODY` (64 KiB; for a client registered per login
   read before policy, `serve::token_body`, so a revocation is told
   apart, [Policy](#policy) step 2; a body it couldn't read is decided
   as no revocation and refused here, naming the credential and scope
   policy resolved, and its `Content-Type` is checked here too); over it, a `Content-Encoding`, or
   a `Content-Type` that is neither the claim's `body` encoding nor its
   refresh encoding (`application/json` for `json`,
   `application/x-www-form-urlencoded` for `form`, parameters allowed;
   `exchange::token_encoding`) is a `400` naming both and
   closes the connection; the body is parsed in the encoding its
   `Content-Type` names.
2. **Checked strictly** (`exchange::check`): a code exchange in the
   claim's `body` encoding (in the refresh one, when it differs, a `400`
   naming the one it must be), a strict JSON object (or a
   UTF-8 form) holding only `grant_type`, `code`, `redirect_uri`,
   `client_id`, `code_verifier`, `state` and `expires_in`, each once;
   `grant_type` `authorization_code` (`refresh_token` is the
   [refresh](#refresh) below; any other grant is refused like the auth
   host, naming `devsandbox login <kind>`: no other grant is brokered),
   `code` and `code_verifier` non-empty strings, `redirect_uri` the
   claim's `redirectUri` (the paste callback) or its
   `device.redirectUri` (the device callback: the exchange is then a
   device login's, [below](#device-login)), `client_id` the claim's, `state` a string,
   `expires_in` a number of seconds. For a client registered per login,
   `client_id` is one of `policy::Exchange::clients` or a client
   metadata document's URL (`logins::metadata_client`; the flow decides,
   step 3), `redirect_uri` a loopback `http` URL
   (`register::loopback`), and `resource`, a string, is taken too. Each
   failure is a `400` naming the field.
3. **The flow**: `Logins::take` with the instance's id, the claim's kind
   and `S256(code_verifier)`. None is a `400` (`exchange::no_flow`: the
   login wasn't opened through devsandbox's opener, a link copied by hand
   or a sandbox `BROWSER` that bypasses it, or its flow expired
   (`FLOW_TTL`), was lost to a daemon restart or was taken by an exchange
   already sent; log in again from the page the tool opens, or
   `devsandbox login <kind>`), and nothing is sent to the provider. Claude Code prints no `error_description`, so the daemon
   raises the same desktop notice as `invalid_grant` (step 5), coalesced
   per instance under its own key. A device login's exchange takes its
   flow by its phantom `code` instead ([Device login](#device-login)).
   A client registered per login needs the flow's `logins::Client`
   (none is a `400`), and its `client_id` and `redirect_uri` must be the
   agent's client and the redirect the flow recorded (else a `400`, the
   flow used up).
4. **The swap**: the body is sent to `brokered.token` in the claim's
   encoding with the flow's verifier for `code_verifier` (a device
   login's: the real code and verifier for the phantoms,
   `Grant::swapped_code`; a client registered per login's: the flow's
   client id for `client_id`, its secret as `client_secret` when the
   server issued one, and the flow's `resource` in place of the one sent,
   dropped when it has none, `Grant::swapped_client`), every other
   field as sent (`Grant::swapped`; JSON re-serialized, a form
   re-encoded), over the service's `oauth::Http` (`Http::post_encoded`:
   its reply bound, `Accept`, `User-Agent`, the public-address check),
   and the reply parsed by `oauth::parse_token_reply`. An unreachable
   endpoint is a `503` with `Retry-After: 30`, an answer that is neither
   a token nor an OAuth error a `502`, both `server_error`.
5. **A provider error** is answered with the provider's status (a `4xx`
   or `5xx`, else `400`) and a rebuilt `{error, error_description}`
   (`exchange::provider_error`), never the provider's body; the host's
   verifier (a device login's real code, verifier and handle; a
   registered client's secret) is masked in it. On a browser login's `invalid_grant` the description says why
   it is likely (`exchange::invalid_grant`): the code wasn't from the page
   devsandbox opened (a link copied by hand can't be brokered) or it
   expired; log in again from the page the tool opens, or `devsandbox
   login <kind>`. The `access.log` line's `reason` says the same, and the
   daemon raises a desktop notice (`credentials`, `Service::notice_login`)
   through the popups' rate limit, coalesced per instance.
6. **Tokens** open a login request ([Permission
   requests](#permission-requests)): the key's credential the login
   target's secret key, scope `login`, the account the claim's
   `brokered.account` fields name in the token response, then its
   `accountClaims` in the claims of the response's `id_token`
   (`exchange::account`: dotted paths, or for a claim paths of whole
   keys, the token parsed as `jwt::parse` does, never verified; the
   strings found joined `, `, escaped; none found reads "an account the
   provider didn't name"; a claim naming neither, as an MCP server's,
   has no account, and the request and its popup name the login's kind
   and instance instead: `a <kind> login from <instance> into
   <credential> (…)`), whether the credential is new, the profile whose
   secret it writes (`LoginAsk::profile`, none for a shared secret), the
   built-in's terms note, what it replaces, and the claim's
   `brokered.hold` as its hold. Its popup and every rendering of it name
   the credential and say which secret it writes
   (`tokens::login_writes`): `new`, `adds profile <P>'s secret, its
   other secrets stay`, `profile <P>'s secret, replaces <what>`, or
   `replaces <what>` for the shared secret. What it replaces is read on
   the home when policy decides the exchange (`policy::exchange`,
   through `Sources::secret`: the file store's record and the
   `credentials.toml` entry, never the sandbox), worded by
   `tokens::replaced` (`<at>` RFC 3339 UTC, the time the policy read it
   deciding the tense):
   - a `static` record: `a pasted token`, or with the entry's
     `expires_at` `a pasted token, expires <at>` / `a pasted token,
     expired <at>`;
   - an `oauth` record with a refresh token: `a login, renewable`, or
     with its `refresh_expires_at` `a login, renewable until <at>` / `a
     login, its refresh token expired <at>`;
   - an `oauth` record without one: `a login, expires <at>` / `a login,
     expired <at>` (its `expires_at`), else `a login, no expiry`;
   - no secret stored: `nothing stored`, shown as `fills an empty
     credential` (`tokens::replacing`);
   - a store that can't be read: `unknown (cannot read the store:
     <why>)`, and the login request still opens.

   A new credential has none, nor has an added secret
   (`LoginAsk::adds`). A refusal to open one (another login pending for
   the same secret) is answered, the tokens dropped. The exchange waits
   for the answer (`Registry::wait_login`):
   - `once`: the tokens are stored before anything is answered
     (`home::store_login`: an `oauth` record with the claim's token URL
     and client id (a client registered per login: the flow's client,
     its secret and `resource`, as `devsandbox login` stores them, so
     the home renews it with devsandbox's client), and an `id_token`
     that parses as a JWT kept as its header and claims in JSON text
     (`OAuthToken::id_claims`, `oauth::id_claims`; no signature, enough
     to mint its phantom again), its `body` the claim's refresh encoding
     (the one the home renews it in), under the name the answer gave or
     the login target's secret key (`home::Expect::New` for a new
     credential, `Expect::Add` for an added secret, `Expect::Replace`
     else); the entry made with the instance's profile, or kept, the
     secret's `broken` and `expires_at` cleared (an added or replaced
     profile secret's in its `for.<P>` table, the credential's own
     fields and its other secrets untouched), the built-in's version
     recorded when it is the shipped one). The `access.log` reason says
     where: `stored as credential <name>`, `stored as profile <P>'s
     secret of credential <name>`, or `stored as profile <P>'s secret,
     added to credential <name>` (`exchange::stored_as`). A replace
     overwrites the whole record, whatever the request said it held (a
     pasted `setup-token` becomes the login's `oauth` record), and
     revokes nothing: the old token stays valid at the provider until it
     expires. A replace is stored only over what the person confirmed:
     under the home's lock and the store's (`Store::renew`),
     `home::store_login` rewords the stored record and the entry at the
     policy's time (`home::Confirmed`), and when that differs from the
     request's (a host `login` or a refresh during the hold) it stores
     nothing and the login is refused, the tokens dropped: "credential
     `<credential>` changed while the login request was pending (it held
     <was>, now <is>): nothing stored, log in again". A new credential
     whose name exists by then, an added secret whose credential is gone
     (never made again) or whose secret exists by then, or a replaced
     one that is gone or changed kind, is refused and nothing is stored.
     A token response with a `refresh_token` then gets the instance a
     refresh phantom for the claim, and one with an `id_token` that
     parses as a JWT an id phantom, each minted with the claim's phantom
     head (`instance::mint_brokered`) and recorded in one `state.toml`
     write under the claim's `minted` (`refresh_token`, `id_token`;
     `Service::mint_login`), replacing the one an earlier login (or
     `run`, for a phantom file: [images and
     features](../instances/images-and-features.md#credential-claims))
     minted, and drops the claim's recorded phantom files filled from a
     login (`InstanceClaim::drop_login_files`): the tool wrote its own;
     `run` keeps them with the claim's phantom at a rebuild
     (`instance::plan`, and `instance::keep_minted` at its final write,
     so one recorded mid-rebuild stays) and `rm` drops them with the
     record. An id phantom is never injected: in an inject slot it is a
     `leak`, as a refresh phantom is. A login whose flow's agent client
     is a client metadata document's URL has that URL remembered on the
     claim for its refreshes, in one more `state.toml` write
     (`InstanceClaim::agent_clients` through
     `instance::remember_client`: once, newest last, at most
     `instance::MAX_AGENT_CLIENTS` (4); `Service::remember_client`),
     kept at a rebuild as `minted` is; it is no phantom (in a slot it is
     a foreign token, never a `leak`), and one that can't be recorded is
     only logged, its refreshes then refused. Then the tool gets `200`
     `application/json`: the provider's JSON object with `access_token`
     the instance's phantom for the claim (a JWT phantom when the real
     token is a JWT, `jwt::phantom`: the real header and claims, `iat`
     now and `exp` the real token's, else now plus `expires_in`, the
     phantom as its marker), `refresh_token` its refresh phantom,
     `id_token` a JWT phantom of the real one the same way with the id
     phantom as its marker (removed when the real one isn't a JWT or no
     id phantom was recorded), every other field kept, any other copy of
     the real refresh token replaced by the refresh phantom, of the real
     id token by its phantom, of the real access token (or an id token
     without one) by the access phantom, a partial copy masked, and the
     host's verifier (a device login's real code, verifier and handle)
     masked (`exchange::answer`). When the login's phantoms can't be
     recorded (the instance's record or claim gone, `state.toml`
     unwritable) the credential stays stored, the daemon's log says why,
     the answer carries no `refresh_token` and no `id_token`, and the
     `access.log` reason says so. A name picked at the answer (`access
     approve --name`) is used only by instances that resolve it: one
     whose `access.<kind>.credential` names another credential keeps
     being refused until its config names the new one.
   - `deny`: `400` `access_denied`, "denied on the home (request <id>)".
   - none while draining: the release refusal with `Retry-After`
     (`asks::released`); none else: `400`, "the login wasn't confirmed
     within <hold> s (request <id>): log in again". The tokens are
     dropped either way.

   The hold outlasts the client's own timeout (Claude Code's 30 s;
   Codex sets none on its exchange): a
   later `once` still stores, so a tool wired to the credential's
   phantom works without logging in again; the answer to a connection
   the client closed is lost.

### Device login

A claim's `brokered.device` names a device login in OpenAI's shape
(`chatgpt`'s, Codex's `codex login --device-auth`: no RFC 8628
`device_code`): its `usercode` and `poll` endpoints and the exchange's
`redirectUri`. A `POST` without a query to either endpoint is
`Action::Exchange` too, for that endpoint (`claim::Endpoint`, policy
decided as for the exchange, but a refusal there that would be a `403`
or `404`, a credential of another kind say, is a `400`: Codex reads
either from a poll as pending and would poll on silently), its body
read as step 1 above but always `application/json`, then served by
`Service::device_code` and
`Service::device_poll` over `broker::device`. Every value the provider
issues for the flow stays on the host; the sandbox gets a phantom for
each, minted with the claim's phantom head and kept in memory only:

1. **The user code**: the body must be a strict JSON object holding only
   `client_id`, the claim's (`device::check_code`); the broker sends its
   own `{"client_id": …}` to `device.usercode`, uninjected, unless the
   instance already holds `MAX_FLOWS_PER_INSTANCE` live flows: then it
   is a `400` naming when the oldest expires (`Logins::device_full`,
   `device::full`), the provider not asked, and no flow is ever dropped
   for a new one. A `2xx`
   answer must name a `device_auth_id` and a `user_code` (or Codex's
   `usercode`), else it is a `502`; the tool gets it with
   `device_auth_id` a phantom handle, every other field (the user code,
   a string `interval`) as sent and any copy of the real handle masked
   (`device::code_answer`), and the flow is recorded
   (`logins::DeviceFlow`: instance, kind, both handles, the user code).
   Any other answer is rebuilt: its status (a `4xx` or `5xx`, else
   `502`) and only the provider's `error` code when it is a plain one
   (`error`, or `error.code`, up to 64 of `a-z`, `0-9` and `_`), else
   `{}` (`device::passed`), so nothing else the provider wrote reaches
   the sandbox; Codex reads no such body, and falls back to its browser login on a `404`,
   which the opener then refuses. The user types the code on the
   provider's page in any browser; nothing is opened or rewritten.
2. **The poll**: a strict JSON object holding only `device_auth_id` and
   `user_code` (`device::check_poll`). The handle must be a flow of this
   instance and kind (`Logins::device`): another instance's is a `400`
   `leak` (`foreign` in `access.log`), another claim's of this instance
   too (`other-claim`), any other value (the provider's
   own handle, an expired flow) a `400` naming the login to run
   (`device::unknown_handle`), and neither is sent. Its `user_code`
   must be the flow's. The broker sends the real handle and the user
   code (`device::poll_body`). A `2xx` must name `authorization_code`
   and `code_verifier` (else `502`): the tool gets both as phantoms,
   `code_challenge` as the phantom verifier's S256, every other field
   as sent, the real code, verifier and handle masked
   (`device::poll_answer`), and the flow keeps the four
   (`logins::Issued`, `Logins::issue`); a second successful poll is
   answered with the first pair, the one kept. Any other answer is
   rebuilt as in step 1, the real handle masked: Codex polls again on a
   `403` or `404` and reads no body.
3. **The exchange**, to `brokered.token` with `redirect_uri` the
   device callback, is the exchange above but for its flow: taken once
   by its phantom `code` (`Logins::take_device`), another instance's or
   claim's being a `400` `leak` and none a `400` naming the login to run
   (`device::unknown_code`), with nothing sent; its `code_verifier`
   must be the flow's phantom verifier (the flow is used up either
   way). The flow is used up before the exchange is sent, so an
   unreachable provider, its error or a refused login request means a
   new login. The real code and verifier are swapped in, and the provider's
   `invalid_grant` passes with its own description, the real values
   masked, and raises no notice: no link was opened.

A flow lives `DEVICE_TTL` (16 minutes: Codex's 15-minute poll loop,
`logins::CODEX_POLL_LIMIT`, and a minute's margin), its clock restarted
when its code is issued so a code issued late can still be exchanged,
at most `MAX_FLOWS_PER_INSTANCE` live per instance (step 1), in the
daemon's one `logins::Logins` beside the browser flows: the instance's
own host's, as its exchange is. Each call leaves one `access.log` line
(`scope` `login`): the user code `allow`, a pending poll `allow` (`a
device login's poll, still pending (<status>)`), an issued one `allow`,
any other answer `refused` naming its status.

### Refresh

A `refresh_token` grant to the same endpoint, in the claim's refresh
encoding (`brokered.refreshBody`, else its `body`: `chatgpt`'s code
exchange is a form, Codex's refresh JSON; the same body rules as step
1, a refresh in the other encoding a `400` naming the one it must be),
is answered by the broker itself and never forwarded
(`Service::refresh`). Policy decides it before the body is read, as any
request to the endpoint (`policy::exchange`, [Policy](#policy) step 2),
so its refusals answer a refresh as they answer a login, `403`
`unauthorized_client` with no body read: a credential of the login
target's name that is another kind's, or for a profile-less instance
isn't granted to it (`a <kind> login or refresh is for credential
<name>, which …`, naming `access.<kind>.credential` and
`profiles`), several granted, an `access.<kind>.credential` naming
another kind's, an unapproved claim version. A login would be refused
the same way, so none of them tells the client to log in again. The
refresh uses the refresh target, never the login target: a refresh
from profile P renews the secret P resolves to, a shared one included.
Then:

1. **Checked strictly** (`exchange::check`, `Checked::Refresh`): only
   `grant_type`, `refresh_token`, `client_id`, `scope` and
   `refresh_reason` (a client registered per login: and `resource`, a
   string, read for nothing), each once; `refresh_token` a non-empty
   string, `client_id` the claim's (registered per login: one of
   `policy::Exchange::clients`, the instance's phantom client or an agent
   client a confirmed login named), `scope` a string (Claude Code sends its
   scopes; the answer's are the record's), `refresh_reason` a string
   (Codex's: `proactive_expiry`, `scheduled`, `unauthorized_recovery`
   or `forced`), read for nothing. Each failure is a `400` naming the
   field.
2. **The holder** (`policy::refresh_holder`, over the `state.toml` the
   request was decided on): the `refresh_token`, by its marker as in an
   inject slot, must be the claim's refresh phantom in this instance's
   record (its `minted` `refresh_token`). The claim's access phantom, or
   another of its minted ones, is refused (`own`); a phantom of this
   instance's other claims (`other-claim`) or of another instance
   (`foreign`), minted or not, is a `leak`, `400` `unauthorized_client`,
   as in an inject slot;
   anything else (a real token, a phantom a later login replaced, none
   minted) is refused. A refused one is `400` `invalid_grant`
   (`exchange::refresh_refused`) naming `devsandbox login <secret>`,
   the login target (the secret a login from this instance writes,
   `<credential>@<profile>` included); a `leak` names nothing to do.
   `invalid_grant` is what has the client log in again.
3. **The login behind it**: no refresh target (nothing resolves: a
   login would make a new credential or add a profile's secret) is
   `400` `invalid_grant`, "no `<kind>` credential is granted to this
   instance any more", naming `devsandbox login <secret>` as step 2
   does. The refresh target is read through the service's `Renewer`
   (`Renewer::current`, [Renewal](#renewal)), which renews the real
   token first when it is due. It must be an `oauth` record with a
   refresh token and the claim's `clientId` (registered per login: the
   claim's `brokered.token` as its token URL, the client being whichever
   devsandbox registered for that login): a pasted token in its place
   (or any other record), a removed secret, or a renewal the provider
   refused is `400` `invalid_grant` naming `devsandbox login
   <secret>`; an unreachable provider is the renewal's `503` with
   `Retry-After: 30`, an unusable store its `503`, neither naming a
   login.
4. **The answer** (`exchange::refreshed`, over the record
   `Renewer::current` returned): `200` `application/json`,
   `access_token` the instance's phantom for the claim (a JWT phantom
   when the current real access token is a JWT, `jwt::phantom`: its
   header and claims, `iat` now and `exp` its own, else now plus
   `expires_in`, the phantom as its marker), `refresh_token` the same
   refresh phantom, `id_token` (only when the record keeps `id_claims`
   and the instance holds an id phantom for the claim) a JWT phantom
   minted from those claims with the id phantom as its marker, `iat` now
   and a life of the claims' own `exp` less `iat`, else the access
   token's, `token_type` `Bearer`, `expires_in` the real access token's
   remaining life (its `expires_at` less now; omitted without one) and
   `scope` the record's. A plain phantom stays as it is (`anthropic`'s
   answer is the two phantoms and the record's life and scope); a JWT
   phantom is re-minted with fresh times and the same marker, so the
   phantom table is unchanged and nothing is written to `state.toml`.

The entry and the secret are the broker's own host's, as for an
injected call: on a host holding no entry, none resolves (`invalid_grant`
naming `devsandbox login <kind>`); holding the entry but not the secret,
the secret reads as removed (`invalid_grant` naming the credential).

Each exchange or refresh leaves one `access.log` line (`scope`
`login`): `allow` (stored, its `credential` the stored name; or a
refresh answered, `reason` `a refresh, answered with the instance's
phantoms`, `phantom` `own`, `refreshed` when the home renewed the real
token), `denied`, `pending` (timeout or drain), `refused` (the body,
the flow, a provider error, a refresh's token or login), `leak` or
`error`, with `request` and `decided` once a request was opened. Never a
token, code, verifier or phantom.

### Placed instances

A placed instance's logins and the calls needing its credential live on
the member that placed it, its placer, where the user and its store
are: the flow the opener records, the exchange that needs it, the login
request, the stored tokens, the refresh grants answered from them, the
credential a call is injected with, the fences, the asks, the LFS
handles and their `access.log`. Its worker's broker keeps none of it
(the decisions: [logins](decisions.md#placed-logins-on-the-placer),
[calls](decisions.md#placed-calls-split-on-the-worker)).

- **What goes**: on the worker, `Service::request` sends to the placer
  every request of a placed instance's claim (`policy::placed`: its
  record carries a placement id, `Instance::placement`, or the claim a
  state) to one of its claims' auth upstreams but a
  `pass` probe (`policy::pass_route`), a registration on its
  claim's `brokered.register` (`policy::registers`), or a `POST` to a
  registered client's `brokered.token` (`policy::exchanges`), whatever the
  claim's state (a body over `exchange::MAX_BODY`, 64 KiB, under
  `Content-Length` is a `413` there and never sent), after the head is read, the WebSocket,
  browser and `Host` guards passed and `state.toml` read; every call
  policy decides `Action::Relay`, a call carrying a `granted` claim's
  phantom in one of its inject slots, or a bare or replaced one ([Policy](#policy), step 4), an LFS
  batch included; and every request on its LFS listener, after the
  browser and `Host` guards and the listener check
  (`Service::lfs_request`, [git](git.md#lfs)). For a
  placed instance's claim no body is read before policy (a GraphQL
  document, an LFS batch, a presence or fork body, a push's command
  list alike): the worker runs
  policy's steps to the phantom on the head alone, the same steps a local
  instance's call runs, so the leak checks hold there and a call with its
  phantom in an inject slot is never sent upstream from the worker. A
  phantom anywhere else (another header, the URL, the body) goes as is,
  never swapped, as a local instance's. Everything else is decided and
  sent from the worker as a local instance's: a call without the phantom
  in a slot goes uninjected, through its package cache where a cache host
  takes it, and under a `none` claim a call with it is refused naming
  `devsandbox login <kind>` on the placer. A WebSocket handshake carrying
  a `granted` claim's phantom goes as its route's call, and after the
  placer's `101` its stream carries the session ([WebSockets](#websockets)).
- **How it goes** (`Service::relay`): `CRED`'s `call`, or `lfs` for a
  request on the LFS listener (`placed::To`;
  `fleet::cred_call::relay`, [fleet](../daemon/fleet.md#cred)), opens a
  stream to the member whose fleet root holds the instance's config
  (`fleet::packages::placer`) and, once answered `{"ok": true}`, the
  request follows as `placed::head` writes it: the head as read, its
  framing as `Content-Length` or `Transfer-Encoding: chunked`, `Expect:
  100-continue` when the tool sent it with a body, and `Connection:
  close` (`Connection: Upgrade` for a WebSocket handshake, its `Upgrade`
  kept); one that wouldn't fit the placer's head parser once rewritten
  (`placed::fits`: `head::MAX_HEAD`, `head::MAX_HEADERS`) is a `431` on
  the worker, never sent. An instance has at most
  `placed::MAX_RELAYS_PER_INSTANCE` (16) calls relayed at once
  (`placed::Slots`, keyed by its `instance_id`); past it a call is a
  `503` with `Retry-After` naming the cap, so a sandbox can't hold the
  link's streams. With `Expect`, the worker waits for the placer's first answer:
  its `100 Continue` goes to the tool and the body follows, a final
  answer goes instead and the body is never read. The body streams as
  the tool sends it (`placed::send_body`, a chunked one chunked again),
  never held whole: the placer's broker applies its own caps as it
  reads. The worker gives the body `placed::BODY_DEADLINE` (10 min) of
  reading from the tool in all (`placed::Budget` over `placed::Bounded`;
  the time it waits on the placer, an ask's hold included, isn't
  counted), else a `408`. A request on the LFS listener, an object of
  any size, gets `placed::LFS_BODY_DEADLINE` (2 h) in all instead and
  `placed::PLACER_WAIT` (30 s) per read, else a `408` too, on both ends
  (`Service::lfs_request` arms its stream the same way). A tool's body that breaks its framing is
  refused on the worker and the stream reset; a placer that stops
  reading it is answered from what it sent. Then the worker half-closes
  the stream and the placer's answer is streamed to the tool as it
  comes. Until the placer's final answer starts the worker writes the
  body and reads (a `100 Continue` included) with no timeout of its
  own: the placer may hold the call for several asks in turn, and
  a held push's pack isn't read until it decides, so the worker's write
  waits on it; the placer's holds and the stream's end with its link
  bound that. The relayed head's write and each read once the answer
  has started are within `placed::ANSWER_WAIT` (`claim::MAX_HOLD_SECS`
  and the upstream's idle bound, `upstream::IDLE`); the connection
  closes after it.
- **The placer down**: one it can't reach (no link nor route, a stream cut
  before its answer, nothing answered), or whose broker isn't up yet (its
  `ok: false` marked `retry`), is a `503` with `Retry-After: 30`
  (`placed::RETRY_AFTER_SECS`), the reason and what goes through it
  (`a login`, `a credentialed call`, `an LFS transfer`: `placed::LOGIN`,
  `placed::CREDENTIALED`, `placed::LFS`) in its body; any other `ok: false` a `403`
  naming its why. Both in the claim's shape (OAuth's for an auth host).
  A request with a body unread closes its connection. The calls the
  worker keeps go on. The worker's `access.log` has exactly one line per
  relayed call: `relayed` with the placer's status (a WebSocket
  session's at its `101`), the refusal, or
  `error` when the tool's end fails (its body cut short, its connection
  gone before an answer reaches it).
- **On the placer**: `Service::serve_placed` serves the one request on
  the `CRED` stream as `Service::request` does an intercepted one, its
  host the call's upstream (as `Service::lfs_request` does one on the
  LFS listener for `lfs`), its caller the placement (`<machine>/<instance>`,
  the placement id as `instance_id`), and its records
  `state.toml`'s plus one per settled placement with claims, but one
  whose key names an instance of this host, which isn't served and is
  logged (`Service::load`; `rename` refuses a `/`)
  (`placed::Placement::records`, `fleet::cred_call::record`: the claims
  the placement keeps, its profile, its repos as the fence, its root as
  the config root, the id as incarnation, the worker's LFS listener as
  its `Intercept::lfs`; no claim state and no `placer_access`, so its
  own home and config's `access` read).
  Everything above then runs there as for a local instance: the guards
  again, policy (so a phantom of another placement or of its own
  instances is a `leak`), its credential, the repo fence from the
  placement's repos and the config's (`github::Live` with its own
  token), the org fence, the asks (keyed by the placement id, shown as
  `<machine>/<instance>` in its popups and pending list, the call held on
  the worker's stream), the injection, the masked answer, never cached;
  the exchange with the placer's flow, its login request, its store, the
  refresh grants and device polls, the registrations, and a login's
  minted phantoms and a registration's phantom client are recorded on
  the placement (`Placement::mint`,
  `placements::PlacedClaim::minted`), never in `state.toml`; `CRED`'s
  `state` pushes `minted` to the worker, which adopts it into its record
  (`cred_state::apply`), so its own leak check knows those phantoms and
  a `rebuild` sends them again. A login's agent clients are recorded on
  the placement too (`Placement::remember_client`,
  `placements::PlacedClaim::agent_clients`) but stay on the placer:
  `state` never pushes them, only the placer's policy reads them, and a
  re-wiring of the same phantom keeps them (`wiring::answer`). A call the worker sent wrongly is decided
  there again: one without the phantom goes uninjected. A `pass` probe is
  a `400` there. An injected LFS batch is rewritten into its own
  `lfs::Store`, owned by the placement, the actions pointed at the
  worker's LFS listener, and an `lfs` stream is served from that store
  ([git](git.md#lfs)); a placement whose wiring named no LFS listener
  has such a batch refused before it goes upstream. A WebSocket handshake is switched as a local one's, the `CRED` stream
  its client side ([WebSockets](#websockets)). A refusal there that names a command says it runs on
  the placer (`policy::on_placer_todo`, through `Sources::for_placement`
  and `Context::on_placer`): `devsandbox login <credential> on the member
  that placed this sandbox`, a config or `credentials.toml` edit; a
  pending ask's `do` is "devsbd access wait <id>, then retry; on the
  member that placed this sandbox: devsandbox access approve <id>", the
  wait relayed there (*Waiting in the container*). The stream's reads are
  bounded by `placed::PLACER_WAIT` (30 s) each and, from the head on,
  `placed::BODY_DEADLINE` of reading in all (`Wire::Placed`), so an ask's
  or a login request's hold isn't counted; its writes by
  `placed::BODY_DEADLINE` each, as a local broker's answer waits on a
  slow tool. The head and body caps are the broker's own, and what the
  worker sent past what was read is drained (up to `placed::DRAIN_LIMIT`,
  the largest body the broker reads whole and a head) before the close.
  Its `access.log` lines name the placement. Its kept *this instance*
  answers, keyed by the placement id, are forgotten when the placement's
  entry is dropped (a failed run's settle, an `rm` typed there:
  `placements::settle` and `placements::remove` return the ids,
  `answers::forget_instance`).
- **Opens**: `open::prepare` on the worker sends a URL on (or near) an
  authorize endpoint of one of a placed instance's claims, brokered or
  `browserRefused` (`logins::on_authorize`), to the placer over
  `CRED`'s `open` (`fleet::cred_call::open_on_placer`) instead of
  rewriting it. The placer refuses one off its claims' authorize
  endpoints (`logins::on_authorize` over the placement's claims), else
  rewrites or refuses it (`open::broker_login`), recording the flow under
  the placement id, and answers the URL. The worker refuses an answer on
  one of its claims' authorize endpoints that is the URL it sent, or
  still carries a loopback callback (`open::loopback_ports`), and routes
  any other as any open:
  `open.deliver` to the member the user last attached from, usually the
  placer ([fleet](../daemon/fleet.md#opening-urls)). A refusal, or a
  placer the worker can't reach, refuses the open with why. Any other URL
  is prepared on the worker as a local instance's.

## Renewal

An OAuth record with a refresh token is renewable: `Renewer` (one per
`Service`, shared by every connection thread) renews it behind the
phantom with RFC 6749 §6's `refresh_token` grant (`refresh`: `grant_type`,
`refresh_token`, `client_id`, the record's `client_secret` when it has
one (a client registered at a browser login, posted as
`client_secret_post`) and its `resource` when it has one (RFC 8707,
from a browser login) posted to the record's `token_url` in
the record's `body` encoding over `oauth::Http`, the public-address
check on; a form unless a brokered login stored its claim's refresh
encoding, JSON for `chatgpt` as Codex posts it, `Http::token_encoded`),
so the tool never sees the token change:

- **Ahead of expiry** (`Renewer::token`): within `MARGIN` (10 minutes,
  longer than the upstream client's 5-minute idle bound, so no call
  outlives its token) of `expires_at` (for a JWT access token, the
  earlier of its `exp` and `expires_in`, `TokenSet::into_record`, so the
  record is due when the JWT phantom a client refreshes by nears its
  end). A record not due is read without a
  lock.
- **At a refresh grant** the broker answers ([Refresh](#refresh),
  `Renewer::current`): the same check as ahead of expiry, the whole
  record returned for the answer's lifetime and scope.
- **After a 401** (`Renewer::after_401`), unless this process renewed it
  within `RECENT` (60 s): then the token is new and the 401 is about
  something else. If the stored token is no longer the one that got the
  401 (another call or a login replaced it), that one is replayed with no
  refresh.

One refresh at a time per secret: a mutex per secret key in the
process (`Renewer` is keyed by `<name>` or `<name>@<profile>`), then
the store's file lock (`Store::renew`) held across the call, so a
concurrent `login` or a second daemon in a handoff waits instead of
spending a refresh token GitHub rotates. Under both, the record is re-read
and renewed only if still wanted. The new record (`refresh::renewed`)
replaces the old in one atomic write: the new access token and expiry,
and the new refresh token with its expiry, or the old ones when the
provider sent none; the `client_id`, `client_secret`, `body` encoding
and `resource` are kept; and the `id_claims` of
the answer's `id_token` when it is a JWT (`oauth::id_claims`, the token
itself never stored), else the old ones. `chatgpt`'s refresh token
rotates at every renewal: the lock is what keeps a second renewal from
spending the one the first replaced.

A renewal that fails answers the call, the provider's error text with
the record's access and refresh tokens and its `client_secret` masked
(`refresh::refresh`):

| failure | answer | broken |
|---|---|---|
| the provider refused (`invalid_grant`, any error but the transient ones) | `403` naming `devsandbox login <credential>` | yes |
| unreachable, `temporarily_unavailable`, `server_error`, `slow_down`, a reply that isn't a token | `503` with `Retry-After: 30` | no |
| the store can't be read or written | `503` | yes |

`credentials.toml` carries the mark on the renewed secret: the entry's
`Entry::broken` for a shared secret, its `for.<profile>` table's
(`ProfileSecret::broken`) for a profile secret (`at`, RFC 3339 UTC,
and a one-line `reason`), set by `home::mark_broken` only if unset, so
the first reason stays; a successful renewal (`home::clear_broken`) or
a `login` of that secret clears it. It refuses no call: it
is for `access ls`.

## Expiry

Every injected call that gets an answer goes through
`Service::track_expiry`. With a pasted secret (`Fresh::pasted`), the
response header the approved claim's `tokens.expiry` names (GitHub's
`github-authentication-token-expiration`) is read
(`tokens::captured`) and, when it differs from the injected secret's
`expires_at` (`Injection::expires_at`: the entry's for a shared secret,
its `for.<profile>` table's for a profile secret), recorded there
(`home::set_expires_at`; a failed write is logged, the call answered
either way). The secret's end is that, or an OAuth record's refresh token's expiry (`Fresh::ends`,
`tokens::ends_at`). Within 7 days of it the daemon shows a desktop
notice (through the broker's popup path, *Popup* below, with no key)
naming `devsandbox login <credential>`, at most once per secret key
per UTC day
(`tokens::Notices`, in memory): the broker sees every call a credential
serves, whichever instance makes it. `access ls` shows the same end and
warns 14 days ahead ([credentials CLI](../../reference/credentials-cli.md#access-ls)).

## Permission requests

An `Action::Ask` holds the call on its connection's thread (each
bridged connection has its own, so only that connection waits) while a
request waits in `asks::Registry`, the daemon's one (`Shared::new`
makes it over `state.toml`'s dir, the broker's data dir; `daemon::run`
hands it to `Service::from_host` and, for the bridges' worker, to
`Host::start`):

- **Ids**: `R-` and 12 Crockford base32 characters, 60 bits from the OS
  random source (`asks::fresh_id`): unguessable to another instance,
  and never a credential name, which has no uppercase letter.
- **Join**: a call whose key matches an unanswered request joins it, a
  retry included, and extends its hold to the joiner's; another repo or
  scope is another request.
- **Cap**: an instance with `MAX_OPEN_SCOPE_ASKS` (3) scope requests
  still in their hold, or `MAX_OPEN_PRESENCE_ASKS` (1) presence ones
  (counted apart), gets a new one of that kind refused at once, `403`
  `pending`, "another request pending for this instance: <id>" naming
  the oldest, no request raised. Login requests count toward neither.
- **Answers** (`Registry::decide`, `asks::Answer`): `once`, `instance`
  (this instance, until its `rm`), `always` (a rule), `deny`. A presence
  request refuses `always` (`asks::BadAnswer`, left unanswered); its
  `instance` and `deny` cover its route and target only. The
  answer is kept first (`asks::remember`, under the registry's lock):
  `instance` and `deny` as an entry in `access.json`
  (`credentials::answers`, one per key: a later answer replaces it),
  `always` as a rule appended to the credential's `rules` in
  `credentials.toml` (`home::Rule`: the key's scope and repo, the
  instance's sandbox, the request id, and the profile when the key is a
  profile secret's, `<name>@<profile>`); a failed write leaves the
  request unanswered.
- **Hold**: `Registry::wait` blocks for the ask's `hold`. Every answer
  but `deny` wakes the waiters through: each decides again (`state.toml`
  reread, the body read before policy reused) with its key answered for
  that call (`asks::Grants`, the `Sources::granted` behind
  `serve::Files`), so a call needing several asks goes through them in
  turn. `deny` refuses `403` `denied`, "denied for this instance
  (request <id>)", naming `devsandbox access revoke <id>`; a kept deny
  refuses the instance's later matching calls the same way at once, so
  an agent stops retrying. A hold ending unanswered refuses
  `403` `pending`, "scope `<scope>`[ on `<repo>`] of credential
  `<credential>` needs permission: request <id> is pending"; a presence
  one, "`<METHOD path>` on `<target>` (scope `<scope>`[ on `<repo>`] of
  credential `<credential>`) needs a person's permission each time:
  request <id> is pending". Every `pending` refusal naming a request
  (`asks::pending`) has the `do` "devsbd access wait <id>, then retry; on
  the host: devsandbox access approve <id>", so an agent waits for the
  answer (*Waiting in the container*) instead of reading a failure.
- **Late answers**: a request no call waits on stays listed
  (`Registry::pending`) for `LATE_GRANT` (5 min) past its hold, then is
  dropped. A `once` then becomes a one-shot grant: the instance's next
  call with that key within `LATE_GRANT` takes it (`Registry::granted`)
  and goes through unheld; the other answers are kept as above.
- **Login requests** (`Ask::login`, an `asks::LoginAsk`: the account the
  tokens belong to, whether the credential is new, the profile whose
  secret it writes, the claim's terms note, and for a replaced secret
  what it holds, [Brokered login](#brokered-login) step 6) stand for
  tokens a sandbox's login brought back, held in memory by the brokered
  exchange that opens it ([Brokered login](#brokered-login)). Its key's
  credential is the login target's secret key (`<credential>` or
  `<credential>@<profile>`), its scope `login`. It is answered only
  `once` or `deny` (`instance` and `always` refuse with
  `asks::BadAnswer`, left unanswered), and `once` on a new credential
  may carry the name of the one to create (`Registry::decide`, checked
  by `credentials::check_name`, and refused when `credentials.toml` has
  it, can't be read, or another open login request targets it; a name on
  any other request or answer is a `BadAnswer`, an added profile
  secret's saying it adds a secret to that credential and takes no
  name). The opener reads the answer and the name through
  `Registry::wait_login` (`asks::LoginAnswer`). Neither answer is kept
  (`asks::remember` writes nothing), so no rule, kept answer or late
  grant ever answers one. It never joins nor is joined: while one for a
  secret (as its target or the name it was given) is unanswered, or
  answered with its waiter not yet woken, another for that secret is
  refused at once, `403` `pending` (`anthropic` and `anthropic@personal`
  are two secrets, so two profiles' logins may be pending at once once
  the credential exists; with none yet, both target the same new
  credential and the second is refused as pending until the first is
  answered): from the same instance "another login pending for
  credential `<credential>`: <id>", from another "another sandbox's
  login for credential `<credential>` is pending: retry once it's
  answered", with no id. It has no late window: when its hold ends
  unanswered it is gone (its answer, like any, stays readable by `access
  wait` for `LATE_GRANT`), and a drain releases it like any held call.
- **Waiting in the container**: `devsbd access wait <request>
  [--timeout SECS]` (the `access-wait` control op,
  [protocol](../helper/protocol.md#control)) is how an agent refused
  `403` `pending` waits for the answer before it retries. The bridge
  hands it to `asks::serve_wait` with its own instance's id, never
  through `dispatch`: no `dispatcher` or `inbox` allowance is needed,
  and only that instance's requests are found (`Registry::wait_answer`,
  keyed by id and instance id), so another instance's id reads as
  `unknown`, the same as none. A placed instance's bridge
  (`Instance::placement`) relays it instead to the member that placed
  it over `CRED`'s `wait` (`SinkHooks::wait_on_placer`,
  `fleet::cred_call::wait_on_placer`,
  [fleet](../daemon/fleet.md#cred)), whose `asks::serve_wait` runs with
  the placement id, where its asks are, at most
  `cred_call::MAX_WAITS_PER_PLACEMENT` (8) at once per placement. The
  worker answers it itself, with why: `no-host` (75) for a placer it
  can't reach or one that refuses retryable (its broker not up, the cap
  reached), `denied` (77) for any other refusal, `failed` (1) when the
  record names no placer to ask. The wait is no waiter of the request: a
  `once` answered while no call is held still leaves its one-shot grant
  for the retry. Every answer is kept for `LATE_GRANT` after it is given
  (`Registry::decide`), so a wait started after the answer still reads
  it. The wait lasts up to `MAX_WAIT` (300 s, the default), pinging
  every 30 s, and prints `once`, `instance`, `always` (exit 0), `deny`
  (3; a deny from the popup too), `pending` (4: the timeout passed, or
  the daemon is draining) or `unknown` (5: no such request for this
  instance, or it expired).
- **Changes**: `Registry::on_change` sets the hook every open, join,
  answer and waiter leaving calls, outside the registry's lock, and a
  request dropped past its late window: by whichever call locks the
  registry next, else by `Registry::prune`, which the host poll
  (`serve::host`) calls every pass. The daemon's hook
  (`daemon::publish_access`) flags `access.changed` for `access`
  subscribers, wakes the Inbox mirror and has the notifier close the
  popups of requests no longer pending (`Notifier::retain`,
  [notifications](../daemon/notifications.md#closing)).
- **Inbox mirror**: every request also shows as an ask thread
  (`Kind::Ask`, [Inbox model](../inbox/model.md#threads)), so every
  client lists it. The hook only wakes the daemon's `serve-asks` thread
  (`daemon::mirror_asks`; wakes coalesce), so neither a held call's
  thread nor anything holding the registry's lock waits on the Inbox's.
  `Shared::sync_asks` reads `Registry::listing` (the pending requests and
  the answers given within `LATE_GRANT`, under one lock; `None` while
  draining) and runs `ops::ask_sync`, which writes nothing once the
  daemon is draining (`Shared::draining`, rechecked under the Inbox's
  lock, never the registry's): a new request opens a thread owned by its instance
  (`daemon::access_ask`: titled and worded by
  `commands::access::request_text`, with no line on held calls, which
  change as calls come and go), one gone from the list closes with its
  answer when the listing has it, else `expired`. The hook is set before
  `Registry::load`, so the first sync runs at startup, where a login
  request (memory only) closes `expired`. The store's write wakes the
  `serve-watch` thread, which flags `inbox.changed`. The thread takes no
  answer of its own: `access.decide` (from the CLI or the dashboard's
  buttons on the thread) answers, and the next sync closes it.
- **Popup**: the call that opens a request (`Ticket::opened`, never a
  join) raises a desktop notification (`Service::raise`) keyed by the
  request's id, through the value `Service::with_notify` sets: on
  Linux the daemon's notifier, which shows it over the session bus
  ([notifications](../daemon/notifications.md)), else
  `desktop::notify_desktop`. It's titled "<instance> asks for <credential>
  · <scope>", its body "[on <repo>][, for <target>]" over the line
  "Answer it in devsandbox's Inbox" (`asks::POPUP_ANSWER`), escaped by
  `open::printable` then `exchange::visible` (below), with two buttons (`asks::popup_actions`): "Approve
  once" (`once`) and "Deny" (`deny`), for a scope and a presence
  request alike (`serve::request_popup`). A login request's
  (`exchange::login_popup`; `<writes>` as `tokens::login_writes`
  words it, [Brokered login](#brokered-login) step 6) depends on its
  account: one the provider named puts it in the title, "<instance> logs
  in <credential> as <account>", over "<writes>" and that line, with
  both buttons, but "Deny" only when the account holds an invisible
  formatting character (bidi controls and isolates, zero-width and word
  joiners, the byte order mark, a soft hyphen, tag characters,
  interlinear annotation marks: `exchange::invisible`); a claim naming
  no account gets "<instance> logs in <credential>" over "<kind> login
  (<writes>)", and one the provider didn't name "as an account the
  provider didn't name (<writes>)", each with "Deny" only. Both kinds
  of popup show those characters escaped, `\u{202e}` as
  `open::printable` writes the ones it escapes (`exchange::visible`), so
  a repo, target or account can't reorder or hide what Approve answers.
  When the daemon found a terminal at start (`Service::with_open_inbox`),
  both kinds also carry the spec's `default` action labelled "Open
  Inbox" (`asks::POPUP_OPEN`, last in `asks::popup_actions`): a click
  on the popup opens the dashboard on the request
  ([notifications](../daemon/notifications.md#open-inbox)), and neither
  answers nor closes it.
  Each instance's popups go through a `desktop::RateLimit`, as the cap bounds a burst of asks but not ones
  answered one after another, so it also bounds a sandbox retrying after
  each popup deny.
  ([decisions](decisions.md#answering-from-a-popup))
- **Who answers**: the API, local clients only: `access.pending` lists
  the requests (`api::AccessRequest`: what the sandbox's call chose,
  method, route, repo, a presence request's target and a login
  request's account and note, with control characters escaped by
  `open::printable`), `access.decide` answers one
  ([API](../../reference/api.md#access)); the CLI's `devsandbox access
  pending`, `access approve <request> [--for …] [--name <credential>]`
  and `access deny <request>` are clients of them
  ([credentials CLI](../../reference/credentials-cli.md#permission-requests)),
  and so are the dashboard's buttons on the Inbox's ask thread
  ([dashboard](../dashboard/tabs-and-actions.md#permission-requests)).
  A popup's button is the daemon's own client of `Registry::decide`
  (`Registry::answer_from_popup`, called with the request id and the
  button's key on the notifier's thread): `once` answers `once`,
  `deny` answers `Answer::DenyOnce` (marker `deny-once`, which
  `Answer::parse` doesn't take, so no client sends it), any other key
  does nothing, and a request no longer pending is left alone. Each
  click is one log line naming the request and the answer. `deny-once`
  keeps nothing (`remember`) and leaves no late grant; the held calls
  it wakes are refused `403` `denied` "denied from its popup, for this
  request only (request <id>): a retry asks again"
  (`asks::denied_once`, naming no `access revoke`), and the next
  matching call opens a new request. On a login request it is the
  login's `deny` (`Registry::wait_login`).
  No `inbox.*` user op answers the thread: each refuses it, naming
  `devsandbox access approve|deny <id>`.
  `lent::admit` refuses
  `access.*`, `credentials.*` and a `subscribe` to `access` to every
  peer, under either trust.

Requests but login ones outlive their daemon (`credentials::open_asks`;
a login request is never written, so `Registry::load` never yields
one): every open
or join writes the request (id, instance and sandbox, its `AskKey`,
what the call chose, method, route, when it opened, the end of its
hold) to `asks.json` beside `access.json`, an answer removes it, a late
`once` grant is written with its end and taken only while it is still
in the file (`Registry::granted`: of two daemons sharing the file, one
takes it), and each write drops what expired (`OpenAsks::prune`); the writes run under the
registry's lock, each a read-modify-write under `asks.lock`, as two
daemons overlap during a handoff. `daemon::run` loads the file into the
registry at startup (`Registry::log_to`, then `Registry::load`), ids
unchanged, expired entries left out; a file that doesn't parse is logged
and the registry starts empty (the next write replaces it). A failed
write is logged and leaves the file stale. So a retry of the same call joins
the request, and `access pending`, `approve`, `deny` and `access wait`
reach it, whichever daemon opened it. A held call never moves between
processes: `Shared::drain` first drains the registry (`Registry::drain`,
before the bridges go), which releases every held call with the
`pending` refusal in its claim's shape plus `Retry-After:
<DRAIN_RETRY_AFTER_SECS>` (2; `asks::released`, `decided` `drain`) and
every `access wait` with `pending`. A draining registry then opens,
raises and writes nothing: a call matching a request it holds is
released against that id at once, any other is refused `403` `pending`
with no request, "devsandbox's daemon is restarting: retry this call",
and the same `Retry-After` (`asks::restarting`), so a request the
successor answered is never written back. The retry opens a new
connection, which reaches the successor.

Kept answers live in the files: `serve::Files::remembered` reads
`access.json` per call, as the rules are read with `credentials.toml`.
They end with `rm` (`answers::forget_instance`: every answer kept for
the instance) or `devsandbox access revoke <id>` (the answer, or the
rule, the request left;
[credentials CLI](../../reference/credentials-cli.md#access-revoke)).
A hand-written rule (no `id`) may also name a `profile`; a rule's
fields, all optional but `scope`, each must equal the call's (`repo`
case-insensitively).

## Replaced tokens

A replaced call ([Policy](#policy), step 4) that went upstream injected
records its claim's kind for the instance's incarnation in
`replaced.json` beside `access.json` (`credentials::replaced`,
`daemon_config::REPLACED`): `Service::forward` calls
`Service::record_replaced` once the upstream took the request,
whatever it answers (a `401` and a renewal failing after it included:
the sandbox's login was replaced all the same). A refusal before the
send (no secret, a renewal failing before injection, a broken
credential), a send that failed, and an uninjected call (no credential
granted) record nothing. A placement's call injected on the member that
placed it records nothing either (`Context::on_placer`): no `run` there
reads it. An entry is the instance id, its incarnation and the kind,
never a token or a header; keyed by incarnation, an instance id reused
after `rm` starts with none.

`Service::replaced` holds the (incarnation, kind) pairs this daemon
claimed: the first replaced call of a pair inserts it, then a detached
thread writes the entry under the sibling `replaced.lock`, temp file and
rename (`serve::locked_file`), off the call's path. A failed write is
one log line, the pair kept claimed so it isn't retried per call; a
write over a file that doesn't parse replaces it and logs so, as `rm`'s
and `gc`'s writes warn.

`run`, `rebuild` and `start` read it: for each kind recorded for the
instance's incarnation, wired on it and still granted, they warn that
the sandbox holds its own login and where to revoke it
([lifecycle](../instances/lifecycle.md#build-notes)). The entries end
with the instance: `rm` (`replaced::forget_instance`) and `gc` for an
instance id not in `state.toml` (`replaced::retain`). A rebuild keeps
them, as it keeps the incarnation: the agent's store survives in its
mounted config dir.

## Refusals

`refusal::Refusal` renders the claim's `refusal` shape: `json` puts the
one-line reason at the claim's field (`detail` for sentry; a dotted field
nests) beside a `devsandbox` object (`verdict`, `credential`, `scope`,
`request`: the permission request of a `pending` or `denied` verdict,
`do`); `anthropic` is Anthropic's error object; `mcp` a JSON-RPC error;
`git` the reason as a text body; `oauth` OAuth's error object
(`error`: `unauthorized_client`, `server_error` for a `5xx`, or the
refusal's own `oauth_error`, `access_denied` for a denied login;
`error_description` the reason), the shape every auth host refusal
takes and every refusal policy makes on an auth route (the serve loop's
own there, before policy, keep the claim's). No shape: `json` with `message`. `403`
for policy refusals, held calls' refusals, leaks and an injected call's
upstream `401` or `insufficient_scope` `403`, `400` for
malformed requests, strict paths, auth hosts and auth routes (a leak there too, and
a brokered exchange's refusals but a drained login's `403`), `503` when a file
can't be read or a token endpoint can't be reached, `502` for a failed
upstream.
Never `WWW-Authenticate`.

## `access.log`

`audit::Audit`: one JSON line per request in `access.log` beside
`state.toml` (0600), moved to `access.log.1` once the next line would
take it past 10 MiB (`MAX_BYTES`). Fields: `time` (RFC 3339 UTC),
`instance`, `instance_id`, `incarnation`, `kind`, `credential`, `method`,
`route` (the path before injection, query dropped), `scope`, `verdict`
(`allow`, `uninjected`, `outside`, `refused`, `pending`, `denied`,
`leak`, `error`, `relayed` for a placed instance's login or credentialed
call sent to its placer ([Placed instances](#placed-instances)); for kind `packages`, a [cache host](#cache-hosts)'s
request, `hit`, `stored`, `peer`, `missed`, `passed`), `reason`, `status`, `phantom` (`own`, `bare`, `replaced`,
`other-claim`, `foreign`), `refreshed: true` when the call renewed the token, and for a
held call `request` (its id) and `decided` (`once`, `instance`,
`always`, `deny`, `deny-once` for a scope or presence request denied
from its popup (a login denied there logs `deny`), `timeout`, `drain`), and for a push `refs`: the refs
its presence asks named; a `packages` line also carries `ms` (from its
head read to its answer's end) and `bytes` (what the client was sent). A switched WebSocket's line is
written when it opens (status `101`), nothing at its close. An
intercepted connection closed before any
request (not intercepted, no TLS, a failed handshake) leaves a line
without `method` or `route`, `status` 0. Never a token or a phantom.
Format reference: [credentials CLI](../../reference/credentials-cli.md#accesslog).

## End to end

`commands::run::tests::sentry_through_the_broker_end_to_end_with_docker`
runs the whole path with a real `sentry` (a pinned release in the test
image): the sentry fixture's claim (`tests/fixtures/features/sentry/`,
the claim `features/sentry` ships), `sentry-work` logged in through
`commands::login::login_at` with `--org o` (checked against the mock),
`run` wiring the instance, and a `Service`
with the test CA's roots behind the instance's bridge
(`devsbd::bridge::spawn_brokered`) calling two mocks over TLS:
`sentry.io` (the claim's one private upstream, `Service::with_authority`)
and `us.sentry.io` (`Service::with_private_host`). `sentry issue list`
resolves the org on sentry.io and lists its issues on the region host the
org names; `sentry project delete` is refused at its `never` DELETE,
which reaches neither mock. The org fence: `o` named by its id passes
(the home learning the id from the mock), the account's other org is
refused before either mock sees it, and `sentry org list` shows only `o`
of the two the mock lists. The mocks see only the real token, as
`Bearer`, and `access.log` neither token nor phantom.
`commands::run::tests::gh_through_the_broker_end_to_end_with_docker` does
the same for gh and its repo fence; base-URL mode's listeners, env and
phantom files are `claims_wire_env_files_and_listeners_with_docker`'s,
over the sentry-cli fixture, one of them under a `${devcontainerId}`
volume; a phantom file filled from the home's login is
`a_codex_instance_starts_logged_in_from_the_homes_chatgpt_login_with_docker`'s,
over the codex fixture: an `auth.json` Codex's parse accepts, owned by
the exec user, holding only phantoms.
`commands::run::tests::mcp_native_end_to_end_with_docker` runs the
native `mcp:linear` claim on a sandbox with no feature (the test's
thread sets `commands::run::native::WIRE_NATIVES`, as test builds
otherwise wire no natives): `mcp:linear` logged in by paste, `run`
setting the proxy and CA env and the member CA covering
`mcp.linear.app`, and curl in the sandbox calling the vendor's URL. A
`POST /mcp` with no `Authorization` and one with a sandbox token both
reach the mock with only the host's token, the second recorded in
`replaced.json` for the instance's incarnation; `POST /token` is the
broker's refusal, never reaching the mock; the protected-resource
metadata `GET` reaches it uninjected.
