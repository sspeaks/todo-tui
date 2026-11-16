import { Status } from "@todo-tui/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { fakeDaemon, item } from "../fake.test-util.js";
import { memoryFoldsFs, MAX_EXPANDED, SAVE_DELAY_MS } from "./folds.js";
import { setup, stopControllers } from "./setup.test-util.js";

afterEach(async () => {
  await stopControllers();
  vi.useRealTimers();
});

const STATE = "/state";
const FILE = `${STATE}/folds.json`;

/** Inbox: before, the ES-like parent with four subtasks, after, and a second family; q2 is in progress, so in Next alone. */
function family() {
  const before = item("before");
  const es = item("ES questions");
  const kids = Array.from({ length: 5 }, (_, i) => item(`q${i}`, { parentId: es.id, ...(i === 2 && { status: Status.IN_PROGRESS }) }));
  const after = item("after");
  const other = item("other parent");
  return { es, other, fd: fakeDaemon([before, es, ...kids, after, other, item("o1", { parentId: other.id })]) };
}

describe("folding subtasks under their parent", () => {
  it("collapses every parent by default; j/k move over the rows shown; f and F unfold and fold", async () => {
    const { fd } = family();
    const t = await setup(fd, { controller: { foldsFs: memoryFoldsFs(), stateDir: STATE } });
    expect(t.titles()).toEqual(["before", "ES questions", "after", "other parent"]);
    await t.c.press("j");
    expect(t.selected()).toBe("ES questions");
    await t.c.press("j");
    expect(t.selected()).toBe("after");
    await t.c.press("kf");
    expect(t.titles()).toEqual(["before", "ES questions", "q0", "q1", "q3", "q4", "after", "other parent"]);
    // On a subtask, f folds its parent and selects it.
    await t.c.press("jjf");
    expect(t.selected()).toBe("ES questions");
    expect(t.titles()).toEqual(["before", "ES questions", "after", "other parent"]);
    // F: every parent open; again, every one folded, the selection going up to the parent it was under.
    await t.c.press("F");
    expect(t.titles()).toEqual(["before", "ES questions", "q0", "q1", "q3", "q4", "after", "other parent", "o1"]);
    await t.c.press("G");
    expect(t.selected()).toBe("o1");
    await t.c.press("F");
    expect(t.titles()).toEqual(["before", "ES questions", "after", "other parent"]);
    expect(t.selected()).toBe("other parent");
    // f on a row with no subtasks says so.
    await t.c.press("gg");
    await t.c.press("f");
    expect(t.toast()).toBe("No subtasks here to fold");
  });

  it("keeps the in-progress and due subtasks under a folded parent", async () => {
    const es = item("ES questions", { status: Status.NEXT });
    const fd = fakeDaemon([
      es,
      item("cold", { status: Status.NEXT, parentId: es.id }),
      item("doing", { status: Status.IN_PROGRESS, parentId: es.id }),
      item("due long ago", { status: Status.NEXT, parentId: es.id, dueDate: { year: 2020, month: 1, day: 1 } }),
      item("due later", { status: Status.NEXT, parentId: es.id, dueDate: { year: 2099, month: 1, day: 1 } }),
    ]);
    const t = await setup(fd);
    await t.c.press("3");
    await vi.waitFor(() => expect(t.titles()[0]).toBe("ES questions"));
    expect(new Set(t.titles())).toEqual(new Set(["ES questions", "doing", "due long ago"]));
    await t.c.press("f");
    expect(t.titles()).toHaveLength(5);
  });

  it("shows every match, grouped, while / narrows", async () => {
    const { fd } = family();
    const t = await setup(fd);
    await t.c.press("/q3<enter>");
    expect(t.titles()).toEqual(["q3"]);
    await t.c.press("<esc>/ES<enter>");
    expect(t.titles()).toEqual(["ES questions"]);
    await t.c.press("f");
    expect(t.toast()).toBe("Every match is shown here: nothing folds");
  });

  it("keeps the marks a fold hides, and a bulk action still acts on them", async () => {
    const { fd } = family();
    const t = await setup(fd);
    await t.c.press("jfjm");
    expect([...t.state().marks].map((id) => t.store.getItem(id)?.title)).toEqual(["q0"]);
    await t.c.press("kf");
    expect(t.titles()).not.toContain("q0");
    expect(t.state().marks.size).toBe(1);
    await t.c.press("x");
    expect(t.byTitle("q0")?.status).toBe(Status.DONE);
  });

  it("A unfolds the parent, so the new subtask shows", async () => {
    const { fd } = family();
    const t = await setup(fd);
    await t.c.press("jA");
    await t.c.press("q5<enter><esc>");
    await vi.waitFor(() => expect(t.titles()).toContain("q5"));
    expect(t.titles().indexOf("q5")).toBeGreaterThan(t.titles().indexOf("ES questions"));
  });

  it("saves the parents unfolded to folds.json a moment later, and reads them at start", async () => {
    const { es, fd } = family();
    const fs = memoryFoldsFs();
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"], shouldAdvanceTime: true });
    const t = await setup(fd, { controller: { foldsFs: fs, stateDir: STATE } });
    await t.c.press("jf");
    expect(fs.files.has(FILE)).toBe(false);
    vi.advanceTimersByTime(SAVE_DELAY_MS + 10);
    expect(JSON.parse(fs.files.get(FILE) ?? "")).toEqual({ expanded: [es.id] });
    t.c.stop();

    const again = await setup(fd, { controller: { foldsFs: fs, stateDir: STATE } });
    expect(again.titles()).toContain("q0");
  });

  it("starts with everything folded from a missing, corrupt or foreign folds.json", async () => {
    for (const text of [undefined, "{not json", '"a string"', '{"expanded": 3}', "null"]) {
      const files = new Map<string, string>();
      if (text !== undefined) files.set(FILE, text);
      const t = await setup(family().fd, { controller: { foldsFs: memoryFoldsFs(files), stateDir: STATE } });
      expect(t.titles(), String(text)).toEqual(["before", "ES questions", "after", "other parent"]);
    }
  });

  it("keeps the newest MAX_EXPANDED ids", async () => {
    const { es, fd } = family();
    const old = Array.from({ length: MAX_EXPANDED }, (_, i) => `old${i}`);
    const fs = memoryFoldsFs(new Map([[FILE, JSON.stringify({ expanded: old })]]));
    const t = await setup(fd, { controller: { foldsFs: fs, stateDir: STATE } });
    await t.c.press("jf");
    t.c.stop();
    const saved = (JSON.parse(fs.files.get(FILE) ?? "") as { expanded: string[] }).expanded;
    expect(saved).toHaveLength(MAX_EXPANDED);
    expect(saved.at(-1)).toBe(es.id);
    expect(saved[0]).toBe("old1");
  });
});
