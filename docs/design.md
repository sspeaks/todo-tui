# todo-tui — Design Document

> Status: Draft v1 (reader-tested, 2 rounds) · Owner: sspeaks · Last updated: 2026-11-03
>
> Audience: an implementing agent who will design the gRPC APIs and then build the system. This doc defines *what* and *why*; API and schema details are deliberately left to the next phase except where they constrain the design.

## 1. Overview, Goals & Non-Goals

### 1.1 What this is

`todo-tui` is a personal, keyboard-driven todo system for the terminal. It has three parts:

- A **Rust daemon** that owns all data and logic, stores it locally in SQLite, and keeps linked items synced with an issue tracker (**Jira Cloud first**; GitHub, Azure DevOps and others later).
- An **Ink (React) TUI in TypeScript** that talks to the daemon over **gRPC on a Unix socket**, plus a CLI one-liner and an MCP server for Claude Code.
- Optional **Claude** integration that *proposes* refinements, merges, priorities, splits, reviews and drafts. You accept proposals one checkbox at a time.

The core idea is GTD-style **capture without friction**: dump a thought in seconds and trust the system to hold it. Then **clarify it later**, with help, into a well-formed item that can live in Jira when it belongs there.

### 1.2 Goals

1. **Frictionless capture**: under 3 seconds from any terminal or from Claude Code. Works offline. Never fails (2.1).
2. **Keyboard-speed triage and editing**: every common field change is one or two keys from the list (2.5).
3. **Jira is the source of truth for linked items**: sync is automatic and best-effort, conflicts resolve in Jira's favor, and **nothing you typed is ever silently lost** (5.1).
4. **Personal workflow on top of Jira**: waiting-on, deferral, someday, focus and private notes live locally, even on Jira items (3.2).
5. **Claude helps but never acts alone**: every AI output is a Suggestion reviewed in one pane (3.11, 2.6).
6. **Nothing stagnates**: stale detection and a weekly review keep the backlog honest (6.5).
7. **Future-proof**: the daemon owns all logic behind a versioned, additive gRPC contract, and trackers, Claude providers, clients and views are all pluggable (4.3, 8.1).
8. **Offline-first, local, exportable**: full functionality offline except network features, plus lossless machine-readable export (7.3, 7.4).
9. **Open-source ready**: no work data in the repo, permissive license, conformance-tested adapters (8.3).

### 1.3 Non-goals (v1)

Multi-device sync (other than through Jira) · team or multi-user features · web, mobile or desktop GUI clients · Jira Server/Data Center · OAuth · editing sprints or unmodelled custom fields · attachment contents · OS notifications and reminders · Windows · out-of-process adapter plugins · human-readable export · trackers other than Jira (until P5).

### 1.4 Glossary

| Term | Meaning |
|---|---|
| **Item** | The single todo entity, from a raw capture to a full Jira issue (3.1) |
| **Core / Overlay / Remote extras** | The three field layers; they determine who owns a field (3.2) |
| **Linked** | An Item with a `RemoteLink` to a tracker issue (3.3) |
| **Instance** | One configured tracker connection, e.g. `work-jira` (5.3). In 3.8 a *recurring instance* is one Item of a series instead |
| **Series / slot** | The Items sharing a `recurrence.series_id` / the date one of them is scheduled for, which the next counts from (3.8) |
| **Fixed / after-completion rule** | A repeat rule on set dates (`@daily`, `@mon,thu`, `@15th`) / one counted from the day the previous instance is done (`@3d`, `@2w`) (3.8) |
| **Scope** | A named tracker query that decides which issues are imported automatically (5.3) |
| **Snapshot** | The last pulled remote state of an Item; the base for conflict detection (5.4) |
| **Outbox** | Durable queue of pending pushes to a tracker (5.6) |
| **Suggestion / Patch** | A proposed change set / one checkbox-able field change within it (3.11) |
| **Tombstone** | A soft-deleted Item; blocks re-import and resolves merge aliases (3.7) |
| **Tracked set / pinned** | All linked Items, kept fresh by id regardless of scope / linked Items you promoted or attached, never archived for leaving scope (5.3) |
| **Event / `op_id`** | Recorded field change / the group of Events from one user action, the unit of undo (3.10) |
| **Revision** | Global counter bumped on every write; drives the change stream (4.4) |
| **Task kind** | One Claude feature: prompt, schema, trigger, model (6.2) |
| **Energy** | How much focus an Item takes, `low`, `medium` or `high`: a local Overlay field (3.2) |
| **L48 / N48** | "Last 48 / Next 48": the activity report of what moved in the last two working days and what is planned for the next two (6.6) |

### 1.5 How to read this document

Section 3 (the domain model) is the foundation, and everything else references it. The API design phase should start from 4.3 (the contract rules) and 4.4 (the change stream), deriving messages from Section 3 and RPCs from Sections 2, 5 and 6. Section 9 lists what is deliberately undecided.

## 2. User Experience

The TUI is designed for two speeds: **capture in under three seconds**, and **triage at the speed of keystrokes**. Every common action is one or two keys from the list, with no forms. Vim conventions throughout.

### 2.1 Capture paths

| Path | How | Notes |
|---|---|---|
| **CLI one-liner** | `todo add "call dentist ^fri +2"` (alias `todo a`) | Prints the short id and parsed fields, then exits. `todo add` with no argument reads stdin, **one capture per line**, for pasting a list or meeting notes. At a terminal each line is captured as it is entered, so Ctrl-C loses only lines not yet captured (normally just the one being typed); piped input is read whole first. |
| **TUI quick-add** | `a` from any view (`A`: as a subtask of the selected Item) | Inline input at the top of the list, with a **live preview** of parsed tokens as you type (`ParseCapture`, one request in flight, the latest text winning; a stale answer is never shown). `enter` saves and stays open for the next capture; `enter` on blank text closes; `esc` discards. A multi-line paste captures each non-blank line in order, as `todo add` reads stdin; text over the 64 KiB limit is refused in the client and kept. A capture whose answer was lost (daemon gone, deadline) is resent with the same `request_id` on the next `enter` of the same text, so it never lands twice; emptying the line or closing quick-add forgets it. If `A`'s parent is deleted while you type, the text stays, now for the top level. |
| **MCP** | From Claude Code: "add a todo to fix the flaky test" | Uses the same capture call; `created_via = mcp`. |

**Capture never fails for want of a daemon.** If the daemon cannot be reached or started within the auto-spawn budget, the CLI appends a line `{ "spool_id": <ULID>, "captured_at": <local timestamp with offset>, "text": "…" }` to `spool.jsonl` in the data directory (7.1), using an exclusive append lock, and exits successfully. The daemon imports the spool when it starts and every 30 s while it runs: each line with `ParseCapture(text, reference_time = captured_at)` so relative dates resolve against the capture time, `created_via = cli`, skipping any `spool_id` it has already imported (crash-safe). The file is truncated after a successful import; lines it cannot import (malformed, blank, or over the capture limit, 2.3) move to `spool.rejected.jsonl`. Text over the limit is neither sent nor spooled: the CLI reports it `NOT CAPTURED` and exits 1. Captures are always local first (`inbox`); nothing touches Jira until you promote.

**Shell prompt integration**: `todo status --short` prints compact counts for prompt or tmux status lines, e.g. `📥3 ⏰1`: 📥 = `inbox` Items, ⏰ = Items due today or overdue (`due_date <= today`). Both pass the implicit rules (2.4), so done, cancelled, archived and deferred Items never count. Zero counts are omitted, and nothing is printed when all are zero. ✦ (pending suggestions) joins in P2. It must never block or start anything: no spawn, no handshake (the one exception to 4.2), just one `GetStatusCounts` call under a **40 ms total deadline**; on any failure (no daemon, no answer in time, an older daemon answering `UNIMPLEMENTED`) it prints nothing and exits 0. `todo status` without `--short` behaves like other commands (auto-spawn, handshake, 5 s timeout) and prints the inbox, due and overdue counts and one line per counted view (2.2).

Future capture surfaces (Raycast, macOS Shortcuts, mobile) are just more gRPC clients. No design change is needed.

### 2.2 Layout

```
┌ 1 Inbox 3 │ 2 Today 5 │ 3 Next 12 │ 4 Waiting 4 │ 5 Someday │ 6 work-jira 18 │ 7 Archive ────┐
│ ▸ ○ +2 Fix flaky login integration test     PLAT-530  ^Fri  ⧗dana 3d  ✦  │ PLAT-530 · Bug        │
│   ○ +3 Renew passport                                 ^Nov 2            │ Fix flaky login …     │
│   ◐ +1*Ship auth migration                  PLAT-412  ^Today       ↑    │ Status   In Review ◐  │
│   ○    Call dentist                                                     │ Priority Medium (+3)  │
│                                                                          │ Waiting  Dana · 3d    │
│                                                                          │ Due      Fri Oct 24   │
│                                                                          │ ── Description ──     │
│                                                                          │ …                     │
├──────────────────────────────────────────────────────────────────────────┴───────────────────────┤
│ NORMAL │ work-jira ● synced 40s ago │ ↑1 pending │ ✦ 2 suggestions │ ? ask  : command  F1 help  │
└────────────────────────────────────────────────────────────────────────────────────────────────┘
```

- **Tab bar**: the views (2.4). A view with `show_count` set (every default but Someday and Archive) shows its count, a COUNT over the same query its list runs, so the badge always equals the rows (`GetStatusCounts(include_views)`). `1`–`9` jump to a view; `[` / `]` (and `h` / `l`, M8) go to the previous / next view.
- **List**: one dense row per Item: status glyph (`○` todo, `◐` in progress, `●` done, `⊘` cancelled), *effective* priority (`*` suffix = local override, 3.2), title, Jira key, due, waiting (person + age), and markers: `✦` pending suggestions, `↑` pending push, `!` sync conflict / push failure, `🔁` recurring. From M8 a one-cell energy glyph follows the priority (`▁` low, `▄` medium, `█` high), in a slot the list has while any of its loaded rows has an energy, so titles stay put as rows scroll. Columns drop before the title gets short (2.2's layout), so the slot never needs to move.
- **Detail pane** shows the Jira status *name* when linked (e.g. "In Review") with the category glyph; the local status otherwise.
- **Right pane**: shows either the **detail** of the selected Item, or the **Suggestions** drawer (`S` toggles). It follows the list selection.
- **Status bar**: mode, per-instance sync state (5.11), pending outbox count, global suggestion count, key hints.
- **Responsive**: at ≥ 110 columns, list and right pane sit side by side (~60/40). Below that, the list is full width and detail/suggestions open as full-screen overlays (`enter` / `S`, `esc` to close). Long titles truncate, never wrap, in the list.

**In P1 (M4)** the layout is this, minus what needs a P2+ service:
- **Screen**: the alternate screen; two bottom lines, a **status bar** and a **message line** (toasts, prompts, the `:` and `/` lines, the `dd` confirm). The frame is computed from the terminal size and never exceeds its rows (Ink would redraw the whole frame every time); only the visible rows are rendered. Below 40×8 the TUI shows only "Terminal too small". Crossing 110 columns closes the overlay.
- **Tab bar**: `View.name` and its `GetStatusCounts.views` count, zero counts omitted; when the tabs do not fit, the other tabs shorten to their initial and count, the current one whole. A transient `Search: q` tab follows the views while open (2.5).
- **Rows**: status glyph, effective priority (`*` for an override), title, progress, key, due (`^Today`, `^Tom`, a weekday within the week, `^Nov 2`, ISO in another year; red when overdue), waiting (`⧗dana 3d`, highlighted when the follow-up is due), then markers rendered from fields: `⏸Nov 3` when deferred into the future, `✦` (as built in M15: `has_suggestion`, a Claude Suggestion waits on it, ADR-0012), `↑`, `!`, `🔁`. Archived rows are dimmed. Each column is as wide as its widest visible cell; when the title would get narrower than 20 cells the markers go first, then the progress, then the waiting column is narrowed to 12 cells (names cut, the age kept) and then dropped, then the key, then the due. Relative labels and ages use `GetStatusCountsResponse.today`, the daemon's date.
- **Hierarchy on flat rows**: the views stay flat (a subtask is a row in whatever view its own status puts it in), so a row carries its context instead. A parent shows **progress** `2/5`, its direct subtasks' `subtasks_done`/`subtasks_total` (3.2), hidden at 0. A subtask shows its parent, dim, after the title: `write migration  ↳ Ship auth migration`, in the room the title leaves; it is cut first, never cuts the title, never widens a column, and is left out when fewer than 4 cells of it would fit. Both come with the Item, so no row waits on a fetch; the detail's Parent line shows `parent_title` until the parent is fetched.
- **Folding** (as built 2026-11-16, TUI only: no contract change): a subtask whose parent is in the same list is shown under it, not at its own place. The group sits where the parent sits, siblings keep the view's order, and each level is indented, `└ write migration`, with no `↳` because the parent is the row above. A subtask whose parent the list does not hold stays where it is, with its `↳`. A parent that heads a group shows `▸` folded or `▾` unfolded. Every parent starts folded. A folded parent still shows its **hot** subtasks (in progress, or due today or before, by the daemon's today) and any subtask on the way down to one, and says how many rows it hides in the markers, `⋯41`. `f` folds or unfolds the selected parent; on a subtask it folds its parent and selects it. `F` unfolds every parent in the tab, or folds them all when all are open. `A` unfolds the parent it adds under. A list `/` narrows, and a `Search:` tab, show every match, grouped but never folded. The parents unfolded are kept across runs in `folds.json` in the state dir (beside `recovered/`), this machine's TUI alone, written half a second after a change and at quit, the newest 1000 kept; a missing or unreadable file starts everything folded. The tab badge still counts the view's Items, so a folded tab can show fewer rows than its badge. `j`/`k`, `V` and the selection move over the rows shown; marks follow the tab's own rows, so a mark a fold hides is kept (`3 marked (1 hidden)`) and a bulk action acts on it. The phone and MCP list flat, as before.
- **Calendar**: under the detail pane when the list and detail are side by side and the body has room for it and at least 10 detail rows (so from 22 rows): this month and the next, Sunday first, in a fixed 9 rows (six weeks each). Today, the daemon's, is in inverse; a day with open Items due (one live `ListItems` over the two months, under the implicit rules) is bold, and red when past. The detail scrolls within the rows above it.
- **Sanitizing**: every piece of user text has C0/C1 controls, bidi overrides and escape sequences stripped before it is rendered: a title can hold ESC (only line breaks are refused), and Ink passes SGR codes through.
- **Empty states** follow the view's seed ("Inbox zero · a to add", "Nothing due today", …; a user view says "No Items match this view"); a narrowed list says what it matched.
- **Status bar**: mode (`NORMAL`, `ADD`, `EDIT`, `VISUAL`, …) · connection (`● live`, or `◌ reconnecting (n)` with the error, the list dimmed) · `saving…` once an action has run 250 ms · `N marked` (`(k hidden)` under `/`) · the pending prefix with its continuations (`p… 1–5 Set the priority · 0 Clear the priority`) · `/q · n` · `u: <undo entry>` (the top of the global undo stack, 3.10) · key hints. Sync state, the outbox count and suggestions join in P2.
- **Detail pane** (read-only in P1): title, status, priority (and override), due, defer, repeats (only with a rule, 3.8: the rule and the slot this instance is scheduled for, which the next counts from, `every Mon, Thu · this one Thu Oct 29`; an after-completion rule shows the rule alone, `3 days after done`, since its next counts from the day it is done), waiting (person, since and age, follow-up, reason), labels, created (with `created_via`), updated, description; archived, type, energy (M8), story points, estimates and private notes when set; the parent's title; the subtasks (any status); relations as "Blocks / Blocked by / Duplicates / Duplicated by / Related to", a deleted end dimmed. It follows the selection after about 80 ms; `tab` focuses it to scroll it.

### 2.3 Inline capture syntax

Parsed by the core (Rust) and exposed as a `ParseCapture(text, reference_time?)` RPC (reference time defaults to now), so CLI, TUI preview, MCP and spool import behave identically. A token is a whitespace-delimited word starting with a sigil; tokens never contain spaces except the quoted `~"…"` form. A token that fails to parse **stays in the title** and the parse result carries a warning (shown in the TUI preview, printed by the CLI). Everything else is the title. `\` escapes a sigil (`\#1 fan`). Capture text is at most **64 KiB** (65536 bytes of UTF-8): `CaptureItem`, `ParseCapture` and the spool import refuse longer text (`INVALID_ARGUMENT` on `text`), and an update refuses a longer title (`item.title`); description has no limit of its own.

On a shell command line, single quotes are the safe form. Unquoted, bash treats `#label` as a comment and `>next` as a redirect, zsh fails on `~name` ("no such user or named directory"), and zsh with `extendedglob` expands `^fri` as a pattern. Double quotes protect the sigils but still expand `$`. `%` needs no quoting.

