---
name: simplify-comments
description: Cut the comments in a change, or under given paths, down to the boundaries this repo allows, moving any why or contract they carried into a test, a name, the module header or the area's decisions.md. Use before committing any change that adds or edits comments, when reviewing a diff, or when the user runs /simplify-comments [paths].
---

# Simplify comments

Comments go stale, restate the code, and stand in for a missing test or a
better name. Code says what it does through names, types and tests;
comments stay only where a reader outside the module needs them.

## Steps

1. Scope. By default, the comments your change adds or edits:
   `git diff -U0 HEAD` (plus staged), lines starting with `+` that are
   comments. With paths (`/simplify-comments src/tui`), every comment under
   them.
2. For each comment, decide with the rules below. A comment not on the
   *Keep* list goes.
3. Before deleting one that carried a why or a contract, move what it said
   to the first of these that fits:
   1. A test that fails when the invariant breaks, if none exists. Its
      name states the why.
   2. A clearer name, type or small structure: a rename, a named
      constant, an extracted function. Local and behavior-preserving;
      anything bigger is reported, not done.
   3. A line in the module header, if it is the module's contract.
   4. An entry or line in the area's `decisions.md` or architecture doc,
      if it is a design reason.
4. Run the checks that cover the files (`cargo test --workspace`,
   `cargo clippy --workspace --all-targets` adding no warnings; for
   `site/` and `npm/`, `pnpm check`; for shell, `bash -n`), then commit
   with the change, or on its own as `chore(comments): …` for a path
   sweep.

Behavior never changes in this pass.

## Keep

- **Doc comments on boundary items**, the types that cross a process or
  file boundary and what's on them:
  - the daemon API's wire types in `src/serve/` (those
    `npm/devsandboxes/index.d.ts` mirrors), and the doc comments in
    `index.d.ts`, which the site renders as the API reference;
  - the helper protocol: the files `src/devsbd/` shares with `devsbd/`
    through `#[path]`;
  - the config schema types in `src/config.rs`;
  - `test-utils`' public macros;
  - the exported API of `npm/devsandboxes`.

  Even there, a doc that only restates the name or type goes.
- **Module headers**: `//!`, a TS file's top comment, a shell script's
  header. Trimmed to the module's contract and why: no narration, no
  history, no tour of its functions.
- **Functional comments**:
  - `///` on clap derive items (`Parser`, `Subcommand`, `Args`,
    `ValueEnum`), which are the CLI's `--help` text;
  - tool directives: `// eslint-disable…`, `// @ts-…`, `// biome-ignore`,
    `/// <reference …>`, `# shellcheck …`, shebangs.

## Remove

Everything else:

- doc comments on non-boundary items, whether private, `pub(crate)` or
  `pub`;
- inline `//` and `#` comments, `// SAFETY:` included;
- test comments: a fixture's meaning goes into variable and test names;
- banners, history (`used to`, `previously`, `the old …`).

A `#[allow(...)] // reason` becomes `#[allow(..., reason = "...")]` when
the reason still holds, and is dropped otherwise.

## Never touch

- Text inside string literals and fixtures that looks like a comment
  (`tests/fixtures/`, the banners in `site/src/lib/dts.test.ts`'s
  sample).
- Markdown and MDX content: those are docs, not comments.
