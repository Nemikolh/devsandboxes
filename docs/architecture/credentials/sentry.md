# sentry: the sentry claim

What `features/sentry` claims, for Sentry's `sentry` CLI
(`getsentry/toolkit`, on Node). Read this before changing the claim's
scopes, `orgs` or `never` list. The contract is [claims](claims.md), how
the broker applies it [broker](broker.md) (the org fence:
[The org fence](broker.md#the-org-fence)), the end-to-end test
[broker](broker.md#end-to-end). What isn't built yet:
[status](../../status.md#credentials).

Code and data: the claim in `github.com/devsandboxes/features`'
`src/sentry/devcontainer-feature.json`, mirrored by
`tests/fixtures/features/sentry/devcontainer-feature.json` (same metadata
and claim, a no-op `install.sh`; keep them in step by hand). The
`sentry-cli` fixture (`tests/fixtures/features/sentry-cli/`) is the
feature's earlier base-URL claim for `sentry-cli`, which no feature
ships now; it keeps base-URL mode and `rewrite` covered.

## The claim

Kind `sentry`, intercept mode on `sentry.io` and the region hosts
`us.sentry.io` and `de.sentry.io`, injected as `Authorization: Bearer …`.
Node's fetch takes `HTTPS_PROXY` only with `NODE_USE_ENV_PROXY=1`, which
devsandbox sets for every intercept claim beside `NODE_EXTRA_CA_CERTS`
([images and features](../instances/images-and-features.md#credential-claims)).
The phantom is `SENTRY_AUTH_TOKEN` only: no rc file, no base URL, no
`rewrite`. No `SENTRY_ORG` is set: the sandbox names its org as it would
anywhere, by slug or by the id a DSN carries.

- **Login**: a pasted user auth token (`sntryu_…`, from the account's
  auth-token page), or the CLI's own OAuth device flow (its public client
  id). `check` is `GET /api/0/users/me/`, which shows the account's
  `email`. Either token spans every org the account is in; the org fence
  narrows it.
- **Scopes**: routes under `/api/0/organizations/{org}/…` and
  `/api/0/projects/{org}/{project}/…`, `GET /api/0/customers/{org}/`
  (`org.read`) and `POST /api/0/teams/{org}/{team}/projects/`
  (`projects.write`), plus the org-less ones that hold no
  org's data (`GET /api/0/`, `/auth/`, `/users/me/`, `/users/me/regions/`
  and `/organizations/`, in `org.read`). No repo `fence`: `orgs` fences
  `{org}` to the credential's orgs, and `GET /api/0/organizations/` is cut
  to them. Org-less routes that would hold another org's data (`GET
  /api/0/projects/`, the `sentry-app-installations/{uuid}` routes) are in
  no scope, so `other` asks for them.
- **`never`**: deleting an org, project, team or integration; the routes
  that mint or list a credential (org auth tokens, `api-tokens`,
  `sentry-apps/{slug}/api-tokens/`, new project client keys,
  `agent-handoff`); the snapshot upload-options read; product-trial
  changes.
- **Refusals**: Sentry's JSON `detail`.
- **Profiles**: one credential per account (`sentry-work`), granted to
  the profiles that may use it; an instance takes the one its profile is
  granted, or, of those, the one `access.sentry.credential` names
  ([credentials CLI](../../reference/credentials-cli.md#names-and-kinds)).

## The installer

The feature sets `SENTRY_CLI_NO_TELEMETRY=1` and
`SENTRY_CLI_NO_UPDATE_CHECK=1` (egress no one asked for), bakes `sentry`
into the image and mounts `${sharedVolumes}/sentry-bin` at
`/var/lib/devsandbox/sentry/bin`, read-only in the sandbox; its `sentry`
update (`customizations.devsandbox.updates`) puts a release there, as
gh's does ([gh](gh.md#the-installer)).