| Token | Meaning | Examples |
|---|---|---|
| `+1` … `+5` | Priority: 1 = highest … 5 = lowest | `+2` |
| `^<date>` | Due date (grammar below) | `^fri`, `^tomorrow`, `^+3d`, `^2026-10-24`, `^nov2`, `^eow` |
| `#<label>` | Label (tag) | `#auth #oncall` |
| `~<person>` | Waiting on: the one known Person (3.5) the text names, else free text (as built in M14: a username, an email or a whole display name, else a display name's first word, case-insensitive; two or more never guess, and the draft says how many) | `~dana`, `~"the vendor"` From the M15 follow-up (ADR-0012) each `~` adds a person, as `#` adds a label: `~kaily ~jon ~theo` waits on all three, each matched on its own, a repeat counted once (no longer "overridden by"). |
| `>someday` / `>next` | Initial status refinement (default `inbox`) | `>someday` |
| `@<rule>` | Repeats (rule grammar below, 3.8) | `@daily`, `@weekdays`, `@mon,thu`, `@15th`, `@2w` |
| `%<energy>` | Energy (M8, 3.2): `low`, `med` or `medium`, `high`, case-insensitive. Anything else stays in the title ("not an energy level") | `%low`, `%high` |

**Date grammar** (shared by `^`, the `^` / `D` prompts, and follow-up dates), case-insensitive, resolved in local time against the reference time. The prompts use `ParseDate(text, reference_time?)` (a leading `^` is allowed), since `ParseCapture` applies no token to text with no title words:

| Form | Meaning |
|---|---|
| `today`, `tod`, `tomorrow`, `tom` | As named |
| `mon` … `sun` (3+ letters) | Next occurrence **strictly after** today (`^fri` on a Friday = next week's Friday) |
| `+Nd`, `+Nw`, `+Nm` | N days / weeks / calendar months from today |
| `eow`, `eom` | This week's Friday (next Friday if today is Sat/Sun) / last day of this month |
| `YYYY-MM-DD` | Absolute |
| `<mon><d>` e.g. `nov2`, `nov02` | Next occurrence of that month/day (this year if not passed, else next year) |

**Repeat rule grammar** (shared by `@` and the `@` prompt), case-insensitive. The prompt also takes spaces (`mon, thu`, `@ daily`); a capture token cannot hold one, so `@mon, thu` warns "a day is missing between commas" and leaves `thu` in the title. The prompt uses `ParseRecurrence(text, reference_time?, anchor?)` (a leading `@` is allowed), which returns the rule, its first date and any warning. `weekly` and `monthly` take their day from the **anchor**: the capture's winning `^` date, else today (in the prompt, the Item's due date, else today). The rule is resolved after every token is read, so `@weekly ^fri` is `^fri @weekly`. As for every sigil, a later `@` overrides an earlier one with a warning, a bad one stays in the title (`@home`: "not a repeat rule"), `\@` escapes, and `bob@x.com` is title text.

| Form | Meaning |
|---|---|
| `daily` | Every day |
| `weekdays` | Monday to Friday |
| `weekly` | On the anchor's weekday |
| `mon,thu` (each a prefix of 3+ letters: `thu`, `thurs`, `thursday`) | On those weekdays; repeats collapse. `weekdays` does not combine with names (`weekdays,sat` is refused) |
| `monthly` | On the anchor's day of the month |
| `1st` … `31st` | That day of every month, or the month's last day when it is shorter (`@31st`: Feb 28, then Mar 31). The suffix must match the number: `22nd`, not `22th` or `22` |
| `<N>d`, `<N>w` | N days / weeks after the previous instance is completed (1 to 3650 days: `@0d` is refused, `@521w` is the most weeks) |

A capture with `@` starts a series in the capture op (3.8), and is never deferred. With a fixed rule its slot is the rule's first date on or after the `^` date, else today (`CaptureDraft.recurrence_first`). Without a `^` date that is also its due date, and the preview and `todo add` show it as one; a `^` date off the schedule is kept as the due date, and the preview adds the slot, `first Mon Oct 26`. The instance stands for that slot, and the next counts from it (3.8). An after-completion rule has no slot of its own: without a `^` date the instance has no due date, and the next is due its N days after this one is done. `todo add` prints the rule as a token, a resolved `weekly` or `monthly` with its day (`@monthly ^2026-11-01` prints `@1st`); the quick-add preview adds `repeats every Mon, Thu`.

### 2.4 Views (tabs)

Views are **saved queries**: a server-side filter + sort (4.3 rule 6). The defaults below are just preconfigured saved views; you add, edit, rename, reorder and delete views with `:view` commands (M6), whose filter is written as query text (4.8 "Query text", ADR-0004).

| # | View | Shows | Default sort | Count |
|---|---|---|---|---|
| 1 | **Inbox** | `inbox` | Oldest first (process in order) | yes |
| 2 | **Today** | Overdue or due today, `in_progress`, waiting follow-ups due, `focus_week` = this week | Overdue → effective priority → due | yes |
| 3 | **Next** | `next` + `in_progress` | Effective priority → due | yes |
| 4 | **Waiting** | `waiting` set | Longest waiting first (`waiting.since` asc) | yes |
| 5 | **Someday** | `someday` | Last touched (`updated_at` desc) | no |
| 6 | **<instance id>** (e.g. `work-jira`), one tab per instance (P2) | Open (not done/cancelled) Items linked to that instance | Remote key | yes |
| 7 | **Archive** | Archived (any reason, deferred included), and done/cancelled Items not yet archived; archived Items are dimmed | Last updated first (`updated_at` desc: a done Item has no archived date; the auto-archive bumps `updated_at`, so an Item it archives moves to the top, 3.7) | no |

Exact filters are in 4.8. Archive must show done Items: otherwise `x` would make an Item vanish from every tab for the 7 days before the scheduler archives it `auto_done` (3.7).

**Implicit rules** apply to every view, `ListItems` and count: exclude deleted; exclude archived; exclude `done`/`cancelled`; exclude `defer_until` in the future (a deferred Item is hidden from Today even when due). Only the filter's `include_*` flags lift them, never its clauses (4.8). `/` and `:search` are in 2.5. So an open Item deferred into the future, and not archived, is in no default view: `:view new Deferred has:defer_until include:deferred sort:defer_until` makes a view of them, `:search` finds one, and `D` with an empty date un-defers it.

Views are stored **in the database** (not the TOML), one set per data directory, and created and edited with `:view new|edit|rename|delete`, ordered by `:view move` (M6), through `ViewService.CreateView`, `UpdateView`, `DeleteView` and `MoveView`. View edits are not undo entries: each is an op for its request id, but writes no events (`:view delete` confirms instead). Names are unique ignoring case (in every script), 1–64 characters. Positions stay dense: an edit that moves views gives each a revision and a `view` Change.

**`:view` (M6)**: `:view new <name> [query]` opens a prompt for the query (or, with one, creates the view at once); as you type, `ParseQuery` shows `→ 12 items`, or the first error with its span coloured, and `enter` stays open on an error. `:view edit [name]` opens the prompt prefilled with the view's `View.query`; saving sends the revision it started from, and a view changed elsewhere with its query unchanged is saved again silently (three times at most), else its new query shows and the next `enter` overwrites it. `:view rename [name] <new>`, `:view move [name] <n|left|right|first|last>` (1-based, as tabs are numbered) and `:view delete [name]` (a seeded view says it will not come back). No name, or `.`, is the current tab; a name with spaces is quoted. `tab` completes the subcommand, then a view name. With every view deleted the body says to make one. **Seeding**: the defaults are `todo_core::view::defaults()` (FakeDaemon mirrors them), each with a seed key (`inbox`, `today`, `next`, `waiting`, `someday`, `archive`). At `Store::open`, after migrations and in one transaction, each default whose key is not yet in `view_seeds` is appended after the existing views (a taken name gets a number), its key recorded, and a `view` Change written; no op or event. So the defaults appear on first run, a default added in a later version is seeded once into existing databases, and a deleted seeded view is never re-created. P2 seeds an instance's tab the same way, with key `instance:<id>`, when the instance first appears in config; P2 also decides where it goes (M3 seeds positions 0–5).

### 2.5 Keymap (normal mode)

All bindings live in one declarative keymap table (4.6), are listed in the `F1` help overlay, and are user-overridable. Each binding has a stable snake_case action id (`set_priority_1`, `mark_done`, `edit_labels`, …), which is what config names (8.2). The `[keymap]` overrides (M6) are applied by the TUI as one set, a sequence naming the action it runs; one that would make a sequence both complete and a prefix is skipped with a warning (`:config` shows it). The help, the status bar's hints and the toasts' key hints name the keys in effect. The help overlay is generated from the table (only what runs now, each binding once), plus a capture-syntax, repeat-rule and date-grammar cheat sheet. `/` in it (`help_search`) narrows it as it is typed to the rows that hold every word, in any case, in their keys, their text or their section's name, each row under its section and the words lit up, and the status bar shows it as the list's `/` does (`/due · 7`); `enter` keeps it for `j`/`k` and `/` edits it again, `esc` while typing shows all of the help where it was, and closing the help drops it. It opens with `?`, any F-key (Ink delivers every F-key alike, so F1 cannot be told apart) or `:help`, the fallback for a terminal that keeps F1; in P4 the Ask bar takes `?` and help keeps the others.

**Key handling**: one input mode owns the keys at a time (normal, quick-add, prompt, status picker, confirm, command, `/`, help). Ink hands over a whole stdin chunk at once, so each chunk is split into one token per key: `jjj` is three moves, `milk⏎bread⏎` two captures. Ink reports ESC then a key within 20 ms and Alt+key alike: outside a text line that is `esc` then the key; in a line Alt with an arrow, `b`, `f`, `d` or backspace moves or deletes by word, and other Alt+named keys do nothing, so they never throw the line away. There are **no counts and no timeouts**: digits switch views, and `d`, `g`, `p` are prefixes (no binding is both complete and a prefix; a test enforces it). An unbound continuation (`d j`, `p 9`) is dropped with a hint, and the status bar shows a pending prefix with its continuations. A bracketed paste never runs as keys: in normal mode it is ignored with a hint.

**Navigation**: `j`/`k` move · `gg`/`G` top/bottom · `ctrl-d`/`ctrl-u` half-page · `tab` cycle focus list ↔ right pane · `1`–`9`, `[` / `h`, `]` / `l` views (`[` and `]` wrap; `h` and `l` from M8, and before that as a `[keymap]` override once M6 has them, 8.2) · `/` incremental filter (below) · `f` / `F` fold or unfold this parent's subtasks / every parent's (2.2 "Folding") · `esc` clear / close. `esc` steps back one level per press: a pending prefix, then the detail (overlay or focus), then a `V` range, then the `/` narrowing, then the marks; on the `Search:` tab with nothing else to clear, back to the view it was opened from. `n`/`N` stay unbound.

**`/` and `:search`**: `/` narrows the current view **on the server** as you type: `ListItems(view_id = current, filter = {any_of: [title, labels, remote_link.key MATCHES q]})`, one request in flight and the latest text winning (no debounce). `enter` keeps the narrowed list, `esc` clears it (back to the selection and scroll from before `/`), a view switch clears it, and the tab count stays un-narrowed. Blank or token-less text is un-narrowed (MATCHES refuses blank text), and the text is capped at 1024 bytes. The selection stays on its Item while it still matches, else goes to the first row. A narrowed list holds only matches, so `n`/`N` are not match jumps. `:search q` searches everything: no view, `any_of` the same targets plus description, with `include_archived`, `include_done` and `include_deferred` (deleted Items stay hidden), most recently updated first. It opens a transient `Search: q` tab after the views; a new `:search` replaces it, and leaving the tab closes it. MATCHES takes plain words, each a prefix, ignoring case and accents (4.8).

**Item actions** (on the selected Item, or on all marked Items). The list keys act on the Item the detail pane shows; with the detail as an overlay, on the Item it shows until `esc`.

| Key | Action |
|---|---|
| `a` / `A` | Quick-add / quick-add as child of selected |
| `enter` | Open detail. Read-only in P1, where every field P1 edits has its own key; field-by-field editing (`j`/`k` over fields, `enter` edits one, which reaches the local priority override and private notes) arrives in P2 |
| `i` | Edit title inline (prefilled; the title is literal, tokens are not parsed) |
| `E` | Edit description in `$EDITOR` (4.6) |
| `p` then `1`–`5` / `0` | Set priority (the Core field: pushed to Jira when linked) / clear (`0` is rejected with a message if the tracker requires a priority). The local override is set from the detail pane |
| `^` | Due date prompt (same date grammar as the `^` capture token), prefilled with the ISO date and previewed through `ParseDate` as you type (`→ Fri Oct 30`, or the warning, which keeps the prompt open on `enter`). **Empty + `enter` clears** the field, and the preview says so first; there are no magic words |
| `D` | Defer until… (as `^`) |
| `@` | Repeat rule prompt (grammar in 2.3), prefilled with the rule as a token without its `@` (`mon,thu`, `15th`, `2w`), and previewed through `ParseRecurrence` against the Item's due date, else today (`→ every Mon, Thu · first Mon Nov 2`, or the warning, which keeps the prompt open on `enter`). `enter` sends `SetRecurrence` (3.8). **Empty + `enter` stops the repeat**, and the preview says so first. A rule on a done or cancelled Item is refused: reopen it first |
| `w` / `W` | Set waiting-on / clear waiting. `w` is one line, `<person> [^date]`: a trailing `^date` is the follow-up, the rest the person (free text, spaces allowed); `tab` completes the person from the People known, then the `waiting.on` texts already in use; from M14 a `tab` that finds no one here asks Jira's directory, and the preview says what `enter` saves (a Person with their address, one "new, from Jira", or the text). The same person (by id, or the same text case aside) writes only `waiting.follow_up_on`, keeping `since` (and the age the Waiting view sorts on); a new person replaces `waiting`, so `since` becomes today. Empty clears From the M15 follow-up, `w` takes several people, comma-separated (`Kaily, Jon Smith ^fri`): `tab` completes the name after the last comma, and the same people in any order keep `since`. |
| `s` | Status picker: a letter each, `i` inbox · `n` next · `p` in progress · `s` someday · `d` done · `c` cancelled; `j`/`k` + `enter` also work; the current status (with marks, the one they share) is ticked |
| `x` / `X` | Mark done / cancelled. No toggle: on an Item already done the toast says "already done; s to reopen" |
| `t` | Edit labels: prefilled `#a #b`, edited as the whole set (`#` optional; one `#` comes off, as in capture, so `##a` is the label `#a`). With marks, `+a -b` adds and removes on each Item's own set |
| `e` then `l` / `m` / `h` / `0` | Set energy low / medium / high, or clear it (M8, 3.2). Local only, never pushed. Mark-aware |
| `M` | Schedule a Teams meeting about the Item, or about the marked Items together (M8, 2.9) |
| `P` | Promote to Jira (target from config; shows missing required fields on failure, 5.7) |
| `L` | Link (attach) to an existing Jira issue by key |
| `o` | Open in browser (Jira URL) |
| `z` | Archive / unarchive |
| `dd` | Delete (local only; confirm `Delete "X" and its 2 subtasks? y/N`, or `Delete 3 items and their 2 subtasks? y/N` with marks, counting direct subtasks not marked themselves; `y` deletes, any other key cancels and is swallowed). `d` is reserved as a prefix, so it is not bound alone |
| `m` / `V` | Mark / visual range-mark for bulk actions. `m` toggles and moves down; `V` marks the rows between where it started and the selection, by index, until `V` or `esc` |
| `u` / `ctrl-r` | Undo / redo (per `op_id`), with `expected_op_id` from the status bar's `u:` entry, so `u` never undoes an op you have not seen (an `UNDO_STACK_CHANGED` refusal says what `u` now undoes). The toasts use the CLI's words: `Undid: …`, `Could not undo: …`, `· N changes kept (changed since)`, `Nothing to undo` |
| `gs` | Sync now |

**In P1 (M4)**: `P`, `L`, `o`, `gs`, `S` and the `space` leader are unbound until their services exist (P2–P4). **Marks** belong to the current view: a view switch, a successful bulk action and `esc` clear them; an Item that leaves the view leaves the marks; `/` keeps them (`3 marked (1 hidden)`). When the view has marks, the mark-aware keys `x X s p ^ D w W t z dd @` (and `e`, M8) act on every marked Item through one `BatchMutate`, so one undo entry (`mark done (3 items) · u undo`); `z` on a mixed set archives if any is unarchived. `@` is prefilled with the rule the marked Items share, if they share one, and resolves its text against each Item's own due date (one `ParseRecurrence` per date), so `weekly` repeats each on its own weekday; each Item without recurrence gets its own series. `i`, `E`, `A` and `enter` act on the selected Item only, `u` and `ctrl-r` on the global stack. More than 1000 marks is refused, since splitting the batch would split the undo.

**Claude actions** (`space` leader; hidden if no provider configured): `space r` refine · `space p` prioritize · `space s` split · `space c` draft comment · `space l` find related · `space m` draft a meeting agenda (2.9). All but the agenda produce Suggestions; the agenda is text for the meeting form, like the standup (6.6). `?` opens the **Ask bar** (6.7). **As built (P3 M12)**: `space r` and `:refine` only, mark-aware; without `[assistant] provider` `space r` is no key and `:refine` says how to turn it on. The status bar shows `✦ refining…` while a refine runs, and a toast says what came of it. **Added after M15**: `space a` and `:claude` split the TUI's tmux pane side by side (`tmux split-window -h -t $TMUX_PANE`, the TUI's working directory, `TODO_TUI_HOME` passed on) and run the person's own `claude "Help me address todo item <short id>"` there, interactive, with their MCP servers, so it reads the Item through `todo mcp`. Outside tmux but in Rex it does the same with `rex split -b $REX_BLOCK --split=right` (`-c` the working directory, `--env TODO_TUI_HOME=…`); inside tmux in Rex, tmux wins, being the nearer pane. It is not the daemon's assistant, so it needs no `[assistant] provider` and stays bound without one. Outside both a toast gives the command to run; with no `claude` on `$PATH` it says so. Nothing is written.

