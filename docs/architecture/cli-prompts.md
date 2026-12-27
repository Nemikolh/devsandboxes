# CLI prompts

How the CLI asks a question on a terminal: a list of answers picked with
the arrows or a hotkey, filtered by typing when it is long, optionally under a tree of details that folds
open in place, a checklist of answers to check any number of, or a line
of text. Read this before adding a prompt or changing how one
looks.

Code: `src/ask/mod.rs` (`select`, `review`, `multi`, `line`, `Answer`, `Key`,
`Frame`, `Widget`, `Raw`, `interactive`, `visible`, `window`, `summary`,
`checked_labels`, `plain_select`, `parse_plain`, `plain_multi`,
`parse_plain_multi`), `src/style.rs` (`Style`, `Role`),
`src/ask/select.rs` (`Select`, `Choice`, `Outcome`, `HOTKEYS`, `keyed`),
`src/ask/multi.rs` (`Multi`, `Outcome`), `src/ask/filter.rs` (`Filter`,
`LONG`),
`src/ask/fold.rs` (`Fold`, `Node`, `PREVIEW`), `src/ask/review.rs`
(`Review`).

## Shape

The widgets (`Select`, `Multi`, `Fold`, `Review`, and `Filter` inside
the first two) are I/O-free state machines:
`key(Key)` changes the state, `lines(Style, …)` / `frame(Style)` render
it as strings. `Key` is the module's own key type, so tests drive them
without crossterm; `key_of` maps crossterm's `KeyEvent` to it. All
output goes to stderr, so a command's stdout stays clean for pipes.

`select(question, choices, default)` and `review(tree, question,
choices, default)` are the entry points. Both return
`Answer::Picked(index)` or `Answer::Cancelled`; callers turn a cancel
into their own refusal. `multi(question, choices, checked)` returns the
checked indexes, ascending (possibly none), or `None` on a cancel.
`line(question)` prints `? question › ` and reads one line: the trimmed
text, or `None` for an empty line or end of input.

The `Widget` trait is what `interactive` runs: `key` returns `None`
while the question is open, else the widget's own `Outcome` type
(`select::Outcome` for `Select` and `Review`, `multi::Outcome` for
`Multi`).

## Callers

