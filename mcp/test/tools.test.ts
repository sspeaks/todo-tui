import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { InMemoryTransport } from "@modelcontextprotocol/sdk/inMemory.js";
import { McpServer } from "@modelcontextprotocol/sdk/server/mcp.js";
import {
  ArchiveReason,
  FakeDaemon,
  ItemField,
  LinkState,
  Priority,
  Status,
  SuggestionKind,
  SuggestionSource,
  SyncState,
  createClients,
  timestampFromDate,
} from "@todo-tui/client/core";
import { describe, expect, it } from "vitest";
import { registerTools } from "../src/tools.js";

// Monday 2026-11-02, noon UTC.
const NOW = new Date("2026-11-02T12:00:00Z");

async function harness(opts: { readOnly?: boolean; items?: ConstructorParameters<typeof FakeDaemon>[0] } = {}) {
  const daemon = new FakeDaemon(opts.items ?? [], { now: () => NOW, timeZone: "UTC" });
  const server = new McpServer({ name: "todo", version: "test" });
  registerTools(server, createClients(daemon.transport), { readOnly: opts.readOnly ?? false });
  const [a, b] = InMemoryTransport.createLinkedPair();
  const client = new Client({ name: "test", version: "test" });
  await Promise.all([server.connect(a), client.connect(b)]);
  /** Calls `name`; resolves to the parsed JSON, or rejects with the tool error text. */
  const call = async (name: string, args: Record<string, unknown> = {}): Promise<any> => {
    const res = await client.callTool({ name, arguments: args });
    const text = (res.content as { text: string }[])[0]!.text;
    if (res.isError) throw new Error(text);
    return JSON.parse(text);
  };
  return { daemon, client, call };
}

