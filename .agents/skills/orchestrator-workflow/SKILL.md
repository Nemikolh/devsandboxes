---
name: orchestrator-workflow
description: Run a multi-step feature as orchestrator - plan in markdown (or break down an existing plan's next rollout step), delegate each step to an implementer subagent, review, commit, repeat.
metadata:
  internal: true
---

# Orchestrator workflow

You orchestrate; subagents implement and review. Only you write to git;
the reviewer runs read-only git, the implementer none.

## Steps

1. **Recon first.** Read the relevant code (grep/glob, then targeted reads)
   until you can name exact files, functions, and line numbers. Never plan
   from memory. Read the area doc and its `decisions.md` too (or
   `docs/architecture/decisions.md` for cross-cutting rules): comments are
   boundary-only, so the why behind code that looks deliberate lives there,
   not next to the code.
2. **Write the plan as a markdown file** at `docs/plans/active/<topic>.md`
   (topic name, no `plan-` prefix; layout in `docs/README.md`): one
   `## Step N` section per commit-sized step, with constraints the
   implementer must obey, code landmarks (file:line), the
   `docs/architecture/` docs each step must update, and the `decisions.md`
   entries it rewrites, deletes or adds. Both the user and the
   subagents read this file. Add an *In progress* line for it to
   `docs/status.md`.

   **If the plan already exists** (a design plan whose rollout step is
   bigger than one commit): don't write a new file or status line. Break
   the rollout step you're doing into commit-sized sub-steps, each with
   the same constraints, landmarks, docs and `decisions.md` entries to
   update, and present that
   breakdown with `present_plan`; the approved breakdown is what you brief
   implementers from. Edit the plan file only where recon shows the
   design is wrong or a decision gets made, and say so.
3. **Present the plan** to the user for approval before touching anything.
   On revision requests, update the plan file (or the breakdown) and
   re-present.
4. **Per step, spawn one implementer subagent**:
   - "task" = `/implementer` skill + the plan file path + step number
     (and, for an existing plan, the sub-step's text from the approved
     breakdown) + code landmarks + the `decisions.md` entries that bear on
     it + anything learned from prior steps' reviews;
   - subagents have no conversation context — brief like a colleague who
     just walked in.
5. **Review every completed step**, in a loop until it's clean:
   1. Yourself: read the diff of the files the implementer reports
      (`git diff --stat -- <files>`, then the important ones), re-run
      build + tests, hunt for cross-cutting defects the step brief
      couldn't foresee (resource leaks, stderr hitting owned terminals,
      cooked-vs-raw mode, blocking the UI thread). Check the step updated
      the area docs (`docs/architecture/`, `docs/reference/`), the
      `decisions.md` entries whose rule it changed, ended or added (in
      this step, not at close) and `docs/status.md`, and that what they
      now say matches the code. Run the `simplify-comments` skill over
      the diff: the implementer can't, it has no git.
   2. Spawn a read-only reviewer subagent, briefed with the plan path,
      the step, and the changed files. It reads `git diff -- <files>` and
      the code around it, makes no changes, and answers with findings
      (`file:line`, what, why) or `NO FINDINGS`. It hunts for: bugs and
      the cross-cutting defects above; work beyond or short of the step;
      a test missing, or one that still passes when the invariant it
      guards breaks; docs, `decisions.md` or `docs/status.md` that no
      longer match the code; comments outside `simplify-comments`' *Keep*
      list, a raised `tests/comments_baseline.txt` line, or a removed why
      that landed nowhere; `AGENTS.md`'s *Rules
      that are easy to miss*.
   3. Findings are input, not instructions: drop wrong ones (say why in
      the next brief), fix small ones directly, resume the implementer
      with the rest. Then review again, the reviewer resumed on the new
      diff. After 3 rounds with findings left, escalate to the user.
6. **Commit the step** with a message that says _why_, staging only the
   step's files (never `git add -A`; leave unrelated workspace diffs alone).
7. Track steps with the todo list; mark off as you go.
8. **Close the plan** in a final commit, once every step has landed (for
   an existing plan: only once its whole rollout has, not after the
   rollout step you were given):
   - what's now true lives in `docs/architecture/` / `docs/reference/`
     (verify it against the code, not the plan);
   - decisions that will hold and no step recorded go into the area's
     `docs/architecture/<area>/decisions.md` (cross-cutting ones in
     `docs/architecture/decisions.md`), edited in place: rewrite the rule
     it changes, delete one it ends; every entry the plan touched still
     matches the code;
   - `docs/status.md`: drop the *In progress* line; add remaining work
     (*Planned* / *Parked*) and known limitations, one verified line each;
   - delete the plan file and every link to it (git keeps its history).

   Then summarize: what landed, review fixes you made on top, known
   limitations.

## Invariants

- One step = one review loop = one commit. No batching.
- Real check outcomes only; report failures, never paper over them.
- User owns scope: new ideas go into the plan (flagged as yours) or a
  *Parked* line in `docs/status.md`, never silently into code.
- `cargo test --workspace` (not plain `cargo test`: it skips `devsbd/`);
  it includes `tests/docs_links.rs`, which fails on broken doc links.