`login` and `access` ask through their `Term` seam
(`src/commands/login.rs`: `Term::choose`, `Term::review`; `Stdio` runs
these entry points, the tests' `Script` answers by choice label and
records a review's tree as `Fold::plain_lines` prints it):

- `login::approved` (behind `approve_or_refuse`, and `access::ask_approve`
  for `run`'s question): Approve / Refuse, Refuse preselected, under the
  claim version's tree (`credentials::review::View::fold`, or
  `Diff::fold` against the latest approved version); with no tree (the
  broad-credential question) a plain select.
- `access::confirm_revoke`: Revoke (or Drop, for a version) / Keep, Keep
  preselected.
- `access::pick_revoke`: ``Revoke what of `<credential>`?``, Cancel
  (preselected), Whole credential, then one choice per secret held
  (its key as label, `the shared secret` or `profile <p>'s secret`
  as hint); asked instead of `confirm_revoke` for a bare credential
  name holding more than one secret.
- `login::pick_method`: one choice per method `offered` (`device`,
  `browser`, `paste`, each with a hint and its first letter as hotkey),
  the method `choose` picks preselected; asked only when there are
  several.
- `login::secret_profile`: ``Log in `<credential>` for``, one choice
  per known profile (its `<credential>@<profile>` as hint) then `all
  profiles`, the first preselected; asked only for a bare name with
  several known profiles on a terminal.

`install` asks with `commands::confirm`, No preselected, once per
dependency ([missing-deps.md](instances/missing-deps.md)).

All treat a cancel as the safe answer (for the method and profile
picks: no login). docs/reference/credentials-cli.md
has what the user sees.

The other commands ask through three helpers in `src/commands/mod.rs`:

- `confirm(prompt)`: Yes (`y`) / No (`n`), No preselected, a cancel is
  No; `false` without asking when stdin isn't a terminal. `rm`'s branch
  question (`rm::question`, also asked by the verb client's confirm
  round, `serve/verbs_client.rs` `run`) and `services::gc`'s `delete
  shell history …?`.
- `pick(prompt, options)`: one choice per option, the first
  preselected, a cancel is a `cancelled` error. The instance ambiguity
  (`commands::resolve_instance`, the verb client's `Ui::pick`,
  `serve/machines/cli.rs` `resolve_and_route`), `run`'s sandbox pick and
  location pick (`serve/verbs_client.rs` `run_target`: this host, each
  machine, `auto` for `--place`, asked only with more than one) and
  `exec`'s session pick (`exec::choose_session`, also from
  `serve/machines/cli.rs` `session_exec`).
- `choose(question, &[(label, hotkey)], default)`: `None` on a cancel;
  the caller gates on a TTY. `machine.rs`: the key fingerprint
  (`confirm_key`: the fingerprint line in bold above it, Trust / Refuse),
  the install (`ensure_devsandbox`: Copy / Don't add it, or Replace /
  Keep) and `upgrade` (Replace / Keep), each with the second answer
  preselected and a cancel taken as it.

`serve/verbs_client/identity.rs` `prompt` asks `QUESTION` with
`choices` (Update `u`, Continue as is `c`, Skip this time `s`; Skip
preselected and a cancel's answer) through `Ui`'s `ask`, which is
`ask::select` outside the tests; the listing above it has each file in
bold (`listing`, styled by `Ui`'s `style`).

A missing instance name ([decisions](decisions.md#missing-names)) is
asked by `commands::target::fill` with `ask::select` directly: one choice
per instance, labelled as the CLI takes it (`box/web`, `@/web` when a
machine has instances), its sandbox and status as the hint; a cancel is a
`cancelled` error. `rename` then asks the new name with `ask::line`.

What the git guard set aside is asked about by
`commands::guard::ask_noted` with `ask::review`, once a command succeeded
and `commands::guard::asks` lets it (stdin and stderr terminals, no
`--json`, no `--in-process`): one question per pending item, oldest
first, under a tree of its path (instance and time as the hint), its
findings and what devsandbox did, each made one line with no control
character (`git_guard::one_line`); "Keep it: I made this change" (no
hotkey, and what was typed ahead during the command is discarded before
the first question: no key typed before it shows keeps a change) or
"Leave it set aside" (`l`, preselected). A cancel leaves that item and
the rest unanswered.

`machine add`'s allowance question (`commands::machine::add`, its
`AllowStep::Ask`) is the one `ask::multi`: one choice per
`AllowInfo::flags` allowance (`allowance_choices`, labels in the CLI's
spelling, each with a hint), the ones the machine lends checked; the
checked set becomes the add's `allow` (`allow_patch`), and a cancel stops
the add.

## Styling

Prompts use the CLI's colour scheme
([decisions](decisions.md#colour-output)) decided for stderr
(`Style::stderr`), so tests render with `Style::plain()` and compare
text.

`Style::lines` styles text by prefix: lines starting with `warning:` in
yellow, `note:` in cyan, line endings kept. `login`'s `styled` delegates
the generic prefixes to it and adds its own (the token URL in bold,
`approved claim version …` in green). `machine` prints its `note:` and
`warning:` stderr through `Style::lines`.

## Widgets and keys

Only the arrows move, in every widget ([decisions](decisions.md#prompt-keys)).
A list of more than `HOTKEYS` (3) choices has no hotkeys: `keyed` drops
them when `Select` or `Multi` is built, so neither the widget nor the
plain fallback shows or takes them.

`Select` shows `? question` (bold) and one line per `Choice`: the label,
its hotkey as ` [a]` and its hint, both dim. The cursor's line starts
with an accent `❯` and a bold label; the others are indented to match.
There is no left gutter bar.

- ↑/↓ move; the cursor clamps at both ends rather than wrapping, so a
  held arrow never lands on the opposite answer.
- A choice's hotkey (case-insensitive) picks it at once.
- Enter picks the cursor's choice; Esc and Ctrl-C cancel. Raw mode turns
  Ctrl-C into a key event, not SIGINT.

A `Select` or `Multi` of more than `LONG` (5) choices has a `Filter`:
every typed character (and Space, in a `Select`) goes to it, Backspace
removes the last one, and only the choices whose label contains the text
(case-insensitive) are listed. The frame pins a filter line and the
key-help line below the list: `/ ` then a dim `type to filter…`
placeholder, or the text and an accent `▏` caret. The cursor is a
choice's index, so the answer is always the choice's index in the
caller's list; when the filter hides the cursor's choice it moves to
the first one shown. With nothing shown the list reads `no matches`
(dim) and Enter does nothing. Esc clears a non-empty filter (the help
line says `esc clear`) and cancels only once it is empty; Ctrl-C always
cancels.

`Fold` is a tree of `Node`s, each with a label, a `Role`, an optional
hint (shown dim in parentheses) and children. A collapsed parent shows
`▸ label` then its first `PREVIEW` (2) children dimmed and `… N more`
when there are more; an open one shows `▾ label` and every child, two
spaces deeper per level. Leaves have no glyph. The navigable nodes are
the roots and the children of open nodes; preview lines are not.

- ↑/↓ move; → opens; Space and Enter toggle; ← closes an
  open node, else moves to its parent.

`Multi` shows `? question` and one line per `Choice`, as `Select`
does, with a mark between the cursor gutter and the label: an accent
`◉` for a checked choice, `◯` otherwise. A dim key-help line
follows. `checked` sets the first marks; the cursor starts on the
first choice.

- ↑/↓ move, clamped, as in `Select`.
- Space toggles the cursor's choice (never typed into the filter); a
  choice's hotkey (case-insensitive) toggles that choice.
- Enter answers with the checked set, empty included, choices the filter
  hides too; Esc and Ctrl-C cancel, Esc after clearing a filter as in
  `Select`.

`Review` stacks a `Fold` above a `Select` with a dim key-help line
below. Focus starts on the choices, at the caller's default (the safe
answer). Tab switches focus; ↑ on the first choice moves into the tree
at its last node, ↓ past the tree's last node moves to the first
choice. Only the focused part shows its cursor. With the tree focused,
hotkeys and Enter act on the tree, so nothing meant for it answers the
question; Esc and Ctrl-C cancel from either side.

## Drawing in place

`interactive` runs a widget when stdin and stderr are terminals and
`TERM` isn't `dumb`. `Raw` puts the terminal in raw mode, hides the
cursor and turns autowrap off (a long line is clipped, so the number of
lines drawn is the number of rows used); its `Drop` restores all three,
on `?` errors and panics too. Each key redraws the frame: back to the
first drawn line, clear to the end of the screen, then the lines joined
with `\r\n` and no trailing newline.

A `Frame` is a scrolling `body` (the tree, or a select's whole list)
and a `foot` that always shows (a review's question and choices, a
filtered list's filter and key-help lines). When the
frame is taller than the terminal, `visible` keeps the foot and a
window of the body; `window` scrolls just enough to keep the focused
line in view and leaves the window where it was while focus is in the
foot. A terminal reporting 0 rows (an unsized pty) is drawn unclamped.

Once answered, the widget is erased and plain lines are left in
scrollback: for `review`, each root of the tree collapsed to one line
(`Fold::summary_lines`); then `? question › answer` (question bold,
answer accent), or `? question › cancelled` dimmed. For `multi` the
answer is the checked labels joined with `, `, or `none`.

## Plain fallback

Off a terminal (stdin or stderr not a TTY, `TERM=dumb`) or when raw
mode can't be enabled, the same entry points print the tree with no
cursor and every node open (`Fold::plain_lines`: nothing can be
expanded there, so a fold would hide lines), except a `brief` node,
which shows its head alone (a claim's scopes: the route count, not the
routes), the question, the choices numbered `1) …`, and
`[1-N, default D] > `. One line is read from stdin: empty picks the
default, a number or a hotkey picks that choice, end of input cancels,
anything else is an error.

`multi` falls back the same way: the question, the choices numbered
with `[x]` / `[ ]` for `checked`, and `[numbers or names,
comma-separated; empty keeps the checked] > `. Empty keeps `checked`;
else the line, split on commas and whitespace, is exactly the set
answered, each item a 1-based number or a label (case-insensitive).
An invalid item prints an error line and the prompt asks again, so a
typo doesn't end the command; end of input cancels.