describe("todo mcp tools", () => {
  it("captures with tokens and lists in a view", async () => {
    const { call } = await harness();
    const { item, warnings } = await call("todo_capture", { text: "Send Priya the deck +2 ^tom #work >next" });
    expect(warnings).toBeUndefined();
    expect(item).toMatchObject({ title: "Send Priya the deck", status: "next", priority: 2, due: "2026-11-03", labels: ["work"] });
    expect(item.short_id).toBe(item.id.slice(-8));

    await call("todo_capture", { text: "Buy milk" });
    const next = await call("todo_list", { view: "next" });
    expect(next.items.map((i: { title: string }) => i.title)).toEqual(["Send Priya the deck"]);
    const all = await call("todo_list", { text: "milk" });
    expect(all.items.map((i: { title: string }) => i.title)).toEqual(["Buy milk"]);
    const tagged = await call("todo_list", { labels: ["#work"] });
    expect(tagged.items).toHaveLength(1);
  });

  it("finds a view by name before a renamed default's seed", async () => {
    const { daemon, call } = await harness();
    const views = createClients(daemon.transport).views;
    const today = (await views.listViews({})).views.find((v) => v.seed === "today")!;
    await views.updateView({ requestId: "01J00000000000000000000001", view: { id: today.id, name: "Focus" }, updateMask: { paths: ["name"] } });
    await views.createView({ requestId: "01J00000000000000000000002", name: "Today", filter: {}, sort: [], showCount: true });
    await call("todo_capture", { text: "open one >next" });
    const listed = await call("todo_list", { view: "Today" });
    expect(listed.items.map((i: { title: string }) => i.title)).toEqual(["open one"]);
    // The seed still finds the renamed default.
    await call("todo_list", { view: "today" });
  });

  it("reports parse warnings and an unknown view", async () => {
    const { call } = await harness();
    const { item, warnings } = await call("todo_capture", { text: "Call home @home" });
    expect(item.title).toBe("Call home @home");
    expect(warnings).toEqual([expect.stringContaining("@home")]);
    await expect(call("todo_list", { view: "nope" })).rejects.toThrow(/no view named nope; the views are Inbox/);
  });

  it("resolves short ids, and refuses unknown ones", async () => {
    const { call } = await harness();
    const { item } = await call("todo_capture", { text: "Dentist" });
    const got = await call("todo_get", { id: item.short_id.toLowerCase() });
    expect(got.id).toBe(item.id);
    await expect(call("todo_get", { id: "ZZZZZZZZ" })).rejects.toThrow("no item has the id ZZZZZZZZ");
    await expect(call("todo_get", { id: "not-an-id" })).rejects.toThrow("not-an-id is not an item id");
  });

  it("updates fields, parsing dates and clearing with an empty string", async () => {
    const { call } = await harness();
    const { item } = await call("todo_capture", { text: "Review RFC ^fri" });
    const updated = await call("todo_update", {
      id: item.short_id,
      title: "Review the RFC",
      priority: 1,
      labels: ["#work", "rfc"],
      defer_until: "+2d",
      private_notes: "ask about caching",
    });
    expect(updated).toMatchObject({ title: "Review the RFC", priority: 1, labels: ["work", "rfc"], due: "2026-11-06", defer_until: "2026-11-04" });
    const overridden = await call("todo_update", { id: item.id, local_priority: 4 });
    expect(overridden).toMatchObject({ priority: 4, own_priority: 1 });
    expect((await call("todo_update", { id: item.id, local_priority: 0 })).own_priority).toBeUndefined();
    const cleared = await call("todo_update", { id: item.id, due: "", priority: 0 });
    expect(cleared.due).toBeUndefined();
    expect(cleared.priority).toBeUndefined();
    expect((await call("todo_update", { id: item.id, energy: "low" })).energy).toBe("low");
    expect((await call("todo_update", { id: item.id, energy: "" })).energy).toBeUndefined();
    expect((await call("todo_capture", { text: "Stretch %high" })).item.energy).toBe("high");
    await expect(call("todo_update", { id: item.id, due: "someday-ish" })).rejects.toThrow(/someday-ish/);
    await expect(call("todo_update", { id: item.id })).rejects.toThrow("give at least one field to change");
  });

  it("sets and clears waiting", async () => {
    const { call } = await harness();
    const { item } = await call("todo_capture", { text: "Budget sign-off" });
    const waiting = await call("todo_update", { id: item.id, waiting_on: "Dana", follow_up: "fri" });
    expect(waiting.waiting).toMatchObject({ on: "Dana", since: "2026-11-02", follow_up_on: "2026-11-06" });
    const listed = await call("todo_list", { view: "waiting" });
    expect(listed.items).toHaveLength(1);
    const done = await call("todo_update", { id: item.id, waiting_on: null });
    expect(done.waiting).toBeUndefined();
  });

  it("waits on several people at once, and a meeting link invites them (M15 follow-up)", async () => {
    const { call, daemon } = await harness();
    const dana = daemon.putPerson({ displayName: "Dana Example", username: "dana", emails: ["dana@example.com"] });
    const { item } = await call("todo_capture", { text: "Meet about the budget ~dana ~lee@example.com" });
    expect(item.waiting.on.person_id).toBe(dana.id);
    expect(item.waiting.others).toEqual(["lee@example.com"]);
    const set = await call("todo_update", { id: item.id, waiting_on: ["Sam", `person:${dana.id}`], follow_up: "fri" });
    expect(set.waiting).toMatchObject({ on: "Sam", follow_up_on: "2026-11-06" });
    expect(set.waiting.others).toEqual([{ name: "Dana Example", email: "dana@example.com", person_id: dana.id }]);
    const link = await call("todo_meeting_link", { ids: [item.id] });
    expect(link.attendees).toEqual(["dana@example.com"]);
  });

  it("names People: ~ links the one person it names, todo_people finds them, and waiting_on takes person:<id>", async () => {
    const { call, daemon } = await harness();
    const dana = daemon.putPerson({ displayName: "Dana Example", username: "dana", emails: ["dana@example.com"] });
    daemon.putPerson({ displayName: "Alex One", username: "aone" });
    daemon.putPerson({ displayName: "Alex Two", username: "atwo" });
    const { item } = await call("todo_capture", { text: "Budget sign-off ~dana" });
    expect(item.waiting.on).toEqual({ name: "Dana Example", email: "dana@example.com", person_id: dana.id });
    const two = await call("todo_capture", { text: "Ask ~alex" });
    expect(two.item.waiting.on).toBe("alex");
    expect(two.waiting_matches).toBe(2);
    const found = await call("todo_people", { query: "dan" });
    expect(found.people).toEqual([{ name: "Dana Example", email: "dana@example.com", username: "dana", person_id: dana.id }]);
    const set = await call("todo_update", { id: two.item.id, waiting_on: `person:${dana.id}` });
    expect(set.waiting.on.person_id).toBe(dana.id);
    await expect(call("todo_people", { query: "jordan", jira: true })).rejects.toThrow(/JIRA_UNAVAILABLE/);
    daemon.putDirectoryUser({ accountId: "JIRAUSER3", displayName: "Jordan Lee", username: "jlee", email: "jordan.lee@example.com" });
    const jira = await call("todo_people", { query: "jor", jira: true });
    expect(jira).toEqual({ people: [], jira: [{ name: "Jordan Lee", email: "jordan.lee@example.com", username: "jlee" }] });
  });

  it("completes a repeating item and returns the next instance; undo takes both back", async () => {
    const { call } = await harness();
    const { item } = await call("todo_capture", { text: "Check the build dashboard @mon" });
    expect(item).toMatchObject({ repeat: "@mon", due: "2026-11-02" });
    const { item: done, next } = await call("todo_set_status", { id: item.id, status: "done" });
    expect(done.status).toBe("done");
    // An inbox instance's next one goes to next (design 3.8).
    expect(next).toMatchObject({ title: "Check the build dashboard", repeat: "@mon", due: "2026-11-09", status: "next" });
    const undone = await call("todo_undo");
    expect(undone.undid).toBeTruthy();
    const open = await call("todo_list", { text: "dashboard" });
    expect(open.items.map((i: { id: string }) => i.id)).toEqual([item.id]);
  });

  it("sets a repeat rule from the due date, and clears it", async () => {
    const { call } = await harness();
    const { item } = await call("todo_capture", { text: "Pay rent ^2026-11-15" });
    expect((await call("todo_set_repeat", { id: item.id, rule: "monthly" })).repeat).toBe("@15th");
    expect((await call("todo_set_repeat", { id: item.id, rule: "@2w" })).repeat).toBe("@2w");
    expect((await call("todo_set_repeat", { id: item.id, rule: "" })).repeat).toBeUndefined();
    await expect(call("todo_set_repeat", { id: item.id, rule: "fortnightly" })).rejects.toThrow(/fortnightly/);
  });

  it("archives, deletes and brings items back", async () => {
    const { call } = await harness();
    const { item } = await call("todo_capture", { text: "Old idea" });
    expect((await call("todo_archive", { id: item.id })).archived).toBe(true);
    expect((await call("todo_list")).items).toHaveLength(0);
    expect((await call("todo_unarchive", { id: item.id })).archived).toBeUndefined();
    expect((await call("todo_delete", { id: item.id })).deleted).toBe(true);
    expect((await call("todo_undelete", { id: item.id })).deleted).toBeUndefined();
  });

  it("counts", async () => {
    const { call } = await harness();
    await call("todo_capture", { text: "Overdue thing ^2026-10-30" });
    await call("todo_capture", { text: "Inbox thing" });
    const status = await call("todo_status");
    expect(status).toMatchObject({ today: "2026-11-02", inbox: 2, due: 1, overdue: 1 });
    expect(status.views.Inbox).toBe(2);
    expect(status).not.toHaveProperty("sync");
  });

  it("todo_status carries each instance's sync state", async () => {
    const { call, daemon } = await harness();
    daemon.setSyncStatus({ instanceId: "work-jira", state: SyncState.OK, items: 4, lastSuccessfulPullAt: timestampFromDate(NOW) });
    daemon.setSyncStatus({ instanceId: "other", state: SyncState.AUTH_ERROR, lastError: "the token was refused (401)" });
    const { sync } = await call("todo_status");
    expect(sync).toEqual([
      { instance: "work-jira", state: "ok", items: 4, last_pull: "2026-11-02T12:00:00.000Z" },
      { instance: "other", state: "auth_error", items: 0, error: "the token was refused (401)" },
    ]);
  });

  it("refuses a Jira field edit on a linked item, in words a model can act on", async () => {
    const link = { trackerKind: "jira", instanceId: "work-jira", remoteId: "1", key: "PLAT-1", url: "https://jira.example.com/browse/PLAT-1" };
    const { call } = await harness({
      items: [
        { id: "01JBQ00000000000000000JRA2", title: "Linked", status: Status.NEXT, remoteLink: link },
        {
          id: "01JBQ00000000000000000JRA3",
          title: "Gone",
          remoteLink: { ...link, remoteId: "9", key: "PLAT-9", linkState: LinkState.BROKEN },
          archived: { reason: ArchiveReason.REMOTE_UNAVAILABLE },
        },
      ],
    });
    // Pushes off (no push key): every Jira field is Jira's.
    await expect(call("todo_update", { id: "0000JRA2", title: "Renamed" })).rejects.toThrow(/^title: this item is a Jira issue and that field is Jira's: change it in Jira/);
    await expect(call("todo_set_status", { id: "0000JRA2", status: "done" })).rejects.toThrow(/only while sync pushes \(push = true\)/);
    const broken = await call("todo_list", { text: "PLAT-9", include_done: true });
    expect(broken.items[0]).toMatchObject({ archived: "remote_unavailable", jira: { key: "PLAT-9", unavailable: true } });
    await call("todo_update", { id: "0000JRA2", private_notes: "mine" });
    expect((await call("todo_get", { id: "0000JRA2" })).private_notes).toBe("mine");
  });

  it("shows the Jira link and sync state when an item has one", async () => {
    const { call } = await harness({
      items: [
        {
          id: "01JBQ0000000000000000JIRA1",
          title: "Fix login timeout",
          status: Status.NEXT,
          priority: Priority.HIGH,
          remoteLink: {
            trackerKind: "jira",
            instanceId: "work-jira",
            remoteId: "10042",
            key: "PLAT-530",
            url: "https://jira.example.com/browse/PLAT-530",
            linkState: LinkState.OK,
          },
          remoteStatusName: "In Review",
          hasConflict: true,
          pendingFields: [ItemField.TITLE],
        },
      ],
    });
    const listed = await call("todo_list", { text: "PLAT-530" });
    expect(listed.items[0]).toMatchObject({
      short_id: "000JIRA1",
      jira: { key: "PLAT-530", url: "https://jira.example.com/browse/PLAT-530", instance: "work-jira", tracker: "jira", remote_status: "In Review" },
      has_conflict: true,
      pending_fields: ["title"],
    });
  });

  it("todo_l48 returns the daemon's report, ready to paste", async () => {
    const { daemon, call } = await harness();
    daemon.setActivityReport({
      last: [{ itemId: "01JB8X4Z5Q6R7S8T9V0W1X2Y3Z", text: "Ship the release" }],
      text: "L48:\n- Ship the release\nN48:\n- (nothing)\n",
      since: { year: 2026, month: 10, day: 29 },
    });
    const r = await call("todo_l48");
    expect(r).toMatchObject({ since: "2026-10-29", last: [{ id: "V0W1X2Y3Z".slice(-8), text: "Ship the release" }], next: [] });
    expect(r.text).toBe("L48:\n- Ship the release\nN48:\n- (nothing)\n");
  });

  it("todo_meeting_link builds the Teams link from short ids", async () => {
    const { call } = await harness();
    const { item } = await call("todo_capture", { text: "Plan the offsite ~dana@example.com" });
    const r = await call("todo_meeting_link", { ids: [item.short_id] });
    expect(r).toEqual({
      url: "https://teams.microsoft.com/l/meeting/new?subject=Plan%20the%20offsite&attendees=dana%40example.com",
      subject: "Plan the offsite",
      attendees: ["dana@example.com"],
    });
  });

  it("registers only the read tools when read-only", async () => {
    const { client } = await harness({ readOnly: true });
    const { tools } = await client.listTools();
    expect(tools.map((t) => t.name).sort()).toEqual([
      "todo_get",
      "todo_l48",
      "todo_list",
      "todo_meeting_link",
      "todo_people",
      "todo_status",
      "todo_suggestions",
      "todo_views",
    ]);
    expect(tools.every((t) => t.annotations?.readOnlyHint)).toBe(true);
  });
});

describe("todo mcp tools with pushes (ADR-0007)", () => {
  const link = { trackerKind: "jira", instanceId: "work-jira", remoteId: "1", key: "PLAT-1", url: "https://jira.example.com/browse/PLAT-1" };

  it("todo_promote creates the issue and links the todo; todo_link links one to a key", async () => {
    const { call, daemon } = await harness({
      items: [
        { id: "01JBQ00000000000000000PR01", title: "Ship the report", status: Status.NEXT },
        { id: "01JBQ00000000000000000PR02", title: "look at login", status: Status.NEXT },
      ],
    });
    daemon.setConfig({ instances: [{ id: "work-jira", kind: "jira-dc", push: true, promoteProject: "PLAT", promoteIssueType: "Task" }] });
    const made = await call("todo_promote", { id: "0000PR01" });
    expect(made.jira?.key).toMatch(/^PLAT-\d+$/);
    daemon.setIssue("PLAT-7", "Fix the login test");
    const linked = await call("todo_link", { id: "0000PR02", key: "PLAT-7" });
    expect([linked.title, linked.jira?.key, linked.replaced]).toEqual(["Fix the login test", "PLAT-7", expect.stringContaining("todo_suggestions")]);
    await expect(call("todo_link", { id: "0000PR02", key: "PLAT-7" })).rejects.toThrow(/already linked/);
  });

  it("pushes the title, the description and a close, and asks for someone else's issue", async () => {
    const { call, daemon } = await harness({
      items: [
        { id: "01JBQ00000000000000000JRA2", title: "Linked", status: Status.NEXT, remoteLink: link, isMine: true },
        { id: "01JBQ00000000000000000JRA4", title: "Theirs", status: Status.NEXT, remoteLink: { ...link, remoteId: "4", key: "PLAT-4" } },
      ],
    });
    daemon.setConfig({ instances: [{ id: "work-jira", kind: "jira-dc", push: true }] });
    expect((await call("todo_update", { id: "0000JRA2", title: "Renamed" })).title).toBe("Renamed");
    expect((await call("todo_set_status", { id: "0000JRA2", status: "done" })).item.status).toBe("done");
    // The description pushes too (ADR-0009); with pushes off it is refused by name.
    expect((await call("todo_update", { id: "0000JRA2", description: "## d" })).id).toBeDefined();
    expect((await call("todo_get", { id: "0000JRA2" })).description).toBe("## d");
    daemon.setConfig({ instances: [{ id: "work-jira", kind: "jira-dc", push: false }] });
    await expect(call("todo_update", { id: "0000JRA2", description: "e" })).rejects.toThrow(/^description: this item is a Jira issue and that field is Jira's/);
    daemon.setConfig({ instances: [{ id: "work-jira", kind: "jira-dc", push: true }] });
    await expect(call("todo_update", { id: "0000JRA4", title: "x" })).rejects.toThrow(/assigned to someone else.*confirm_not_mine: true/);
    expect((await call("todo_update", { id: "0000JRA4", title: "x", confirm_not_mine: true })).title).toBe("x");
    expect((await call("todo_set_status", { id: "0000JRA4", status: "cancelled", confirm_not_mine: true })).item.status).toBe("cancelled");
  });

  it("todo_suggestions lists what sync left to review, and todo_status counts the outbox", async () => {
    const { call, daemon } = await harness({ items: [{ id: "01JBQ00000000000000000JRA2", title: "theirs", remoteLink: link, isMine: true }] });
    daemon.putSuggestion({
      itemId: "01JBQ00000000000000000JRA2",
      kind: SuggestionKind.PUSH_FAILED,
      source: SuggestionSource.SYNC,
      rationale: "Jira refused the due date on PLAT-1",
      error: "You cannot set a due date",
      patches: [{ field: ItemField.DUE_DATE, expectedOld: { kind: { case: "cleared", value: {} } }, new: { kind: { case: "dateValue", value: { year: 2026, month: 12, day: 1 } } } }],
    });
    expect(await call("todo_suggestions")).toEqual([
      {
        item: { short_id: "0000JRA2", title: "theirs", jira: "PLAT-1" },
        kind: "push_failed",
        why: "Jira refused the due date on PLAT-1",
        jira_said: "You cannot set a due date",
        changes: [{ field: "due_date", jira: null, yours: "2026-12-01" }],
      },
    ]);
    daemon.setSyncStatus({ instanceId: "work-jira", state: SyncState.OK, items: 1, pendingOps: 2, failedOps: 1 });
    const { sync } = await call("todo_status");
    expect(sync[0]).toMatchObject({ to_push: 2, refused: 1 });
  });
});
