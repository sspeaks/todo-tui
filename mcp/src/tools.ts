// The MCP tools (design 4.6): a curated set, each one or two ItemService or
// ViewService calls through @todo-tui/client. No logic of its own beyond
// resolving ids and dates; the daemon validates everything.

import type { McpServer } from "@modelcontextprotocol/sdk/server/mcp.js";
import {
  Code,
  ConnectError,
  CreatedVia,
  ErrorInfoSchema,
  Energy,
  type FilterSchema,
  type Item,
  ItemField,
  type MessageInitShape,
  type Person,
  PatchState,
  SuggestionKind,
  MAX_MATCHES_BYTES,
  Operator,
  Priority,
  type ProtoDate,
  SyncState,
  timestampDate,
  type TodoClients,
  archiveItem,
  captureItem,
  deleteItem,
  buildMeetingLink,
  errorReason,
  getActivityReport,
  getStatusCounts,
  listViews,
  parseDate,
  parseRecurrence,
  redo,
  setRecurrence,
  setStatus,
  unarchiveItem,
  undeleteItem,
  undo,
  updateItem,
} from "@todo-tui/client/core";
import { z } from "zod";
import { ENERGY_LEVELS, PRIORITY_LEVELS, STATUS_NAMES, isoDate, project, prune, shortId, valueOf } from "./project.js";

export interface ToolOptions {
  /** Register only the tools that read (`todo mcp --read-only`). */
  readOnly?: boolean;
}

type FilterInit = MessageInitShape<typeof FilterSchema>;
type Result = { content: { type: "text"; text: string }[] };

const json = (value: unknown): Result => ({ content: [{ type: "text", text: JSON.stringify(value, null, 2) }] });

/** A tool error a model can act on; the SDK turns a throw into an isError result. */
class ToolError extends Error {}

/** The ConnectError as one line, with the ErrorInfo reason when there is one. */
function describe(err: unknown): Error {
  if (err instanceof ToolError) return err;
  if (err instanceof ConnectError) {
    const reason = errorReason(err);
    const field = err.findDetails(ErrorInfoSchema)[0]?.metadata.field;
    if (err.code === Code.Aborted) return new ToolError(`changed elsewhere since it was read; get it again and retry (${err.rawMessage})`);
    if (reason === "JIRA_UNAVAILABLE") return new ToolError(`JIRA_UNAVAILABLE: Jira is not answering (offline?): ${err.rawMessage}`);
    if (err.code === Code.Unavailable) return new ToolError(`the todo daemon is not answering: ${err.rawMessage}`);
    if (reason === "LINKED_READ_ONLY") {
      return new ToolError(
        `${field ? `${field.replace(/_/g, " ")}: ` : ""}this item is a Jira issue and that field is Jira's: change it in Jira. ` +
          "Only the title, description, priority, labels, due date and status push to Jira, and only while sync pushes (push = true) and the link is whole; " +
          "the assignee, components, fix versions, parent, points and estimates never do. Waiting, defer, notes, the local priority, energy, archive and delete stay local",
      );
    }
    if (reason === "NOT_MINE") {
      return new ToolError(
        "this Jira issue is assigned to someone else, and the change would reach their ticket in Jira. Ask Seth first; if he agrees, call again with confirm_not_mine: true",
      );
    }
    return new ToolError(`${Code[err.code]}${reason ? ` ${reason}` : ""}: ${err.rawMessage}`);
  }
  return err instanceof Error ? err : new Error(String(err));
}

/** confirm_not_mine, as the edit tools take it (design 5.9). */
const CONFIRM_NOT_MINE = z
  .boolean()
  .optional()
  .describe("The issue is assigned to someone else and Seth agreed to change it in Jira; without it such an edit is refused");

const ID = z
  .string()
  .min(1)
  .describe("The item's id: the full 26-character id, or the 8-character short id that `todo add` and every tool print");

