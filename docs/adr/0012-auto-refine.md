# ADR-0012: Auto refine on capture, and Claude's questions

- Status: accepted
- Date: 2026-11-16
- Amends: ADR-0010 (refine on request only), design 6.2 (`refine`'s trigger), 6.3
  (the pipeline), 2.2 (the row's `✦`), 2.6 (the Suggestions pane), 8.2
  (`[assistant]`); P3's second milestone (M15)

## Context

todo-tui is a terminal todo manager. Its Rust daemon owns the data, and its clients
are thin: an Ink TUI, the `todo` CLI, an MCP server and a phone app. Its design is
[`docs/design.md`](../design.md). Since ADR-0010 the daemon can ask Claude, through
the person's own Claude Code CLI, to refine an Item: to propose a clearer title, a
due date, a priority, labels and who it waits on. What Claude proposes is a
Suggestion in the TUI's `S` pane, which the person applies or not. A refine ran only
when the person asked for it (`space r`, `todo refine`).

Design 6.2 has refine run after every capture, so that quick captures arrive tidy.
ADR-0010 left that for later: each call costs a few seconds of CLI time and some
tokens, for proposals the person may not want.

A refine also had only two answers: propose, or find nothing to change. When a
capture is too terse to read ("sort out the thing w/ dana"), Claude can only guess.

## Decision

**Auto refine is opt-in, quiet and one call per Item. Claude may ask questions,
which the person answers once.**

- **Opt-in**: `[assistant] auto_refine = "auto"` (default `"on_request"`) and
  `auto_refine_after_seconds` (default 30, 1 to 600).
- **Which captures**: what a person typed: the TUI's quick-add, `todo add` and the
  spool, and the phone. Not MCP captures (Claude Code wrote them), nor what the
  daemon makes (Jira imports, recurrence, splits, restores). A replayed capture
  queues nothing.
- **When**: the job is queued in the capture's own transaction and runs
  `auto_refine_after_seconds` later, so an edit made in the meantime is what Claude
  sees. A spooled capture counts from when it is imported.
- **Jobs are rows**: the runner polls the store for the next job that may run (a
  person's ahead of a capture's, then the oldest) and sleeps until one may, or until
  it is woken (a capture, a Refine, an Answer, a config change). A restart keeps the
  captures' jobs; a person's are failed, as before.
- **A person's refine takes over**: `space r` on an Item whose capture's refine is
  still waiting makes it the person's, at once.
- **Skip-if-unchanged** (design 6.3): each call's input is hashed (the model, the
  prompt's version and the whole task). An auto refine whose hash a finished job
  already asked makes no call. A person's request always asks.
- **Retries**: an auto refine that fails is tried again after 1, 5 and then
  30 minutes, then fails. A missing CLI or a logged-out one is not retried, since
  neither fixes itself. A person's refine still fails at once and says so.
- **Quiet**: the Item gets `has_suggestion` (field 87) while a Claude Suggestion
  waits on it, and the row shows `✦`. The status bar's `✦ N` counts what waits. An
  auto refine makes no toast.
- **Questions**: the prompt (`refine.v2`) lets Claude ask up to three short
  questions when the text is too unclear to propose from. It still proposes what it
  can, so a refine may be questions alone. They are on the Suggestion
  (`Suggestion.questions`). In the pane, `a` asks them one at a time on the message
  line; `todo refine` asks them on a terminal. `AssistantService.Answer` queues a
  follow-up: a person's refine with the questions and answers in its context.
  - **One round**: the follow-up's own questions are dropped.
  - **Used once**: the answers go only into the follow-up's context. Nothing about
    the Item changes.
  - **Newer replaces older**: a refine that finishes with something to say expires
    the Item's earlier Claude Suggestion still waiting, so auto, `space r` and a
    follow-up never stack up.

### Addendum (2026-11-17): a meeting's people

The first capture with auto refine on, "Meet with Kaily, Jon and Theo to discuss
the approval flow", came back with a good title and the three people still in it:
waiting-on held one person, refine proposed it as text only, and `M`'s meeting form
invited no one.

- **Waiting on several people.** `Waiting.on` stays the first; `Waiting.others`
  holds the rest (additive, `api_minor` 30). Every `~` adds one; `w` takes them
  comma-separated; a `waiting.on` filter matches any of them; `M` invites them all.
- **Refine lists everyone** an Item waits on or meets with (`refine.v3`), each name
  as written, and is shown the People already there by name.
- **The daemon resolves each name**, as `~name` would among People and then in Jira's
  directory: exactly one known Person; else exactly one directory user, added as a
  Person (so "Kaily" is Kaily Collins, not Kailyn Lake); else, when several users
  answer to it, a question on a first refine ("Which Jon: Jon Smith or Jon Ray?");
  else the text. Jira offline or refusing leaves the text, silently.

## Alternatives considered

- **Batching** (design 6.3: one call for every capture in the window). Five quick
  captures would cost one CLI run instead of five. But one answer then speaks for
  several Items, and a mistake in it reaches all of them. Seth chose one call per
  Item. Batching stays possible: the job already holds a list of Items.
- **A toast for each auto refine**. It would interrupt whatever the person is doing
  a few seconds after every capture. The `✦` says the same without that.
- **Refining MCP captures**. Claude Code already chose the words; refining them
  would be Claude tidying Claude.
- **Several rounds of questions**. They could loop, and each round is another call.
  One round answers what the text left out.
- **Keeping the answers on the Item** (in its private notes). Later refines would
  see them, and so would the person. But it writes to the Item without the person
  applying anything, and private notes are not sent to Claude by default
  (design 6.10).
- **An in-memory queue**, as M12 had. A delay of 30 s, and retries of up to half an
  hour, would not survive a daemon restart.

## Consequences

- With auto refine on, every typed capture costs one Claude call unless nothing
  changed since one was asked. `todo assistant usage` lists them as `auto refine`,
  and a retry that waits as `queued (retry 2 at 14:05)`.
- The runner wakes at most every five minutes when idle, and otherwise only when
  something is queued or due.
- `api_minor` 29: `Item.has_suggestion` and `ITEM_FIELD_HAS_SUGGESTION`,
  `Suggestion.questions`, `AssistantService.Answer`, `AssistantJob.trigger`,
  `attempts` and `next_attempt_at`, `AssistantConfig.auto_refine`. Migration `0013`
  adds the columns and the `assistant_calls` table, and marks the Items that a
  Claude Suggestion already waits on. The export carries the questions.
- MCP shows `claude_suggests` on an Item and `claude_asks` in `todo_suggestions`.
  Answering, like applying, is the person's.
