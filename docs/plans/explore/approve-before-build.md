# Approve before build: refuse an unapproved claim before the image builds

Status: explored, not agreed. Changes when `run` and `rebuild` decide on a
claim version the credential hasn't approved
([credential claims](../../architecture/instances/images-and-features.md)).

`run` builds the images, resolves mounts and only then wires the claims, and
the approval check sits in that wiring (`commands::run::claims::wire` →
`brokered_here` → `check_credentials_for`). A run that ends up refused
because a feature's claim version is unapproved has first waited through
the whole build. For a real image that is minutes. A test shows it in small:
`unapproved_claim_rolls_back_a_run_and_keeps_a_rebuild_with_docker` builds
both images before each refusal. With `Unapproved::Ask` on a TTY the
question also comes only after the build, when the user may have walked
away.

## What the check needs

Nothing from the image:

- The claims come from feature metadata: `image::feature_container_opts`
  collects `feature.metadata.credentials` from `features::resolve`, the same
  resolution the image build does.
- `check_credentials_for` reads the home's credentials, the sandbox's
  `access`, the profile, the selected claims (`instance::select`) and the
  `Unapproved` mode. Image facts, mounts and the identity plan are only
  needed later, to wire phantoms, listeners and env.

## Idea

Run the approval part of the check early, in `materialize` before
`tracker.enter(Phase::Building)`:

1. Resolve the enabled features' claims (a `features::resolve` per feature,
   which the build then repeats).
2. `instance::select` them as `wire` does, and for a home here run
   `check_credentials_for` with the run's `Unapproved` mode: record pending,
   ask, fail with `NeedsApproval`, or refuse, exactly as now.
3. Leave `wire` as it is. By then every version is approved (or the run has
   stopped), so its own check finds nothing to ask. A second recording of a
   pending version can't happen, because nothing pending is left.

The refusal stays the same error (`Refused` / `NeedsApproval`, so
`unapproved_stop` and the rollback in
[record first, roll back on cancel](../../architecture/instances/decisions.md#record-first-roll-back-on-cancel)
still apply), only earlier: a refused fresh `run` rolls back having built
nothing.

## Open questions

- **`rebuild`**: it removes the old container before `materialize`
  (`commands::rebuild`), and a refusal keeps the instance `failed`. With the
  check moved before the removal, as `run::clone::switch` already does for a
  checkout switch, a refused rebuild would leave the old container as it
  was. That is likely better, but it rewrites the "a `Refused` after
  `rebuild` keeps the instance as failed" rule in `commands::run::claims`'s
  header and the instances decisions.
- **Placed instances**: on a worker the placer decides approval over `CRED`
  (`wire_placed`). An early check there costs a round trip to the placer
  before the build. Either do it too (same benefit, one more call), or keep
  the placed path late in a first step.
- **Feature fetches twice**: a registry feature is fetched for the check and
  again by the build. Check whether `features::resolve` hits the local
  cache the second time (the tag re-pull is rate-limited to every 5
  minutes); if not, pass the resolved features to the build.
- **Order with other prompts**: `run` already asks other questions before
  the build (the sandbox, where to run it, config identity). The approval
  question would join them, so all questions come before the long wait.
  Check that `--json` and the dashboard's `FailOnAsk` path still send
  exactly one `NeedsApproval`.

## Gain

A refused run stops in seconds instead of after a full build, and an asked
approval is answered before the wait instead of after it. The test suite
gains 1–3 s per refused run under load (`unapproved_claim_rolls_back…`).
