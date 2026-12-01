> Archived 2026-12-01. Historical, may be wrong; do not use as a reference.
> Current: [decisions live with their area](../../architecture/decisions.md#decisions-live-with-their-area),
> [comments only at boundaries](../../architecture/decisions.md#comments-only-at-boundaries)

# Decisions and comments

Two cleanups, done in order:

1. The ADRs in `docs/decisions/` (63 files, append-only, chains of
   partial supersedes, rationale repeated in `architecture/`) become one
   living `decisions.md` per architecture area.
2. Code comments are cut down to boundaries. Once the decisions have a
   home, the why that lives in comments today goes into tests, names, the
   module header, or the area's `decisions.md`.

## Part 1: living decisions

### Format

- One file per area: `docs/architecture/<area>/decisions.md` for
  `automations`, `credentials`, `daemon`, `dashboard`, `helper`, `inbox`,
  `instances`. Cross-cutting rules, and those for the top-level docs
  (`config.md`, `runtimes.md`, `cli-prompts.md`, `overview.md`), go in
  `docs/architecture/decisions.md`.
- The file opens with one sentence: the rules that shape the area, each
  with why and what was rejected. No status lines, no dates, no numbers.
- Each entry:

  ```md
  ## Signed configs

  Every member runs a config root only at the version the authority signed.

  - Why: …
  - Rejected: per-member configs: …; signing on every verb: …
  - Code: `fleet::mesh::check_root`, `daemon::sign_configs`
  ```

  - Heading: a short, stable noun phrase. Its GitHub slug is the citation
    anchor (`decisions.md#signed-configs`), and `docs_links` already
    checks anchors.
  - First line: the rule, present tense, as it holds today.
  - `Why` and `Rejected` are required. `Rejected` names each alternative
    and why it lost. When no alternative was ever weighed, it says what
    the obvious one is and why it doesn't hold. `Code` cites symbols,
    never line numbers.
  - Entries are short: 3-10 lines of body. Mechanism belongs in the
    area's other docs, which link to the entry instead of restating its
    reasoning.
- Edited in place. A rule that changes is rewritten, and one that stops
  holding is deleted. Git and `plans/archive/` keep the history. There
  are no supersede chains: entries that build on each other are merged
  into one rule.

### Step 1: rules and the migration table

- Update `docs/README.md` (layout table, reading order, the
  plan-lifecycle wording) and `AGENTS.md` (*Conventions & checks*:
  "Decisions that still hold are ADRs…"). A shipped plan now moves its
  decisions into its area's `decisions.md`.
- Update `.agents/skills/orchestrator-workflow/SKILL.md` step 8 and
  `.agents/skills/release/SKILL.md` where they mention ADRs.
- Append the migration table under *Migration table* below. Each row is
  one ADR → its target `decisions.md#anchor`. Entries merged from a
  chain share a target. Every one of the 63 files needs a row. Assign
  each by the area doc that covers its code; a rule spanning areas goes
  to the top-level file.

### Step 2: one area per subagent

For each area (8, up to 3 in parallel, disjoint files):

- Write its `decisions.md` from its rows in the table. Merge each chain
  into one rule that holds today, checking it against the code (a
  partly superseded ADR's surviving part only). Recover rejected
  alternatives from the plan the ADR came from (`plans/archive/`; the
  ADR or its commit names it) where the ADR lacks them.
- In the area's other docs, replace restated rationale with a link to
  the entry. Leave mechanism alone.
- Don't delete ADR files and don't touch citations outside the area's
  docs: step 3 does both.
- Check: `timeout -k 10 900 cargo test --workspace --test docs_links`.

### Step 3: citations, then delete

- Rewrite every citation of `docs/decisions/…` and every "ADR NNNN" /
  "decision NNNN" mention from the table: `src/`, `devsbd/`, `site/`,
  `skills/`, `.agents/skills/`, `docs/` (archived plans and their
  banners included), `next-steps.md`. Prose that only said "see ADR N"
  becomes a link to the entry. Fleet plan "decision NN" numbers are the
  plan's own and stay.
- Delete `docs/decisions/`.
- Check: `timeout -k 10 1800 cargo test --workspace`, `cd site && pnpm
  check && pnpm build`.

### Migration table

| ADR | Target | Heading |
|---|---|---|
| 0001 | `docs/architecture/decisions.md#files-are-the-truth` | Files are the truth |
| 0002 | `docs/architecture/decisions.md#config-is-the-security-boundary` | Config is the security boundary |
| 0003 | `docs/architecture/instances/decisions.md#host-git` | Host git |
| 0004 | `docs/architecture/instances/decisions.md#one-working-tree-per-instance` | One working tree per instance |
| 0005 | `docs/architecture/instances/decisions.md#run-creates-start-restarts` | Run creates, start restarts |
| 0006 | `docs/architecture/instances/decisions.md#instance-id` | Instance id |
| 0007 | `docs/architecture/instances/decisions.md#record-first-roll-back-on-cancel` | Record first, roll back on cancel |
| 0008 | `docs/architecture/decisions.md#extends-merge` | Extends merge |
| 0009 | `docs/architecture/instances/decisions.md#drift-by-hash-labels` | Drift by hash labels |
| 0010 | `docs/architecture/instances/decisions.md#service-scope` | Service scope |
| 0011 | `docs/architecture/instances/decisions.md#service-rebuild-in-place` | Service rebuild in place |
| 0012 | `docs/architecture/decisions.md#backend-capabilities` | Backend capabilities |
| 0013 | `docs/architecture/instances/decisions.md#native-features` | Native features |
| 0014 | `docs/architecture/daemon/decisions.md#one-daemon-per-user` | One daemon per user |
| 0015 | `docs/architecture/daemon/decisions.md#newest-binary-wins` | Newest binary wins |
| 0016 | `docs/architecture/daemon/decisions.md#verbs-as-subprocesses` | Verbs as subprocesses |
| 0017 | `docs/architecture/daemon/decisions.md#hang-up-cancels` | Hang-up cancels |
| 0018 | `docs/architecture/daemon/decisions.md#shared-host-poll` | Shared host poll |
| 0019 | `docs/architecture/daemon/decisions.md#forwards-through-the-helper` | Forwards through the helper |
| 0020 | `docs/architecture/daemon/decisions.md#links-over-plain-ssh` | Links over plain ssh |
| 0021 | `docs/architecture/helper/decisions.md#embedded-helper` | Embedded helper |
| 0022 | `docs/architecture/helper/decisions.md#dependency-free-helper` | Dependency-free helper |
| 0023 | `docs/architecture/helper/decisions.md#additive-protocol` | Additive protocol |
| 0024 | `docs/architecture/helper/decisions.md#one-helper-daemon-per-container` | One helper daemon per container |
| 0025 | `docs/architecture/helper/decisions.md#ssh-agent-relay` | SSH agent relay |
| 0026 | `docs/architecture/inbox/decisions.md#shared-locked-store` | Shared locked store |
| 0027 | `docs/architecture/inbox/decisions.md#generic-channel` | Generic channel |
| 0028 | `docs/architecture/inbox/decisions.md#thread-ownership` | Thread ownership |
| 0029 | `docs/architecture/automations/decisions.md#autostart-once-per-boot` | Autostart once per boot |
| 0030 | `docs/architecture/automations/decisions.md#dispatcher-control-on-the-host` | Dispatcher control on the host |
| 0031 | `docs/architecture/dashboard/decisions.md#daemon-client` | Daemon client |
| 0032 | `docs/architecture/dashboard/decisions.md#io-free-state-machine` | I/O-free state machine |
| 0033 | `docs/architecture/dashboard/decisions.md#in-process-terminal` | In-process terminal |
| 0034 | `docs/architecture/dashboard/decisions.md#mouse-selection-and-osc-52` | Mouse selection and OSC 52 |
| 0035 | `docs/architecture/decisions.md#json-output` | JSON output |
| 0036 | `docs/architecture/daemon/decisions.md#machine-agent-relay` | Machine agent relay |
| 0037 | `docs/architecture/daemon/decisions.md#shared-host-poll` | Shared host poll |
| 0038 | `docs/architecture/instances/decisions.md#host-user-identity` | Host user identity |
| 0039 | `docs/architecture/instances/decisions.md#browser-sandbox` | Browser sandbox |
| 0040 | `docs/architecture/decisions.md#root-config-migration` | Root config migration |
| 0042 | `docs/architecture/daemon/decisions.md#pinned-fleet-build` | Pinned fleet build |
| 0043 | `docs/architecture/daemon/decisions.md#one-fleet` | One fleet |
| 0044 | `docs/architecture/daemon/decisions.md#fleet-authority` | Fleet authority |
| 0045 | `docs/architecture/daemon/decisions.md#routed-streams` | Routed streams |
| 0046 | `docs/architecture/daemon/decisions.md#routed-streams` | Routed streams |
| 0047 | `docs/architecture/daemon/decisions.md#signed-release-checksums` | Signed release checksums |
| 0048 | `docs/architecture/instances/decisions.md#profile-choice` | Profile choice |
| 0049 | `docs/architecture/daemon/decisions.md#signed-configs` | Signed configs |
| 0050 | `docs/architecture/daemon/decisions.md#signed-configs` | Signed configs |
| 0051 | `docs/architecture/daemon/decisions.md#kubernetes-terms` | Kubernetes terms |
| 0052 | `docs/architecture/daemon/decisions.md#rows-name-their-config-root` | Rows name their config root |
| 0053 | `docs/architecture/daemon/decisions.md#pinned-fleet-build` | Pinned fleet build |
| 0054 | `docs/architecture/helper/decisions.md#exec-sessions` | Exec sessions |
| 0055 | `docs/architecture/instances/decisions.md#gpu-requirements` | GPU requirements |
| 0056 | `docs/architecture/daemon/decisions.md#gpu-placement` | GPU placement |
| 0057 | `docs/architecture/instances/decisions.md#host-git` | Host git |
| 0058 | `docs/architecture/credentials/decisions.md#broad-tokens` | Broad tokens |
| 0059 | `docs/architecture/instances/decisions.md#feature-updates` | Feature updates |
| 0060 | `docs/architecture/instances/decisions.md#feature-updates` | Feature updates |
| 0061 | `docs/architecture/instances/decisions.md#per-instance-caches` | Per-instance caches |
| 0062 | `docs/architecture/daemon/decisions.md#daemon-written-package-store` | Daemon-written package store |
| 0063 | `docs/architecture/credentials/decisions.md#fenced-github-reads` | Fenced GitHub reads |
| 0064 | `docs/architecture/credentials/decisions.md#fenced-github-reads` | Fenced GitHub reads |

## Part 2: comments only at boundaries

### The rule

A comment goes stale, often restates the code, and can stand in for a
missing test or a better name. Code says what it does through names,
types and tests. Comments stay only where a reader outside the module
needs them.

**Keep:**

1. Doc comments on boundary items, meaning the types that cross a process
   or file boundary and what's on them:
   - wire types of the daemon API in `src/serve/` (the ones
     `npm/devsandboxes/index.d.ts` mirrors), and the doc comments in
     `index.d.ts`, which the site renders as the API reference;
   - the helper protocol: the files `src/devsbd/` shares with `devsbd/`
     through `#[path]` (channels, caps, envelopes, the boot file);
   - the config schema types in `src/config.rs`;
   - `test-utils`' public macros;
   - the exported API of `npm/devsandboxes`.
2. Comments that are functional, not commentary:
   - `///` on clap derive items (`Parser`, `Subcommand`, `Args`,
     `ValueEnum`), which are the `--help` text;
   - tool directives (`// eslint-disable…`, `// @ts-…`, `// biome-ignore`,
     `/// <reference …>`, `# shellcheck …`, shebangs);
   - text inside string literals and test fixtures (`tests/fixtures/` is
     never touched).
3. Module headers: `//!`, a TS file's top comment, a shell script's
   header. Trimmed to the module's contract and why. No narration, no
   history, no file-by-file tours.

**Remove everything else**: doc comments on non-boundary items (private,
`pub(crate)`, and `pub` alike), inline `//` and `#` comments, test
comments, and `// SAFETY:` comments (the user's call). A
`#[allow(...)] // reason` becomes `#[allow(..., reason = "...")]` when
the reason still holds, and is dropped otherwise.

**A removed comment that carried a why or a contract** is replaced by the
first of these that fits:

1. A test that fails when the invariant breaks, if none exists. Its name
   states the why.
2. A clearer name, type or small structure: a rename, a named constant,
   an extracted function. Local and behavior-preserving. Anything bigger
   is reported, not done.
3. A line in the module header, if it is the module's contract.
4. An entry or line in the area's `decisions.md` or architecture doc, if
   it is a design reason.

Behavior never changes. No new comments appear outside the "keep" list.

### Step 4: the rule in the repo's instructions

- `AGENTS.md`: the comment rules (*Conventions & checks*, *Doc comments
  explain why*) say the rule above.
- `.agents/skills/simplify-comments/SKILL.md` is rewritten to apply it.
- `.agents/skills/implementer/SKILL.md`, if it mentions comments.

### Step 5: batches, each a cleanup and review loop

Per batch:

1. A cleanup subagent applies the rule to the batch's files, adds the
   tests, and runs the checks (`timeout -k 10 1800 cargo test --workspace`;
   `cargo clippy --workspace --all-targets` adds no warnings; for `site/`
   and `npm/`, `pnpm check`; for shell, `bash -n`). The orchestrator
   commits: `chore(comments): …`.
2. An adversarial reviewer subagent (read-only) reads the commit with
   `git show`. For every removed comment, it asks whether something that
   mattered was lost, and whether a test should have been added or the
   added test is wrong (it doesn't fail when the invariant breaks). It
   also flags kept comments the rule says to remove, and any behavior
   change. It answers with findings (`file:line`, what, why) or
   `NO FINDINGS`.
3. Findings go back to the cleanup subagent (resumed). Its fix is
   committed and reviewed again, until `NO FINDINGS`. After 3 rounds the
   orchestrator escalates to the user.

The batch is done once its reviewer has no findings. Part 2 is done
when every batch is. The cleanup commits (not step 4's) are then
squashed into one.

Batches (comment lines, roughly):

1. `build.rs`, `tests/` (not `tests/fixtures/`), `test-utils/`,
   `src/ask/`, `src/config_identity/` (~260, the pilot)
2. `src/broker/*.rs` (~1200)
3. `src/broker/` subdirectories (~900)
4. `src/credentials/` (~770)
5. `src/runtime/`, `src/inbox/` (~1700)
6. `src/commands/*.rs`, files a-l (~1300)
7. `src/commands/*.rs`, files m-z (~1300)
8. `src/commands/run/`, `src/commands/dispatch/` (~1950)
9. `src/*.rs`, files a-l (~1500)
10. `src/*.rs`, files m-z (~1450)
11. `src/devsbd/` (~2200)
12. `devsbd/src/` (~1800)
13. `src/serve/*.rs`, files a-l (~1900)
14. `src/serve/*.rs`, files m-z (~1950)
15. `src/serve/fleet/*.rs`, files a-l (~2050)
16. `src/serve/fleet/*.rs`, files m-z (~2100)
17. `src/serve/fleet/code/`, `src/serve/verbs_client/`,
    `src/serve/machines/cli/` (~1050)
18. `src/serve/machines/*.rs` (~2300)
19. `src/tui/*.rs` (~2250)
20. `src/tui/app/` (~2100)
21. `npm/devsandboxes/` (~1000)
22. `site/` code (not content), `scripts/`, `release.sh` (~1050)

A batch over ~2000 lines may be split by its subagent; files a-l / m-z
split on the file name.