**Command line** (`:`) with fuzzy completion, which doubles as the command palette: `:review`, `:standup`, `:sync`, `:promote`, `:link PLAT-123`, `:export`, `:view new …`, `:help`. P1 runs `:q`/`:quit`, `:help`/`:h`, `:search <q>`, `:refresh`, `:config` (the file and its warnings, the keymap's first), `:view …` (2.4) and `:export [path]` (7.4, to `~/todo-export-YYYYMMDD-HHMM.jsonl` by default), with `tab` prefix completion (the fuzzy palette comes later); a planned command says when it arrives (`:l48` and `:meet` in M8, `:sync`, `:promote`, `:link` and `:w` in P2, `:review` and `:standup` in P4), anything else "Not a command".

**Quitting**: `q`, `:q` and `ctrl-c` in normal mode; in an input mode `ctrl-c` cancels it. Quitting waits up to 1 s for an action in flight. `ctrl-z` stops the TUI as a shell job (`fg` resumes it, redrawn, the change stream catching up); with no job control it says so and carries on.

**Editing safeguards**: Core edits on a linked Item assigned to someone else ask for confirmation first (5.9). Editing a lossy description warns first (5.6).

### 2.6 Suggestions pane

The single place where you review AI proposals **and** sync fallout:

```
✦ Suggestions (2 items, 7 changes)                         enter toggle · ctrl-s apply · r reject
▾ Fix flaky login integration test · refine · "Inferred from your note"
   [x] title       follow up w/ Dana re… → Fix flaky login integration test
   [x] type        Task → Bug
   [ ] priority    — → +3
   [x] waiting     — → Dana (since today)
   [x] relate      ↔ PLAT-412 Auth test suite timeouts
▾ PLAT-530 · sync_conflict · "Jira changed priority while you were offline"
   [ ] priority    +1 (Jira) → +2 (yours)
```

- `j`/`k` move between suggestion headers and patch rows. **`enter` toggles the checkbox** under the cursor (on a header: toggles all its *ungrouped* patches). Ungrouped patches start **checked** for `source: claude` and **unchecked** for `source: sync` and `source: rules` (re-applying a conflict is opt-in). Grouped patches never start selected.
- Patches in an **alternative group** (3.11) render as radio buttons `( )` / `(•)`: checking one unchecks the others; none is pre-selected.
- `ctrl-s` (or `:w`) **applies all checked patches** across all suggestions in one undoable operation. Patches that became stale since rendering are skipped, not applied, and the toast says how many. Unchecked patches stay pending.
- `r` rejects the suggestion under the cursor; `R` regenerates it (Claude kinds only). `e` edits a proposed value before applying (recorded for learning, 6.8).
- Stale patches (3.11) are shown struck through and cannot be checked.
- Scope: `S` on an Item filters the pane to that Item; `:suggestions` shows everything.
- **As built (P2 M10)**: `S` and `:suggestions` both open the whole pane (no per-Item filter yet), listing the sync kinds: a heading per Suggestion (`PLAT-530 · sync_conflict · Jira changed the title on PLAT-530 while yours waited to push`, a `push_failed` with Jira's error) and a row per change, the status pair one row (`[ ] status  to do (Jira) → done (yours)`). `j`/`k`, `enter` or `space` (on a heading: all its changes), `ctrl-s` or `:w`, `r`, and `esc`, `q` or `S` to close; the cursor follows its row when others change. `R`, `e`, alternative groups and struck-through stale rows wait for P3's Claude kinds; a stale patch is skipped at apply, and the toast says so. Someone else's issue asks first ("PLAT-4 is assigned to Alex: change it in Jira? y/N"), and the yes goes with the apply as `confirm_not_mine`. The status bar shows `✦ 1` while a Suggestion waits.
- **As built (P3 M15, ADR-0012)**: a Claude Suggestion may carry **questions** (at most three), shown as `? Which thing?` rows under its heading, with `(a to answer)`. `a` asks them one at a time on the message line (`Which thing? (1/2)`; an empty answer skips one, `esc` goes back to the pane) and sends the answers (`AssistantService.Answer`): Claude is asked again with them, as the person's refine, and its Suggestion replaces the one answered. It asks nothing more. `a answer` is in the pane's hints only while one asks. A refine that finishes with something to say expires the Item's older Claude Suggestion still waiting.

### 2.7 Weekly review mode

`:review` (or the prompt shown at first launch on the review day) enters a full-screen guided flow through the five steps in 6.5. Each step is a list + Suggestions pane pair using the same keys as above. `]` / `[` go to the next / previous step, and the progress indicator shows the step. Exiting early saves progress (a review session record: week, current step, Items handled), and `:review` resumes it.

### 2.8 Feedback and errors

- Every mutation gives immediate visual feedback (optimistic, from the local daemon) with a one-line toast for anything non-obvious ("Promoted → PLAT-531", "Undid: mark done (3 items)").
- Errors never block: failures become `!`-marked Items plus Suggestions (`push_failed`), and auth problems show in the status bar.
- Background events don't move the selection or scroll position. New rows appear in place, briefly highlighted.

**In P1 (M4)**:
- **The serial action pipeline.** The TUI is not optimistic: the local daemon settles an action in about 5 ms at 60 rows (50 ms at 2000). Every key queues behind the action in flight, which runs in order: the RPC; the response's Items into the live store; an awaited reload of the current view and the undo state; the toast; then the next key. So `xx` completes two Items, never one twice, and `j` after `x` moves in the list as `x` left it. "saving…" shows once an action has run 250 ms.
- **Toasts** go on the message line, one at a time, newest wins: info for 4 s, errors for 8 s or until the next key. Toasted: actions that move or remove a row (`x X s z D dd`, and a plain edit that takes the Item out of the view), every bulk action, a capture into a view that will not show it (`capture "x" → Inbox`), undo and redo, errors. Not toasted: plain edits (`p ^ t i w @`). An action's text is the `OpSummary.description` of the top undo entry, read with `GetUndoState` in the settle when its `op_id` is the action's, plus ` · u undo` (`mark done (3 items) · u undo`, `delete "P" and 2 subtasks · u undo`, `mark done "water plants" · next Mon Nov 2 · u undo` for a recurring Item, 3.8); when another op landed on top first, a client-side description without the `u` offer.
- **Errors** map to one line: `ITEM_DELETED` / `ITEM_NOT_FOUND` "“X” was deleted elsewhere" (in a bulk action that Item is dropped and the batch retried once, with a new `request_id`); `PARENT_DELETED` "Undelete the parent first"; `ITEM_CLOSED` "“X” is done or cancelled: reopen it first"; `INVALID_ARGUMENT` with its `BadRequest` field; `UNDO_STACK_CHANGED` "Undo stack changed — u now: …"; anything else its code and message. Keys queued behind a failed action that would act are dropped ("· 2 keys dropped"); the navigation keys queued before them still run; text typed into quick-add is kept as lines to capture next.
- **The daemon going away**: the status bar shows `◌ reconnecting (n)` with the error and the list dims; navigation keeps working on the rows shown. An action cut by a connection failure waits up to 5 s for the stream to be live, then sends the **same request** again, `request_id` and all, so it applies once (4.3 rule 4); otherwise "Not saved: daemon unavailable", with any typed text kept. The live store respawns the daemon at the start of an outage and every 5 s while it lasts.
- **Selection**: an Item id, remembered per view. When the Item leaves the list (your action or another client's), the selection falls to the row now at its index, or the last row; when your own action reorders the list (`p 1` in Next), it follows the Item. Background changes never move the selection or the scroll: the scroll is anchored on the top row's id, with a scrolloff of 2. Rows a background change brings into view are highlighted briefly.
- **Midnight**: a 60 s poll compares the local date with `GetStatusCountsResponse.today` and, once it passes, re-reads the views and counts once per `today` (4.4). A single long timer would stall while a laptop sleeps.

### 2.9 Scheduling a Teams meeting (M8)

Some todos are really "get these people in a room". `M` (and `:meet`) opens Microsoft Teams' new-meeting form, already filled in, so you finish scheduling there. todo-tui never creates the meeting itself: it needs no Microsoft login, no Graph API and no credentials, and Teams' own scheduling assistant still shows who is free.

- **How**: Teams accepts a deep link, `https://teams.microsoft.com/l/meeting/new?subject=…&content=…&attendees=…&startTime=…&endTime=…`. Each parameter is optional, values are percent-encoded with `%20` for a space (Teams refuses `+`), times are ISO 8601 with a UTC offset, and Teams has no location parameter. The daemon builds the link (`ItemService.BuildMeetingLink`, so MCP and the CLI build the same one) and the client opens it as `o` opens a Jira URL: `open` on macOS, `xdg-open` on Linux. Teams, desktop or web, then shows the form; nothing is saved until you press Send there.
- **What it fills**: the subject is the Item's title, or for marked Items the first title plus `+ 2 more`. The content is the description's first paragraph and, for linked Items, the Jira key and URL. The attendees are the email addresses of `waiting.on`, the assignee and the reporter, from People (3.5), so before P2 there are none and you add them in Teams. As built in M14: a Person's current address (the first of their emails). A `waiting.on` that is free text containing one `@` (`~dana@example.com`) counts as an address in P1 too. No times are filled: Teams applies its own default, and its scheduling assistant is the right place to find a slot. From the M15 follow-up: everyone `waiting` holds, the first and the others.
- **The prompt**: `M` opens a one-line prompt prefilled with the subject, then `enter` opens the link. `M` on a done or cancelled Item works (a post-mortem is a meeting too).
- **Afterwards**: nothing is recorded on the Item, so `M` writes no event and is not an undo entry. If the meeting is something you now wait on, `w` sets that as usual.
- **Feasibility**: the link opens the form only for an account whose Teams can schedule meetings, and an organisation can block deep links; then the browser shows Teams' own error. Opening the URL is the whole integration, so there is nothing to keep in sync.
- **Claude (P4)**: with a provider configured, `space m` drafts the agenda for the `content` from the Item, its subtasks and recent events, shown in the prompt for you to edit first, as a `comment_draft` is (6.2).
- **Config** (8.2): `[meetings] provider = "teams"`, the only provider; `"none"` unbinds `M`. Outlook (`outlook.office.com/calendar/deeplink/compose`) and Google Calendar links take the same fields, so another provider is just another link builder.
- **As built (M8)**: `BuildMeetingLink(ids, subject)` returns the URL, subject, content and attendees; with meetings off it fails `FAILED_PRECONDITION` / `MEETINGS_OFF`, and `:meet` says so. The content is cut at 2000 bytes (long links fail in some browsers), attendees are deduplicated ignoring ASCII case, and control characters become spaces. The prompt is a `meeting` PromptKind with no preview; when `open` / `xdg-open` cannot start, the error toast carries the link. On macOS the TUI opens the desktop app's own form of the link first, `msteams:/l/meeting/new?…`: given the `https` link, a browser can show web Teams instead of handing the form to the app. When no app claims `msteams:` (`open` fails at once), the `https` link goes to the browser. There is no CLI command; MCP has `todo_meeting_link`, read-only since it writes nothing. FakeDaemon builds the same link (`packages/client/src/meeting.ts`, Rust's whitespace and case rules), checked by a suite both daemons run.

## 3. Domain Model

### 3.1 One entity: the Item

Everything is an **Item**. A two-second capture ("call dentist") and a fully specified Jira bug are the same type at different levels of completeness. A capture is just an Item with a `title` and `status = inbox`; every other field is optional. There is no separate "quick note" type to migrate later.

Every Item has:

- **`id`** — a local ULID, assigned at creation, never changes, never reused. All local references (relations, events, suggestions) use it.
- **`remote_link`** (optional) — present once the Item is linked to a tracker issue. See 3.3.
- **`created_via`** — `tui | cli | mcp | mobile | remote_import | restore | split | recurrence`, for filtering and for the standup.
- **`created_at`, `updated_at`** — local timestamps (distinct from `remote_*_at`).
- **`revision`** — the global revision (4.4) of the Item's last change; used as an etag by clients.

There is deliberately no separate "context" field (GTD `@phone` / `@errands`). Labels cover it (`#phone`).

### 3.2 Three field layers and ownership

Item fields fall into three layers. The layer determines **who owns the field**, and ownership is the single rule the sync engine (Section 5) follows.

| Layer | What it is | Owner when unlinked | Owner when linked |
|---|---|---|---|
| **Core** | Fields that map to standard tracker fields | Local | **Remote (Jira)** |
| **Overlay** | Fields with no tracker equivalent; personal workflow metadata | Local | **Local** (never pushed) |
| **Remote extras** | Tracker fields we don't model (custom fields) | n/a | Remote, read-only in v1 |

"Owner" means: on disagreement, the owner's value wins. For a linked Item, a local edit to a Core field is a *request* to change Jira; it is pushed via the outbox and only becomes authoritative once Jira accepts it (Section 5).

#### Core fields

| Field | Type | Notes |
|---|---|---|
| `title` | string | Jira `summary` |
| `description` | Markdown | Converted to/from Jira ADF; lossy for exotic ADF nodes (panels, macros). Lossiness must be detected so an unedited description is never re-pushed and corrupted. |
| `item_type` | enum-ish string | `task` by default; Jira issue type name when linked (`Bug`, `Story`, …) |
| `status_category` | `todo \| in_progress \| done` | See 3.4 |
| `resolution_kind` | `done \| cancelled`, only when category is `done` | Derived from the remote resolution when linked (5.8) |
| `remote_status_name` | string | Read-only, e.g. "In Review" (3.4) |
| `priority` | `none \| lowest \| low \| medium \| high \| highest` | Mapped to Jira priority names per instance (5.8). UI shorthand: `+1` highest, `+2` high, `+3` medium, `+4` low, `+5` lowest |
| `assignee`, `reporter` | Person ref | `reporter` read-only |
| `labels` | set\<string\> | Meaningful locally too |
| `components`, `fix_versions` | set\<string\> | Jira-only in practice; null when unlinked |
| `due_date` | date | |
| `parent` | Item ref | **The only representation of hierarchy** (epic / parent issue / sub-task / local parent); see 3.6 |
| `sprint` | string | Read-only in v1 |
| `story_points` | number | Mapped from an instance-configured custom field id |
| `original_estimate`, `remaining_estimate` | duration | |
| `resolution` | string | Read-only; informs `done` vs `cancelled` |
| `remote_created_at`, `remote_updated_at` | timestamp | Read-only |

#### Overlay fields (always local)

| Field | Type | Notes |
|---|---|---|
| `todo_refinement` | `inbox \| next \| someday` | Only meaningful while `status_category = todo`; retained (not cleared) otherwise, and reset per 3.4 when re-entering todo |
| `waiting` | `{ on: Person ref \| free text, reason, since: date, follow_up_on: date? }` or null | The "waiting on someone" flag. Orthogonal to status: an Item can be `in_progress` *and* waiting. |
| `defer_until` | date | Hidden from active views until this date |
| `private_notes` | Markdown | Never sent to Jira |
| `focus_week` | ISO week (e.g. `2026-W43`) or null | Set during the weekly review (6.5); the Item counts as "focus" while the week matches |
| `local_priority_override` | priority | Lets you rank an Item differently from its Jira priority without fighting your team. Views sort by *effective priority* = override if set, else `priority` |
| `archived` | `{ at, reason: user \| left_scope \| remote_unavailable \| auto_done }` or null | See 3.7 |
| `recurrence` | `{ series_id, occurrence_date?, rule? }` or null | The series the Item belongs to, the slot it is scheduled for, and its repeat rule (3.8). Written by `SetRecurrence`, a capture's `@`, the generation of a next instance, and undo and redo; `UpdateItem` refuses it |
| `energy` | `none \| low \| medium \| high` (M8) | How much focus the Item takes, the GTD "energy" context: so on a tired afternoon a view of `%low` Items gives you something you can still finish. Not size, which is what `story_points` and the estimates are for, and not urgency, which is priority. Set by the `%` capture token (2.3), `e` (2.5) and `UpdateItem`; copied to the next instance of a series (3.8). Never pushed: Jira has no such field, so it is the same on linked Items |

#### Remote extras

A JSON map of remote field id → raw value, refreshed on every pull. Stored so that nothing is lost, they are visible in a detail view, and Claude can read them for context. Not editable in v1.

#### Derived and sync-state fields (read-only, computed by the daemon)

`status` (the 6-value convenience status, 3.4) · `effective_priority` (override if set, else `priority`) · `is_overdue` (4.8) · `is_mine` (5.9) · `pending_fields` (Core fields with an un-pushed local value, 5.6) · `has_conflict` / `has_push_failure` · `description_lossy` and `description_dirty` (5.6) · staleness signals (3.10) · `scopes` (5.3) · `deleted_at` (3.7) · `subtasks_total` / `subtasks_done` (direct subtasks that are not deleted or cancelled, archived and deferred ones included, and how many of them are done) and `parent_title` (whenever `parent` is set, the parent deleted or not), computed when the Item is read (4.8).

Read-only Core fields (`reporter`, `sprint`, `remote_status_name`, `remote_*_at`, `resolution_kind` when linked) and remote extras **cannot be targeted by any patch or update**; the daemon rejects such writes.

### 3.3 Remote link

```
RemoteLink {
  tracker_kind    // "jira" (others later)
  instance_id     // which configured site, e.g. "work-jira"
  remote_id       // stable numeric id — the join key
  key             // "PLAT-530" — display only; changes if the issue moves projects
  url
  last_pulled_version   // Jira `updated` timestamp at last successful pull
  link_state      // pending (promote queued) | ok | broken (remote deleted / no permission)
  pinned          // true if created by promote or attach: never archived for leaving scope (5.3)
}
```

`remote_id`, not `key`, is the identity, because keys change when issues are moved between projects.

**As built (P2 M9, read-only)**: only **import** exists. A linked Item's Core fields are the tracker's, and a person's (or a Suggestion's) edit of one fails with `FAILED_PRECONDITION` / `LINKED_READ_ONLY` naming the field, until pushes arrive (ADR-0006). Overlay edits, archive and delete work as on any Item.

**As built (P2 M10, pushes; ADR-0007)**: a narrow set of Core fields is now pushed: `title`, `priority`, `labels`, `due_date`, and the status pair (`status_category` with `resolution_kind`, 3.4). A person's or a Suggestion's edit of one is taken while the Item's instance pushes (`push`, the default) and its link is `ok`, and queued in the outbox (5.6). Every other Core field (`description`, `item_type`, `assignee`, `components`, `fix_versions`, `parent`, `story_points`, the estimates) stays `LINKED_READ_ONLY`, as does every Core field of a broken link or under `push = false`. An instance's `local_fields = ["due_date"]` makes its due date an Overlay field in all but storage: the person's, taken with pushes on or off, never queued, empty on import and kept over pulls (for a Jira whose screens refuse it). The description waits for wiki-markup conversion (5.6 "Description safety").

**As built (P2 M11, ADR-0009)**: the `description` pushes too. It is Markdown on every Item: the adapter converts Jira's wiki markup on each pull (`todo_jira::wiki`), and the push sends it back as wiki markup. Whatever Markdown cannot express is kept, never dropped (5.6), so `description_lossy` and `description_dirty` are never set: nothing is lost, and `pending_fields` already shows an unpushed description.

An Item gains a link in one of three ways: **import** (an issue matched the configured auto-import query, Section 5), **promote** (you push a local Item to create a new Jira issue), or **attach** (you link an existing local Item to an existing Jira issue; Core fields are then overwritten by Jira's values, and any local Core values that differed are offered back to you as a Suggestion rather than silently discarded).

**As built (P2 M13)**: promote and attach both link through `todo_core::remote::link_to` (`Store::link`): the Item takes the issue's Core fields as a pull would, keeps its Overlay and its id, and is pinned (state `ok`). The pushed fields whose non-empty local value Jira's replaced (title, description, priority, labels, due date, status) become one `link_conflict` Suggestion (source `sync`, migration `0011`), its patches Jira's value → yours, unticked; applying one pushes it back. Labels compare as a set, and promote's description is compared as Jira reads back what it was sent, so a promote Jira took as sent offers nothing. A field the instance keeps local (`local_fields`) stays the person's, never offered. While the Suggestion waits the Item shows `has_conflict`, and pulls keep it. A local parent stays: a pull of an issue with no parent keeps one that no tracker knows (a local Item). Attach takes any issue the person can read, by key (a project key may have `_`), theirs or a teammate's. Neither is an undo stack entry (ops `promote`, `attach`): the issue has no inverse (3.10). An Item already linked, or an issue another Item holds, is `ALREADY_LINKED`.

### 3.4 Status

Status is **stored as three fields** (3.2) and **exposed as one derived 6-value `status`**:

| Derived `status` | `status_category` (Core) | `resolution_kind` (Core) | `todo_refinement` (Overlay) | Jira status category |
|---|---|---|---|---|
| `inbox` | `todo` | — | `inbox` | To Do |
| `next` | `todo` | — | `next` | To Do |
| `someday` | `todo` | — | `someday` | To Do |
| `in_progress` | `in_progress` | — | (retained) | In Progress |
| `done` | `done` | `done` | (retained) | Done |
| `cancelled` | `done` | `cancelled` | (retained) | Done, with a resolution listed in `cancelled_resolutions` (5.8) |

Clients change status with one call, `SetStatus(item, status)`, which the daemon decomposes into the three fields. Consequences for a linked Item:

- **Jira owns the category and resolution.** If Jira moves the issue between categories, local status follows. Arriving into To Do from another category sets refinement to `next` — **unless** the move was our own transition: a transition op records its `target_refinement` (e.g. `SetStatus(someday)` on an `in_progress` Item), and when the pull observes that category change the recorded refinement is used instead.
- **Local owns the refinement.** Moving an Item from `next` to `someday` never touches Jira.
- **Changing category locally** (e.g. `next` → `in_progress`, or `x` / `X`) enqueues a Jira *transition*. Which transition to use per (project, target category) comes from instance config, with a default (first available transition into that category; for `cancelled`, one that can set a cancelled resolution). If no valid transition exists, or the transition screen requires fields, the op fails and a `push_failed` Suggestion offers a `choose_transition` alternative group (3.11) and/or the missing fields.
- The exact Jira status name (e.g. "In Review") is `remote_status_name`, read-only, shown in the detail pane.
- **As built (P2 M9, read-only)**: an import into To Do gets `next`; In Progress, Done and Cancelled come from the category and the resolution (`cancelled_resolutions`). Changing the category locally is refused (`LINKED_READ_ONLY`) until transitions exist; `inbox` / `next` / `someday` within To Do are local and allowed.
- **As built (P2 M10)**: a change of category is one `transition` row in the outbox, the category and resolution kind judged as one pair. `x` closes with `done_resolution` (default `Done`), `X` with `cancel_resolution` (default `Won't Do`), from BRME's own record (ADR-0007); a cancel resolution missing from `cancelled_resolutions` joins it, and a done one in it gives way, so a close reads back as itself. The transition is the first Jira offers into the target category, or the one `transitions = { todo = …, in_progress = … }` names by its target status. A close sets the resolution the screen asks for, by the id Jira lists; a reopen never sets one. No transition, a screen needing another field, or a resolution Jira does not allow is a refusal: a `push_failed` Suggestion naming what Jira offers (no `choose_transition` group yet). No `target_refinement` is recorded, and none is needed: a pull never writes the refinement (Overlay), so `s someday` on an in-progress Item lands in Someday and stays there through its push and read-back. A move into To Do made in Jira keeps the refinement the Item had, too, not `next`.

`waiting` is a flag (3.2), not a status, because Jira will keep reporting "In Progress" while you wait on someone.

### 3.5 People

```
Person { id, display_name, emails[], remote_identities: [{ instance_id, account_id }] }
```

Assignee, reporter, and `waiting.on` reference People. People are created on demand from Jira data. `waiting.on` may instead be free text ("the vendor") so capture is never blocked on choosing a person. **As built (M15 follow-up, ADR-0012)**: waiting waits on several people: `waiting.on` is the first, `waiting.others` (proto field 5, the `waiting_others` column of migration `0014`) everyone else, none twice; `waiting.on` filters match any of them, and the meeting link (2.9) invites them all.

**As built (P2 M14, ADR-0011)**: People are made only by sync: each user a pull, a reconciliation or a link reads (and the token's own user, each pass), found by identity (instance, Data Center user key), its name and username following Jira, a new address added in front and a hidden one kept; migration `0012` (`people`, `person_identities`) reads every linked Item again so the free-text assignees and reporters become People, an ordinary sync change. Each change is a `TOPIC_PERSON` change before the Items naming the person. A person id given to an assignee, reporter or `waiting.on` must name a known person (`INVALID_ARGUMENT`). `~name` links on exactly one match (2.3), in the capture's own transaction; the draft carries `waiting_person` or `waiting_matches`. Old free text is left as it is. People are never deleted or merged; `todo people [query] [--jira]` lists them, MCP's `todo_people` too.

**People are P2.** Local-only P1 has no Jira data, so no Person can exist: assignee cannot be set and `waiting.on` is always free text. `Person`, `PeopleService`, the `person` topic and `~` fuzzy matching arrive with P2; creating "local People" from `~name` now would force a merge with Jira identities later. In P1 the `w` prompt completes from the free-text `waiting.on` values already on Items.

### 3.6 Relations

```
Relation { from: Item id, to: Item id, kind: blocks | duplicates | relates_to }
```

- Hierarchy is **not** a relation: it is the Core `parent` field only (3.2). Local Items may have local parents (Claude's `split` creates local children); a linked Item's `parent` is remote-owned and maps to Jira's parent field (epics, parents and sub-tasks alike).
- If **both** ends are linked to the same Jira instance, the relation is remote-owned and maps to Jira issue links.
- If either end is local-only, the relation is local.
- Promoting a child whose parent is linked creates it as a Jira child/sub-task of that parent.
- **Identity** is the whole triple `(from, to, kind)`. `relates_to` is symmetric and stored canonically with `from < to`, so either spelling names the same relation.
- **Local relations (M2)** change only through `AddRelation` / `RemoveRelation`, never `UpdateItem`. Both ends must exist and differ; to *add*, both must be live. A relation is kept when an end is deleted, listed on both Items (`Item.relations`; a client sees the deleted end through `GetItem`), and can still be removed. Each change is one op that bumps both ends' revisions (the Item aggregate) and records one `relation_add` / `relation_remove` event on `from`; it is an undo entry like any edit (3.10). Adding an existing relation or removing a missing one changes nothing. No `expected_revision`: relations are a set. Not part of `BatchMutate` yet.

### 3.7 Archive, delete, merge

- **Archive** hides an Item from active views but keeps it fully synced. Reasons:
  - `user` — you archived it.
  - `left_scope` — an **unresolved**, unpinned issue no longer matches any scope (e.g. reassigned). If it later matches again, it is automatically unarchived.
  - `remote_unavailable` — the Jira issue was deleted or you lost permission. The link is marked `broken` and content is kept.
  - `auto_done` — `done` / `cancelled` Items are archived after `archive_done_after_days` (default 7; applies to local and linked Items alike — an issue resolved in Jira is *not* `left_scope`). The scheduler (4.5) archives every live, unarchived done or cancelled Item whose `status_entered_at` (else `updated_at`, on a row written before it was recorded) is at least that many × 24 h ago. It sweeps at start, every 60 s and after each user op, so only while the daemon runs; a daemon that was stopped catches up on its first sweep. The days are `[ui] archive_done_after_days` (8.2, default 7; a bad value warns and uses 7), read on each sweep, so a reload applies at the next one. There is no switch to turn it off.
    - **Stickiness**: a `z` after the Item closed, archive or unarchive, is kept. So `z` before day 7 archives it now, and `z` on an Item the scheduler archived keeps it out for good, until it closes again. An Item with a non-`system` `set` event on `archived` (user, sync or suggestion) at or after its `status_entered_at` is skipped. Only a decision still in effect counts: not the scheduler's own events, not the restores an undo or redo writes, and not a `z` that was undone. Closing the Item again (done → cancelled too) restarts the clock.
    - **Healing**: `SetStatus` to an open status also clears an `auto_done` archive, in the same op. The scheduler unarchives any other Item archived `auto_done` that is open again (an undo of its completion), on the sweep the undo wakes, so moments later, in an op of its own.
    - **`updated_at`**: archiving bumps it, so auto-archived Items sort to the top of Archive (2.4).
- **Delete** is local only and never deletes in Jira. It is a **soft delete**: the Item row keeps its content and gets `deleted_at` (+ `merged_into` for merges). A deleted Item *is* the tombstone: it is hidden everywhere, and its `(instance_id, remote_id)` blocks re-import. Deleting cancels the Item's pending outbox ops that are not in flight. **Undelete** (the same thing as "un-forget") clears `deleted_at` and restores the Item with its original id and overlay; it is also what `u` does after `dd`. Outbox ops cancelled by the delete are **not** restored (the toast says how many were dropped). A linked Item is immediately re-fetched by id (5.5 step 2 rules) so changes made in Jira while it was deleted are applied. Tombstones are exported.
- **Parents** (M2): **Delete** also soft-deletes every live descendant, in the same op and with the same `deleted_at`; **Undelete** restores the descendants deleted by that same op, not those deleted before it. Undeleting an Item whose parent is deleted fails with `FAILED_PRECONDITION` / `PARENT_DELETED` ("undelete the parent first"); a `BatchMutate` is checked as it leaves the Items when it ends, so the order of its undeletes does not matter. Invariant: **no live Item has a deleted parent**. No depth limit, no status roll-up; archive does not cascade. Live Items that an M1-era database left under a deleted parent (before deletes cascaded) are not repaired, and ops that touch them do not fail on it.
- **Merge** (from Claude's "this capture duplicates an existing item", Section 6): applied in this order within one op: (1) accepted `set_field` patches on the target; (2) any accepted Jira-side patches on the source (a "duplicates" link, resolving the source as cancelled), which are enqueued while the source still exists; (3) the source is soft-deleted with `merged_into = target`. `GetItem(source_id)` returns the target with `resolved_from = source_id`. Both histories are kept.

### 3.8 Recurrence

A recurrence rule (daily, weekly on given days, monthly by date, every N days after completion: a small set of our own, not iCalendar's RRULE, which has no after-completion rule and skips a month too short for its day) lives **on the Item** (ADR-0003). A **series** is the Items sharing a `series_id`; there is no series record, table, service or topic. Completing an instance generates the next instance as a new Item. Recurrence is **local-only and never synced**. An individual instance can be promoted or attached to a Jira issue like any other Item; that does not link future instances.

**The rule** (`todo_core::recurrence::Rule`) is always concrete: `daily`; `weekly { days }` (non-empty, sorted Monday first, no repeats); `monthly { day: 1..=31 }` (the month's last day when it is shorter, recomputed each month); `after_completion { days: 1..=3650 }`. `weekly` and `monthly` without days are resolved against an anchor before they are a rule (2.3). The stored form is JSON with fixed `snake_case` tags. There is no fixed every-other-week rule (`@2w` counts from completion) and no last-day-of-month rule (`@31st` comes closest). `Item.recurrence` is `{ series_id, occurrence_date?, rule? }`: `occurrence_date` is the instance's **slot**, the date it is scheduled for, and is unset for an after-completion rule on an Item without a due date. The slot is not the due date: `^` moves only the due date, and the next instance still counts from the slot (a weekly-Mon instance with slot Mon Nov 2, moved to Nov 10 and completed Nov 4, is followed by Mon Nov 9). A legacy row with a series and no rule never generates.

**Today**, throughout this section, is the daemon's local date when the op runs (as for labels, 2.2). A spooled capture resolves its `@` against the day it was captured (2.1).

**Setting a rule**: `SetRecurrence(id, rule?)`, from `@` (2.5). It is an absolute action, so bulk-capable through `BatchMutate`, and the TUI sends no `expected_revision`. A capture's `@` token (2.3) sets the rule inside the capture op instead (op kind `capture`), with the effect of the first row below.

| Case | Effect |
|---|---|
| Rule on an Item without recurrence | A new `series_id` (each Item of a bulk action gets its own). A fixed rule: the slot is the first scheduled date on or after `due_date`, else today, and `due_date` is set to it only if unset (a due date you set is kept). An after-completion rule: the slot is `due_date`, which is left alone |
| Rule on an Item that already recurs (a legacy row without a rule too) | The same `series_id`; the rule is replaced and the slot recomputed as above. A due date is kept, so changing `@mon` to `@thu` on an Item due Mon leaves it due Mon, with slot Thu (`this one Thu …`, 2.2) |
| No rule | Clears `recurrence`: the Item stays and the series ends. A later rule on it starts a new series |
| Rule on a done or cancelled Item | `FAILED_PRECONDITION` / `ITEM_CLOSED` ("reopen it first"). Clearing one is allowed. In a batch, one closed Item refuses the whole batch, which changes nothing, and the error names it |

It writes `recurrence` and `due_date` as two events (only those that changed), so undo restores each to its old value as a separate unit (3.10): the old rule and slot, or after a clear the old series; a due date changed since keeps its value. `recurrence` stays read-only to `UpdateItem` (`recurrence.rule` is no field path).

**Completing an instance.** After the mutations of a user op (`x`, `X`, `s`, a bulk action; MCP clients too, M7), and before its summary, the same op creates the next instance of each Item that was open before it, is `done` or `cancelled` after it (so done → cancelled does not count), is live and still has a rule. It creates none while another live, open instance of the series exists, counting the batch's working copies, the instances this pass has made and the stored rows. So the batch's final state decides: `[x A, s A→next]`, `[x A, dd A]` and `[x A, @clear A]` generate nothing, and two instances of one series completed in one batch generate one. `X` skips an instance: it generates the next just as done does. Reopening a completed instance can leave two open; completing either then generates nothing, since the other is still open, and completing the second generates the next. Undo and redo never generate: they restore what an op did, the instance it created included.

- **Next date**: a fixed rule skips the dates missed, taking the first scheduled date after the slot (`occurrence_date`, else `due_date`, else today) that is not before today. An after-completion rule takes today + its days.
- **Copied** from the completed instance: title, description, `item_type`, priority, local priority override, energy (M8), labels, parent and estimates. **Not copied**: remote link and extras, scopes, tracker-only fields, waiting, private notes, focus week, archive, relations and subtasks. A parent that is deleted (an M1-era orphan, 3.7) is dropped, so the new instance starts at the top level.
- **The new instance** has `created_via = recurrence`; the same series and rule; `due_date` and `occurrence_date` on the next date; `defer_until` on it too, unless it is today or earlier; and the completed instance's refinement as its status, with `inbox` becoming `next`. Its status and its last user touch start now.
- **One undo entry**: the op's actor stays `user`. It writes a `create` event for the instance, whose inverse is a soft delete (3.10), so `u` reopens the completed instance and removes the next one, and `ctrl-r` brings both back. A redo whose instance's parent was deleted since skips that undelete as `invalid`.
- **Responses**: `SetStatusResponse.generated` and `BatchMutateResponse.generated` (in mutation order) hold the new instances; a `request_id` replay returns the same ones and creates none. The parent's subtask counts are re-emitted by the fan-out (4.8).
- **Summary**: `mark done "water plants" · next Mon Nov 2` (the year added when it is not this year's), `cancel "x" · next …`, or `mark done (3 items) · 2 next` for several. The TUI toasts it unchanged (2.8).

**Ending a series**: clearing the rule, or deleting the open instance (`dd`), since then no open instance is left to complete. `u` after the delete undeletes the instance, and the series resumes. Defer needs no scheduler work: it is evaluated at read time (4.4).

### 3.9 Comments and attachments

- **Comments** `{ id, item_id, remote_id?, author, body (Markdown), created_at, state: synced | pending_push | draft }`. Synced comments are remote-owned and read-only. Drafts (including Claude-drafted status updates) stay local until you push them.
- **Attachments**: references only `{ name, url, size, mime }`. No local copies in v1.

### 3.10 Change history (events)

Every mutation appends an **Event**, alongside the current-state tables (the state tables are authoritative; events are not replayed to rebuild state):

```
Event { id (ULID), item_id, at, actor: user | sync | suggestion(<id>) | system, field, old, new, op_id }
```

`op_id` groups the events of one user action, which is the unit of **undo**. Events power undo, audit ("what did Claude change?"), the weekly review, and the staleness signals below.

**Undo semantics**:
- One **global** undo stack, shared by all clients (undo in the TUI can undo an MCP capture). An op is an **entry** when its actor is `user` or `suggestion(…)`, it is not itself an undo or redo, and it wrote at least one event: no-ops, replays and sync, system and scheduler ops never are. Spool-imported captures are user captures, so they are entries. A new entry clears the redo stack; nothing else does. Ops recorded before M2 are not entries. No depth or age limit.
- Undo reverts the **top** entry; there is no out-of-order undo. `Undo` / `Redo` take an optional `expected_op_id` (the entry the client shows; "per `op_id`" in 2.5 means this guard): another top fails with `ABORTED` / `UNDO_STACK_CHANGED`. With nothing to undo or redo the call succeeds without an entry, and its `request_id` is still recorded, so a late retry never acts on a newer op.
- The inverse is **guarded field restores**, in reverse event order: a field gets the event's `old` back only if it still holds the event's `new` (by value, so a field changed and changed back matches; string sets such as labels compare as sets; the status triple is one unit). Otherwise it keeps its value and is reported: `changed_since`, `item_deleted` or `invalid` (`not_undoable` is reserved, see below). Restores write the exact recorded values (the original `archived { at, reason }`, `deleted_at`), never `now`; the inverse of a capture is a soft delete at now.
- Undo and redo are **ops of their own** (kind `undo` / `redo`, actor `user`), linked to their entry and written like any edit: undo is itself recorded, and pushed to the tracker like any edit (inverting a Core change on a linked Item enqueues an outbox update, 5.6). Redo inverts the entry's latest undo under the same guard, and a later undo inverts that redo, so a partial undo gives a matching partial redo. An undo or redo that restores nothing **drops** the entry from both stacks and reports why.
- The parent rule (3.7) holds where the whole undo or redo leaves the Items, as for a batch, not after each step. A step that would leave a live Item under a deleted parent there is skipped as `invalid`: of the step that undeleted or moved the child and the one that deleted its parent, the later one.
- **Staleness** is restored, not refreshed: each op records, per touched Item, one `derived` event with the signals before and after. Undo restores a signal only together with the content it belongs to (also on an Item the undo itself deletes), and only where it still holds the after value; signals are never reported. An undo is not a user touch; `updated_at` is set to now.
- **Not undoable** (the op is skipped with a message): ops with an already-completed remote side effect that has no inverse — a successful promote/create, a pushed comment, a completed merge's Jira-side patches. If such effects are still queued (not yet pushed), undo cancels them instead.

**Derived staleness signals** (computed from events, cached on the Item): `last_user_touch_at`, `last_remote_change_at`, `status_entered_at`, `waiting_since`. These drive the anti-stagnation nudges in Section 6.

### 3.11 Suggestions

A **Suggestion** is a proposed change, never applied without your action:

```
Suggestion {
  id, item_ids[]                 // usually one; merges/relations involve several
  kind: refine | merge | split | prioritize | relate | fill_required | stale_review | comment_draft | sync_conflict | link_conflict | push_failed
  source: claude | rules | sync     // rules = produced by local deterministic rules (e.g. stale review without Claude, 6.5)
  rationale                      // one or two sentences, shown in the pane
  patches: [ Patch { id, op, group?, state: pending | applied | rejected | stale } ]
  state: pending | applied | partially_applied | rejected | expired | superseded
  prompt_version?                // Claude kinds (6.4)
  error?                         // push_failed: typed error detail, e.g. MissingFields, available transitions
  created_at
}
```

- A patch's **op** is one of: `set_field { item_id, field, expected_old, new }` · `set_status { item_id, expected_old, new }` (values are the derived 6-value status) · `add_relation { from, to, kind }` · `create_item { draft, parent? }` (split) · `merge_into { source, target }` · `add_comment_draft { item_id, body }` · `bump_touch { item_id }` (stale "keep": records an Event that sets `last_user_touch_at` = now) · `choose_transition { item_id, transition_id, name }`. Non-field ops carry their own precondition (e.g. both Items still exist and are not deleted).
- **`group`**: patches sharing a group id are **mutually exclusive alternatives** (at most one may be applied), e.g. a `stale_review`'s keep / someday / cancel / split options, or several `choose_transition` options. Patches without a group are independent.
- **Apply** (`ApplySuggestionPatches`) takes a list of patch ids plus optional **value overrides** per patch (the `e` edit in 2.6). It applies all still-valid selected patches in one op and returns which were skipped as stale. A suggestion becomes `applied` when all its patches are resolved and some were applied, `partially_applied` while some remain pending, `rejected` when all are rejected.
- **`superseded`** (Claude and rules kinds only): a new suggestion of the same (kind, item) — from `R` regenerate or a later job — replaces the pending one; patches already applied stay applied. **Sync kinds are never superseded**: each `sync_conflict` / `link_conflict` / `push_failed` stays until you apply or reject it, so a second conflict on the same Item never hides the first.
- **Lifecycle**: when an Item is deleted or merged away, its pending suggestions become `expired`. When it becomes `done`/`cancelled`, its pending Claude/rules suggestions expire; sync suggestions stay. Archiving changes nothing.
- Each **patch** is a checkbox in the Suggestions pane. You tick any subset and submit once; the accepted patches are applied as one `op_id` (undoable together).
- `expected_old` provides optimistic concurrency. If the field has changed since the suggestion was made, that patch is marked stale and cannot be applied. A suggestion whose patches are all stale becomes `expired`.
- Sync conflicts (5.6) and attach-time differences (3.3) use the same structure with `source: sync`. You review AI proposals and sync fallout in **one place, with one interaction**.
- Applying a patch goes through the same validation as a direct edit: the "assigned to someone else" warning (5.9) and the lossy-description confirmation (5.6) are shown by the client before apply, and the apply call carries the corresponding confirmation flags.
- **As built (P2 M10)**: only the sync kinds exist, `sync_conflict` and `push_failed`, both `source: sync`, each one Item with `set_field` patches (one per refused or overwritten field; the status pair is one patch per field, applied together as one `SetStatus`). Migration `0008_outbox` adds `suggestions` and `suggestion_patches`; `expired` covers a Suggestion whose patches all went stale, and `superseded` is not written. `ApplySuggestionPatches(ids, confirm_not_mine)` applies the patches named as one undoable op (`OP_KIND_APPLY_SUGGESTION`, actor `suggestion(<id>)`), each on the Item as the op's earlier patches left it; a stale patch (the field no longer holds `expected_old`) is skipped and returned; a re-applied pushed value queues for Jira afresh. No value overrides yet (`e`). `RejectSuggestion` lets the rest go (`OP_KIND_REJECT_SUGGESTION`, never an undo entry) and takes an undone apply of it off the redo stack. An undo of an apply re-offers, by field, what it restored; a redo applies it again. Suggestions stream on `TOPIC_SUGGESTION` (`Change.suggestion`). A deleted Item's are not listed and take no apply, but do not expire: an undelete brings them back (an amendment of the lifecycle above). A `push_failed` counts in `failed_ops` until the next push of its field, or until it is applied, rejected or goes stale.

### 3.12 Versioning

Three independent version axes: the **API** is versioned by protobuf package (`todo.v1`, rules in 4.3); the **database** has a schema version with forward-only migrations (7.2); **exports** carry a `format_version` (7.4). At every layer, unknown fields are preserved, not dropped.

### 3.13 Worked example

1. **Capture.** In a terminal: `todo add "follow up w/ Dana re flaky login test"` → Item `01JB…` with `status = inbox`, title as typed, nothing else.
2. **Refine.** Claude produces a `refine` Suggestion with 5 patches: title → "Fix flaky login integration test", `item_type` → Bug, priority → medium, `waiting` → { on: Dana, since: today }, and a `relate` patch to the existing linked Item `PLAT-412` ("Auth test suite timeouts"). You tick all except priority and submit. One `op_id`, five events.
3. **Promote.** You promote the Item to Jira project PLAT → issue `PLAT-530` is created with title, description, type, labels and the relation as a Jira link. Core fields become Jira-owned. `waiting` remains a local overlay.
4. **Remote change.** A teammate moves PLAT-530 to "In Progress". Next pull: local status → `in_progress`; the `waiting` flag is untouched.
5. **Conflict.** You edit priority to high on a plane (queued in the outbox). Meanwhile a teammate sets it to highest in Jira. On reconnect Jira wins (priority = highest), and a `sync_conflict` Suggestion appears: "Your offline change high was overwritten by Jira (highest). Re-apply?"

## 4. Architecture

### 4.1 Shape

```
                ┌──────────────┐   ┌──────────────┐   ┌──────────────┐
                │  Ink TUI     │   │ `todo add …` │   │  MCP server  │   (future: web, mobile, …)
                │ (TypeScript) │   │  (Rust CLI)  │   │ (TypeScript) │
                └──────┬───────┘   └──────┬───────┘   └──────┬───────┘
                       │  gRPC over Unix domain socket (proto: todo.v1)
                ┌──────┴──────────────────┴──────────────────┴───────┐
                │                    todo daemon (Rust)              │
                │  API layer (tonic)                                 │
                │  Domain service ── single writer, events, revisions│
                │  Sync engine (per instance) ── Jira adapter        │
                │  Assistant (Claude) ── produces Suggestions        │
                │  Scheduler ── auto-archive, staleness, nudges      │
                │  Store (SQLite)                                    │
                └────────────────────────────────────────────────────┘
```

**The daemon owns all state and all logic.** Clients are views and input devices: they hold no business rules beyond input validation and presentation. Every capability is a gRPC call, so any new client (a web UI, a phone app via a future network transport, a Raycast extension) gets the full feature set without touching the daemon. This is the main future-proofing decision.

**In P1 (M5)** the scheduler does one job: the `auto_done` archive and its healing (3.7). Recurrence needs no scheduler, since completing an instance generates the next in the same op (3.8), and defer is evaluated at read time (4.4). Staleness and nudges arrive in P4.

### 4.2 Daemon lifecycle

- **One binary, `todo`** (Rust), with subcommands: `todo daemon` (run the server), `todo add …` (one-shot capture), `todo` with no arguments (launch the TUI), plus admin commands: `todo config path|check|reload` (8.2), `todo export` / `todo import` (7.4), `todo backup now|list` and `todo restore` (7.5) in M6, and `todo auth` (P2).
- **Auto-spawn**: every client tries the socket first. If no daemon answers, it spawns `todo daemon --detach` and retries with a short backoff (budget ~2s). A lock file (exclusive `flock`) guarantees a single daemon per user.
- **Stays running** after clients disconnect, so background sync and scheduled jobs continue. An optional `todo daemon install` registers a launchd agent (macOS) / systemd user unit (Linux) so it starts at login. Not required.
- **Version handshake**: the first call from any client is `GetServerInfo(client_kind: interactive | oneshot | mcp, client_version, required_api_minor)` → daemon version, `api_minor` (an integer bumped with every additive change to `todo.v1`, and when an RPC that answered `UNIMPLEMENTED` starts working; 7 added recurrence rules and `SetRecurrence` / `ParseRecurrence` as stubs, and 8 since they work, completions report the next instance and the scheduler runs; M6 added 9 the config, 10 `ParseQuery` and `View.query`, 11 the view edits, 12 `Backup`, 13 `Export` and `Import`), and capability strings (e.g. `jira`, `assistant`). Interactive clients connected drive the faster pull cadence (5.4). **One exception**: `todo status --short` (2.1) makes no handshake and never spawns or restarts the daemon; an older daemon's `UNIMPLEMENTED` just prints nothing.
- **Upgrade restart**: if the daemon's `api_minor` is lower than the client requires, the daemon binary on disk is presumably newer (an upgrade happened). The client calls `Shutdown(restart = true)`; the daemon refuses if other interactive clients are connected (the client then shows "restart required; close other sessions"), otherwise it waits up to 10s for in-flight work (outbox ops `in_flight`, open Claude calls) and exits; the client re-spawns `todo daemon` from **its own install path**.
- **Socket**: `daemon.sock` in the runtime directory (7.1), mode `0600`; the gRPC `:authority` is `localhost`.
- **Remote listener** (opt-in, ADR-0008): with `[remote] listen = "127.0.0.1:7743"` in the config, the daemon also serves the same services as **gRPC-Web** (HTTP/1.1) on that loopback address, for the phone app. TLS comes from `tailscale serve` in front of it, not from the daemon. Every call needs `authorization: Bearer <token>` from `todo remote pair`, checked against the hashes in `data/remote-tokens.json`, which the daemon rereads when it changes. `Shutdown` is refused on it. A config or bind problem is logged and leaves the socket serving. The phone is a thin client of this daemon, not a sync replica: it keeps only the last list it showed (the tabs, the first tab's rows, the counts), to show at launch until the daemon's answer replaces it.

### 4.3 The gRPC contract

**Tooling**: protobuf definitions in `proto/`, managed by **Buf**. `buf lint` and `buf breaking` (against the main branch) run in CI, so wire-incompatible changes fail the build. Rust stubs are generated with `tonic`/`prost`. TypeScript stubs with `protobuf-es` and **Connect-ES** using the gRPC protocol over HTTP/2 on the Unix socket.

> Risk to retire early: confirm Connect-ES's Node transport can dial a Unix socket (via HTTP/2 `createConnection`) and interoperate with tonic. Fallback: `@grpc/grpc-js` (native `unix:` targets) + `ts-proto`. This choice is confined to the shared client package (4.6), so switching is cheap.

**Services** (package `todo.v1`), split by concern so they can evolve independently:

| Service | Responsibility |
|---|---|
| `SystemService` | Server info, health, shutdown/restart, `GetConfig` and `ReloadConfig` (the daemon **never writes** the TOML; ADR-0005), `Export` and `Import` (7.4), `Backup` (7.5) |
| `ItemService` | Capture, `ParseCapture`, `ParseDate`, get, list/query, update (`FieldMask`), `SetStatus` (completing a recurring instance generates the next one in **one op**, 3.8), `SetRecurrence` and `ParseRecurrence` (3.8, 2.3), archive/unarchive, delete/undelete, relations, comments (local drafts), undo/redo, status and tab counts (`GetStatusCounts`, for `todo status` and the tab bar) |
| `ViewService` | Saved views: list (M3); `CreateView`, `UpdateView`, `DeleteView`, `MoveView` and `ParseQuery` (M6; 2.4, 4.8) |
| `PeopleService` | (P2, 3.5) List/search (for `~` fuzzy match), get, update display name, merge duplicates. **As built (P2 M14, ADR-0011)**: `ListPeople(query, limit)` (ranked), `GetPerson`, `SearchDirectory(query)` (Jira's directory, minus those known; `JIRA_UNAVAILABLE` offline) and `AddPerson(account_id)`; no display-name edit or merge yet |
| `ReviewService` | Weekly review sessions (start, resume, advance step), standup generation (works without Claude; Claude condenses when configured) |
| `SuggestionService` | List, apply (selected patches), reject, request generation. **As built (P2 M10)**: `ListSuggestions(item_id?)` (the waiting ones, oldest first, at a revision), `ApplySuggestionPatches(patch_ids, confirm_not_mine)` and `RejectSuggestion(id)` (3.11); errors `SUGGESTION_NOT_FOUND`, `PATCH_NOT_FOUND`, `PATCH_INVALID` (a patch the guard refuses), and the edit guard's own `LINKED_READ_ONLY` / `NOT_MINE`. Request generation waits for P3 |
| `SyncService` | Instances, link/promote/attach, sync now, sync status, auth setup. **As built (P2 M9)**: `GetSyncStatus` and `SyncNow` (`NO_INSTANCE` without one); `SyncNowResponse.request` numbers the request and `SyncStatus.served_request` names the newest one a finished pass began after, so `todo sync now` waits for its own pass. Each change is a `Notice.sync_status` on `Subscribe`, the full set after every `CaughtUp`; `UNSPECIFIED` means the instance left the config. **P2 M10**: `ListOutbox(instance_id?)`, what waits to push and what Jira refused, oldest first (`OutboxEntry`: Item, key, title, field, the value it pushes, state, attempts, next try, last error); `SyncStatus.pending_ops` and `failed_ops` (5.11). `UpdateItem`, `SetStatus`, `SetRecurrence` and `BatchMutate` take `confirm_not_mine` (5.9) |
| `AssistantService` | Claude-backed operations that aren't plain suggestions (Q&A, drafting) |
| `WatchService` | The change stream (below) |

**Contract rules** (binding on the API design phase):

1. **Additive evolution only** within `v1`: never renumber or reuse field numbers, and mark removed fields `reserved`. A breaking change means a new package `todo.v2`, served alongside `v1` for at least one release. Each additive change, and each stubbed RPC that starts working, bumps `api_minor` (4.2).
2. **Partial updates use `FieldMask`**, so old clients never wipe fields they don't know about. Clients must round-trip unknown fields.
3. **Enums** always have an `*_UNSPECIFIED = 0` value. Clients must handle unknown enum values gracefully (render as "unknown", never crash).
4. **Every mutating call** accepts a client-generated `request_id` (ULID; idempotency: a replay within 24h returns the original result) and returns the resulting `op_id` (for undo) and new `revision`.
   - **Bulk**: `ItemService.BatchMutate(mutations[])` applies a list of mutations (any of the single-item mutation messages) atomically as **one op** — what bulk actions on marked Items (2.5) use, so "Undid: mark done (3 items)" is one undo. Single-item RPCs are equivalent to a batch of one.
   - **Concurrency**: each mutation may carry `expected_revision` (the Item's `revision`, 3.1). If the Item changed since, the call fails with `ABORTED` and the client refreshes. The TUI sends it only for edits made from a rendered value, which in P1 are `i` (title), `E` (description) and `t` (labels). On `ABORTED` it reads the Item again: if the edited field is unchanged on the server (someone changed another field), it retries on the new revision without a word; otherwise it keeps the prompt open with your text and "Changed elsewhere to “…” — enter overwrites · esc discards", and `enter` saves on the new revision. `E` has no prompt to keep, so its text goes to `<state dir>/recovered/<id>-<timestamp>.md` and the toast names the file. Absolute actions (`x X s p ^ D w W z dd @`) omit it: they do not depend on the old value, and one background touch of a marked Item would otherwise fail a whole batch. The TUI runs its own mutations one at a time (2.8), so it never conflicts with itself. MCP and the CLI may omit it (last writer wins).
   - **Retry**: after a connection failure a client sends the same request again with the same `request_id`, which is safe whether or not the first reached the daemon. The TUI does so once the stream is live again, within 5 s (2.8); a capture whose answer was lost is resent with its `request_id` when you press `enter` on the same text.
5. **Errors** use standard gRPC status codes with structured details (`google.rpc.ErrorInfo`, `BadRequest`). Domain-specific details such as `MissingFields` (5.7) are typed messages, never parsed from strings.
6. **Queries are server-side**: `ListItems` takes a structured filter (status, flags, dates, text, scope, archived, …), sort and page token. Clients don't filter large lists themselves. Saved views (Section 2) are stored filters.
7. Google's AIP guidelines (resource-oriented design, standard methods, pagination) are the default style reference where this doc is silent.

### 4.4 Change stream and revisions

- The store keeps a single monotonically increasing **revision**, incremented on every committed write (user, sync, suggestion, scheduler). Every read response (`GetItem`, `ListItems`, …) includes the revision it was read at. **`ListItems` pages read live data**, each at its own revision; nothing pins a revision. Paging is keyset (4.8), so a write between pages never makes unchanged rows skip or repeat, but a row whose sort key moved past the cursor can come twice (clients keep the first). The page token pins the first page's `today`, so a list does not change its mind at midnight. LiveStore reads views in pages of 1000.
- `WatchService.Subscribe(since_revision, topics[])` returns a server stream of `WatchMessage`, a oneof of:
  - **`Change { revision, topic, id, deleted: bool, resource: oneof { Item, Suggestion, View, Person, ReviewSession, ConfigSnapshot } }`** — durable, replayable. `topic` ∈ `item` (covers the Item aggregate incl. its comments, relations, pending-push state and recurrence), `suggestion`, `view`, `person`, `review`, `config`. The full resource is included unless `deleted`. Views are hard-deleted, so a replayed `view` row whose view is gone is sent as `deleted`. There is no `series` resource: a series is the Items sharing a `series_id` (3.8), so its changes are `item` changes. `Change` field 14, once allocated to it, is `reserved`, and `TOPIC_SERIES` is kept but unused (ADR-0003).
  - **`Notice { kind, … }`** — ephemeral, **no revision**, not replayed: `sync_status` (5.11), `import_progress` (5.4), `assistant_job` (queued/running/done), `toast`.
  - **`ResyncRequired {}`** — sent once when `since_revision` is older than the replay window (7.2), or ahead of the current revision; the stream then continues from the current revision and the client must reload. A restored (7.5) or imported (7.4) database is made to cause it: its revision moves past the one it replaces, at least one revision ahead, and its change log is emptied.
  - **Config changes** (M6, ADR-0005) carry the config current when they are sent, also on replay: config is not stored. One is recorded at every daemon start, at each reload that changes the config, and with an import.
- Clients load data, remember its revision, subscribe from it, and resume from the last seen revision on reconnect. Because filtering is server-side, a client re-runs the current view's `ListItems` and the counts (debounced) when `item` changes arrive, or applies the change locally if it can evaluate membership cheaply; a `view` change re-runs the views that name it. **No change marks a new day**: Today, `is_overdue`, deferrals and ⏰ move at midnight without a revision, so a client re-reads its views and counts once its date passes `GetStatusCountsResponse.today` (LiveStore `refresh()`, from the TUI's 60 s poll, 2.8).
- This one mechanism keeps the TUI live while sync and Claude work in the background, and it gives future clients the same live behavior for free.

### 4.5 Daemon internals (Rust)

Cargo workspace crates:

| Crate | Contents | Depends on |
|---|---|---|
| `todo-core` | Domain types, ownership rules, status mapping, suggestion patch application, recurrence, staleness computation. **No I/O.** | — |
| `todo-store` | SQLite persistence, migrations, revisions, events, outbox tables | core |
| `todo-sync` | Sync engine, adapter trait, fake adapter | core, store |
| `todo-jira` | Jira Cloud adapter, ADF ↔ Markdown | sync |
| `todo-assistant` | Claude providers, job queue, prompt construction, suggestion parsing | core, store |
| `todo-proto` | Generated code + conversions between proto and core types; the export format's lines (7.4) | core, store (for the export rows) |
| `todo-daemon` | tonic services, task supervision, scheduler, watch fan-out | all above |
| `todo-cli` | The `todo` binary: subcommand dispatch, `add` + spool, admin commands, TUI/MCP launch, auto-spawn; `todo daemon` runs `todo-daemon` in-process | proto, daemon |

- **Runtime**: tokio. All writes go through one **domain service** that runs each mutation in a SQLite transaction, appends Events, bumps the revision, and publishes to the watch broadcaster after commit. A single writer keeps the ordering guarantees simple.
- **Background tasks** (one supervised task per sync instance, one assistant worker queue, one scheduler) are restarted on panic with backoff, and their health is reported via `SystemService`.

As built in M5 (this amends the bullet above):
- **The supervisor**: `spawn_supervised(name, …)` runs a task and runs it again each time it panics, after a wait of 1 s that doubles up to 60 s and resets after a minute without a panic. Each panic is logged. A task that returns is not restarted, nor is a panic once shutdown has started; at shutdown each task is left to see the signal and end at its next pause, then aborted and awaited, so the store's writer is joined before the lock is released. It runs the spool loop (2.1) and the scheduler. No health RPC yet: a panic shows only in `daemon.log`.
- **The scheduler** (`todo-daemon/src/scheduler.rs`) sweeps when the daemon starts, every 60 s, and when a user op wakes it (each capture, mutation, relation change, undo and redo; wakes coalesce), so healing after an undo is immediate. Each sweep runs `Store::auto_archive` until nothing more is due (3.7), at most 100 times (a larger backlog waits for the next sweep): one op of kind `auto_archive` per 1000 Items, actor `system`, so never an undo entry, with selection and writes in one transaction. Healing goes first. Nothing due records nothing: no op, no revision. A failure is logged and the next sweep tries again.
- **Tests** start the daemon with `Daemon::start_with(paths, DaemonOptions { scheduler_interval, archive_done_after, spool_interval, restart_after, … })`; `Daemon::start(paths)` uses the defaults.
- The assistant calls the Claude API **from the daemon**, so the API key lives in one place and background work (staleness nudges, auto-refining new captures) runs without a client open. Section 6.

### 4.6 TypeScript side

pnpm workspace:

| Package | Contents |
|---|---|
| `packages/client` | Generated protobuf-es/Connect code, Unix-socket transport, auto-spawn + handshake, typed helpers, a small **live store** (normalized maps fed by `Subscribe`, exposed via `useSyncExternalStore`) |
| `tui` | The Ink app |
| `mcp` | The MCP server |

**TUI**: Ink (React for terminals, current major version), function components and hooks. State is kept light. Server data lives in the `packages/client` live store; UI-only state (focus, selection, open panes, checkbox selections in the Suggestions pane) is plain React state/context. No Redux-style global store. Keybindings live in a declarative keymap table, listed in the help overlay and overridable from config in v1 (8.2).

As built in M4 (this amends the paragraph above):
- **UI state** lives in a small `UiStore`: a plain object with `setState(fn)` and `subscribe`, read in components through `useSyncExternalStore`. It is not React state, because a burst of keys and the async action pipeline must read the latest state synchronously, between renders. Server data stays in the live store, which gained `applyItems(items, revision)` (a mutation's response, applied before the next key), `fetchItem(id)` and `useItem(id, {fetch})` (the parent and relation ends), and a `LiveUndoState` (`useUndoState()`, the `u:` hint), all additive. The RPC clients reach components through `ClientsProvider` / `useClients()`.
- **A controller** with no Ink in it owns the keys: the tokenizer (2.5), the modes (one input mode at a time, plus the narrow layout's detail overlay, orthogonal to it), the keymap compiled to a trie per mode, the input queue and the action pipeline (2.8). Tests drive it directly over FakeDaemon, and render tests run the whole app in a virtual terminal of a set size.
- **Quick-add and the prompts** edit through a line editor of our own (a pure reducer: cursor, backspace, `ctrl-w`, `ctrl-u`, `ctrl-k`, home/end, word motions, paste), scrolled by display cells. FakeDaemon ports the capture parser, and one capture conformance suite runs against both daemons.
- **`$EDITOR` (`E`)**: Ink's `suspendTerminal()` hands the terminal over around a **`spawnSync`** of `$VISUAL`, else `$EDITOR`, else `vi`, run through `sh -c` as git runs it (so `code --wait` works), on a temp `.md` file removed afterwards. `spawnSync` leaves no typed key for the TUI to read, unlike an async spawn; the change stream catches up on resume. While it runs, the TUI ignores `SIGINT` and `SIGQUIT`, as git does, so a `ctrl-c` meant for a waiting editor does not end it. A non-zero exit saves nothing (a missing editor is named); one trailing newline is not a change; unchanged text sends nothing; otherwise `UpdateItem(description)` with `expected_revision` and the rebase of 4.3 rule 4. The runner is injectable for tests. `ctrl-z` uses the same hand-over to stop the TUI as a job.

**MCP server**: a thin stdio MCP server (official TypeScript MCP SDK) that maps a curated set of tools 1:1 onto gRPC calls. Tools: capture an item, search/list items, get an item, update fields, set status, list pending suggestions (P2+). It contains no logic of its own. Launched as `todo mcp` and registered with Claude Code as a local stdio server (8.4).

- **Writes via MCP are allowed** when you use Claude Code interactively: you are directing it, so it is a user action (`created_via = mcp`, actor `user`). This is the one deliberate exception to "Claude only suggests" (Section 6).
- **`todo mcp --read-only`** exposes only read tools. The daemon's own `claude_code` provider (6.1) always uses this mode, so the background assistant can still only suggest.

**TUI launch**: `todo` with no arguments execs `node <tui.js>`, the bundled TUI, so the TUI owns the terminal and its exit status. The environment passes through, with `TODO_BIN` set to the running binary unless already set, so the TUI auto-spawns the same daemon. The bundle is the first that exists of: `$TODO_TUI_ENTRY` (when set and non-empty it must exist: a missing file is an error, not a fall-through); `<dir of the binary>/../share/todo-tui/tui.js` (the packaged layout, 8.4); `tui/dist/tui.js` in the source checkout the binary was built from (`target/debug/todo`, `cargo install --path crates/todo-cli`). With none, `todo` says to run `pnpm -C <checkout>/tui build` and exits 1; without `node` on `PATH` it says so and exits 1. A config key (8.2) can join the order once config exists. Packaging into a single executable is deferred to Section 8.

### 4.7 Repository layout

```
todo-tui/
├── proto/todo/v1/*.proto      # source of truth for the contract; buf.yaml, buf.gen.yaml
├── crates/                    # Cargo workspace (4.5)
├── packages/client/           # shared TS client
├── tui/                       # Ink app
├── mcp/                       # MCP server
├── docs/design.md             # this document
└── Cargo.toml, pnpm-workspace.yaml, buf.*.yaml
```

Generated code is not committed; CI and local builds run `buf generate`.

### 4.8 API modelling guidance

Binding conventions for the API design phase, so implementers don't diverge:

- **Presence**: nullable scalars use proto3 `optional`; nullable composites (`waiting`, `archived`, `remote_link`) use message presence. Empty `repeated` = empty set (no null/empty distinction; `components` is just empty when unlinked).
- **Enums**: `*_UNSPECIFIED = 0` is never a valid domain value. Domain "none" values are explicit (`PRIORITY_NONE`), and "no priority" is **always** `PRIORITY_NONE`, never `FieldValue.cleared`; `cleared` is only for fields without a domain "none" (dates, `waiting`, `parent`, overrides).
- **Types**: dates are `google.type.Date` interpreted in the user's local zone; instants are `google.protobuf.Timestamp`; durations are `google.protobuf.Duration`; `story_points` is `double`; `focus_week` is a string `YYYY-Www`; ids are ULID strings; remote extras are `map<string, google.protobuf.Value>`.
- **People**: `PersonRef { oneof { string person_id; string free_text } }` (free text only valid for `waiting.on`). Full `Person` records are fetched separately and streamed on the `person` topic.
- **Typed patch values**: `set_field.expected_old` / `new` use a `FieldValue` oneof covering every field type (string, markdown, enum values, date, person ref, string set, number, duration, …) plus `cleared`. No JSON strings. `field` is an enum `ItemField`, not a free-form path.
- **Update vs patch**: `UpdateItem` uses `FieldMask` over the same `ItemField` set. Applying a `set_field` patch is equivalent to an `UpdateItem` with precondition `expected_old`.
- **Filter language** (views, `ListItems`): `Filter { all_of: [Clause], any_of: [Clause], include_archived, include_done, include_deferred, include_deleted }`. Semantics: an Item matches if **every** `all_of` clause matches **and** (`any_of` is empty **or** at least one `any_of` clause matches), and it passes the implicit rules unless the matching `include_*` flag is true (all default false, 2.4). Clauses never lift a rule: `status in [done]` without `include_done` matches nothing.
  - A `Clause` is a typed predicate on one target: any stored field, any nested field (`waiting.on`, `waiting.follow_up_on`, `archived.reason`, `remote_link.instance_id`), or a derived field (`status`, `effective_priority`, `is_mine`, `is_overdue`, `has_conflict`, `scopes`, staleness signals). Operators by type: `in`, `=`, `!=`, `<`, `<=`, `>`, `>=`, `is_set`, `is_unset`, `contains_any`, `contains_all`, and `matches` (FTS text search). Date operands may be absolute or relative: `today`, `start_of_week` (Monday) or `end_of_week` (Sunday; capture's `eow` is Friday) plus `offset_days`, and `current_week`, the ISO week-year `YYYY-Www`, for `focus_week` (its offset must be 0).
  - A Clause may instead be a nested group `{ all_of, any_of }` with the same semantics; an empty group matches every Item.
  - **Today**: each request resolves exactly one civil `today` in the daemon's zone, from its `reference_time` (`ListItems`, `GetStatusCounts`) or else the daemon's clock. It drives relative dates, the defer rule and **`is_overdue`** = `due_date < today` and status not `done`/`cancelled` (archive, defer and delete do not affect it).
  - **Unset**: a target is unset when its optional value or message is absent, or any enclosing message is (`waiting.reason` on an Item that is not waiting). `in`, `=`, `<`, `<=`, `>`, `>=` never match unset; `!=` is exactly NOT `=`, so it does. `is_set` / `is_unset` apply only to targets that can be unset (otherwise use `=`). `FieldValue.cleared` is never an operand.
  - **Sets** (`labels`, `components`, `fix_versions`, `scopes`) are never unset: `is_set` = non-empty, `is_unset` = empty. `contains_any` / `contains_all` are exact, case-sensitive membership, false on an empty set.
  - **Priority** ranks `lowest` = 1 … `highest` = 5. `none` behaves as unset for ordering: it never matches `<`, `<=`, `>`, `>=`, is invalid as their operand, and sorts last in both directions; `=`, `in` and `!=` treat it as a value.
  - **Strings** compare by exact code point. Ordering operators on strings are invalid, except on `focus_week`.
  - **`matches`** (full-text search) targets one of `title`, `description`, `labels`, `remote_link.key`, which picks the FTS column. The text is plain words, never FTS syntax: split on code points ≤ U+0020, each term quoted (doubling `"`) with `*` for a prefix match, and the terms ANDed, so a term's words match in order within one field. Blank text is invalid. `items_fts` uses `unicode61 remove_diacritics 2`: case- and accent-insensitive, so `tieng` finds "Tiếng" in NFC or NFD. FakeDaemon approximates the tokenizer; exact `unicode61` parity is not a goal.
  - **Sort** is a list of `(key, direction)`, applied in order. Unset values sort last in both directions; priorities by rank (`none` last), enums by proto number, `false` < `true`, strings by code point. Markdown, set, person and message-presence targets are invalid keys. At most 8 keys, none repeated. The tie-break `created_at asc, id asc` is appended, minus any key already present; an empty sort is that tie-break.
  - **Paging is keyset**, not offset: completing rows is the commonest write, and offset paging would skip rows. The token (`p3.` + base64url) holds a fingerprint of the **effective** filter and sort (after `view_id` merging; not page size or today), the first page's today and the last row's keys and id. A token from another query is invalid on `page_token`. Pages read live data (4.4).
  - **`view_id`** (`ListItems`) narrows a saved view: the effective filter is the view's filter AND the request's clauses as one extra group, each `include_*` flag is the OR of the two, and a non-empty request sort replaces the view's. An unknown view is `NOT_FOUND` / `VIEW_NOT_FOUND` (metadata `view_id`). A tab count is a COUNT over the same compiled query, all counts read in one transaction.
  - **Errors**: an invalid target × operator × operand combination is `INVALID_ARGUMENT` with a `BadRequest` naming the first offending path in document order, e.g. `filter.all_of[1].group.any_of[0].predicate.op` or `sort[2].key` (a total over a limit: `filter` or `sort`). A valid combination that is not built yet is `UNIMPLEMENTED` / `NOT_IMPLEMENTED` (metadata `field`), reported only when nothing is invalid: relative dates on instant targets, `remote_extras`, `pending_fields` with `contains_*`. The full type × operator table is in `filter.proto`.
  - **Limits** (`todo_core::filter`, mirrored in `packages/client/src/limits.ts`): groups nest at most 4 deep; a filter holds at most 128 predicates and 4000 operands, a predicate at most 1000; `matches` text at most 1024 bytes; a sort at most 8 keys. Groups themselves cost nothing: one that always matches (an empty group, or one of only such groups) compiles to nothing, so the SQL never nests deeper than the predicates do. Every value is a bound SQL parameter; SQL text comes only from a fixed vocabulary.
  - **Query text** (M6, ADR-0004, `todo_core::query`): a filter, sort and count flag written as words, as `:view` takes them, read by `ViewService.ParseQuery` and written back by `print_query` (every view carries it as `View.query`). Terms are separated by whitespace and ANDed; field names are `ItemField` paths (`due_date`, `waiting.on`), case-insensitive.
    - `field:a,b` is IN (CONTAINS_ANY on a set), `field:=v` EQ, `!=` `<` `<=` `>` `>=` as written, `field:all=a,b` CONTAINS_ALL, `field~words` MATCHES. `is:s,…` is `status:s,…`; `has:f` / `no:f` are IS_SET / IS_UNSET; `#label` is `labels:label`; bare words or `"quoted text"` are title MATCHES, side-by-side words one MATCHES.
    - `-` negates only `:` (`-f:v` is `f!=v`) and `has:` / `no:`: a filter has no NOT. `any:( … )` is a group of alternatives, `( … )` one whose terms all hold; the first `any:` at the top fills the filter's own `any_of`.
    - `sort:k,-k` (`-` descending), `include:archived,done,deferred,deleted`, `count:off`.
    - Values: enum names in snake_case (`in_progress`, `high`, `auto_done`); dates `2026-11-02`, `today`, `week_start`, `week_end`, each with `+3d` / `-2w`; `this_week` or `2026-W45` for `focus_week`; numbers; durations (`2h30m`, `-1h`); `true` / `false`; timestamps; `person:<id>` for a Person, other person text free text. A value with a space, quote, comma, parenthesis or operator character is `"quoted"` (`\"` and `\\` escape).
    - The six defaults print as: Inbox `is:inbox sort:created_at`; Today `any:(due_date<=today is:in_progress (has:waiting waiting.follow_up_on<=today) focus_week:=this_week) sort:-is_overdue,-effective_priority,due_date`; Next `is:next,in_progress sort:-effective_priority,due_date`; Waiting `has:waiting sort:waiting.since`; Someday `is:someday sort:-updated_at count:off`; Archive `any:(has:archived is:done,cancelled) include:archived,done,deferred sort:-updated_at count:off`.
    - Errors are returned in the response, every one in one pass, each with its span in code points; a validator error (above) points at the term it is about. Text is at most 4096 bytes. A view's relative dates are at most 36525 days from their anchor, so the view resolves on any day; `ParseQuery` refuses more too. A filter only the API can build (a group with both `all_of` and `any_of`) prints as one matching the same Items.
  - **Default views** (seeded, 2.4), with the implicit rules on top and every sort ending in the tie-break: **Inbox** `status in [inbox]`, `created_at asc`. **Today** `any_of: [due_date <= today, status in [in_progress], {all_of: [waiting is_set, waiting.follow_up_on <= today]}, focus_week = current_week]`, `is_overdue desc, effective_priority desc, due_date asc`. **Next** `status in [next, in_progress]`, `effective_priority desc, due_date asc`. **Waiting** `waiting is_set`, `waiting.since asc`. **Someday** `status in [someday]`, `updated_at desc`. **Archive** `include_archived, include_done, include_deferred, any_of: [archived is_set, status in [done, cancelled]]`, `updated_at desc`. **Instance tab** (P2) `remote_link.instance_id = <id>`, `remote_link.key asc`.
  - **`energy`** (M8) is an enum target like `priority`: `Energy` ranks `low` = 1 … `high` = 3, and `ENERGY_NONE` behaves as unset for ordering, exactly as `PRIORITY_NONE` does (it never matches `<`, `<=`, `>`, `>=` and sorts last). Item field 48 (the first free Overlay number) and `ITEM_FIELD_ENERGY = 48`. No default view filters on it; a "Quick wins" view is one `:view new` away (`energy:low sort:-effective_priority`).
  - **`is_blocked`** (P4, standup and Ask; no tab, marker or key needs it before): true iff some relation `X blocks this` exists where X is not deleted and not `done`/`cancelled` (archive does not matter). When X crosses open/closed, or is deleted or undeleted, the op must also record a change for every Item X blocks, or cached Items go stale. Field number 83 is allocated by comment only (`item.proto`, `field.proto`).
  - **`subtasks_total`, `subtasks_done`, `parent_title`** (84–86) carry the same duty, and are kept by it: they are computed when an Item is read (`todo_store::hierarchy`, two batched queries beside the relations), and an op re-emits the Items whose values it changes without changing them (`Batch::fan_out`). That is the old and new parent of every Item whose parent, counted state (live and not cancelled) or done state changed, and every direct subtask of a retitled Item; one level, since a relative re-emitted this way does not change. The fan-out gets a revision and a change, **not** a new `updated_at` (Someday and Archive sort by it, so ticking a subtask must not move its parent), and it is not part of the op's answer (`MutateOutput`, `UndoOutput`, `OpSummary.item_ids`): clients see it on the stream. `write_op` attaches after it writes every row, so a snapshot has the op's counts; undo and redo share it. A capture under a parent re-emits the parent first, so the capture's revision is still the op's last. No `ItemField` yet: they are not filter or sort targets until a view needs them (84–86 allocated by comment).

## 5. Sync Engine

The sync engine keeps linked Items consistent with their tracker issues. It runs inside the daemon (Section 4), and it is the only component that talks to trackers.

> **As built in P2's first milestone (M9, ADR-0006): read-only, Jira Data Center.** What follows is the whole design; M9 builds its pull half. In short:
> - **Adapter** (`crates/todo-jira`, `kind = "jira-dc"`): a PAT as `Authorization: Bearer`, REST v2. It only reads: `GET /myself`, `/priority`, `/field`, `/issue/{id}` and `POST /search`. Redirects are refused and proxies ignored; `base_url` must be https (http only to loopback) with no userinfo, query or fragment. Descriptions are kept as the raw wiki text. 5.2's write operations (`validate_create`, `update`, `transition`, `add_comment`) and text conversion wait for pushes.
> - **Pulls** (5.3, 5.4): one instance (another is skipped, with a warning). Each scope from its cursor: `updated >= ` the cursor less 2 minutes, in the user's time zone from `/myself` (unknown: 14 h earlier in UTC; a DST fold: an hour earlier), `ORDER BY updated, key`, paged by the cursor itself with a seen set, so a long run of one minute never skips. Each page is one `OpKind::Sync` op (actor `sync`, never an undo entry) committed with its cursor (`sync_cursors`, migration `0006`). The tracked set outside every scope is re-read by `id in (…)` batches of 100, on a cursor of its own. A subtask whose parent comes later is linked once the parent arrives (`todo-tui.parent_remote_id` in its extras). Cadence: 60 s while a TUI is connected (one arriving wakes the loop), 600 s otherwise (`poll_seconds`); offline doubles its wait up to 10 minutes; a refused token waits for the config or "sync now".
> - **Reconciliation** (5.5) at start, hourly and on every "sync now": each Item in a scope that the scope pulls did not return is read again by id (so a resolution, which takes it out of the default scope's query, shows at once); L − R is fetched and archived `left_scope` or broken `remote_unavailable`; outside Items that no longer exist are broken; R − L is imported whatever its age. A scope pull adds its scope to an Item's membership; only reconciliation takes one away.
> - **Read again by id on every pass**: an Item whose pull it missed while deleted (it is undeleted), or whose issue could not be read (broken): its pulled version is cleared, and it is fetched until it answers, the link then whole again and the `remote_unavailable` archive lifted. The outside cursor is the newest `updated` Jira returned for them, never this machine's clock.
> - **Status** (5.11): `starting`, `syncing` (with `pulled`), `ok`, `offline`, `auth_error`, `degraded`, with `last_successful_pull_at`, `last_error` and `items`; no outbox counts yet.
> - **Clients**: the TUI's `⇅` status, `o`, `gs` / `:sync`, the Jira fields in the detail, the read-only toast and bulk actions that leave refused Items out; `todo sync check|status|now`; MCP's `todo_status.sync` and its refusal text.
> - **Not yet**: the outbox, conflicts and Suggestions (5.6), promote and attach (5.7), editing Items you don't own (5.9), changelog attribution, comments, People. Discovery runs at the start of each pass, not daily.
>
> **As built in M10 (ADR-0007): pushes.** The title, priority, labels, due date and status of a linked Item reach Jira through the outbox (5.6), with conflicts and refusals left as Suggestions (3.11), `is_mine` asked (5.9) and the outbox in sync status (5.11). Still not: the description (wiki-markup conversion), promote and attach, comments, People, changelog attribution, a second instance.

### 5.1 Principles

1. **Ownership decides everything** (3.2). A pull overwrites Core fields of linked Items — **except fields with a pending local edit** (5.6) — and never touches Overlay fields. Local edits to Core fields are *requests* sent through the outbox.
2. **Local writes never block on the network.** Every edit commits locally first. Pushing is asynchronous and survives restarts.
3. **Nothing is silently lost.** Whenever the remote side wins over a local edit, the losing value becomes a Suggestion (`sync_conflict`, `link_conflict`, `push_failed`).
4. **Tracker-agnostic core, tracker-specific adapters.** The engine (cursors, outbox, conflict logic, scope tracking) is generic. Everything Jira-specific lives in the Jira adapter.

### 5.2 Tracker adapter interface

Adapters are compiled into the daemon and implement a Rust trait. This is a conceptual shape; exact signatures belong to the API phase:

| Operation | Purpose |
|---|---|
| `capabilities()` | Static flags: `transitions`, `story_points`, `sprints`, `components`, `rich_text_format`, `issue_links`, `parent_child`, `comments`, `create_metadata` |
| `discover(instance)` | Fetch and cache field metadata, priorities, issue types, statuses + categories, create-screen requirements |
| `pull_changes(scope, cursor)` | Stream normalized `RemoteIssue` snapshots changed since `cursor`; return a new cursor |
| `list_scope_ids(scope)` | Cheap full listing of remote ids in a scope (for reconciliation, 5.5) |
| `fetch(remote_id)` | → `Found(RemoteIssue) \| NotFound \| Forbidden` |
| `validate_create(draft)` / `create(draft)` | → `RemoteIssue` or `MissingFields[{ field, name, allowed_values? }]` |
| `update(remote_id, patches)` | Apply Core field patches |
| `transition(remote_id, target_category, preference?)` | Move between status categories |
| `add_comment(remote_id, body)` | |
| `to_remote_text(md)` / `from_remote_text(raw)` | Rich-text conversion, reporting lossiness |

`RemoteIssue` is a **normalized** snapshot: Core fields in local vocabulary, plus `extras` (raw custom fields), plus `remote_updated_at`. Adapters must not leak tracker-native shapes into the engine.

**Capabilities drive behavior elsewhere.** The UI hides unsupported fields, Claude does not suggest story points for a tracker without them, and transitions fall back to plain status setting for trackers that lack workflows.

Interface stability: the trait is versioned, and adding a capability flag or optional operation must not break existing adapters. If out-of-process adapters are ever wanted, this trait is the seam to expose over gRPC, but that is explicitly not v1.

### 5.3 Instances, scopes, cursors

- An **instance** is one configured tracker connection (e.g. `work-jira`). Multiple instances, including different tracker kinds, are supported by the model from day one; v1 ships and tests one Jira instance.
- Each instance has one or more named **scopes**, each a tracker-native query. v1 has one default scope: `assignee = currentUser() AND resolution = Unresolved`. Scopes are config, not code, so "reported by me" or "team sprint" are added later without design changes.
- Each linked Item records which scopes it currently matches.
- **Tracked set**: every linked, non-deleted Item — in scope or not, pinned or not — is kept in sync by id. Scope queries discover and import issues; the tracked set keeps known issues fresh (5.4 step 2b).
- An unresolved, **unpinned** Item in no scope is archived with `left_scope` (3.7) and unarchived automatically if it matches again. **Pinned** Items (created by promote or attach, 3.3) are never archived for leaving scope, so promoting an issue that defaults to another assignee, or attaching a teammate's issue, keeps it in your views.
- Each (instance, scope) keeps a **cursor**: the highest `remote_updated_at` it has seen. Pulls query `updated >= cursor − overlap` (Jira JQL time has minute granularity; overlap ≈ 2 minutes), and the result is deduplicated by comparing against stored snapshots.

### 5.4 The pull loop

Per instance, one task:

1. **Cadence**: every ~60s while any interactive client (TUI) is connected; every ~10 min otherwise; immediately on a manual "sync now"; and immediately for a single item after a push to it. All intervals are configurable.
2. **Fetch changed issues**: (a) per scope, `updated >= cursor − overlap`, page by page; (b) for the tracked set *outside* every scope, the same `updated >=` condition restricted to their ids (batched `id in (…)` queries, ≤ 100 ids per query).
3. **For each `RemoteIssue`**: find the Item by `(instance_id, remote_id)`. If it is deleted (tombstoned), skip it. Otherwise create an Item (new import, `created_via = remote_import`) or diff against the stored **remote snapshot**.
4. **Apply the diff** to Core fields, emitting Events with `actor = sync`, **except** for fields that have a pending outbox patch: for those, the pending local value stays displayed and the conflict rule in 5.6 runs immediately. Optionally (if the adapter supports it) attribute changes to a remote user from the issue changelog for display ("Alex changed priority").
5. **Store the new snapshot**: the last normalized `RemoteIssue`, including the raw rich-text description and the most recent comments (default 50). This snapshot is the base for diffing the *next* pull; conflict detection uses the per-patch base values stored in the outbox (5.6).
6. Advance the cursor only after the page is committed.

**New imports** get a `todo_refinement` matching their category: To Do → `next` (3.4). The first sync runs as a bulk import that streams progress to clients.

### 5.5 Reconciliation (deletions, scope exits, moves)

Change queries do not report issues that were deleted or that left the query. Periodically (default hourly, plus on startup) and per scope:

1. `list_scope_ids(scope)` → set R. Linked Items marked in-scope → set L. Additionally, for the tracked set *outside* every scope (5.3), list which ids still exist via batched `id in (…)` queries (ids only); every id not returned goes to step 2's `fetch` as well.
2. For each id in L − R: `fetch(id)`.
   - `Found` → **apply the fetched snapshot** (as in 5.4 steps 4–5, so a resolution in Jira becomes `done`/`cancelled`), remove scope membership, and — only if the issue is unresolved, unpinned and in no scope — archive `left_scope`.
   - `NotFound` or `Forbidden` → link `broken`, archive `remote_unavailable` (the detail pane says which), surfaced in sync status.
3. For each id in R − L: if it has an Item, add scope membership (unarchiving a `left_scope` Item); if it is deleted, skip; otherwise import it.

Issue moves (key change) need no special handling, because identity is `remote_id`. The stored `key` is simply updated.

### 5.6 The outbox (pushes)

Every local change to a linked Item's Core fields, plus every promote, comment and transition, becomes a durable **outbox operation**:

```
OutboxOp {
  id, item_id, instance_id, op_id     // op_id ties back to the user action / Events
  kind: create | update | transition | comment | link
  payload                             // for update: [{ field, new, base }] — `base` is the field's remote value
                                      //   in the snapshot the edit was made against; for transition: target + base category; …
  state: pending | in_flight | done | failed | cancelled
  attempts, next_attempt_at, last_error
}
```

- **Ordering**: ops run in order (FIFO) for a given Item; different Items run in parallel up to a small limit (default 2–4 concurrent requests per instance).
- **Coalescing**: pending `update` ops on the same Item and field collapse to the latest value, keeping the **original** `base`.
- **Retry**: transient errors (network, 5xx, 429) retry with exponential backoff and honor `Retry-After`. Permanent errors (400 validation, 403, invalid transition) mark the op `failed` and create a `push_failed` Suggestion containing the error and the rejected values.
- **Optimistic display**: the local Item shows the pending value immediately, with a "pending push" marker (exposed via the API so clients can render it).

#### Conflict rule (at pull time and at push time)

For each pending patch, compare the current remote value with the patch's stored `base`. This runs whenever a pull sees the field (5.4 step 4) and again just before pushing (the engine fetches the issue first):

- Remote value **equals `base`** → no conflict; keep pending / push.
- Remote value **equals the patch's `new`** → no conflict; the patch is satisfied and dropped.
- Otherwise → **Jira wins**. Drop that patch, set the local value to Jira's, and create a `sync_conflict` Suggestion (one unchecked `set_field` patch) offering to re-apply the local value. Other patches in the op are unaffected.
- **Transitions** follow the same rule on `status_category`: if the remote category differs from the op's base category and from its target, the transition is dropped and becomes a `sync_conflict`.

Jira has no conditional update (no `If-Match`), so a small race window remains between the read and the write. That is acceptable for a personal tool, and it is documented, not engineered away.

#### As built (P2 M10, ADR-0007)

- **Rows, not ops.** Migration `0008_outbox` keeps one row per Item and field while it waits (a unique index over `pending` and `in_flight`): kind `update` for a field, `transition` for the status pair. A row holds `base` (Jira's value when the first queued edit was made), `new`, and `sent` while in flight; `op_id` is the op that queued it last. A later edit replaces `new` and keeps `base`; an edit back to `base` cancels the row; a reorder of labels is no change. The rows are written by `write_op`, in the op's own transaction, for a person's edit, a Suggestion's apply, and undo and redo alike (3.10). A delete cancels the Item's rows, those in flight too; an undelete does not bring them back, and the Item is read again by id, so it shows Jira's values, not the edits that no longer go. With pushes off, an undo or redo of a pushed field still queues its value, which waits for pushes to come back; a direct edit is refused.
- **The worker**, after each pass's pull (so the rule runs on fresh data), takes up to 50 Items with rows due, oldest first. Per Item: read the issue again, run the conflict rule on it, mark what still waits in flight with the value it sends, then send the fields (one `PUT`) and the status (its transition) as two units, a reopen before the fields and a close after them, and read the issue back, which settles what Jira took. Different Items run one after another, not in parallel. An edit that queues a row wakes the loop after its commit, so it goes in seconds.
- **In flight.** An edit made while a row is in flight changes `new` only; once the read-back finds Jira at `sent`, the base moves there and the edit is pushed next, so it is neither lost nor a conflict. A transition is not idempotent: a row whose answer was lost stays in flight, and the next try reads first, finds it done and settles it, never sending it twice.
- **Retry**: offline, a 5xx or a 429 ends the batch and the pass (`offline`): the rows retry from 15 s, doubling per attempt, at most 10 minutes; a 429's `Retry-After` holds the whole instance, pulls included. A 401 ends the pass as `auth_error`. A retry falling due wakes the loop early only after a pass that got as far as pushing: an offline, a refused token or a failing pull keeps its own wait. **A refusal** (a 400, a 403, no transition) fails the unit's rows, makes a `push_failed` Suggestion with Jira's error and your values over Jira's, and marks the Item to be read again by id, so Jira's value stands even when the read-back fails. A refused unit leaves the other: a refused close keeps a title Jira took.
- **Priorities** have a nearest Jira name for each level (5.8); a level with no name of its own is queued as the level that name reads back as, so its read-back settles it.
- **`push = false`** (the kill switch) sends nothing and refuses new edits of the pushed fields; what waits stays queued, pulls show Jira's values meanwhile, and it goes once pushes are on again. A reload applies it at once: the worker checks before each Item, so a pass under way stops. **`local_fields`** (3.2) keeps a field out entirely: no row is made, a row queued before is cancelled at the next edit of the field or when its turn comes, and the conflict rule leaves it out. A `local_fields` that is not a list skips the instance, rather than sync it with nothing local.
- **Not the linked issue**: the worker sends nothing to an issue whose key, read just before, is not the link's (a move, picked up by the next pull).
- **Optimistic display**: `Item.pending_fields` lists the fields with a row waiting; the TUI marks the row `↑` and the detail says what waits for Jira.
- **Not yet**: `create`, `comment` and `link` rows (promote, comments, issue links), the description and its safety rules (below), concurrency per instance.

#### Description safety

The description is pushed **only if it was edited locally** (`description_dirty`). If the remote description contains rich-text nodes the converter cannot represent, the Item is flagged `description_lossy`. Editing it then requires an explicit confirmation in the UI ("formatting X will be lost in Jira"), and the backend refuses to push a lossy description without that confirmation flag.

**As built (P2 M11, ADR-0009)**: nothing is lossy, so there is no flag and no confirmation. `todo_jira::wiki::to_markdown` converts headings, bullets and numbered lists, `*bold*`, `{{monospace}}`, `[text|url]` and `[url]` links, `{code}` blocks and tables of one heading row and plain cells; the rest stays as it was, as text (`_italic_`, `{color:#888}…{color}`), as a `` `wiki:…` `` code span, or as a ```` ```wiki ```` block, which `to_wiki` copies back verbatim. Each converted line and block is checked against `to_wiki` and kept raw when they differ, so `to_wiki(to_markdown(w))` is `canonical(w)` (`\n` line ends, no trailing spaces or blank lines, a list marker at its line's start) and an unedited description pushes nothing new. A description is an `update` row like the title; the worker queues `to_markdown(to_wiki(md))`, what Jira reads back as, so the read-back settles it, as a priority's does (5.8). Clients show the raw spans as code (the TUI dims those lines) and the MCP tools and the skill say to keep them as they are.

### 5.7 Promote (create)

1. **Validate first, even offline.** Using cached create metadata (5.8), `validate_create` checks the target project and issue type for required fields. If any are missing, promotion fails **immediately** with a structured `MissingFields` list (field id, display name, allowed values if enumerable). The Item stays local.
2. The client shows the missing fields. **If Claude is configured**, the client may request a Claude Suggestion that proposes values for exactly those fields, constrained to the allowed values. You tick and submit, then retry promote.
3. Once valid, a `create` op is queued and the Item gets a `RemoteLink` with `link_state = pending`, `pinned = true`.
   - **While pending**, Core edits are folded into the queued create's payload (not separate updates); the Item can be deleted (cancels the create if not in flight) but not attached or promoted again.
   - **Issue type**: the Item's `item_type` if it is valid for the target project, else `promote_default.issue_type`. A child whose parent is linked is created with the instance's `subtask_issue_type` (or as a child via the parent field for next-gen projects, per discovery).
   - The create request sends every Core field that is set locally (including `assignee` if set; if unset, Jira's default applies).
   - On success, `link_state = ok`, Core ownership flips to remote, and the returned issue becomes the first snapshot. Any Core value that was **sent but came back different** (e.g. Jira overrode priority) is offered back as a `link_conflict` Suggestion, exactly as for attach (3.3). Fields that were unset locally and filled by Jira defaults are simply adopted.
4. **Creates are not idempotent in Jira.** If a create times out with an unknown outcome, the engine must **not** blindly retry. It first searches for an issue it may have created (recent issues by the current user with a matching summary, and an issue property `todo-tui.local_id` set at creation if the instance allows it). It retries only if none is found. See Open Questions.
5. If the remote metadata has changed (a new required field) and the create fails server-side, it becomes a `push_failed` Suggestion listing the missing fields. The flow returns to step 2.

**As built (P2 M13)**: promote runs **while the caller waits** (Seth's choice), not through the outbox: `SyncService.Promote(item_id, project?, issue_type?)` builds an adapter from the current config, sends `POST /issue` with the title, description (wiki markup, ADR-0009), priority, labels and due date (not one kept local), in the project and type given, else `promote_default`'s, a subtask of a linked parent as `subtask_issue_type` under it, reads the issue back and links the Item. No create metadata is cached or checked first: Jira's 400 naming fields is `MISSING_FIELDS` (ErrorInfo `fields`), and the TUI says which; there is no `fill_required` step yet. Offline, a 5xx, a 429, or a 2xx whose body does not explain it (`CreateError::Unknown`) **looks for the issue before saying it failed**. `find_created` searches the project, type and parent asked for, among the person's issues created in the last ten minutes with exactly that summary (lower-cased, so AND, OR and NOT are words), made since the request was sent. A lost answer never makes a second issue. If none is found the call fails `JIRA_UNAVAILABLE` and the person may try again. If the search itself fails it is `CREATE_UNKNOWN`: look in the project first. An issue made and not read back is read once more, else `CREATED_UNREAD`, naming its key to link with `L`. A promote runs in a task of its own, so the issue is linked even if the caller stops waiting (the CLI waits 60 s, as the TUI does). The TUI sends it once, never resending on UNAVAILABLE. Promote and attach hold a link lock from the check that the Item is local until it is linked. A pass holds the same lock while it writes a page, so a second promote of the Item meanwhile is `ALREADY_LINKED`, and a pass cannot import the new issue as a second Item. `push = false` refuses it (`PUSH_OFF`), as does no project with no `promote_default` (`NO_PROMOTE_TARGET`). No `pending` link state is used.

### 5.8 Field mapping and discovery

Per instance, `discover` runs on setup, daily, and on demand. It caches:

- Field catalogue (ids ↔ names) — used to auto-detect the story points field, sprint field, epic/parent field.
- Priority names → mapped onto the five non-`none` local levels by rank (Jira returns them ordered): with exactly 5, one-to-one; with fewer, spread across the scale; with more, the extras collapse to the nearest level. Local → Jira picks the Jira priority mapped to that level (first by rank on ties). Override with `priority_map` in instance config. `none` maps to "unset" only if the field is optional.
- Resolutions: which resolution names mean `cancelled` (`cancelled_resolutions`, default `["Won't Do", "Won't Fix", "Duplicate", "Cannot Reproduce", "Declined"]`); every other resolution means `done`.
- The authenticated user's account id (for `is_mine`, 5.9).
- Issue types, statuses, and status → category mapping.
- Create-screen metadata per (project, issue type): required fields and allowed values.
- Transitions are **not** cached globally. They are fetched per issue when needed, because they depend on the workflow and current status.

**Instance config** (format in 8.2) holds: base URL, account email, credential reference, scopes, default promote target (project + issue type), priority mapping overrides, custom-field overrides, and transition preferences per (project, target category).

### 5.9 Editing Items you don't own

All linked Items are editable locally. If the Item's assignee is not the authenticated user, the API marks it `is_mine = false`. Clients must warn before submitting a Core edit ("PLAT-412 is assigned to Alex — push change to Jira anyway?"). The edit then follows the normal outbox path.

**As built (P2 M10)**: the daemon enforces it, not only the clients. A person's or a Suggestion's edit of a pushed field on an Item with `is_mine = false` fails `FAILED_PRECONDITION` / `NOT_MINE`, naming the field, unless the request sets `confirm_not_mine` (`UpdateItem`, `SetStatus`, `SetRecurrence`, since a rule sets the due date, `BatchMutate` and `ApplySuggestionPatches`). A field kept local (`local_fields`) never asks. The TUI asks from inside the action ("PLAT-4 is assigned to Alex: change it in Jira? y/N"), so a yes holds for its retries; MCP's tools take `confirm_not_mine`, and the skill tells Claude to ask Seth first.

### 5.10 Credentials

A `CredentialStore` abstraction with backends in priority order: macOS Keychain → Linux Secret Service → environment variable → permission-checked file. Instance config stores only a credential *reference*. v1 auth for Jira Cloud is email + API token (basic auth). OAuth 2.0 (3LO) is a later addition behind the same abstraction.

**As built (M9, `crates/todo-sync`)**: `keychain:service[/account]` (macOS, through `/usr/bin/security find-generic-password`, so no native dependency), `env:NAME`, and `file:PATH` (`~/` allowed), refused unless only its owner can read it (0600). Linux Secret Service waits for a need. A missing or empty secret is `auth_error`; the secret never reaches a log, an error or the API. Data Center takes a Personal Access Token.

### 5.11 Offline behaviour and sync status

- Network failure moves an instance into `offline` state. The pull loop pauses with backoff probing, and the outbox keeps accepting ops. On reconnect: pull first (so conflict checks use fresh data), then drain the outbox.
- Each instance exposes a **sync status** stream: `state (ok | syncing | offline | auth_error | degraded)`, `last_successful_pull_at`, `pending_ops`, `failed_ops`, `last_error`. Clients render it as a compact indicator.
- **As built (P2 M10)**: `pending_ops` counts what waits (a status change once, a deleted Item's rows not at all), and `failed_ops` the refusals whose `push_failed` Suggestion still waits. One daemon task keeps the counts, after every change, so an edit made offline shows at once. The TUI's status bar shows `⇅ work-jira ↑2 !1` and `✦ 1`, a row `↑` (waiting) or `!` (refused), and `:sync outbox` lists the outbox. `todo sync outbox` prints it oldest first; `todo sync status` adds "2 to push, 1 refused" and exits non-zero while one is refused. MCP's `todo_status` carries `to_push` and `refused`, and `todo_suggestions` lists the Suggestions (read-only: applying one is the person's, in the pane).

### 5.12 Failure modes

| Situation | Behaviour |
|---|---|
| API token expired / revoked | Instance → `auth_error`; pulls and pushes pause; outbox retained; prominent status in UI |
| Permission lost on an issue | Link `broken`; archived `remote_unavailable`; content kept |
| Issue deleted remotely | Link `broken`; archived `remote_unavailable`; content kept |
| Issue moved to another project | `key` updated; nothing else |
| Transition not available / needs fields | Op `failed` → `push_failed` Suggestion with a `choose_transition` group and/or missing fields |
| Required field added after creation | Update may fail validation → `push_failed` with the field list |
| 429 rate limit | Honour `Retry-After`; reduce concurrency for the instance temporarily |
| Lossy description edited | Push refused without explicit confirmation flag |
| Ambiguous create (timeout) | Reconcile-before-retry (5.7 step 4) |

### 5.13 Testing strategy

- An **in-memory fake adapter** implementing the trait, with controllable time, failures and remote edits. Most engine tests (conflicts, outbox ordering, reconciliation, tombstones) run against it.
- **Recorded HTTP fixtures** of real Jira Cloud responses for adapter tests (mapping, ADF conversion, pagination, error shapes).
- An optional, manually triggered live test suite against a sandbox Jira project.
- **As built (M9)**: the adapter and daemon tests run against `todo_jira::fake::FakeJira`, an in-process HTTP server on 127.0.0.1 with synthetic issues (`PLAT-1`, `jira.example.com`), which reads the JQL as the adapter writes it; `scripts/smoke.sh` uses a small Python one (`scripts/fake-jira.py`). The live check is `todo sync check` and `todo sync now` against the real instance, run by hand; it only reads.
- **As built (M10)**: both fakes take writes: `PUT /issue/{id}` and the transitions of BRME's workflow (Open, In Progress, Closed with a required resolution), applied to their issues; a test adds its own route to refuse a write or lose an answer. The daemon tests push edits, closes, conflicts and refusals end to end against FakeJira; smoke's step 9 closes `PLAT-1` with `x` and reads it back done. No test writes to a real Jira; the live check of pushes is Seth's, on one issue he picks.

> Implementation note for Jira Cloud (verify at build time): use REST API v3; issue search via the enhanced JQL search endpoint with token pagination; per-issue changelog for attribution; per-issue transitions endpoint; create-metadata per project/issue type. Rate limiting is signalled by HTTP 429 with `Retry-After`. JQL date literals are interpreted in the **Jira user's profile time zone** at minute precision, so cursors must be stored as UTC instants and converted to that zone (fetched with the account during discovery) when building queries.

## 6. Claude Integration

Claude is **optional**: with no provider configured, every feature in this section is absent, and the rest of the system is unaffected. When present, the daemon's assistant **only proposes**. Everything it produces is a Suggestion (3.11) or read-only text. It never writes to Items, Jira, or comments directly. (Separately, *you* may direct Claude Code to edit Items through the MCP server; that is a user action, see 4.6.)

### 6.1 Providers

The assistant talks to Claude through a `ClaudeProvider` abstraction in `todo-assistant` with one operation: *run a task with this system prompt, context, optional read-only tools, and output schema → validated JSON (or text) + token usage*.

| Provider | Auth | Billing | Notes |
|---|---|---|---|
| `api` | `ANTHROPIC_API_KEY`, or an `ant auth login` OAuth profile | Claude API (Console) | Raw HTTP to `POST /v1/messages` (no official Rust SDK). Supports structured outputs, prompt caching, model per task. **Default.** |
| `claude_code` | Whatever the user's installed Claude Code is logged into, including a Pro/Max subscription | User's Claude plan | Daemon shells out to the user's `claude` CLI in headless/print mode with JSON output. Read-only tools are provided by pointing it at `todo mcp --read-only` (4.6). Slower per call; batching (6.3) matters more. |

**As built (P3 M12, ADR-0010)**: `claude_code` first, as `todo_assistant::ClaudeCode`: `claude -p --output-format json --json-schema <schema> --system-prompt <prompt> --tools "" --strict-mcp-config --setting-sources "" --no-session-persistence [--model m]`, the context on stdin, killed after `timeout_seconds` (120). No tools, MCP servers, settings or saved session: the CLI sees only the context the daemon builds (checked against Claude Code 2.1.308, which then offers only its own structured-output tool). The envelope's `structured_output` is the answer; `usage` and `total_cost_usd` are recorded. A missing binary, a hang, a login error and an API error each say what to do. `api` is not built (`provider = "api"` warns and leaves the assistant off). Tests and smoke use a stand-in (`DaemonOptions.assistant`) or a stub `claude` script, never a real call.

Claims to verify at build time: `ant auth login` OAuth profiles work for direct HTTP calls; structured outputs via `output_config.format`; current Claude Code headless flags. Rules: the app never reads, copies or refreshes Claude Code's credentials itself. It only invokes the user's own `claude` binary. Before open-sourcing, confirm that this provider is consistent with Anthropic's current terms for third-party tools.

### 6.2 Tasks

Every Claude feature is a **task kind**, with its own prompt template, output schema, default model and trigger. Model and effort are per-kind config, so you can tune cost without code changes.

| Task | What it produces | Default trigger | Default model |
|---|---|---|---|
| `refine` | Clean title, description, type, priority, due date, labels, waiting-on inferred from prose; **or** a `merge` suggestion if the capture duplicates an existing Item; **or** (M15) up to three questions when the text is too unclear | Auto on capture (config: `auto` \| `on_request`; as built, `on_request` by default, ADR-0012) | Haiku 5.5, low effort |
| `relate` | Duplicate / relates-to / blocks proposals between existing Items | Part of `refine`; on request | Haiku 5.5 |
| `prioritize` | Priority / due date proposals with rationale | On request; part of weekly review | Haiku 5.5 |
| `split` | Child Items (local, 3.6) for a large Item | On request | Sonnet 5.5 |
| `fill_required` | Values for missing required Jira fields, constrained to allowed values (5.7) | On promote failure, if configured | Haiku 5.5 |
| `stale_review` | Per-stale-Item action proposals (6.5) | Scheduled, weekly | Sonnet 5.5 |
| `comment_draft` | A Jira comment / status update for an Item | On request | Sonnet 5.5 |
| `standup` | Personal standup text (6.6) | On request | Sonnet 5.5 |
| `l48` | The L48 / N48 report in your own style (6.6) | On request | Sonnet 5.5 |
| `meeting_agenda` | An agenda for a Teams meeting about the Items (2.9) | On request | Haiku 5.5 |
| `ask` | Answer to a free-form question, with Item references (6.7) | On request | Opus 5.5 |

Model IDs are config values (`claude-haiku-5-5`, `claude-sonnet-5-5`, `claude-opus-5-5` at time of writing). Defaults favor cheap models for high-frequency work.

### 6.3 Pipeline

**As built (P3 M12)**: on request only, `refine` only. `AssistantService.Refine(item_ids)` (1 to 20) queues a job in `assistant_jobs` (migration `0010`) and returns at once; a request for an Item a waiting job holds joins it. One supervised task runs jobs one at a time, one Claude call per Item: the Item (private notes only with `include_private_notes`), today, the labels in use, `style_notes`, and up to 20 Items whose title or key shares a word of three letters or more (FTS5, OR, best first) as `(key or short id, title)`. The answer is validated as step 5 says, and patches applying would refuse (a linked Item's tracker-only fields, a field kept local) are dropped. Each Item with something to change gets one `refine` Suggestion (source `claude`), streamed on `TOPIC_SUGGESTION`; none when nothing would change. `GetJob` and `ListJobs` give the state, error, tokens, cost and time; a job a stopped daemon left behind is failed at start. No debounce, batching, cache breakpoints or skip-if-unchanged yet: a person asks for each refine.

**As built (P3 M15, ADR-0012)**: auto refine, opt-in (`auto_refine = "auto"`). A capture a person typed (TUI, `todo add` and the spool, the phone; not MCP, nor the daemon's own) queues a job of trigger `auto` in its own transaction, to run `auto_refine_after_seconds` (30) later: the debounce, one Item per call, no batching. Jobs are rows: the runner takes the next that may run (a person's first, then the oldest), sleeps until one may or it is woken, and a restart keeps the captures' jobs (a person's are failed). A person's refine of an Item a waiting auto job holds takes that job over, at once. **Skip-if-unchanged**: each call's input (model, prompt version, task) is hashed in `assistant_calls` (migration `0013`); an auto job whose hash a finished job asked makes no call. A failed auto job is tried again after 1, 5 and 30 min (`attempts`, `next_attempt_at`), then fails; a missing or logged-out CLI is not retried. Turning auto refine off fails the auto jobs that wait. The prompt (`refine.v2`) may ask questions; `Answer` queues a follow-up with them in its context, which asks nothing more. The Item's `has_suggestion` is kept like `has_conflict`. No toast: the row's `✦` says it.


```
trigger ──► job queue ──► context builder ──► provider ──► validate ──► Suggestion(s) ──► watch stream ──► TUI
```

1. **Job queue** (daemon, persistent): `{ kind, item_ids, trigger: auto | user | scheduled, created_at }`. User-triggered jobs jump ahead of background ones. Duplicate jobs for the same (kind, item) collapse. Jobs wait while the provider is unreachable, so capture works offline and refinement catches up later.
2. **Debounce and batch**: auto-`refine` waits a short window (default 30s) after capture, so a quick edit isn't wasted, and batches all captures in that window into **one** call.
3. **Context builder** assembles, in cache-friendly order (6.4):
   - the stable system prompt for the kind and the output schema;
   - **constraints** from tracker metadata: allowed priorities, issue types, labels and components in use, required fields with allowed values;
   - **your preferences**: style notes from config, plus recent accepted/rejected examples (6.8);
   - **candidates**: for refine/relate, the top ~20 existing Items from local SQLite FTS5 search on the capture text (titles, keys, short descriptions only), so duplicate detection never sends your whole database;
   - the target Item(s) themselves.
4. **Provider call** with structured output (JSON schema per kind; on `api`, via `output_config.format`).
5. **Validate**: parse against the schema. Drop any patch whose field or value is invalid for the target: unknown priority, disallowed component, a Core field on a tracker without that capability. Set each patch's `expected_old` to the Item's value **as sent in the context**, so anything you changed meanwhile makes that patch stale (3.11).
6. **Emit** Suggestions. They reach the TUI through the normal change stream.
7. **Record usage** (input/output/cached tokens, model, latency) per job, viewable with `todo usage`.

No hard spending cap. Cost stays low through: cheap default models, batching, debounce, FTS-limited context, prompt caching, and **skip-if-unchanged** (a job whose inputs hash to the same value as a previous job is not re-run).

### 6.4 Prompt structure and caching

Each request is ordered most-stable first: system prompt (fixed per kind and version) → schema → constraints (change when tracker metadata changes) → preference examples (refreshed at most daily) → candidates and target (change every call). Cache breakpoints go after the constraints and after the preferences. Caching only applies above a model-dependent minimum prefix size, so small prompts may simply not cache; that is acceptable. Prompt templates are versioned files in the repo, and the version is recorded on each Suggestion for debugging.

### 6.5 Anti-stagnation and the weekly review

**Stale rules** (defaults; all configurable). Computed by the scheduler from the derived signals in 3.10:

| Condition | Default threshold |
|---|---|
| `next`, untouched by you | 14 days |
| `in_progress`, no local or remote change | 7 days |
| `waiting`, since-date passed without follow-up | 7 days, or `follow_up_on` passed |
| `someday`, untouched | 90 days |
| `inbox`, unprocessed | 3 days |
| Linked, no remote activity | 30 days |

**Weekly review session**: a guided TUI flow at the start of the week (default Monday; the scheduler pre-generates everything in the background beforehand so it opens instantly):

1. **Inbox to zero**: each inbox Item with its `refine` Suggestion ready to apply.
2. **Stale Items**: each with a `stale_review` proposal: one of *keep (bump touch date)*, *move to someday*, *cancel*, *split*, *re-prioritize*, *follow up with X* (which offers a `comment_draft` for Jira Items).
3. **Waiting on others**: who you're waiting on and how long; nudge or clear.
4. **Coming up**: due this week, deferrals expiring.
5. **Focus**: pick this week's focus Items (sets the `focus_week` Overlay field, 3.2; focus Items appear in Today).

Every step uses the standard Suggestions checkbox interaction. The scheduler always creates a baseline `stale_review` suggestion per stale Item with `source: rules`: one alternative group of *keep* / *move to someday* / *cancel*, rationale = the rule that fired. With Claude configured, the Claude `stale_review` job supersedes it with a richer version (its own rationale plus *split*, *re-prioritize*, *follow up* options). So the review works without Claude, just with fewer options.

### 6.6 Personal standup

`todo standup` (and a TUI view) produces a short text: *done since last standup*, *in progress / planned today*, *blocked / waiting on*, built from Events since the last standup (the time of the last `todo standup` is stored; default for the first run: the previous working day). Without Claude it is a plain list; with Claude it is condensed into readable sentences. Output can be copied to the clipboard. It is never posted anywhere automatically.

**L48 / N48 (M8 without Claude, P4 with it).** The report your scrum asks for: what you worked on in the **last 48** hours and what you plan for the **next 48**, a few short lines each:

```
L48:
- Release 2.3 test support; certification run this week
- Build tooling for the staging rollout (PLAT-412); 3 of 5 subtasks done
- Started the load-model discussion with the perf team; follow-up next week
N48:
- Help Dana validate the replay tests
- Planning memo; slightly behind schedule
- Close out the database migration; waiting on Sam
```

It is the standup over a fixed window, so it shares the standup's builder. `todo l48` prints it, `:l48` shows it in a transient panel with `y` to copy, and `ItemService.GetActivityReport(window)` serves both, plus MCP (`todo_l48`). It is on `ItemService` because `ReviewService` does not exist until P4; the standup reuses it then.

- **The window** is two **working days**, not 48 clock hours, so Monday's L48 covers Thursday and Friday (from the start of Thursday in the daemon's zone) and its N48 runs through Wednesday: `[l48] working_days = ["mon", …, "fri"]` and `window_days = 2` (1 to 31, 8.2). Holidays are not modelled. `--since` overrides the start, counting back from today (`todo_core::parse_past_date`): `thu` is the last Thursday, `oct29` the last October 29, `-3d`, `yesterday`, or an ISO date; one after today is refused.
- **L48 lines** are the Items with a user Event in the window (3.10): completed, moved to `in_progress`, edited, or given a subtask that was completed. One line per top-level Item, its subtasks folded under it (`MR-3 prep: 3 of 5 subtasks done`); a completed recurring instance is one line, not one per day. Sync, system and scheduler Events do not count, so an auto-archive is not work. An Item whose only changes in the window are to labels, priority, the override, energy or `focus_week` is left out: triage is not work.
- **N48 lines** are the open Items that are `in_progress`, due within the next window, waiting with a follow-up in it, or in this week's focus (`focus_week`), ordered like Today: the planned work, not the whole backlog.
- **Each line** is the Item's title, then `; waiting on <person>` when it waits. Linked Items get their Jira key in parentheses. Without Claude that is the whole text, and you add the colour ("we're slightly behind schedule") after copying. Control and bidi formatting characters are dropped, since the text goes to terminals and clipboards as it is.
- **As built (M8)**: `GetActivityReport(reference_time, since)` returns both halves as lines (`item_id`, `text`) and as the text to paste, with `since`, `until` and `today`. An L48 Item counts when a user or an applied suggestion wrote a `set` event on it in the window, outside undo and redo ops and undone or discarded entries, on a field other than the triage ones; captures (and so a generated next instance) are not work. The subtask note counts the line's direct subtasks completed in the window and done now (`2 of 5 subtasks done`). N48 lists at most 15. FakeDaemon answers from a fixture (`setActivityReport`): the rules are tested on the daemon. `todo l48 --copy` tries `pbcopy`, `wl-copy`, then `xclip` (2 s each); `:l48`'s `y` falls back to OSC 52, which most terminals turn into a clipboard write.
- **With Claude (P4)**: an `l48` task kind (6.2, Sonnet) rewrites the same lines into the style of your past reports. Each report you copy after editing is kept as an example (6.8), so it picks up your phrasing. It runs only on request, never posts anywhere, and the text is shown for you to edit before it is copied.
- **Automation** (both stages): `todo l48 --copy` for a shell alias, and with the daemon running a reminder is just a recurring Item (`todo add "send L48/N48 @mon,thu"`). Sending to Teams or email is out of scope: you paste it.

### 6.7 Ask

The **Ask bar** (`?` in the TUI, `todo ask "…"` on the CLI) takes one question ("what am I blocked on?", "what's due before Friday?", "anything about the auth migration?") and returns one answer, rendered in a transient panel with selectable Item references. It is not a persistent chat. Claude gets **read-only tools** (search Items, get Item, list recent Events). If the answer implies changes ("you should cancel these three"), they are emitted as Suggestions of the matching kind (e.g. `prioritize`, `stale_review`), never applied.

### 6.8 Learning from your choices

Every apply or reject records, per patch: kind, field, proposed value, accepted or rejected, and your edited value if you changed it before applying. The context builder includes a small sample of recent decisions for the same kind as examples. Config also has a free-text **style notes** field ("titles imperative, under 60 chars; never set priority above high"), included in every prompt. No model fine-tuning; all learning is in-context.

### 6.9 Natural-language capture

Two layers, both on the same capture path (`todo add`, TUI quick-add, MCP):

1. **Local parser (no Claude, instant, deterministic)**: explicit inline tokens you typed are applied directly, as edits not suggestions (syntax in 2.3): priority, due date, labels, waiting-on, status.
2. **Claude `refine`**: infers fields from the *prose* ("ping Dana fri about login test" → due Friday, waiting on Dana). Because these are inferences, they arrive as Suggestions.

### 6.10 Data sent to Claude

What is sent: Item Core and Overlay fields of the Items in context, minus `private_notes` (excluded by default; config can include them). A global switch (omit `assistant.provider` to disable) and a per-instance toggle (`assistant_enabled`, 8.2) exist even though v1 assumes sending is fine, so a future corporate policy needs no redesign.

**As built (P3 M12)**: as above, with private notes left out unless `include_private_notes = true`; no remote extras are sent; the candidates are only titles and keys. `assistant_enabled` per instance is not read yet.

## 7. Storage, Offline & Export

### 7.1 Storage engine

- **SQLite** in WAL mode, one database file, owned exclusively by the daemon. No client ever opens it.
- Rust access via `rusqlite` with a **dedicated writer thread** (the single writer from 4.5) and a small read connection pool, bridged to tokio. FTS5 is required (search, 6.3 candidates).
- Locations:

| What | macOS | Linux |
|---|---|---|
| Config | `$XDG_CONFIG_HOME/todo-tui/config.toml`, default `~/.config/todo-tui/config.toml` | same |
| Data: database, backups, spool | `~/Library/Application Support/todo-tui/` | `$XDG_DATA_HOME/todo-tui/` (default `~/.local/share/todo-tui/`) |
| Logs | `~/Library/Logs/todo-tui/` | `$XDG_STATE_HOME/todo-tui/` (default `~/.local/state/todo-tui/`) |
| Runtime: socket, lock | `$TMPDIR/todo-tui/` (per-user on macOS) | `$XDG_RUNTIME_DIR/todo-tui/`, fallback `/tmp/todo-tui-$UID/` (mode `0700`) |

- The runtime directory is chosen to keep the socket path well under the ~104-byte Unix socket limit. If the resolved socket path would exceed 100 bytes, the daemon falls back to `/tmp/todo-tui-$UID/`.
- `TODO_TUI_HOME=<dir>` overrides everything with a fixed layout: `<dir>/config.toml`, `<dir>/data/`, `<dir>/logs/`, and the runtime dir `<dir>/run/` (same 100-byte fallback rule). Used for tests and multiple profiles.

### 7.2 Logical schema

Conceptual tables. Exact columns belong to the implementation phase, but each maps to a concept in Section 3 or 5:

`items` (incl. soft-delete / tombstone columns, 3.7) · `remote_links` · `remote_snapshots` · `remote_extras` · `relations` · `people` (+ `person_identities`) · `comments` · `events` · `ops` (op_id, actor, undo/redo state) · `suggestions` · `suggestion_patches` · `suggestion_decisions` (6.8) · `outbox` · `sync_instances` (cursors, state, account id, time zone) · `scope_membership` · `tracker_metadata` (cached discovery, 5.8) · `views` + `view_seeds` (2.4, 4.8) · `review_sessions` (2.7) · `assistant_jobs` · `assistant_usage` · `request_ids` (idempotency, 24h) · `spool_imports` (imported spool ids) · `kv` (e.g. last standup time) · `changes` (watch replay, 4.4) · `meta` (schema version, current revision) · `items_fts` (FTS5 over title, description, key, labels).

- **Sync** (P2 M9): `0006_sync` adds `sync_cursors (instance_id, scope, cursor_at)`, one row per scope and one (`\0outside`) for the tracked Items outside every scope, only ever moved forward. The remote snapshot, scope membership and extras are columns of `items`, written since `0001`.
- **Pushes** (P2 M10): `0008_outbox` adds `outbox` (5.6: one waiting row per Item and field, `base_json` / `new_json` / `sent_json` in the events' value codec, state, attempts, `next_attempt_at`, `last_error`), `suggestions` (the sync kinds, with `rationale` and Jira's `error`) and `suggestion_patches` (`field`, `expected_old_json`, `new_json`, state), 3.11. An apply records what it applied and cleared in the op's `report` (JSON, the column undo's skips use since `0002`), so a replay and an undo know it. (`0007` is the phone app's `created_via = mobile`.)
- **Descriptions** (P2 M11): `0009_markdown_descriptions` marks every linked Item as not pulled (deleted ones too, for an undelete), so the next pass reads it again by id and replaces the wiki text stored until then with Markdown (ADR-0009), as an ordinary sync change. Until that read a description edit of the Item is refused (`LINKED_READ_ONLY`): its base would be the wiki text, and the read would take it for a conflict. No new column: Jira's text is `to_wiki` of the Markdown, so no raw snapshot is kept (5.4 step 5).
- **Links** (P2 M13): `0011_link_conflict` rebuilds `suggestions` so `link_conflict` joins its kinds. The ops `promote` and `attach` need no migration (`ops.kind` has no CHECK).
- **Recurrence** has no table of its own (3.8, ADR-0003): it is the `items` columns `recurrence_series_id`, `recurrence_occurrence_date` and `recurrence_rule` (JSON, from `0004`), with partial indexes for the series guard and the scheduler's scans.
- **Migrations** are embedded in the binary, forward-only, and run at daemon start inside a transaction, after an automatic pre-migration backup. A daemon refuses to open a database whose schema version is newer than it understands. Real databases exist since M1, so from `0002` on every schema change is a **new** migration, and the statements of a migration that databases have applied are never edited (this replaces "edit `0001` until the first release").
- **`changes` retention**: last 30 days or 50k rows, whichever is larger. Clients older than that get `RESYNC_REQUIRED` (4.4).
- **`events` retention**: kept indefinitely (personal scale is small). A compaction policy can be added later without changing semantics.

### 7.3 Offline

The system is **offline-first**: all reads and writes are local, and only two subsystems use the network.

| Works offline | Degrades offline |
|---|---|
| Capture (all paths), all views, search, editing, undo, export, backups, local stale rules, review flow without proposals | Jira pull/push (outbox queues, 5.11); Claude jobs (queue waits, 6.3); `o` (open in browser) |

The status bar makes offline state obvious. Nothing prompts or blocks because of it.

### 7.4 Export and import (machine-readable)

- `todo export [--out PATH] [--no-history]` (also the `SystemService.Export` server stream, and `:export [path]` in the TUI) writes **JSON Lines**:
  - line 1: the header, `{"format": "todo-tui-export", "formatVersion": 1, "schemaVersion": N, "exportedAt": "…", "daemonVersion": "…", "revision": R, "history": true}`;
  - each following line: `{"type": "<record type>", "data": { … }}`, one per record, in dependency order. As built in M6, and M14's `person` first: `person` (with its identities) → `item` (every Item, deleted ones too, each with its recurrence, each parent and merge target before the Items naming it; there is no `series` record, 3.8) → `relation` (with its `created_at`) → `view` → `view_seed` (so a deleted default stays deleted) → `sync_cursor` (P2 M9: per instance and scope, and `\u0000outside`) → `op` (in log order, kind, actor and undo state in the store's words) → `event` (in op order). A linked Item's remote snapshot, extras and scope membership are fields of its `item` record. An import into a home where sync has already pulled (its config has `[[instances]]`) replaces what sync pulled: only Items and ops a person made make it not empty. Later phases add their records in this order: people before items; remote snapshots and extras, scope membership, comments after relations; sync instances (cursors) and the outbox (non-`done`) after views; suggestions (+ patches), suggestion decisions, review sessions and kv after events.
- **Record shapes are protobuf messages in their canonical proto3 JSON mapping**, in the package `todo.export.v1` (`proto/todo/export/v1/export.proto`): an Item is a `todo.v1.Item` with only its stored fields (what is computed when it is read, the status, effective priority, overdue flag, subtask counts, parent title and relations, is left unset); records no RPC exposes (ops, events, seeds, later snapshots and cursors) get messages of their own there. The `.proto` files are the export schema, with no second schema to maintain, and follow the same additive-evolution rules (4.3): a field a later minor adds is skipped on import.
- **Excluded** (caches, derived or ephemeral): `tracker_metadata`, `changes`, `items_fts`, `assistant_jobs`, `assistant_usage`, `request_ids`, `spool_imports`, `done` outbox ops; the config (it lives in the TOML). `--no-history` omits `events` and `ops`. **Never included**: credentials or API keys.
- Snapshots, cursors and pending outbox ops (P2) are included so a restore resumes sync without a full re-import and without losing conflict detection.
- **As built (P2 M10)**: two records follow `sync_cursor`, before `op`: `outbox_op` (each row not `done`: Item, instance, field, kind, base, new, an in-flight row's sent value, state, attempts, next try, last error) and `suggestion` (with its patches, in order). A row's `op_id` is kept when its op came too (`--no-history` drops it). An imported row in flight waits, as after a restart: the worker reads the issue first and settles it if Jira has it. An import into a home sync filled first works as in M9. An export taken before M11 holds a linked Item's description as wiki text; after its import, the next pull of the Item replaces it with Markdown.
- `todo import PATH|-` (`SystemService.Import`, a client stream) restores an export into an **empty** database: no Item and no op (the default views are seeded into every database, and give way to the export's). It is all or nothing, and an error names the line (`line 3: …`); the header must be `format_version` 1 from a schema no newer than the daemon's. The round trip is full fidelity: export → import → export yields identical record lines. The revision moves past both databases', one ahead at least, with the change log emptied and one change there, so every connected client resyncs (4.4). Merging into a non-empty database is out of scope for v1 (Section 9). `remote_extras` numbers travel as `google.protobuf.Value` doubles: integers beyond 2^53 lose precision (none are written before P2).

### 7.5 Backups

Automatic backups exist **only together with automatic cleanup**:

```toml
[backup]
enabled = true        # default: true
interval = "daily"    # default: "daily", the only one
retain_days = 14      # default: 14; must be ≥ 1
```

With no `[backup]` section the defaults apply (daily, 14 days).

- Implemented with SQLite `VACUUM INTO` (a consistent snapshot, the WAL included, no daemon pause) to `backups/todo-YYYYMMDD-HHMM.db` (`-2`, `-3` in one minute), written to a temporary file and linked into place whole, mode 0600: no backup ever replaces another, and a failed one leaves nothing behind. Runs are one at a time.
- **When** (M6): a supervised task (4.5) backs up when the daemon starts and a day after the newest automatic backup, while `[backup]` enables it, and looks again on a config change.
- **Cleanup**: each run deletes the backups older than `retain_days`, by the date in their names: automatic, pre-migration (`todo-premigrate-vN-…`) and pre-restore (`todo-prerestore-…`) ones, never another file. If `retain_days` is invalid (< 1, not a number), automatic backups are disabled and a warning is shown (the daemon still starts, per 8.2's warnings-not-errors rule). The daemon never accumulates backups without bound.
- **Before a migration** (7.2): the database is copied to `backups/todo-premigrate-v{N}-YYYYMMDD-HHMMSS.db` first; if that fails, the migration does not run.
- `todo backup now` (`SystemService.Backup`) backs up at once, also while automatic backups are off, and cleans up only while they are on. `todo backup list` lists the backups, with no daemon.
- `todo restore PATH [--yes]` checks the file (a todo database, intact, of a schema this build reads: an older one is migrated, with its own pre-migration backup), asks on a terminal, and stops the daemon, which refuses while other TUIs are open. Holding the daemon's lock, it backs the current database up as `todo-prerestore-…`, copies PATH beside it (its WAL included, mode 0600), moves its revision past both and empties its change log so every client resyncs (4.4), renames it into place, and starts the daemon again. A step that fails leaves the current database as it was. A restore is undone by restoring its pre-restore copy.

## 8. Extensibility & Open-Source Readiness

### 8.1 Extension points

| To add… | You touch | Not touched |
|---|---|---|
| A new client (web, Raycast, Shortcuts, mobile) | A gRPC client of `todo.v1` | Daemon |
| A new tracker (GitHub, Azure DevOps) | A new `todo-<tracker>` crate implementing the adapter trait (5.2) + its config section | Engine, store, clients (capabilities adapt the UI) |
| A new Claude feature | A task kind: prompt template, output schema, trigger, default model (6.2) | Pipeline, Suggestions UI |
| A new Claude backend | A `ClaudeProvider` impl (6.1) | Tasks |
| A new view | `:view new` / `ViewService` (stored in the database) | Code |
| Different keys | Keymap config | Code |
| A new credential store | A `CredentialStore` impl (5.10) | Adapters |
| A new field | Core: proto + core + adapter mapping. Overlay: proto + core only | Sync engine logic (ownership comes from the layer) |

**Adding a tracker, checklist**: implement the trait; declare capabilities; map statuses to the three categories and priorities to the local scale; implement rich-text conversion (or plain text); record HTTP fixtures; pass the shared adapter conformance test suite that runs against every adapter (pull/push/create/transition/reconcile scenarios, built on the fake adapter's scenarios).

### 8.2 Configuration

TOML at the path in 7.1. Top-level `config_version`. Unknown keys produce warnings, not errors. `todo config check` validates. **Secrets never appear in config**, only credential references (5.10). Illustrative shape:

```toml
config_version = 1

[ui]
review_day = "monday"
archive_done_after_days = 7
# views are stored in the database (2.4), not here

[keymap]
# "K" = "move_up"         # overrides only: a key sequence and the action it runs
# "g d" = "mark_done"     # tokens separated by spaces; ctrl+x, enter, esc, tab, …
# "x" = ""                # an empty action unbinds the key

[backup]
enabled = true
interval = "daily"
retain_days = 14

[l48]                       # M8 (6.6)
window_days = 2
working_days = ["mon", "tue", "wed", "thu", "fri"]

[meetings]                  # M8 (2.9)
provider = "teams"          # "teams" | "none"

[[instances]]
id = "work-jira"
kind = "jira-dc"            # Data Center (ADR-0006); "jira" (Cloud) later
base_url = "https://jira.example.com"
# email = "me@example.com"  # Cloud only
credential = "keychain:todo-tui/work-jira"   # or env:NAME, file:PATH (0600)
# poll_seconds = 60         # while a TUI is connected; 600 otherwise
promote_default = { project = "PLAT", issue_type = "Task" }
subtask_issue_type = "Sub-task"
# push = true                # false: read-only (ADR-0007)
# local_fields = ["due_date"]  # kept local: never pushed, never overwritten by a pull
# done_resolution = "Done"   # what x closes with; cancel_resolution = "Won't Do" for X
# transitions = { todo = "Open", in_progress = "In Progress" }   # by target status; else the first Jira offers
# priority_map = { highest = "Blocker", high = "Critical" }   # overrides only
# cancelled_resolutions = ["Won't Do", "Duplicate"]            # overrides default (5.8)
scopes = [{ name = "mine", query = "assignee = currentUser() AND resolution = Unresolved" }]
assistant_enabled = true

[assistant]
provider = "claude_code"    # "claude_code" (ADR-0010) | omit to disable; "api" later
# claude_bin = "claude"     # the Claude Code CLI; on PATH by default
# model = "claude-haiku-5-5"  # else the CLI's own default
# timeout_seconds = 120
auto_refine = "auto"        # "auto" | "on_request" (the default, ADR-0012)
# auto_refine_after_seconds = 30   # the wait after a capture, 1 to 600
style_notes = ""
include_private_notes = false
[assistant.models]
refine = "claude-haiku-5-5"
stale_review = "claude-sonnet-5-5"
ask = "claude-opus-5-5"

[stale]
next_days = 14
in_progress_days = 7
```

**As built in M6** (ADR-0005): the daemon reads the file and serves it as a `ConfigSnapshot` (`SystemService.GetConfig`), with the defaults filled in and one warning per problem, naming its key (`ui.archive_done_after_days: must be a whole number ≥ 1; using 7`): the value falls back to its default, and nothing stops the daemon. Sections a later phase reads (`[[instances]]`, `[assistant]`, `[stale]`) warn that they are not used yet. The daemon reads it at start, on `todo config reload` (`ReloadConfig`) and on SIGHUP; a reload of a file that is not TOML is refused and the running config stays (at start such a file is read as empty, with a warning). `todo config check` reads it in-process, prints each warning and fails if there is one; `todo config path` prints where it is. M6 reads `[ui] archive_done_after_days` (3.7) and `review_day` (kept for P4), `[backup]` (7.5) and `[keymap]`. In `[keymap]`, a key sequence names the action it runs, an action id of 2.5's table (`move_up`, `set_priority_1`, `mark_done`, …); the action keeps its own keys, and the sequence is taken off what held it. The daemon checks the ids and key names (a copy of the TUI's vocabulary, kept equal by a test); `ctrl+h`, `ctrl+i`, `ctrl+j` and `ctrl+m` are refused, since the terminal sends them as backspace, tab and enter. The TUI applies the overrides (2.5).

**As built in P2 M9** (ADR-0006): `[[instances]]` is read, at most one instance (another warns "only one instance syncs for now"), with `id`, `kind = "jira-dc"`, `base_url`, `credential`, `scopes` (default: `mine`, `assignee = currentUser() AND resolution = Unresolved`; names unique), `poll_seconds` and `cancelled_resolutions`. An instance with an error is skipped, with a warning naming the key; `email`, `promote_default`, `subtask_issue_type`, `priority_map` and `assistant_enabled` warn "not used until pushes and promote arrive". `ConfigSnapshot.instances` serves the instance without its credential. A reload starts a pass (with reconciliation) on the new config once the current pass ends.

**As built in P2 M10** (ADR-0007): an instance also reads `push` (default `true`; `false` is the read-only kill switch), `done_resolution` and `cancel_resolution` (defaults `Done`, `Won't Do`), `transitions` (by target status, `todo` / `in_progress`, the Jira status to move to), `priority_map` (overrides, by local level), and `local_fields` (only `["due_date"]`; any other name warns and is dropped, and a value that is not a list skips the instance). `email` and `assistant_enabled` warn "not used yet"; `promote_default = { project, issue_type }` and `subtask_issue_type` (default `Sub-task`) are read since M13 (5.7), and `InstanceConfig` serves `promote_project` and `promote_issue_type`. `InstanceConfig` serves `push` and `local_fields`. The daemon applies `push` and `local_fields` at start, before any call, and a reload applies them at once, a pass under way included (5.6).

### 8.3 Open-source readiness

- **Name** `todo-tui`. **License**: MIT OR Apache-2.0 (dual).
- **No work data in the repo**: Jira URLs, project keys, people and fixtures must be synthetic. Recorded HTTP fixtures are scrubbed before commit (a CI check rejects fixtures that contain non-placeholder domains or emails).
- **No telemetry.** Claude usage stats (6.3) are local only.
- **CI**: `buf lint` + `buf breaking`; `cargo fmt --check`, `clippy -D warnings`, `cargo test`; `pnpm typecheck`, `lint`, `test`; adapter conformance suite; export round-trip test.
- **Docs**: this design doc plus `docs/adr/` (one short Architecture Decision Record per significant change to it), `CONTRIBUTING.md`, and an "adding a tracker" guide derived from 8.1.

### 8.4 Distribution

- **Platforms**: macOS (primary) and Linux. Windows is not supported in v1.
- **Homebrew** (tap first) is the primary install. It installs the `todo` binary plus the bundled TUI and MCP JavaScript (each a single esbuild bundle), with Node as a runtime dependency.
- `cargo install` is for contributors (Rust part only); the TUI then runs from the repo with `pnpm`.
- **MCP registration** is one command: `claude mcp add todo -- todo mcp`. `todo mcp` execs the bundled TypeScript MCP server (still a separate thin process, 4.6).
- Removing the Node runtime dependency (single-executable packaging) is a later option, tracked in Section 9.

## 9. Open Questions & Phased Roadmap

### 9.1 Roadmap

Each phase ends usable. Later phases must not require reworking earlier contracts, and the contract rules in 4.3 apply from P0.

| Phase | Scope | Exit criteria |
|---|---|---|
| **P0 — Spike** | Repo skeleton (4.7 layout), Buf setup, a minimal `todo.v1` (`GetServerInfo`, `CaptureItem`, `ListItems`, `Subscribe`) using the **real** `Item` message shape from 3.2/4.8 (it can't be renumbered later), tonic daemon on a Unix socket with SQLite + revisions + `changes`, Connect-ES client in Node, Ink list that updates live | TS client calls tonic over UDS incl. a server stream; auto-spawn + lock works. Fallback decision (4.3) made |
| **P1 — Local core** | Full domain model (Section 3, minus remote parts, Suggestions and comment drafts, which move to P2 where they can be pushed), store + migrations, capture parser + `ParseCapture`, `todo add` + spool, TUI layout/views/keymap/detail/undo/bulk, recurrence, archive/delete/undelete, export/import, backups, `todo status`, MCP server (incl. `--read-only`). **Services**: `SystemService`, `ItemService` (incl. `BatchMutate`, `SetRecurrence` and `ParseRecurrence`), `ViewService`, `WatchService` complete for local data; recurrence has no service of its own (3.8). People (`PeopleService`, `~` fuzzy matching) move to P2, since P1 cannot create a Person (3.5) | Daily-drivable as a local-only todo app |
| **P2 — Jira sync** | Adapter trait + fake adapter + conformance suite, Jira adapter, discovery, pull loop + tracked set, reconciliation, outbox, promote/attach, conflicts, comment drafts and their push, **Suggestion model + pane** (for `sync_conflict` / `link_conflict` / `push_failed`), credentials, sync status, People and `~` fuzzy matching (3.5), Teams meeting attendees from People (2.9, after M8). **Services**: `SyncService`, `SuggestionService`, `PeopleService` | Your assigned Jira issues stay in sync both ways on a work instance; offline edits recover correctly |
| **P3 — Claude core** | Providers (`api`, `claude_code`), job queue, context builder, `refine` (incl. merge), `relate`, `prioritize`, `fill_required`, learning from decisions, NL inference, usage tracking. **Services**: `AssistantService` (request jobs, usage) | Captures arrive refined; duplicates are caught |
| **P4 — Review & Claude workflows** | Stale rules + `stale_review` (rules and Claude), weekly review mode, standup, Ask bar, `split`, `comment_draft`, the Claude `l48` report (6.6) and `meeting_agenda` (2.9) on top of M8, derived `is_blocked` (4.8). **Services**: `ReviewService` | Monday review is the routine |
| **P5 — Open source** | Packaging (Homebrew), docs, fixture scrubbing, a **second adapter** (GitHub Issues) to prove the adapter abstraction | Public release |

**P1 progress.** P1 is built in milestones:

| Milestone | Scope | Status |
|---|---|---|
| M1 | Write path, capture, `todo add` and the spool | done |
| M2 | Undo/redo, relations, parent rules | done |
| M3 | Filters, sort and paging, seeded views, counts, `todo status`, `ParseDate` | done |
| M4 | The TUI daily driver: views as tabs, the list and detail pane, one-key triage, quick-add with a live preview, prompts, undo, marks and bulk, `/` and `:search`, `$EDITOR` | done: P1's exit criterion, "daily-drivable", is met |
| M5 | Recurrence and the scheduler (incl. the `auto_done` archive, 3.7): `@` in capture and as a key, `SetRecurrence`, the next instance generated on completion (3.8), the supervisor (4.5) | done |
| M6 | Config (incl. keymap overrides), export/import, backups, view CRUD (`:view`) | done: P1 is complete, but for what moved to P2 (People, 3.5) |
| M7 | The MCP server | done, ahead of M6: it needed nothing from M6, and Claude Code could then manage todos |
| M8 | Personal workflow, after M6: the `energy` field (`%`, `e`, the glyph, a filter and sort target, 3.2, 4.8); `h` / `l` for the previous / next view (2.5); the L48 / N48 report without Claude (`todo l48`, `:l48`, 6.6); `M` / `:meet` for a prefilled Teams meeting form (2.9) | done |

M4 left these for later: keymap overrides and `:view` to M6 (config and view CRUD); the relation and reparent UI to P3, where `relate` and `split` first create relations (nothing in P1 does); the detail pane's field editor, and with it editing the local priority override and private notes, to P2, where they matter (every field P1 edits has a key); `✦`, sync state and the outbox count to P2; the Ask bar to P4. The contract did not change in M4 (`api_minor` is still 5).

After M4, subtask context on flat rows (2.2): `subtasks_total`, `subtasks_done` and `parent_title` on the Item, kept fresh by the fan-out (4.8); `api_minor` 6. Two hierarchy views build on it later:
- **Navigable detail (P2, with the field editor)**: the detail's Parent line and each subtask become selectable rows among the fields; `enter` on one jumps to that Item, in the current view when it is there, else through the zoom tab. This gives `enter` work on a wide terminal, where it now only focuses the pane.
- **Zoom tab (P3, with the reparent UI)**: `>` on an Item opens a transient tab after the views, as `Search:` does, holding that Item and its subtree indented by depth, every status shown (done and cancelled dimmed), the tree setting the order (siblings by `created_at`). `<` goes up to the parent's subtree; `esc`, with nothing else to clear, back to the view it was opened from; a new `>` replaces it. Its count is the subtree's. A subtree is small, so it is read whole: no paging, and no rows shown for context that the view does not hold. Marks, `V` and the triage keys work as on any tab.

M7 built the MCP server (4.6) as `mcp/`: `todo mcp [--read-only]` execs the `mcp.js` bundle, found as the TUI's is (`$TODO_MCP_ENTRY`, then `share/todo-tui/mcp.js`, then `mcp/dist/mcp.js`). Its tools are `todo_list`, `todo_get`, `todo_status` and `todo_views` (the read-only set), and `todo_capture`, `todo_update`, `todo_set_status`, `todo_set_repeat`, `todo_archive` / `todo_unarchive`, `todo_delete` / `todo_undelete` and `todo_undo` / `todo_redo`. They take a full or a short (8-character) id, take dates in the capture grammar through `ParseDate`, and return a compact JSON projection of the Item that already carries the remote link, `has_conflict`, `has_push_failure` and `pending_fields`, for P2. Pending suggestions wait for P2. `claude/skills/todo/` is a Claude Code skill over the tools. The contract did not change (`api_minor` is still 8).

M8 comes from the `#todo-tui` items in the todo list (2026-11-02). It runs after M6 because two of its pieces lean on M6: energy is most useful in a `:view`, and `h` / `l` change default keys, which M6's overrides let you undo (`"h" = ""`). Until M8, `"h" = "view_prev"` and `"l" = "view_next"` in `[keymap]` give the keys as soon as M6 ships. Neither key is bound today, and neither is a prefix, so the keymap's prefix test passes. What M8 leaves for later: Teams attendees need People (P2; until then only a `waiting.on` that is an email address); the Claude `l48` and `meeting_agenda` task kinds need the assistant (P4). The contract grows additively: `Item.energy`, `ITEM_FIELD_ENERGY`, `GetActivityReport` and `BuildMeetingLink`, one `api_minor` bump per contract phase, after M6's 13. The `energy` column is a new migration (`0005` or later, 7.2), and M6's config loader learns `[l48]` and `[meetings]`, which it warns about as unknown until then. `e` becomes a prefix in normal mode (`e` in the Suggestions pane, 2.6, is another mode).

M5 left these for later: copying subtasks to the next instance (it copies the parent, never the children, 3.8); the health RPC for background tasks (4.5), so a restarted task shows only in `daemon.log`; the `archive_done_after_days` config key to M6, with config (until then 7 days, hard-coded, 3.7); staleness and nudges in the scheduler to P4. The contract grew additively in M5: `api_minor` 7 with the stubs, 8 since they work (4.2), with `Change` field 14 reserved and `TOPIC_SERIES` unused (4.4, ADR-0003).

M6 built config, view editing, backups and export/import, in seven phases (`api_minor` 9–13, 4.2):
- **Config** (8.2, ADR-0005): the daemon reads `config.toml` and serves a `ConfigSnapshot`; a `config` Change carries the current one (4.4). `todo config path|check|reload`, SIGHUP. The scheduler's wait comes from `[ui] archive_done_after_days` (3.7). The TUI applies `[keymap]` (2.5), and `:config` shows the warnings.
- **Views** (2.4, 4.8, ADR-0004): query text, `ParseQuery` and `View.query`; `CreateView`, `UpdateView`, `DeleteView` and `MoveView`, never undo entries; `:view new|edit|rename|delete|move`.
- **Backups** (7.2, 7.5): the pre-migration backup, a daily task with its cleanup, `todo backup now|list`, `todo restore`.
- **Export and import** (7.4): `todo.export.v1`, `todo export` / `todo import`, `:export`.

M6 left these for later: MCP tools that edit views (`todo_views` lists them; a view is found by name before its seed key, since a default can be renamed); a query-text parser in FakeDaemon, which answers `ParseQuery` only for the text it is given; export and import in FakeDaemon; the keymap's warnings listed in the help overlay (`:config` shows the first). `todo-proto` depends on `todo-store` for the export rows (4.5).

M8 built the personal-workflow pieces, in five phases (`api_minor` 14–16, 4.2):
- **`h` / `l`** step to the previous / next view beside `[` / `]` (2.5); `"h" = ""` in `[keymap]` takes either off.
- **Energy** (3.2, 4.8; `api_minor` 14): `Item.energy` (48), `ITEM_FIELD_ENERGY`, `FieldValue.energy`; migration `0005_energy` (a `NOT NULL DEFAULT 'none'` column, 7.2). The `%low` / `%med` / `%high` capture token, `e l|m|h|0` (mark-aware), the row glyph and the detail's Energy row; query text takes `energy:low`, `energy>=medium`. An Item written before 14 (an older export) reads as none. MCP shows and sets it.
- **L48 / N48** (6.6; `api_minor` 15): `GetActivityReport`, `[l48]`, `todo l48 [--since] [--copy]`, `:l48` in a panel of its own keymap mode (`report`: `j`/`k`, `y`, `esc`), and the read-only MCP tool `todo_l48`.
- **Meetings** (2.9; `api_minor` 16): `BuildMeetingLink`, `[meetings]`, `M` and `:meet`, and the read-only MCP tool `todo_meeting_link`.

M8 left these for later: Teams attendees from People (P2; until then only a `waiting.on` that is an email address); the Claude `l48` and `meeting_agenda` task kinds (P4); the standup (P4), which is to reuse the report's builder; an energy field in the detail pane's editor (P2, with the editor).

**P2 progress.** P2 is built in milestones; the first is read-only (ADR-0006):

| Milestone | Scope | Status |
|---|---|---|
| M9 | Read-only sync from Jira Data Center: `[[instances]]`, credentials, `todo sync check`; the store's sync write path and the `LINKED_READ_ONLY` guard; the adapter; the pull loop, reconciliation and `SyncService`; the clients (`⇅`, `o`, `gs`, `:sync`, `todo sync status|now`, MCP) | done (`api_minor` 17–19) |
| M10 | Pushes (ADR-0007): the outbox and its worker, transitions, conflicts and refusals as Suggestions, the Suggestions pane, `is_mine` (5.9), the outbox in sync status and every client (5.6, 3.11) | done (`api_minor` 21–23) |
| M11 | The description: wiki markup ↔ Markdown (ADR-0009, nothing dropped), pulled as Markdown and pushed as wiki (5.6); the phone asks before changing someone else's issue (5.9) | done (`api_minor` 24–25) |
| M13 | Promote and attach (5.7, 3.3): `SyncService.Promote` while you wait, with the lost-answer search; `SyncService.Attach` to any issue you can read; `link_conflict` Suggestions; `P` / `L`, `:promote` / `:link`, `todo promote` / `todo link`, MCP `todo_promote` / `todo_link` | done (`api_minor` 27) |
| M14 | People and `~` (3.5, ADR-0011): People from sync with migration `0012`, the `PeopleService` with Jira's directory, `~` linking on one match, `w` completing from People and the directory, names in every client, meeting attendees from People | done (`api_minor` 28) |
| then | Comments (3.9), issue links (3.6) | planned |

M9 built it in five phases: config and credentials (`api_minor` 17: `ConfigSnapshot.instances`); the store's `apply_pull` and `reconcile` with migration `0006` and the read-only guard; the Data Center adapter; the pull loop and `SyncService` (`api_minor` 18: `GetSyncStatus`, `SyncNow`, `Notice.sync_status`, `OP_KIND_SYNC`); the clients (`api_minor` 19: `SyncNowResponse.request`, `SyncStatus.served_request`).

M9 left these for later: everything that writes to Jira (the outbox, transitions, comments, promote, attach); `is_mine` warnings (5.9); a second instance; a daily discovery cache (it runs each pass); `priority_map`; Linux Secret Service; import progress (`Notice.import_progress`, reserved); a Cloud adapter.

M10 built pushes in four phases (`api_minor` 21–23, after the phone app's 20):
- **The adapter's write half** (ADR-0007): `update_fields` (one `PUT` of summary, priority by name, labels, duedate) and `transition` by target category, with the resolution the screen asks for; `push`, `done_resolution`, `cancel_resolution`, `transitions`, `priority_map`.
- **The outbox** (5.6; migration `0008`, `api_minor` 21): the narrowed guard (3.2), rows queued in the op's own transaction, the conflict rule before every pull, `sync_conflict` Suggestions on `TOPIC_SUGGESTION`, the outbox and Suggestions in the export.
- **The worker** (`api_minor` 22): read, rule, send, read back; retries and refusals; in-flight rows; `NOT_MINE` and `confirm_not_mine` (5.9).
- **Suggestions in every client** (`api_minor` 23): `SuggestionService`, `ListOutbox`, the pane on `S` (2.6; the plan had `w`, which is waiting-on), the status bar's counts, `todo sync outbox`, MCP's `todo_suggestions` and `confirm_not_mine`, the skill's Jira reference.
- After them, `local_fields = ["due_date"]` (3.2), for BRME, whose screens refuse a due date.

M11 built Jira descriptions in four phases (`api_minor` 24–25, ADR-0009): the converter (`todo_jira::wiki`); pulls convert, with migration `0009` reading every linked Item again (24); the description pushes, read back as `to_markdown(to_wiki(md))` (25); the clients: `E` pushes, the detail dims the raw lines, the MCP tools and the skill keep raw spans, and the phone asks (an alert) before changing someone else's issue: every field it edits, the status, the repeat rule and the done swipe.

M11 left these for later: other Jira constructs Markdown could hold (`_italic_` as `*italic*`, strikethrough, quotes) are kept as text; ADF for Jira Cloud.

M10 left these for later: the description and its safety rules (next); `choose_transition` alternatives and missing-field prompts for a refused transition (3.4); value overrides (`e`), `R` and a per-Item filter in the pane (2.6); a `target_refinement` record (3.4; not needed while pulls leave the refinement alone); concurrent pushes per instance; comments, issue links, promote and attach; a second instance.

M14 built People in four phases: core and the adapter (the matcher, users' names and addresses, `search_users`, `get_user`); the store, `PeopleService` and the contract (`api_minor` 28: `Person`, `Change.person`, the export's `person` record before items, `CaptureDraft.waiting_person` and `waiting_matches`); the clients (`LivePeople`, `personName`, `w`, quick-add, the pane, MCP, the phone, a conformance suite both daemons run); the review. It left these for later: merging People (a second instance), editing a display name, `assignee:me` in query text, linking old free text in bulk, more than 1000 People in a client (`LivePeople` reads the first 1000 by name), and the Person's own times in the export.

**P3 progress.** Seth asked for the Claude work before P2's promote and attach (2026-11-12): P3 starts while P2's last milestones wait.

| Milestone | Scope | Status |
|---|---|---|
| M12 | `refine` on request through the Claude Code CLI (ADR-0010): `AssistantService` (`Refine`, `GetJob`, `ListJobs`), the job runner, `refine` Suggestions (source `claude`, ticked in the pane), `space r` / `:refine`, `todo refine`, `todo assistant usage` | done (`api_minor` 26) |
| M15 | Auto refine on capture and Claude's questions (ADR-0012): `auto_refine`, durable polled jobs with retries and skip-if-unchanged, `has_suggestion` and the row's `✦`, `Suggestion.questions`, `Answer`, `a` in the pane, `todo refine` asking at the terminal | done (`api_minor` 29) |
| next | The `api` provider (6.1), batching and prompt caching (6.3, 6.4) | planned |

M15 built it in four phases: the store and the contract (`api_minor` 29: migration `0013`, `Item.has_suggestion`, `Suggestion.questions`, `Answer`, the job's trigger, attempts and next attempt); the daemon (the config, the polled runner, retries, skip-if-unchanged, `refine.v2` and its questions); the clients (the `✦`, the pane's `a`, `todo refine` and `todo assistant usage`, MCP's `claude_suggests` and `claude_asks`, FakeDaemon, smoke 7c); the review (a Suggestion of questions alone can be rejected; one replaced or answered is let go as a reject is, so undo and redo never bring it back; a person's refine makes a running auto job theirs; a job left running by a stopped daemon counts as a failed try; a job whose row fails to record is failed, not taken again). It left these for later: batching several Items into one call, the `api` provider and prompt caching breakpoints, an MCP refine or answer tool, a sign in the status bar while an auto refine runs, and a second round of questions. Its follow-up (2026-11-17, `api_minor` 30), after a capture "Meet with Kaily, Jon and Theo …" kept the people in the title and invited no one: waiting on several people (`Waiting.others`, every `~` adding one, `w` comma-separated, `⧗Kaily +2` on the row), and `refine.v3` listing everyone an Item waits on or meets with, each name resolved by the daemon to a known Person, else to exactly one user of Jira's directory (added as a Person), else a question ("Which Jon: Jon Smith or Jon Ray?"), else text. Left for later: the phone picking several people, and a cache of directory answers across jobs.

M12 built it in three phases: the provider and `[assistant]`; the service, runner and migration `0010` (`api_minor` 26); the clients. It left these for later: the `api` provider, auto refine on capture with debounce and batching, skip-if-unchanged, `merge_into` patches (a duplicate is named in the rationale), `relate`, `prioritize` and the other kinds, learning from decisions (6.8), `assistant_enabled` per instance, an MCP refine tool (Claude Code edits directly).

### 9.2 Open questions

| # | Question | Default until decided | Decide by |
|---|---|---|---|
| 1 | Can Connect-ES dial a Unix socket and interoperate with tonic (incl. streams)? | Fallback: `@grpc/grpc-js` + `ts-proto` | P0 |
| 2 | How to safely reconcile an ambiguous Jira create (issue property vs. heuristic search)? | Heuristic: recent issues by me with an identical summary in the last 10 min | P2 |
| 3 | Markdown ↔ ADF: existing library or in-house converter; which ADF nodes are supported losslessly? | **Answered** for Data Center (ADR-0009): its wiki markup, in-house, line by line; what does not convert is kept raw, so nothing is lossy. ADF waits for a Cloud adapter | — |
| 4 | Is the `claude_code` provider compatible with Anthropic's terms for a distributed open-source tool? | Ship it as user-opt-in, documented as invoking the user's own CLI | Before P5 |
| 5 | Should newly imported issues land in `next` or `inbox`? | `next` (avoid inbox flood on first sync) | After a month of P2 use |
| 6 | Allow editing sprint and custom fields? | Read-only | Post-P4 |
| 7 | Network transport for remote clients (phone, web): TLS + token? | Not supported | When a remote client is planned |
| 8 | Import-merge into a non-empty database | Restore-to-empty only | Post-P5 |
| 9 | Stale thresholds (6.5) | As specified | After a month of P4 use |
| 10 | Drop the Node runtime dependency (single-executable TUI) | Node required | P5 |
| 11 | Jira Server / Data Center (PAT auth, API v2, wiki markup) | **Answered** (ADR-0006): Data Center first, read-only in M9; Cloud is a second adapter, on demand | — |
| 12 | Multi-device sync beyond Jira | Out of scope; export/import only | — |
