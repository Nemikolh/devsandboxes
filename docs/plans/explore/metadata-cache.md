# Metadata cache: packuments kept by the daemon

Status: explored, not agreed. Extends the
[package cache](../../architecture/daemon/package-cache.md), which keeps
tarballs only and passes every packument through.

pnpm 12 fetches the full packument of every dependency on a cold
install. A new instance starts with an empty pnpm metadata cache, so
each one fetches them all again: about 130 MiB compressed for an
800-package install, even with tarballs warm in the store.

## Rejected first: a shared pnpm metadata volume

Mounting one pnpm `cache-dir` into every instance would remove the
refetch, but every sandbox writes it and every other one trusts it. A
sandbox could plant a forged packument that another resolves against.
pnpm then trusts the forged `integrity` for anything the lockfile
doesn't pin. That breaks the rule the store rests on
([Daemon-written package store](../../architecture/daemon/decisions.md#daemon-written-package-store)).

## Idea

The daemon keeps packuments as it keeps tarballs: only from its own TLS
fetch, keyed by URL plus the `Accept` (abbreviated or full) and
`Accept-Encoding` it fetched with, stored as served (compressed) with
its `ETag` and `Last-Modified`.

- A request for a kept packument revalidates upstream with
  `If-None-Match`/`If-Modified-Since` on a pooled connection. On a `304`
  the stored body is answered. On a `200` the new body replaces it as it
  streams. Nothing is answered without revalidating, so a packument is
  never staler than a direct fetch would be.
- A client's own conditional request (pnpm sends `If-None-Match` for
  its local cache) is answered from the stored `ETag` when it matches,
  or passed upstream as today.
- Per-instance only for requests without `Authorization` or `Cookie`, as
  tarballs.

The saving is the body bytes on a `304`, at one round trip per
packument. The full refetch would turn into revalidation, and the
bridge would still carry each body once per instance.

## Open questions

- Is the saving worth it once pass-through is compressed? Measure a
  second cold instance's install with `access.log` `ms`/`bytes` first.
- What store budget? Packuments churn (every publish), so they could
  get their own LRU cap apart from `[packages] max-gib`.
- What key? The same URL with another `Accept` is a different document.
  Keeping one variant (full) and serving abbreviated from it would mean
  parsing metadata, which the cache refuses today.