const DATE = z
  .string()
  .describe('A date as capture takes it: "today", "tom", "fri", "+3d", "+2w", "eow", "eom", "nov2" or "2026-11-02". Empty string clears it.');

const STATUS = z.enum(Object.keys(STATUS_NAMES) as [string, ...string[]]);

const textOf = (text: string): FilterInit["anyOf"] =>
  [ItemField.TITLE, ItemField.LABELS, ItemField.REMOTE_LINK_KEY, ItemField.DESCRIPTION].map((target) => ({
    kind: { case: "predicate", value: { target, op: Operator.MATCHES, operands: [{ kind: { case: "text", value: text } }] } },
  }));

export function registerTools(server: McpServer, clients: TodoClients, opts: ToolOptions = {}): void {
  const { items, views, sync, suggestions, people } = clients;

  /**
   * Everyone the daemon knows, by id, read afresh for each call that shows
   * Items (a person's name may have changed); an older daemon has none.
   */
  async function known(): Promise<ReadonlyMap<string, Person>> {
    try {
      const res = await people.listPeople({ limit: 1000 });
      return new Map(res.people.map((p) => [p.id, p]));
    } catch {
      return new Map();
    }
  }

  /** Runs `fn`, rewording daemon errors for a model. */
  async function run(fn: () => Promise<unknown>): Promise<Result> {
    try {
      return json(await fn());
    } catch (err) {
      throw describe(err);
    }
  }

  /** The Item a full or short id names; a short id must name exactly one. */
  async function resolve(id: string): Promise<Item> {
    const wanted = id.trim().toUpperCase();
    if (wanted.length === 26) {
      const res = await items.getItem({ id: wanted });
      if (!res.item) throw new ToolError(`no item ${id}`);
      return res.item;
    }
    if (!/^[0-9A-HJKMNP-TV-Z]{4,25}$/.test(wanted)) throw new ToolError(`${id} is not an item id`);
    const found: Item[] = [];
    let pageToken = "";
    do {
      const page = await items.listItems({
        filter: { includeArchived: true, includeDone: true, includeDeferred: true },
        pageSize: 1000,
        pageToken,
      });
      found.push(...page.items.filter((i) => i.id.endsWith(wanted)));
      pageToken = page.nextPageToken;
    } while (pageToken !== "");
    if (found.length === 0) throw new ToolError(`no item has the id ${id}`);
    if (found.length > 1) {
      throw new ToolError(`${id} names ${found.length} items (${found.map((i) => `${shortId(i.id)} "${i.title}"`).join(", ")}); use the full id`);
    }
    return found[0]!;
  }

  /** A capture-grammar date, or undefined for "" (clear). */
  async function date(text: string): Promise<ProtoDate | undefined> {
    if (text.trim() === "") return undefined;
    const res = await parseDate(items, text);
    if (!res.date) throw new ToolError(`${text}: ${res.warning || "not a date"}`);
    return res.date;
  }

  /**
   * The id of the view named `name` (case-insensitive), else of the default
   * seeded as it ("today"), else with that id: a name wins, since views can
   * be renamed and a user's view can take a default's old name.
   */
  async function viewId(name: string): Promise<string> {
    const { views: all } = await listViews(views);
    const key = name.trim().toLowerCase();
    const view = all.find((v) => v.name.toLowerCase() === key) ?? all.find((v) => v.seed === key) ?? all.find((v) => v.id === name);
    if (!view) throw new ToolError(`no view named ${name}; the views are ${all.map((v) => v.name).join(", ")}`);
    return view.id;
  }

  // Reads.

  server.registerTool(
    "todo_list",
    {
      title: "List todos",
      description:
        "List items, optionally within a saved view (Inbox, Today, Next, Waiting, Someday, Archive) and narrowed by text or labels. " +
        "Without a view it lists every open item. Done, cancelled, archived and deferred items are left out unless include_done is set " +
        "(a view's own filter may include them). Text matches the title, labels, description and Jira key.",
      inputSchema: {
        view: z.string().optional().describe('A view name, e.g. "today" or "waiting"'),
        text: z.string().max(MAX_MATCHES_BYTES).optional().describe("Words to match"),
        labels: z.array(z.string()).optional().describe("Only items with any of these labels (exact, without #)"),
        include_done: z.boolean().optional().describe("Also done, cancelled, archived and deferred items"),
        limit: z.number().int().min(1).max(500).optional().describe("At most this many (default 100)"),
      },
      annotations: { readOnlyHint: true },
    },
    ({ view, text, labels, include_done, limit }) =>
      run(async () => {
        const filter: FilterInit = {
          ...(text?.trim() && { anyOf: textOf(text.trim()) }),
          ...(labels?.length && {
            allOf: [
              {
                kind: {
                  case: "predicate",
                  value: {
                    target: ItemField.LABELS,
                    op: Operator.CONTAINS_ANY,
                    operands: labels.map((l) => ({ kind: { case: "value", value: { kind: { case: "stringValue", value: l.replace(/^#/, "") } } } })),
                  },
                },
              },
            ],
          }),
          ...(include_done && { includeDone: true, includeArchived: true, includeDeferred: true }),
        };
        const res = await items.listItems({
          filter,
          pageSize: limit ?? 100,
          ...(view !== undefined && { viewId: await viewId(view) }),
        });
        const names = await known();
        return { items: res.items.map((i) => project(i, { people: names })), more: res.nextPageToken !== "" };
      }),
  );

  server.registerTool(
    "todo_get",
    {
      title: "Get a todo",
      description: "One item in full, including its description and private notes.",
      inputSchema: { id: ID },
      annotations: { readOnlyHint: true },
    },
    ({ id }) => run(async () => project(await resolve(id), { detail: true, people: await known() })),
  );

  server.registerTool(
    "todo_status",
    {
      title: "Todo counts",
      description:
        "The inbox, due and overdue counts, the count of each view that shows one, today's date as the daemon sees it, and each Jira instance's sync state (ok, syncing, offline, auth_error, degraded) with its last pull, " +
        "how many changes wait to reach Jira (to_push) and how many Jira refused (refused; todo_suggestions lists them).",
      annotations: { readOnlyHint: true },
    },
    () =>
      run(async () => {
        const [counts, { views: all }, synced] = await Promise.all([
          getStatusCounts(items, { includeViews: true }),
          listViews(views),
          sync.getSyncStatus({}),
        ]);
        const names = new Map(all.map((v) => [v.id, v.name]));
        return {
          today: isoDate(counts.today),
          inbox: counts.counts?.inbox ?? 0,
          due: counts.counts?.due ?? 0,
          overdue: counts.counts?.overdue ?? 0,
          views: Object.fromEntries(counts.views.map((v) => [names.get(v.viewId) ?? v.viewId, v.count])),
          ...(synced.instances.length && {
            sync: synced.instances.map((s) => ({
              instance: s.instanceId,
              state: SyncState[s.state]?.toLowerCase() ?? "unknown",
              items: s.items,
              ...(s.pendingOps && { to_push: s.pendingOps }),
              ...(s.failedOps && { refused: s.failedOps }),
              ...(s.lastSuccessfulPullAt && { last_pull: timestampDate(s.lastSuccessfulPullAt).toISOString() }),
              ...(s.lastError && s.state !== SyncState.OK && { error: s.lastError }),
            })),
          }),
        };
      }),
  );

  server.registerTool(
    "todo_views",
    {
      title: "List views",
      description: "The saved views (tabs) in order, with their names.",
      annotations: { readOnlyHint: true },
    },
    () =>
      run(async () => {
        const { views: all } = await listViews(views);
        return all.map((v) => ({ name: v.name, ...(v.seed !== undefined && { seed: v.seed }) }));
      }),
  );

  server.registerTool(
    "todo_l48",
    {
      title: "L48 / N48 report",
      description:
        "The scrum report: L48, what moved in the last two working days (completed, started, edited; not captures or triage), " +
        "and N48, what is planned for the next two (in progress, due, follow-ups, this week's focus). `text` is ready to paste; " +
        "rewrite it in the user's own style only if they ask.",
      inputSchema: {
        since: z.string().optional().describe('Count L48 from this day instead, back from today: "thu" (last Thursday), "-3d", "oct29", "2026-10-29"'),
      },
      annotations: { readOnlyHint: true },
    },
    ({ since }) =>
      run(async () => {
        const res = await getActivityReport(items, since === undefined ? {} : { since });
        return {
          since: isoDate(res.since),
          until: isoDate(res.until),
          last: res.last.map((l) => ({ id: shortId(l.itemId), text: l.text })),
          next: res.next.map((l) => ({ id: shortId(l.itemId), text: l.text })),
          text: res.text,
        };
      }),
  );

  server.registerTool(
    "todo_meeting_link",
    {
      title: "Teams meeting link",
      description:
        "A link that opens Microsoft Teams' new-meeting form prefilled from the items: the subject (the first title, '+ N more'), " +
        "their descriptions and Jira links as the content, and the email addresses they wait on. It creates nothing: " +
        "give the link to the user to open and send from Teams.",
      inputSchema: {
        ids: z.array(ID).min(1).max(1000),
        subject: z.string().optional().describe("Instead of the first item's title"),
      },
      annotations: { readOnlyHint: true },
    },
    ({ ids, subject }) =>
      run(async () => {
        const resolved: string[] = [];
        for (const id of ids) resolved.push((await resolve(id)).id);
        const res = await buildMeetingLink(items, resolved, subject === undefined ? {} : { subject });
        return { url: res.url, subject: res.subject, attendees: res.attendees };
      }),
  );

  server.registerTool(
    "todo_suggestions",
    {
      title: "Suggestions to review",
      description:
        "What waits for Seth to review: sync_conflict (Jira changed a field while his edit of it waited to push; Jira's value stands, his is offered again), " +
        "push_failed (Jira refused his change, with its error; Jira's value stands) and refine (Claude's cleaner fields for an item, which he asked for " +
        "or which his capture asked for by itself, and any questions Claude asked about it). " +
        "Applying, rejecting or answering is his, in the TUI's Suggestions pane (S); these tools never apply or answer one.",
      inputSchema: { id: ID.optional().describe("Only this item's") },
      annotations: { readOnlyHint: true },
    },
    ({ id }) =>
      run(async () => {
        const itemId = id === undefined ? undefined : (await resolve(id)).id;
        const res = await suggestions.listSuggestions(itemId === undefined ? {} : { itemId });
        const names = await known();
        const byId = new Map<string, Item>();
        for (const s of res.suggestions) {
          if (!byId.has(s.itemId)) {
            const got = await items.getItem({ id: s.itemId }).catch(() => undefined);
            if (got?.item) byId.set(s.itemId, got.item);
          }
        }
        return res.suggestions.map((s) => {
          const item = byId.get(s.itemId);
          return prune({
            item: item && { short_id: shortId(item.id), title: item.title, jira: item.remoteLink?.key },
            kind:
              s.kind === SuggestionKind.SYNC_CONFLICT
                ? "sync_conflict"
                : s.kind === SuggestionKind.PUSH_FAILED
                  ? "push_failed"
                  : s.kind === SuggestionKind.REFINE
                    ? "refine"
                    : s.kind === SuggestionKind.LINK_CONFLICT
                      ? "link_conflict"
                      : "unknown",
            why: s.rationale,
            jira_said: s.error || undefined,
            claude_asks: s.questions.length ? s.questions : undefined,
            changes: s.patches
              .filter((p) => p.state === PatchState.PENDING)
              .map((p) => ({
                field: ItemField[p.field]?.toLowerCase() ?? String(p.field),
                jira: valueOf(p.expectedOld, names),
                yours: valueOf(p.new, names),
              })),
          });
        });
      }),
  );

  server.registerTool(
    "todo_people",
    {
      title: "Find people",
      description:
        "The people sync knows from Jira (assignees, reporters, and anyone added), best match first, each with a person_id for " +
        'todo_update\'s waiting_on ("person:<person_id>"). With jira: true, also asks Jira\'s user directory for people not known yet (online only); ' +
        "those are listed but not added: waiting on one in the TUI adds them.",
      inputSchema: {
        query: z.string().optional().describe("A name, username or email; empty lists everyone"),
        jira: z.boolean().optional().describe("Also search Jira's user directory"),
      },
      annotations: { readOnlyHint: true },
    },
    ({ query, jira }) =>
      run(async () => {
        const res = await people.listPeople({ query: query ?? "", limit: 50 });
        const out: Record<string, unknown> = {
          people: res.people.map((p) => prune({ name: p.displayName, email: p.emails[0], username: p.username, person_id: p.id })),
        };
        if (jira) {
          if (!query?.trim()) throw new ToolError("give a query to search Jira's directory");
          const found = await people.searchDirectory({ query });
          out.jira = found.users.map((u) => prune({ name: u.displayName, email: u.email, username: u.username }));
        }
        return out;
      }),
  );

  if (opts.readOnly) return;

  // Writes.

  server.registerTool(
    "todo_capture",
    {
      title: "Capture a todo",
      description:
        "Create an item from capture text, exactly as `todo add` does. Fields go in inline tokens: +1..+5 priority (1 highest), " +
        "^date due, #label, ~person or ~\"two words\" waiting on, >next or >someday status (default inbox), %low / %med / %high energy, @rule repeat " +
        "(@daily, @weekdays, @mon,thu, @weekly, @monthly, @15th, @3d, @2w), \\ escapes a sigil. A token that does not parse stays in the title and comes back in warnings.",
      inputSchema: {
        text: z.string().min(1).describe('e.g. "Send Priya the Q4 deck +2 ^fri #work"'),
        parent: ID.optional().describe("Capture it as a subtask of this item"),
      },
    },
    ({ text, parent }) =>
      run(async () => {
        const parentId = parent === undefined ? undefined : (await resolve(parent)).id;
        const res = await captureItem(items, text, { createdVia: CreatedVia.MCP, ...(parentId !== undefined && { parentId }) });
        return {
          item: res.item && project(res.item, { people: await known() }),
          warnings: res.draft?.warnings.length ? res.draft.warnings : undefined,
          // Two or more people answer to the ~ text: it was kept as text.
          waiting_matches: res.draft && res.draft.waitingMatches > 1 ? res.draft.waitingMatches : undefined,
        };
      }),
  );

  server.registerTool(
    "todo_update",
    {
      title: "Update a todo",
      description:
        "Change fields of an item; only the fields given change. Empty string (or null) clears a field. " +
        "Status, repeat, archive and delete have their own tools. On a Jira-linked item the title, description, priority, labels and due date are " +
        "pushed to Jira (pending_fields shows them queued until Jira has them; ask Seth before renaming his ticket as a side effect), " +
        "except a due date the instance keeps local (local_fields), which is his alone; " +
        "the other Jira fields are Jira's, and refused. A Jira description is Markdown converted from Jira's markup: keep its `wiki:` code spans and ```wiki blocks " +
        "as they are (Jira formatting with no Markdown form; they go back unchanged). defer_until, waiting, private_notes, local_priority and energy " +
        "stay local. An issue assigned to someone else needs confirm_not_mine.",
      inputSchema: {
        id: ID,
        title: z.string().optional(),
        description: z.string().optional().describe("Markdown; on a Jira item it reaches Jira"),
        priority: z.number().int().min(0).max(5).optional().describe("1 (highest) to 5 (lowest); 0 for none"),
        local_priority: z.number().int().min(0).max(5).optional().describe("A local override of priority, never pushed to Jira; 0 clears it"),
        energy: z.enum(["low", "medium", "high", ""]).optional().describe("How much focus it takes, local only; empty clears it"),
        due: DATE.optional(),
        defer_until: DATE.optional().describe("Hide the item from views until this date"),
        labels: z.array(z.string()).optional().describe("The whole new label set (replaces the old one)"),
        waiting_on: z
          .union([z.string(), z.array(z.string()).min(1).max(20)])
          .nullable()
          .optional()
          .describe(
            'Who or what it waits on, or everyone a meeting is with. A list replaces everyone (the first is "on"); one string replaces only the first, keeping the others. Each "person:<person_id>" from todo_people for a known person, else free text; null or empty to stop waiting',
          ),
        waiting_reason: z.string().optional(),
        follow_up: DATE.optional().describe("When to chase the waiting-on"),
        private_notes: z.string().optional().describe("Markdown, local only"),
        confirm_not_mine: CONFIRM_NOT_MINE,
      },
    },
    (args) =>
      run(async () => {
        const item = await resolve(args.id);
        const patch: Record<string, unknown> = { id: item.id };
        const paths: string[] = [];
        const set = (path: string, value: unknown, key = path) => {
          paths.push(path);
          if (value !== undefined) patch[key] = value;
        };
        if (args.title !== undefined) set("title", args.title);
        if (args.description !== undefined) set("description", args.description);
        if (args.priority !== undefined) set("priority", args.priority === 0 ? Priority.NONE : PRIORITY_LEVELS[args.priority]);
        if (args.local_priority !== undefined) {
          set("local_priority_override", args.local_priority === 0 ? undefined : PRIORITY_LEVELS[args.local_priority], "localPriorityOverride");
        }
        if (args.energy !== undefined) set("energy", args.energy === "" ? Energy.NONE : ENERGY_LEVELS[args.energy]);
        if (args.due !== undefined) set("due_date", await date(args.due), "dueDate");
        if (args.defer_until !== undefined) set("defer_until", await date(args.defer_until), "deferUntil");
        if (args.labels !== undefined) set("labels", args.labels.map((l) => l.replace(/^#/, "")));
        if (args.private_notes !== undefined) set("private_notes", args.private_notes, "privateNotes");
        if (args.waiting_on === null || args.waiting_on === "") {
          set("waiting", undefined);
        } else if (args.waiting_on !== undefined || args.waiting_reason !== undefined || args.follow_up !== undefined) {
          // Start waiting with the whole message (since defaults to today);
          // on an item already waiting, change only the subfields given.
          const followUp = args.follow_up === undefined ? undefined : await date(args.follow_up);
          const sub: [string, string, unknown][] = [];
          // "person:<id>" names a Person (todo_people); anything else is free text.
          const refOf = (who: string) => {
            const id = /^person:([0-9A-Za-z]{26})$/.exec(who.trim())?.[1];
            return id ? { ref: { case: "personId", value: id.toUpperCase() } } : { ref: { case: "freeText", value: who } };
          };
          if (Array.isArray(args.waiting_on)) {
            // Everyone at once: the whole waiting, its reason and follow-up
            // kept (or given); since restarts unless the people are the same.
            const [on, ...others] = args.waiting_on.map(refOf);
            const key = (r: { ref: { case: string; value: string } }) => `${r.ref.case}:${r.ref.value.trim().toLowerCase()}`;
            const now = new Set(item.waiting ? [item.waiting.on, ...item.waiting.others].flatMap((r) => (r ? [key(r as never)] : [])) : []);
            const next = new Set(args.waiting_on.map(refOf).map(key));
            const same = now.size === next.size && [...next].every((k) => now.has(k));
            const followUp = args.follow_up === undefined ? item.waiting?.followUpOn : await date(args.follow_up);
            set("waiting", {
              on,
              others,
              reason: args.waiting_reason ?? item.waiting?.reason ?? "",
              ...(same && item.waiting?.since && { since: item.waiting.since }),
              ...(followUp && { followUpOn: followUp }),
            });
          } else if (args.waiting_on !== undefined) {
            sub.push(["waiting.on", "on", refOf(args.waiting_on)]);
          }
          // With a list, the reason and follow-up went in the whole waiting.
          if (!Array.isArray(args.waiting_on)) {
            if (args.waiting_reason !== undefined) sub.push(["waiting.reason", "reason", args.waiting_reason]);
            if (args.follow_up !== undefined) sub.push(["waiting.follow_up_on", "followUpOn", followUp]);
          }
          if (!item.waiting && args.waiting_on === undefined) throw new ToolError("the item is not waiting; give waiting_on to start");
          if (!Array.isArray(args.waiting_on)) {
            const waiting: Record<string, unknown> = {};
            for (const [, key, value] of sub) if (value !== undefined) waiting[key] = value;
            patch.waiting = waiting;
            if (item.waiting) paths.push(...sub.map(([path]) => path));
            else paths.push("waiting");
          }
        }
        if (paths.length === 0) throw new ToolError("give at least one field to change");
        const res = await updateItem(items, patch as Parameters<typeof updateItem>[1], paths, args.confirm_not_mine ? { confirmNotMine: true } : {});
        return res.item && project(res.item, { people: await known() });
      }),
  );

  server.registerTool(
    "todo_set_status",
    {
      title: "Set a todo's status",
      description:
        "Move an item to inbox, next, someday or in_progress, or close it as done or cancelled. Completing (or cancelling) " +
        "a repeating item creates its next instance, returned as `next`. On a Jira-linked item done, cancelled, in_progress and a move " +
        "back to to-do are pushed to Jira as a transition: done closes the issue with resolution Done, cancelled with Won't Do " +
        "(pending_fields shows it queued). inbox, next and someday between themselves stay local. An issue assigned to someone else needs confirm_not_mine.",
      inputSchema: { id: ID, status: STATUS, confirm_not_mine: CONFIRM_NOT_MINE },
    },
    ({ id, status, confirm_not_mine }) =>
      run(async () => {
        const item = await resolve(id);
        const res = await setStatus(items, item.id, STATUS_NAMES[status]!, confirm_not_mine ? { confirmNotMine: true } : {});
        return { item: res.item && project(res.item, { people: await known() }), next: res.generated && project(res.generated, { people: await known() }) };
      }),
  );

  server.registerTool(
    "todo_set_repeat",
    {
      title: "Set a todo's repeat rule",
      description:
        "Set, replace or clear (empty string) an open item's repeat rule: daily, weekdays, mon,thu, weekly, monthly, 15th, 3d or 2w " +
        "(an @ is optional). weekly and monthly take the weekday or day from the item's due date. Without a due date, the first scheduled date becomes it.",
      inputSchema: { id: ID, rule: z.string(), confirm_not_mine: CONFIRM_NOT_MINE },
    },
    ({ id, rule, confirm_not_mine }) =>
      run(async () => {
        const item = await resolve(id);
        const confirm = confirm_not_mine ? { confirmNotMine: true } : {};
        if (rule.trim() === "") {
          const res = await setRecurrence(items, item.id, undefined, confirm);
          return res.item && project(res.item, { people: await known() });
        }
        const parsed = await parseRecurrence(items, rule, item.dueDate ? { anchor: item.dueDate } : {});
        if (!parsed.rule) throw new ToolError(`${rule}: ${parsed.warning || "not a repeat rule"}`);
        const res = await setRecurrence(items, item.id, parsed.rule, confirm);
        return res.item && project(res.item, { people: await known() });
      }),
  );

  const simple = (
    name: string,
    title: string,
    description: string,
    call: (id: string) => Promise<{ item?: Item | undefined }>,
    destructive = false,
  ) =>
    server.registerTool(
      name,
      { title, description, inputSchema: { id: ID }, annotations: { destructiveHint: destructive } },
      ({ id }) =>
        run(async () => {
          const res = await call((await resolve(id)).id);
          return res.item && project(res.item, { people: await known() });
        }),
    );

  simple("todo_archive", "Archive a todo", "Archive an item: it leaves every view but the Archive one.", (id) => archiveItem(items, id));
  simple("todo_unarchive", "Unarchive a todo", "Bring an archived item back.", (id) => unarchiveItem(items, id));
  simple(
    "todo_delete",
    "Delete a todo",
    "Soft-delete an item and its subtasks (todo_undelete or todo_undo bring it back). Deleting the open instance of a repeating item ends the series. Never deletes anything in Jira.",
    (id) => deleteItem(items, id),
    true,
  );
  simple("todo_undelete", "Undelete a todo", "Bring a deleted item back.", (id) => undeleteItem(items, id));

  server.registerTool(
    "todo_promote",
    {
      title: "Create a Jira issue from a todo",
      description:
        "Creates a Jira issue from a local todo (its title, description, priority, labels and due date) and links the todo to it: the issue is real, " +
        "visible to Seth's team, and cannot be undone here. Ask Seth first, with the project. The project defaults to promote_default's.",
      inputSchema: {
        id: ID,
        project: z.string().optional().describe("The Jira project key, e.g. PLAT; else promote_default's"),
        issue_type: z.string().optional().describe("The issue type's name; else promote_default's"),
      },
      annotations: { destructiveHint: false, openWorldHint: true },
    },
    (args) =>
      run(async () => {
        const item = await resolve(args.id);
        const res = await sync.promote({ itemId: item.id, project: args.project ?? "", issueType: args.issue_type ?? "" });
        return { ...(res.item && project(res.item, { people: await known() })), ...(res.suggestionId && { jira_changed: "Jira changed what it was created with; it waits in todo_suggestions" }) };
      }),
  );

  server.registerTool(
    "todo_link",
    {
      title: "Link a todo to a Jira issue",
      description:
        "Links a local todo to an existing Jira issue by key (anyone's Seth can read). Jira's fields replace the todo's; what differed is offered back " +
        "as a link_conflict in todo_suggestions. Jira itself is not changed.",
      inputSchema: { id: ID, key: z.string().describe("The issue key, e.g. PLAT-12") },
      annotations: { destructiveHint: false },
    },
    (args) =>
      run(async () => {
        const item = await resolve(args.id);
        const res = await sync.attach({ itemId: item.id, key: args.key });
        return { ...(res.item && project(res.item, { people: await known() })), ...(res.suggestionId && { replaced: "Jira's values replaced some of the todo's; see todo_suggestions" }) };
      }),
  );

  server.registerTool(
    "todo_undo",
    {
      title: "Undo",
      description: "Undo the most recent change, whoever made it (this tool, the TUI or `todo add`).",
    },
    () =>
      run(async () => {
        const res = await undo(items);
        const names = await known();
        return {
          undid: res.entry?.description ?? "nothing to undo",
          items: res.items.map((i) => project(i, { people: names })),
          skipped: res.skipped.length ? res.skipped.map((s) => s.message) : undefined,
        };
      }),
  );

  server.registerTool(
    "todo_redo",
    { title: "Redo", description: "Redo the most recently undone change." },
    () =>
      run(async () => {
        const res = await redo(items);
        const names = await known();
        return {
          redid: res.entry?.description ?? "nothing to redo",
          items: res.items.map((i) => project(i, { people: names })),
          skipped: res.skipped.length ? res.skipped.map((s) => s.message) : undefined,
        };
      }),
  );
}
