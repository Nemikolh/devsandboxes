# Logins of an instance with no container

How an `isolation = "none"` instance
([on the host](../instances/lifecycle.md#on-the-host)) gets devsandbox's
logins for git, `gh`, Claude Code and Codex, by env and one file of the
instance's own, with nothing written in the user's home. Read this before touching what its `exec` sets or the
daemon's listener for it.

Code: `src/commands/run/host_logins.rs` (what is wired, the record, the CA
files), `src/commands/run/codex_home.rs` (Codex's login file),
`src/commands/run/go_build.rs` (the Go a program was built with),
`src/credentials/host_logins.rs` (the env, pure),
`src/serve/host_logins.rs` (the listener), `src/devsbd/httpproxy.rs` (the
proxy protocol, shared with the helper).

**In [the OS's sandbox](../instances/os-sandbox.md), these are the only
logins there are.** The process holds a phantom, and can neither read the
credential nor approve its own request: the data dir and the daemon's socket
are hidden, and so are the user's ssh keys, keychain, credential helpers'
files, and the logins of `gh`, Claude Code and Codex. The network is open, so whatever else the
process can read can leave.

**With `os-sandbox = false` they are a convenience, not a protection.** The
process can then read the credential files themselves, or approve its own
request through the CLI. What the broker adds is one login per account, the
scopes and the repo fence against mistakes, and `access.log`. Where this page
says that a tool keeps the user's own login, that is this case only: in the
sandbox it has none.

## What is wired

Decided at each `exec`, so a `devsandbox login` reaches the next one, and a
login that is gone stops being wired. The dashboard's terminal is an
`exec`. Lifecycle commands get none of it.

A kind is wired when the credential home grants the instance a usable
credential (`home::resolve`, with its profile and
`access.<kind>.credential`). With none, the tool keeps the user's own
login and nothing is said; in the sandbox, one `note:` names the
`devsandbox login` to run when the program started is one that would use it
(`host_logins::no_login`): `claude`, `codex`, or `git`, `gh` or a shell in an
instance with a GitHub repo. A login made inside, in the tool's own config
dir, silences it. A credential that can't be used (several
granted, a missing secret, one that stopped working) is one `warning:`,
and so is a daemon that can't be reached. An `exec` never fails over a
login.

| kind | claim | not wired, with a note, when |
|---|---|---|
| `anthropic` | the built-in | the env sets `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL` or a `CLAUDE_CODE_OAUTH_TOKEN` that isn't a phantom |
| `github` | the last one the credential approved (`Entry::latest_approved`), since a feature brings it and none runs here; devsandbox adds the git wiring | the credential approved none that covers `github.com`; the env sets `GIT_SSL_CAINFO`, `GIT_SSL_CAPATH` or `GIT_SSL_NO_VERIFY`; `NO_PROXY` covers `github.com` and no other tool is wired |
| `github`, for `gh` | the same | the env sets `GITHUB_TOKEN`, `GH_HOST` or a `GH_TOKEN` that isn't a phantom; on macOS, [its Go is too old](#gh). git stays wired |
| `chatgpt` | the built-in, with the codex feature's wiring (`host_logins::codex_claim`) | the env sets `CODEX_API_KEY` or `CODEX_ACCESS_TOKEN`; the sandbox's own env sets `CODEX_HOME`; [a login was made inside](#codex) |

`github` also needs a repo in the [fence](fence.md); with none, nothing is
wired or said. `access.<kind>.enabled = false` turns a kind off, silently.
`access` takes no other kind here (`credentials::ON_HOST_KINDS`).

`gh` and Codex are wired only when the program is on the `PATH` the `exec`
gives (`os_sandbox::find_program`). Without it their hosts don't go through
the broker, unless another shell of the instance still open has them.

The claims go on the instance's record as a container's do, with the proxy
password (`Intercept::secret`), under the state lock and only when
something changed: `exec`s running at once hand out the same phantoms. When
the logins go, the claims do too, and the password stays, so a shell still
open keeps its way out.

## git

`GIT_CONFIG_COUNT` entries, after the user's own. Unlike
[a container's](git.md), each names one repo of the fence, in both
spellings, `https://github.com/<owner>/<repo>` and the same with `.git`,
with the owner and repo as the remotes write them and in lower case. Every
other repo keeps the user's ssh keys and keychain.

| key | value |
|---|---|
| `http.<url>.proxy`, `.proxyAuthMethod` | the listener, with git's user; `basic` |
| `http.<url>.sslCAInfo` | the member CA's file |
| `http.https://github.com/?lfs.sslCAInfo` | the bundle for git-lfs ([below](#the-ca-files)) |
| `credential.<url>.helper` | empty, which drops the inherited ones (Apple's git brings `osxkeychain`), then a shell function answering `get` with the phantom |
| `credential.<url>.useHttpPath` | `true`: git matches a URL's path before it drops it, but other programs asking for a login must send it |
| `url.<url>.git.insteadOf`, `pushInsteadOf` | the URL itself, longer than a dotfile's rewrite to ssh, so it wins |
| `url.<url>.git.insteadOf` | each recorded ssh URL of the repo that ends in `.git` |
| `credential.http://127.0.0.1:<port>.helper` | empty: git offers a proxy password that worked to the credential helpers, which would store ours |

git-lfs takes `proxy` by the repo's URL, as git does, but looks `sslCAInfo`
up by host alone, so the repo's never reaches it. The `?lfs` key does:
git-lfs drops a URL's query, while git compares it as part of the path and
finds no request it fits. git's other repos keep their own CA setting.

`insteadOf` is a plain prefix, so a URL without `.git` is never rewritten:
the entry for `org/app` would catch `org/app2`. `app.github.io` begins with
`app.git`, so a rewritten ssh URL comes with an entry keeping that one.

## The other tools

With any of `gh`, Claude Code and Codex wired:

| variable | value |
|---|---|
| `HTTPS_PROXY`, `https_proxy` | the listener, with the general user |
| `NO_PROXY`, `no_proxy` | loopback and the user's own entries, less those covering a claim's host |
| `NODE_EXTRA_CA_CERTS` | the member CA, after the user's own file of that name if there was one |
| `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `DENO_CERT` | a bundle ([below](#the-ca-files)), so that curl, Python, Go and Deno programs in the same shell reach the claims' hosts too |

With git alone wired, none of these is set. Then, for each tool:

| tool | variable | value |
|---|---|---|
| Claude Code | `CLAUDE_CODE_OAUTH_TOKEN` | the phantom |
| `gh` | `GH_TOKEN` | the phantom git has |
| | `GH_TELEMETRY` | `false` |
| Codex | `CODEX_HOME` | the instance's `codex` dir, over the caller's |
| | `CODEX_CA_CERTIFICATE` | a bundle, after the user's own file of that name |

### gh

A Go program on macOS reads `SSL_CERT_FILE` only when built with Go 1.27 or
later; an older `gh` would fail TLS on every call. So there, `gh` is wired
only when its build info names such a Go (`go_build::go_version`, which reads
the file itself and needs no `go`). An older one, or a file with no build
info, such as a script or a version manager's shim, isn't wired; starting
`gh` or a shell then says why in one `note:`.

### Codex

Codex takes a login only from `auth.json` in its config dir. An `exec` that
wires it writes one there from the template and renderer containers use
(`instance::render_files`), with this instance's phantoms.

| what `auth.json` is | at an `exec` that wires Codex | when the login is gone or turned off |
|---|---|---|
| missing | written | |
| ours: all its tokens are phantoms | kept when they are this login's, dates aside, as Codex refreshes it; else replaced | removed |
| anything else: a login made inside | kept, and Codex isn't wired, with a note | kept |

A login made inside is Codex's own, so its hosts leave the broker's list: the
broker refuses OpenAI's login host to what isn't brokered.

What runs in the sandbox can write in that dir. It is read, written and
emptied through `nofollow`, which takes no link in the place of the dir or
of the file: with one there, nothing is touched, Codex isn't wired and a
`warning:` says so. The lock, `codex.lock`, is beside the dir, out of reach.

## The CA files

In the data dir's `on-host/<instance id>/ca/`:

| file | holds |
|---|---|
| `member.pem` | the member CA, for git, and for Claude Code when the user had no file of their own |
| `node.pem` | the user's `NODE_EXTRA_CA_CERTS` file, then the member CA |
| `lfs.pem` | the host's roots, the file the user's own `http.sslCAInfo` for `github.com` names, then the member CA |
| `bundle.pem` | the host's roots, then the member CA |
| `bundle-<hash>.pem` | the host's roots, a file the user's own variable names, then the member CA; one for each such file, named by its content, so that shells started from different envs don't share one |

`lfs.pem` is written whenever git is wired, whether the claim takes part in
LFS or not, since git-lfs goes through the proxy either way. It holds
everything because git-lfs trusts only what the file holds, and uses it for
the user's other `github.com` repos too, which it dials directly. A host
whose roots don't load gets Mozilla's set (`trust::host_roots`). A user's
`http.sslCAInfo`, or a file one of the variables names, that can't be read is
left out.

Each `exec` rewrites them when they differ, so a reissued CA reaches open
shells too: the sandbox mounts the dir, read-only, not the files. `rm`
deletes them.

## An `exec` inside an `exec`

`DEVSANDBOX_EXEC_SET` holds what was set and what stood there before.
`devsandbox` undoes it first thing (`drop_inherited`), whatever the verb,
so a nested `exec` starts from the user's own env, for the same instance or
another, and never chains to the listener. In the sandbox `devsandbox`
refuses instead. What the shell changed since is
kept.

## The listener

One loopback port per daemon, for every host instance. `State::login_port`
records it, so a restarted daemon, or the successor in a handoff, takes it
again and open shells go on. When something else holds it, the daemon tries
for 2 s, says so in `serve.log` and records another; the next `exec` then
makes a new password, as the port's new holder may have been sent the old.

It is bound when an `exec` asks (`logins.listen`,
[API](../../reference/api.md#loginslisten)) or at the daemon's start when an
instance has a password recorded. A wired instance
[holds the daemon](../daemon/role.md#holders-and-idle-exit). An
`--in-process` `exec` uses a running daemon and starts none.

Any user of the host can connect, so each connection proves its instance
([why](decisions.md#a-password-is-the-identity-on-the-host)). The proxy
URL is `http://<user>:<password>@127.0.0.1:<port>`, and the user names the
instance id and a route:

| user | `CONNECT` to the broker |
|---|---|
| `devsandbox-tools-<id>` | port 443 of the hosts of the claims wired: `anthropic`'s, `chatgpt`'s, and `github`'s but `github.com` when `gh` is |
| `devsandbox-git-<id>` | `github.com`, port 443 |

Proven, the connection's `Caller` is that instance and the broker's usual
rules hold. Any other target, `github.com` with the general user included,
is dialed directly or through the proxy the user had at the last `exec`
(`Intercept::proxy_env`). An absolute-form request is forwarded as the
helper's proxy does. The record is read for each connection, so `rm` cuts
the password off and `rename` changes nothing.

Without a valid password the answer is `407`. A `CONNECT` may try again on
the same connection, as git and curl do. At most 64 connections may be
unproven at once, 10 s for each head.

One request needs no password: an [LFS](git.md#lfs) transfer, a plain
request whose path is a handle the broker gave out. The handle is the
secret, and its owner is the caller. Any other plain request is a `403`.
