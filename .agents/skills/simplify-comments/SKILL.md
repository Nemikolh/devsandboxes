---
name: simplify-comments
description: Cut the comments in a change, or under given paths, down to the boundaries this repo allows, moving any why or contract they carried into a test, a name, the module header or the area's decisions.md. Use before committing any change that adds or edits comments, when reviewing a diff, or when the user runs /simplify-comments [paths].
---

# Simplify comments

Comments go stale, restate the code, and stand in for a missing test or a
better name. Code says what it does through names, types and tests;
comments stay only where a reader outside the module needs them.

`tests/comments_policy.rs` enforces this in `cargo test`: no plain comment
in Rust, and every other exception (a header over its budget, a `///` off a
boundary item, a comment outside a file's header) counted per file in
`tests/comments_baseline.txt`. A pass lowers the lines it cut; raising a
line, or adding one, needs the user's agreement.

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
   3. A line in the module header, if it is the module's contract and
      the header stays within its budget (below).
   4. The area's architecture doc (`docs/architecture/<area>/`), if it
      says how the module works: its steps, timeouts, edge cases.
   5. An entry or line in the area's `decisions.md`, if it is a design
      reason.
4. Run the checks that cover the files (`cargo test --workspace`, which
   runs `comments_policy`, lowering `tests/comments_baseline.txt` to what
   it reports as stale; `cargo clippy --workspace --all-targets` adding
   no warnings; for `site/` and `npm/`, `pnpm check`; for shell,
   `bash -n`), then commit with the change, or on its own as
   `chore(comments): …` for a path sweep.

Behavior never changes in this pass.

## Keep

- **Doc comments on boundary items**, the types that cross a process or
  file boundary and what's on them:
  - the daemon API's wire types: the structs and enums
    `npm/devsandboxes/index.d.ts` mirrors (an `interface` or `type` of
    the same name), wherever they are defined, and the doc comments in
    `index.d.ts`, which the site renders as the API reference;
  - the helper protocol: the files `src/devsbd/` shares with `devsbd/`
    through `#[path]`;
  - the config schema types in `src/config.rs`;
  - `test-utils`' public macros;
  - the exported API of `npm/devsandboxes`.

  Even there, a doc that only restates the name or type goes.
- **Module headers**: `//!`, a TS file's top comment, a shell script's
  or manifest's leading comment. At most 20 lines (`MAX_HEADER`): what a
  caller can rely on and refuse, and the why that shapes it. No
  narration of how it works (that is the area's architecture doc), no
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
- comments past a file's header in manifests, configs and workflows
  (`Cargo.toml`, `.cargo/config.toml`, `rust-toolchain.toml`,
  `.github/workflows/`): a dependency's or a step's why goes to
  `decisions.md`;
- section banners (`/* Buttons */`, `// --- API ---`): split the file or
  let the names group it;
- test comments: a fixture's meaning goes into variable and test names;
- banners, history (`used to`, `previously`, `the old …`).

A `#[allow(...)] // reason` becomes `#[allow(..., reason = "...")]` when
the reason still holds, and is dropped otherwise.

## Never touch

- Text inside string literals and fixtures that looks like a comment
  (`tests/fixtures/`, the banners in `site/src/lib/dts.test.ts`'s
  sample).
- Markdown and MDX content: those are docs, not comments.
