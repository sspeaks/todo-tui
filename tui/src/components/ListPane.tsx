import { type Item, errorReason, useConnection, usePeople, useViews } from "@todo-tui/client";
import { Box, Text } from "ink";
import { type RowCells, energyGlyph, fitWaiting, priorityLabel, rowCells, statusGlyph, titleCell, treePrefix, withHidden } from "../format/item.js";
import { displayWidth, fit, singleLine } from "../format/text.js";
import { ENERGY_PREFIX, GAP, type RowColumns, rowColumns } from "../state/layout.js";
import type { FoldRow } from "../state/fold.js";
import { reconcile } from "../state/selection.js";
import { searchQuery } from "../state/tabs.js";
import type { TabId } from "../state/types.js";
import { useFreshIds } from "../useFreshIds.js";
import { useRows, useToday, useUi } from "./hooks.js";

/** What an empty view says, by its seed (design 2.4). */
const EMPTY: Readonly<Record<string, string>> = {
  inbox: "Inbox zero · a to add",
  today: "Nothing due today",
  next: "No next actions",
  waiting: "Not waiting on anyone",
  someday: "Someday is empty",
  archive: "Nothing done or archived yet",
};

const describe = (err: unknown) => (err instanceof Error ? err.message : String(err));

/**
 * A tab's list, windowed: only the rows that fit are rendered (Ink lays out
 * every row it is given). Mount it per tab (key={tab}), so the new-row
 * highlight starts from that view's rows.
 */
export function ListPane({ tab, width, height }: { tab: TabId; width: number; height: number }) {
  const { snap, rows: shown, ids, list } = useRows(tab);
  const live = useConnection().state === "live";
  const focus = useUi((s) => s.focus);
  const seed = useViews().views.find((v) => v.id === tab)?.seed;
  const today = useToday();
  const fresh = useFreshIds(ids, snap.status === "ready");
  const marks = useUi((s) => s.marks);
  const narrow = useUi((s) => s.narrow?.shown);
  const search = searchQuery(tab);
  const people = usePeople().people;

  let body;
  if (snap.status === "loading") {
    body = <Text dimColor>Loading…</Text>;
  } else if (snap.status === "error") {
    const gone = errorReason(snap.error) === "VIEW_NOT_FOUND";
    body = (
      <Text color="red" wrap="truncate-end">
        {gone ? "This view no longer exists" : `Could not load this view: ${singleLine(describe(snap.error))}`}
      </Text>
    );
  } else if (!snap.items.length) {
    let empty = EMPTY[seed ?? ""] ?? "No Items match this view";
    if (search !== undefined) empty = `No Items match “${singleLine(search)}”`;
    if (narrow !== undefined) empty = `Nothing here matches “${singleLine(narrow)}” · esc clears`;
    body = <Text dimColor wrap="truncate-end">{empty}</Text>;
  } else {
    const r = reconcile(list, ids, height);
    const rows = shown.slice(r.offset, r.offset + height);
    const cells = rows.map((row) => cellsOf(row, today, people));
    const widest = (pick: (c: RowCells) => string) => Math.max(0, ...cells.map((c) => displayWidth(pick(c))));
    // A cell of margin on the right, before the detail's separator.
    // The parent fills what the title leaves: it never widens a column.
    // The energy slot is there only when a row shown has energy. Columns
    // drop before the title gets narrower than MIN_TITLE, so at any width
    // the TUI runs in (MIN_COLUMNS) the slot leaves the title room.
    // Over every row loaded, not the window, so titles never shift as rows
    // with energy scroll in and out.
    const energySlot = snap.items.some((i) => energyGlyph(i.energy));
    const cols = rowColumns(
      width - 1,
      {
        progress: widest((c) => c.progress),
        key: widest((c) => c.key),
        due: widest((c) => c.due),
        waiting: widest((c) => c.waiting),
        markers: widest((c) => c.markers),
      },
      energySlot ? ENERGY_PREFIX : undefined,
    );
    body = rows.map((row, i) => (
      <Row
        key={row.item.id}
        item={row.item}
        prefix={treePrefix(row)}
        cells={cells[i] ?? cellsOf(row, today, people)}
        cols={cols}
        selected={row.item.id === r.selectedId}
        marked={marks.has(row.item.id)}
        active={focus === "list"}
        fresh={fresh.has(row.item.id)}
        dim={!live}
        energySlot={energySlot}
      />
    ));
  }
  return (
    <Box flexDirection="column" width={width} height={height} overflow="hidden">
      {body}
    </Box>
  );
}

/**
 * A row's cells, as folded: a subtask under its parent leaves out the
 * "↳ parent" the row above says, and a collapsed parent says how many rows
 * it hides.
 */
function cellsOf(row: FoldRow, today: number, people: Parameters<typeof rowCells>[2]): RowCells {
  const cells = rowCells(row.item, today, people);
  return { ...cells, parent: row.depth ? "" : cells.parent, markers: withHidden(cells.markers, row.hidden) };
}

const cell = (text: string, width: number) => (width ? " ".repeat(GAP) + fit(text, width) : "");

interface RowProps {
  item: Item;
  /** The subtask indent and the fold glyph, before the title (treePrefix). */
  prefix: string;
  cells: RowCells;
  cols: RowColumns;
  selected: boolean;
  /** Marked (m, V): a • after the selection marker, the row in magenta. */
  marked: boolean;
  /** The list has focus: the selection shows in inverse. */
  active: boolean;
  fresh: boolean;
  /** Not live: the rows may be out of date. */
  dim: boolean;
  /** A cell after the priority for the energy glyph. */
  energySlot: boolean;
}

/**
 * One row: "› ○ +3▄ title  ↳ parent  2/5  ^Fri  ⧗dana 3d  ⏸Nov 3" ("›•○"
 * when marked), archived rows dimmed; in a group, "▸ parent … ⋯41" and
 * "└ subtask".
 */
function Row({ item, prefix, cells, cols, selected, marked, active, fresh, dim, energySlot }: RowProps) {
  const archived = item.archived !== undefined;
  const lead = fit(prefix, Math.min(displayWidth(prefix), Math.max(0, cols.title - 1)));
  const title = titleCell(singleLine(item.title), cells.parent, cols.title - displayWidth(lead));
  return (
    <Text
      wrap="truncate-end"
      inverse={selected && active}
      dimColor={dim || archived}
      color={fresh ? "green" : marked ? "magenta" : undefined}
      bold={fresh || marked}
    >
      {selected ? "›" : " "}
      {marked ? "•" : " "}
      {statusGlyph(item.status)} {fit(priorityLabel(item), 3)}
      {energySlot ? fit(cells.energy, 1) : ""} {lead ? <Text dimColor>{lead}</Text> : null}
      {title.title}
      {title.parent ? <Text dimColor>{title.parent}</Text> : null}
      {cell(cells.progress, cols.progress)}
      {cell(cells.key, cols.key)}
      <Text color={cells.overdue ? "red" : undefined}>{cell(cells.due, cols.due)}</Text>
      <Text color={cells.followUpDue ? "yellow" : undefined} bold={cells.followUpDue}>
        {cols.waiting ? " ".repeat(GAP) + fitWaiting(cells, cols.waiting) : ""}
      </Text>
      {cell(cells.markers, cols.markers)}
    </Text>
  );
}
