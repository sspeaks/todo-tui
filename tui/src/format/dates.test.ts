import { describe, expect, it } from "vitest";
import { dayLabel, dayNumber, isoDay, localDay, longDay, relativeDays, shortDay } from "./dates.js";
import { fitWaiting, rowCells, titleCell } from "./item.js";
import { create, Energy, ItemSchema, Status } from "@todo-tui/client";

const today = dayNumber(2026, 10, 26); // a Monday

describe("date labels", () => {
  it("labels days relative to today", () => {
    expect(shortDay(today, today)).toBe("Today");
    expect(shortDay(today + 1, today)).toBe("Tom");
    expect(shortDay(today + 4, today)).toBe("Fri");
    expect(shortDay(today + 7, today)).toBe("Nov 2");
    expect(shortDay(today - 2, today)).toBe("Oct 24");
    expect(shortDay(dayNumber(2027, 1, 5), today)).toBe("2027-01-05");
    expect(longDay(today + 4)).toBe("Fri Oct 30 2026");
    expect(dayLabel(today + 4, today)).toBe("Fri Oct 30");
    expect(dayLabel(dayNumber(2027, 1, 5), today)).toBe("Tue Jan 5 2027");
    expect(isoDay(today)).toBe("2026-10-26");
    expect([relativeDays(today, today), relativeDays(today + 3, today), relativeDays(today - 2, today)]).toEqual([
      "today",
      "in 3 days",
      "2 days ago",
    ]);
  });

  it("takes the local date of a time", () => {
    expect(localDay(new Date(Date.UTC(2026, 9, 26, 23, 59)))).toBe(today); // TZ=UTC in the test env
  });

  it("builds a row's cells from today: due, overdue, waiting age and follow-up, markers", () => {
    const item = create(ItemSchema, {
      status: Status.INBOX,
      dueDate: { year: 2026, month: 10, day: 25 },
      isOverdue: true,
      waiting: { on: { ref: { case: "freeText", value: "dana\x1b[31m" } }, since: { year: 2026, month: 10, day: 23 }, followUpOn: { year: 2026, month: 10, day: 26 } },
      deferUntil: { year: 2026, month: 11, day: 3 },
      pendingFields: [1],
      hasConflict: true,
      hasSuggestion: true,
      recurrence: {},
      remoteLink: { key: "PLAT-1" },
      subtasksTotal: 5,
      subtasksDone: 2,
      parentTitle: "Ship\nauth",
      energy: Energy.MEDIUM,
    });
    expect(rowCells(item, today)).toEqual({
      parent: "Ship auth",
      progress: "2/5",
      key: "PLAT-1",
      due: "^Oct 25",
      overdue: true,
      waiting: "⧗dana 3d",
      waitingAge: " 3d",
      followUpDue: true,
      markers: "⏸Nov 3 ✦ ↑ ! 🔁",
      energy: "▄",
    });
    // Several people: the first by name, how many more, the age kept with it.
    const meeting = create(ItemSchema, {
      waiting: {
        on: { ref: { case: "freeText", value: "Kaily" } },
        others: [{ ref: { case: "freeText", value: "Jon" } }, { ref: { case: "freeText", value: "Theo" } }],
        since: { year: 2026, month: 10, day: 23 },
      },
    });
    expect(rowCells(meeting, today)).toMatchObject({ waiting: "⧗Kaily +2 3d", waitingAge: " +2 3d" });
    expect(fitWaiting(rowCells(meeting, today), 10)).toBe("⧗Ka… +2 3d");
    expect(rowCells(create(ItemSchema, { deferUntil: { year: 2026, month: 10, day: 26 } }), today)).toMatchObject({
      parent: "",
      progress: "",
      due: "",
      waiting: "",
      markers: "",
      energy: "",
    });
  });

  it("puts the parent in the room the title leaves, never cutting the title for it", () => {
    expect(titleCell("write migration", "Ship auth migration", 40)).toEqual({ title: "write migration", parent: "  ↳ Ship auth migration  " });
    expect(titleCell("write migration", "Ship auth migration", 30)).toEqual({ title: "write migration", parent: "  ↳ Ship auth …" });
    // Fewer than MIN_PARENT cells of it would fit: the title alone, padded.
    expect(titleCell("write migration", "Ship auth", 22)).toEqual({ title: "write migration       ", parent: "" });
    expect(titleCell("a very long title that is cut", "p", 20)).toEqual({ title: "a very long title t…", parent: "" });
    expect(titleCell("no parent", "", 20)).toEqual({ title: "no parent           ", parent: "" });
  });

  it("fits the waiting cell by cutting the name and keeping the age", () => {
    expect(fitWaiting({ waiting: "⧗dana 3d", waitingAge: " 3d" }, 10)).toBe("⧗dana 3d  ");
    expect(fitWaiting({ waiting: "⧗the account manager 12d", waitingAge: " 12d" }, 14)).toBe("⧗the acco… 12d");
    expect(fitWaiting({ waiting: "⧗someone with no since", waitingAge: "" }, 8)).toBe("⧗someon…");
  });
});
