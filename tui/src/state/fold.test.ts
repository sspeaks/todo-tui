import { create, type Item, ItemSchema, type MessageInitShape, Status } from "@todo-tui/client";
import { describe, expect, it } from "vitest";
import { dayNumber } from "../format/dates.js";
import { foldRows, groupHeads, isHot } from "./fold.js";

const TODAY = dayNumber(2026, 11, 16);

type Init = Omit<MessageInitShape<typeof ItemSchema>, "id" | "$typeName">;
const it_ = (id: string, init: Init = {}): Item => create(ItemSchema, { id, title: id, status: Status.SOMEDAY, ...init });
const due = (day: number) => ({ year: 2026, month: 11, day });

const titles = (items: readonly Item[], expanded: string[] = [], fold = true) =>
  foldRows(items, { expanded: new Set(expanded), today: TODAY, fold }).rows.map((r) => `${"  ".repeat(r.depth)}${r.item.id}`);

describe("foldRows", () => {
  it("groups a parent's subtasks under it, in the list's order, and collapses it", () => {
    // The ES shape: the parent first, its subtasks spread among other rows.
    const items = [it_("other1"), it_("P"), it_("a", { parentId: "P" }), it_("other2"), it_("b", { parentId: "P" }), it_("c", { parentId: "P" })];
    expect(titles(items, ["P"])).toEqual(["other1", "P", "  a", "  b", "  c", "other2"]);
    const folded = foldRows(items, { expanded: new Set(), today: TODAY, fold: true });
    expect(folded.ids).toEqual(["other1", "P", "other2"]);
    expect(folded.rows[1]).toMatchObject({ kids: 3, hidden: 3, open: false });
  });

  it("puts the group where the parent is, even when a subtask comes first", () => {
    const items = [it_("a", { parentId: "P" }), it_("x"), it_("P")];
    expect(titles(items, ["P"])).toEqual(["x", "P", "  a"]);
  });

  it("keeps a collapsed parent's hot subtasks: in progress, due today, overdue", () => {
    const kids = Array.from({ length: 42 }, (_, i) => it_(`k${i}`, { parentId: "P" }));
    kids[3] = it_("k3", { parentId: "P", status: Status.IN_PROGRESS });
    kids[7] = it_("k7", { parentId: "P", dueDate: due(16) });
    kids[9] = it_("k9", { parentId: "P", dueDate: due(10) });
    kids[11] = it_("k11", { parentId: "P", dueDate: due(17) });
    const items = [it_("P"), ...kids];
    expect(titles(items)).toEqual(["P", "  k3", "  k7", "  k9"]);
    expect(foldRows(items, { expanded: new Set(), today: TODAY, fold: true }).rows[0]).toMatchObject({ kids: 42, hidden: 39 });
  });

  it("leaves a subtask whose parent is not listed at the top level", () => {
    expect(titles([it_("a", { parentId: "gone" }), it_("b")])).toEqual(["a", "b"]);
  });

  it("nests deeper, each level folding on its own, and shows the way down to a hot grandchild", () => {
    const items = [it_("P"), it_("C", { parentId: "P" }), it_("g1", { parentId: "C" }), it_("g2", { parentId: "C", status: Status.IN_PROGRESS })];
    expect(titles(items)).toEqual(["P", "  C", "    g2"]);
    expect(titles(items, ["P"])).toEqual(["P", "  C", "    g2"]);
    expect(titles(items, ["P", "C"])).toEqual(["P", "  C", "    g1", "    g2"]);
    const rows = foldRows(items, { expanded: new Set(), today: TODAY, fold: true }).rows;
    expect(rows.map((r) => r.hidden)).toEqual([1, 1, 0]);
    expect(groupHeads(rows)).toEqual(["P", "C"]);
  });

  it("shows every row, grouped, when not folding (a narrowing or a search)", () => {
    const items = [it_("P"), it_("a", { parentId: "P" }), it_("b", { parentId: "P" })];
    expect(titles(items, [], false)).toEqual(["P", "  a", "  b"]);
  });

  it("survives a parent cycle and a self-parent: every Item is shown once", () => {
    const items = [it_("a", { parentId: "b" }), it_("b", { parentId: "a" }), it_("s", { parentId: "s" })];
    const ids = foldRows(items, { expanded: new Set(["a", "b"]), today: TODAY, fold: true }).ids;
    expect([...ids].sort()).toEqual(["a", "b", "s"]);
  });

  it("tells a hot Item", () => {
    expect(isHot(it_("x", { status: Status.IN_PROGRESS }), TODAY)).toBe(true);
    expect(isHot(it_("x", { dueDate: due(16) }), TODAY)).toBe(true);
    expect(isHot(it_("x", { dueDate: due(17) }), TODAY)).toBe(false);
    expect(isHot(it_("x"), TODAY)).toBe(false);
  });
});
