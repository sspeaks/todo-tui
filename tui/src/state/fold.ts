// Subtasks under their parent (design 2.2, "Folding"): a view's rows, in
// the server's order, with each Item whose parent the list also holds
// moved under that parent, indented. A parent is collapsed unless the
// person expanded it, and a collapsed one still shows its hot subtasks,
// those in progress or due by today, and the subtasks on the way down to
// a hot one. Pure over the list, so the list
// pane and the controller's selection read the same rows.

import { type Item, Status } from "@todo-tui/client";
import { dayOf } from "../format/dates.js";
import { searchQuery } from "./tabs.js";
import type { TabId } from "./types.js";

/** One row as shown. */
export interface FoldRow {
  readonly item: Item;
  /** 0 at the top level; a subtask grouped under its parent is one deeper. */
  readonly depth: number;
  /** Its subtasks this list holds (grouped under it), 0 when it heads no group. */
  readonly kids: number;
  /** Rows under it that its folding hides, at any depth. */
  readonly hidden: number;
  /** Expanded: every subtask shown. */
  readonly open: boolean;
}

export interface Folded {
  readonly rows: readonly FoldRow[];
  readonly ids: readonly string[];
}

export interface FoldOptions {
  /** The parents the person expanded. */
  readonly expanded: ReadonlySet<string>;
  /** The daemon's today, as a day number. */
  readonly today: number;
  /** false: grouped, every row shown (a `/` narrowing or a search, so a match is never hidden). */
  readonly fold: boolean;
}

/** A subtask a collapsed parent still shows: in progress, or due today or before. */
export const isHot = (item: Item, today: number): boolean =>
  item.status === Status.IN_PROGRESS || (item.dueDate !== undefined && dayOf(item.dueDate) <= today);

/** The rows of `items` grouped under their parents and folded. */
export function foldRows(items: readonly Item[], { expanded, today, fold }: FoldOptions): Folded {
  const index = new Map(items.map((item, i) => [item.id, i]));
  // An Item's parent, when the list holds it; following parents from
  // each Item must reach the top, so an Item on a cycle stays a root.
  const parentOf = new Map<string, string>();
  for (const item of items) {
    if (item.parentId === undefined || item.parentId === item.id || !index.has(item.parentId)) continue;
    parentOf.set(item.id, item.parentId);
  }
  for (const item of items) {
    const path = new Set<string>([item.id]);
    for (let p = parentOf.get(item.id); p !== undefined; p = parentOf.get(p)) {
      if (path.has(p)) {
        parentOf.delete(item.id);
        break;
      }
      path.add(p);
    }
  }
  const children = new Map<string, Item[]>();
  for (const item of items) {
    const p = parentOf.get(item.id);
    if (p !== undefined) children.set(p, [...(children.get(p) ?? []), item]);
  }
  const subtree = new Map<string, number>();
  const size = (id: string): number => {
    let n = subtree.get(id);
    if (n === undefined) {
      n = 0;
      for (const kid of children.get(id) ?? []) n += 1 + size(kid.id);
      subtree.set(id, n);
    }
    return n;
  };

  // Hot, or over a hot subtask at any depth: a collapsed parent still shows it, as the way down to the hot one.
  const warm = new Map<string, boolean>();
  const isWarm = (item: Item): boolean => {
    let w = warm.get(item.id);
    if (w === undefined) {
      w = isHot(item, today) || (children.get(item.id) ?? []).some(isWarm);
      warm.set(item.id, w);
    }
    return w;
  };

  const rows: FoldRow[] = [];
  // Adds `item` and what of its subtree shows; returns how many rows it added.
  const place = (item: Item, depth: number): number => {
    const kids = children.get(item.id) ?? [];
    const open = !fold || expanded.has(item.id);
    const at = rows.length;
    rows.push({ item, depth, kids: kids.length, hidden: 0, open });
    let shown = 0;
    for (const kid of kids) if (open || isWarm(kid)) shown += place(kid, depth + 1);
    const row = rows[at];
    if (row) rows[at] = { ...row, hidden: size(item.id) - shown };
    return 1 + shown;
  };
  for (const item of items) if (!parentOf.has(item.id)) place(item, 0);
  return { rows, ids: rows.map((r) => r.item.id) };
}

/** Whether `tab`'s rows fold: not a search, and not while `/` narrows them (`narrowed`), so a match is never hidden. */
export const foldsIn = (tab: TabId, narrowed: string | undefined): boolean => searchQuery(tab) === undefined && narrowed === undefined;

const cache = new WeakMap<readonly Item[], { opts: FoldOptions; folded: Folded }>();

/**
 * foldRows, kept per list while its options hold: the list pane and the
 * controller ask for the same rows on every render and key.
 */
export function shownRows(items: readonly Item[], opts: FoldOptions): Folded {
  const hit = cache.get(items);
  if (hit && hit.opts.expanded === opts.expanded && hit.opts.today === opts.today && hit.opts.fold === opts.fold) return hit.folded;
  const folded = foldRows(items, opts);
  cache.set(items, { opts, folded });
  return folded;
}

/** The parents in `rows` that head a group: what F expands or collapses. */
export const groupHeads = (rows: readonly FoldRow[]): string[] => rows.filter((r) => r.kids > 0).map((r) => r.item.id);
