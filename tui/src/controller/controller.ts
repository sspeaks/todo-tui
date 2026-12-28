// The dispatcher (Decision 2): every key goes through the input queue to
// the mode that owns it, and becomes a change to the UiStore or an action
// through the pipeline. It also keeps the current tab's view observed and
// its selection pinned, and runs the midnight poll. No Ink here, so the
// controller tests drive it directly.

import {
  type ConfigSnapshot,
  ConfigSnapshotSchema,
  type Item,
  type ItemsClient,
  type LiveStore,
  type LiveView,
  type ViewSnapshot,
  type ViewsClient,
  create,
  envFromProcess,
  equals,
  getActivityReport,
  resolvePaths,
} from "@todo-tui/client";
import type { Key } from "ink";
import { dayOf, localDay } from "../format/dates.js";
import { singleLine } from "../format/text.js";
import { completeCommand, resolveCommand } from "../keys/commands.js";
import { helpLines } from "../keys/help.js";
import { type Action, BINDINGS, type Binding, isAvailable, type KeymapMode } from "../keys/keymap.js";
import { applyOverrides, keyFor } from "../keys/overrides.js";
import { altInLine, editLine, emptyLine, insert, type LineState, lineOf } from "../keys/line-editor.js";
import { altKey, isChar, type KeyToken, keyLabel, parseKeys, sequenceLabel, tokenize } from "../keys/tokenize.js";
import { buildTrie, continuations, step, type TrieNode } from "../keys/trie.js";
import { type Folded, foldRows, foldsIn, groupHeads, shownRows } from "../state/fold.js";
import { layout } from "../state/layout.js";
import { anchorIndex, markedInOrder, pruneMarks, rangeMarks, toggleMark } from "../state/marks.js";
import { halfPage, initialList, type ListState, listOf, move, reconcile, type Resolved, sameList, select } from "../state/selection.js";
import { matchText, searchQuery, searchTab, tabQuery } from "../state/tabs.js";
import { type Mode, noMarks, normalMode, type TabId, type Target, type UiState } from "../state/types.js";
import { UiStore } from "../state/ui-store.js";
import { ItemActions } from "./actions.js";
import { MAX_BULK, TOO_MANY } from "./bulk.js";
import { DescriptionEditor, type EditorRunner, type Suspend, systemEditor } from "./editor.js";
import { type HelpMode, helpSearchKey, openHelpSearch, typedHelp } from "./help-search.js";
import { Narrowing } from "./narrow.js";
import { stopSelf } from "./job.js";
import { DEFAULT_TIMING, Pipeline, type Timing } from "./pipeline.js";
import { Prompts } from "./prompts.js";
import { type ExportFs, Exporter } from "./export.js";
import { FoldsFile, type FoldsFs } from "./folds.js";
import { type Clipboard, systemClipboard } from "./clipboard.js";
import { Meetings, type UrlOpener } from "./meeting.js";
import { Sync, type SyncClient } from "./sync.js";
import { Link } from "./link.js";
import { Refine } from "./refine.js";
import { ClaudePane, type PaneEnv, type PaneRunner } from "./claude-pane.js";
import { Suggestions } from "./suggestions.js";
import { errorItemId } from "./bulk.js";
import { errorText, hints, notMineText } from "./messages.js";
import { Views } from "./views.js";
import { QuickAdd, typedLines } from "./quick-add.js";
import { type Input, InputQueue } from "./queue.js";

export const INFO_TOAST_MS = 4_000;
export const ERROR_TOAST_MS = 8_000;
/** How often the midnight poll looks at the date: a long timer would stall while a laptop sleeps. */
export const MIDNIGHT_POLL_MS = 60_000;

export interface ControllerOptions {
  store: LiveStore;
  /** The ItemService client actions call. */
  items: ItemsClient;
  ui?: UiStore;
  /** The clock the midnight poll compares with the daemon's today (default: the system clock). */
  now?: () => Date;
  /** Delays and deadlines (tests shorten them). */
  timing?: Partial<Timing>;
  /** E's editor (default: $VISUAL / $EDITOR through the shell's suspendTerminal). */
  editor?: EditorRunner;
  /** Where E keeps a description it could not save, under recovered/, and folds.json (default: the state dir, paths.ts). */
  stateDir?: string;
  /** folds.json's files (tests). */
  foldsFs?: FoldsFs;
  /** ctrl-z: stops the process as a shell job, resolving once it continues; false when nothing stopped it (default: job.ts). */
  stopProcess?: () => Promise<boolean>;
  /** The default bindings, before config's [keymap] (default: BINDINGS). */
  bindings?: readonly Binding[];
  /** The ViewService client :view calls (default: one over the store's transport). */
  views?: ViewsClient;
  /** Where :export writes (tests). */
  exportFs?: ExportFs;
  /** :l48's y (default: pbcopy, wl-copy or xclip, else OSC 52). */
  clipboard?: Clipboard;
  /** M's Teams link and o's issue (default: open / xdg-open). */
  openUrl?: UrlOpener;
  /** space a's tmux or rex, and the environment it reads (default: tmux or rex, $TMUX_PANE, $REX_BLOCK, claude on $PATH). */
  pane?: PaneRunner;
  paneEnv?: () => PaneEnv;
  /** The SyncService client gs and :sync call (default: one over the store's transport). */
  sync?: SyncClient;
}

/** How a toast is cut when it does not fit (Toast.keepEnd). */
export interface ToastOptions {
  readonly keepEnd?: boolean;
}

/** The actions a key queued behind a failed action still runs: they only move the selection or the tab. */
const NAVIGATION: ReadonlySet<Action["type"]> = new Set(["move", "top", "bottom", "half_page", "view", "view_step"]);

/** The modes that edit a line of text, where alt+X can be a word edit. */
const TEXT_MODES: ReadonlySet<Mode["kind"]> = new Set(["quickAdd", "prompt", "command", "search", "query", "answer"]);

const clamp = (n: number, lo: number, hi: number) => Math.max(lo, Math.min(hi, n));

const triesOf = (bindings: readonly Binding[]): Readonly<Record<KeymapMode, TrieNode>> => ({
  normal: buildTrie(bindings, "normal"),
  help: buildTrie(bindings, "help"),
  report: buildTrie(bindings, "report"),
  suggestions: buildTrie(bindings, "suggestions"),
});

/** Keys of a which-key group: "1–5" for a run of consecutive digits, else each ("1 2 4 5", "1 6"). */
function keyRange(keys: readonly string[]): string {
  const sorted = [...keys].sort();
  const digits = sorted.every((k) => /^\d$/.test(k));
  const run = digits && sorted.every((k, i) => i === 0 || Number(k) === Number(sorted[i - 1]) + 1);
  return run && sorted.length > 2 ? `${sorted[0]}–${sorted.at(-1)}` : (digits ? sorted : keys).join(" ");
}

const describe = (err: unknown) => (err instanceof Error ? err.message : String(err));

export class Controller {
  readonly store: LiveStore;
  readonly items: ItemsClient;
  readonly views: ViewsClient | undefined;
  readonly ui: UiStore;
  readonly timing: Timing;
  /** Runs actions: the RPC, the response into the store, the reload. */
  readonly pipeline: Pipeline;
  /** Quits the app (Ink's exit); set by the shell. */
  onQuit: (() => void) | undefined;
  /** Hands the terminal over and back (Ink's suspendTerminal), for E and ctrl-z; set by the shell. */
  suspendTerminal: Suspend | undefined;
  private readonly actions: ItemActions;
  private readonly prompts: Prompts;
  private readonly viewEdits: Views;
  private readonly exporter: Exporter;
  private readonly quickAdd: QuickAdd;
  private readonly narrowing: Narrowing;
  private readonly editor: DescriptionEditor;
  private readonly stopProcess: () => Promise<boolean>;
  private readonly clipboard: Clipboard;
  readonly meetings: Meetings;
  readonly syncing: Sync;
  readonly suggestions: Suggestions;
  readonly refine: Refine;
  readonly claudePane: ClaudePane;
  readonly link: Link;
  private readonly folds: FoldsFile;
  /** The Suggestions the last sync saw, to tell one that arrives. */
  private knownSuggestions: ReadonlySet<string> = new Set();
  /** The NOT_MINE question's answer, while it is asked. */
  private notMine: ((yes: boolean) => void) | undefined;
  readonly now: () => Date;
  private readonly queue: InputQueue;
  private readonly defaults: readonly Binding[];
  private tries: Readonly<Record<KeymapMode, TrieNode>>;
  /** The config the keymap was last built from, without its load time. */
  private keymapFrom: ConfigSnapshot | undefined;
  private readonly stops: (() => void)[] = [];
  /** The current tab's view, observed so that it stays live (only that one). */
  private watched: { tab: TabId; stop: () => void } | undefined;
  private toastTimer: ReturnType<typeof setTimeout> | undefined;
  private toastSeq = 0;
  /** The daemon's today the midnight poll last refreshed for. */
  private refreshedFor: number | undefined;
  private readonly idsCache = new WeakMap<ViewSnapshot, readonly string[]>();
  private readonly idSets = new WeakMap<ViewSnapshot, ReadonlySet<string>>();

  constructor(opts: ControllerOptions) {
    this.store = opts.store;
    this.items = opts.items;
    this.views = opts.views;
    this.ui = opts.ui ?? new UiStore();
    this.now = opts.now ?? (() => new Date());
    this.timing = { ...DEFAULT_TIMING, ...opts.timing };
    this.defaults = opts.bindings ?? BINDINGS;
    this.tries = triesOf(this.defaults);
    this.ui.setState((s) => ({ ...s, keymap: { bindings: this.defaults, warnings: [] } }));
    hints.openKey = keyFor(this.defaults, "open_remote", sequenceLabel);
    this.queue = new InputQueue(
      (input) => this.handle(input),
      (err) => this.toast("error", describe(err)),
    );
    this.pipeline = new Pipeline(
      this.store,
      this.timing,
      () => this.currentViews(),
      (busy) => this.ui.setState((s) => (s.busy === busy ? s : { ...s, busy })),
      (err, targets) => this.askNotMine(err, targets),
    );
    this.actions = new ItemActions(this);
    this.prompts = new Prompts(this);
    this.viewEdits = new Views(this);
    this.exporter = new Exporter(this, opts.exportFs);
    this.quickAdd = new QuickAdd(this);
    this.narrowing = new Narrowing(this);
    const stateDir = opts.stateDir;
    const dir = () => stateDir ?? resolvePaths(envFromProcess()).logs;
    this.editor = new DescriptionEditor(this, opts.editor ?? systemEditor(() => this.suspendTerminal), dir);
    this.folds = new FoldsFile(dir, opts.foldsFs);
    this.stopProcess = opts.stopProcess ?? (() => stopSelf());
    this.clipboard = opts.clipboard ?? systemClipboard();
    this.meetings = new Meetings(this, opts.openUrl);
    this.syncing = new Sync(this, opts.openUrl, opts.sync);
    this.suggestions = new Suggestions(this);
    this.refine = new Refine(this);
    this.claudePane = new ClaudePane(this, opts.pane, opts.paneEnv);
    this.link = new Link(this);
  }

  /** Observes the store: the tabs, the current view, the counts and the undo state; starts the midnight poll. */
  start(): void {
    if (this.stops.length) return;
    const saved = this.folds.load();
    if (saved.length) this.ui.setState((s) => ({ ...s, expanded: new Set([...saved, ...s.expanded]) }));
    this.stops.push(this.store.subscribe(() => this.sync()));
    // The tab badges and the daemon's today, and the undo hint.
    this.stops.push(this.store.subscribeCounts(() => {}));
    this.stops.push(this.store.undoState.subscribe(() => {}));
    const poll = setInterval(() => this.midnight(), MIDNIGHT_POLL_MS);
    this.stops.push(() => clearInterval(poll));
    this.sync();
  }

  stop(): void {
    this.folds.flush();
    for (const stop of this.stops.splice(0)) stop();
    this.watched?.stop();
    this.watched = undefined;
    this.narrowing.release();
    if (this.toastTimer) clearTimeout(this.toastTimer);
    this.toastTimer = undefined;
  }

  // --- input ---

  /** One useInput event. */
  input(input: string, key: Partial<Key>): void {
    this.push(tokenize(input, key));
  }

  /** One usePaste event. */
  paste(text: string): void {
    this.push([{ paste: text }]);
  }

  /**
   * Feeds keys written as parseKeys reads them ("jj<esc>"), and resolves
   * once they are handled. An action that asks the NOT_MINE question is
   * not handled until it is answered: a test does not await that press.
   */
  press(keys: string): Promise<void> {
    this.push(parseKeys(keys));
    return this.queue.idle();
  }

  /** Resolves once every input so far is handled. */
  idle(): Promise<void> {
    return this.queue.idle();
  }

  /** Resolves once the quick-add and prompt previews, and `/`'s rows, have caught up with the text (tests). */
  async previewIdle(): Promise<void> {
    await Promise.all([this.quickAdd.previewIdle(), this.prompts.previewIdle(), this.narrowing.idle(), this.viewEdits.previewIdle()]);
  }

  /**
   * Queues input behind the action in flight, if any. Only q or ctrl-c in
   * normal mode, with nothing else waiting, goes past it: quitting waits
   * for the action at most a second. So does the answer to a NOT_MINE
   * question, which the action in flight asks.
   */
  private push(inputs: readonly Input[]): void {
    const { mode } = this.state;
    // The NOT_MINE question is asked from inside the action in flight, so
    // its answer cannot wait behind it: the first key answers, the rest
    // queue behind the action as before.
    if (mode.kind === "confirm" && mode.action === "not_mine" && this.notMine) {
      const [key, ...rest] = inputs;
      // No key (an event that names none), or a paste: no answer; a paste
      // waits for the action as any input does.
      if (key === undefined) return;
      if (typeof key !== "string") return this.queue.push(inputs);
      this.notMineKey(mode, key);
      if (rest.length) this.queue.push(rest);
      return;
    }
    const [first] = inputs;
    const bound = typeof first === "string" ? step(this.tries.normal, [], first) : undefined;
    const quitKey = bound?.kind === "run" && bound.binding.action.type === "quit";
    if (quitKey && this.queue.inFlight && !this.queue.waiting && mode.kind === "normal" && !mode.pending.length) {
      void this.quit();
      return;
    }
    this.queue.push(inputs);
  }

  /** The terminal size; crossing the split breakpoint closes the overlay and gives the list focus. */
  setSize(columns: number, rows: number): void {
    const { size } = this.state;
    if (size.columns === columns && size.rows === rows) return;
    const crossed = layout(size.columns, size.rows).wide !== layout(columns, rows).wide;
    this.ui.setState((s) => ({ ...s, size: { columns, rows }, ...(crossed && { overlay: { kind: "none" }, focus: "list" }) }));
    this.sync();
  }

  /** The detail pane's content height for the Item it shows, so that scrolling stops at its end. */
  setDetailLines(id: string | undefined, lines: number): void {
    this.ui.setState((s) =>
      s.detail.id === id && s.detail.lines === lines ? s : { ...s, detail: { id, scroll: s.detail.id === id ? s.detail.scroll : 0, lines } },
    );
  }

  /** The selected Item's id in the current tab. */
  selectedId(): string | undefined {
    const cur = this.current();
    return cur && reconcile(this.listState(cur.tab), cur.ids, this.height).selectedId;
  }

  /** The first key the keymap in effect binds `id` to, as help shows it; undefined when it binds none. */
  keyFor(id: string): string | undefined {
    return keyFor(this.state.keymap.bindings, id, sequenceLabel);
  }

  /** The which-key hint for a pending prefix: "g… g First row". */
  whichKey(pending: readonly KeyToken[]): string {
    const groups = new Map<string, string[]>();
    for (const [key, b] of continuations(this.tries.normal, pending)) groups.set(b.help, [...(groups.get(b.help) ?? []), keyLabel(key)]);
    const hints = [...groups].map(([help, keys]) => `${keyRange(keys)} ${help}`);
    return `${pending.map(keyLabel).join(" ")}… ${hints.join(" · ")}`;
  }

  /** The selected Item in the current tab, as the store holds it. */
  selectedItem(): Item | undefined {
    const id = this.selectedId();
    return id === undefined ? undefined : this.store.getItem(id);
  }

  /**
   * What an action started now acts on, with the revisions rendered: for a
   * mark-aware key in a tab with marks, every marked Item in list order
   * (Decision 8), else the selected Item. More than a BatchMutate takes is
   * refused, with a toast, and nothing acts.
   */
  target(markAware = false): Target | undefined {
    const marked = markAware ? this.markedIds() : [];
    if (marked.length > MAX_BULK) {
      this.toast("error", TOO_MANY);
      return undefined;
    }
    const ids = marked.length ? marked : [this.selectedId()].filter((id) => id !== undefined);
    const items = ids.flatMap((id) => this.store.getItem(id) ?? []);
    if (!items.length) return undefined;
    return { ids: items.map((i) => i.id), bulk: marked.length > 0, revisions: new Map(items.map((i) => [i.id, i.revision])) };
  }

  /** The marked ids still in the tab's own rows, in their order. */
  markedIds(): string[] {
    return markedInOrder(this.state.marks, this.base()?.ids ?? []);
  }

  /** The current tab's ids as listed (narrowed, when `/` narrows), as last loaded. */
  currentIds(): readonly string[] {
    return this.current()?.ids ?? [];
  }

  /** The views an action's settle reloads: the rows shown, and the tab's own (whose ids the marks follow). */
  currentViews(): LiveView[] {
    const { tab, narrow } = this.state;
    if (tab === undefined) return [];
    const base = this.store.view(tabQuery(tab));
    return narrow?.shown === undefined ? [base] : [this.store.view(tabQuery(tab, narrow.shown)), base];
  }

  /** Selects `id` in the current tab, scrolled into view, if the tab lists it. */
  selectId(id: string): void {
    const cur = this.current();
    const at = cur?.ids.indexOf(id) ?? -1;
    if (!cur || at < 0) return;
    this.setList(cur.tab, listOf(select(this.listState(cur.tab), cur.ids, this.height, at)));
  }

  /** Selects row `index` (clamped) of the current tab. */
  selectIndex(index: number): void {
    const cur = this.current();
    if (!cur || cur.snap.status !== "ready") return;
    this.setList(cur.tab, listOf(select(this.listState(cur.tab), cur.ids, this.height, index)));
  }

  /** The row index of the first marked Item listed; -1 when none is. */
  firstMarkedIndex(): number {
    const { marks } = this.state;
    return marks.size ? this.currentIds().findIndex((id) => marks.has(id)) : -1;
  }

  /** Clears the marks, and V's range. */
  clearMarks(): void {
    this.ui.setState((s) => (s.marks.size || s.visual ? { ...s, marks: noMarks, visual: undefined } : s));
  }

  /**
   * After the rows shown changed under `/`: the selection stays on its Item
   * when it is still listed, else goes to the first row (Decision 9).
   */
  keepOrFirst(): void {
    const cur = this.current();
    if (!cur || cur.snap.status !== "ready") return;
    const list = this.listState(cur.tab);
    const kept = list.selectedId !== undefined && cur.ids.includes(list.selectedId);
    this.setList(cur.tab, listOf(kept ? reconcile(list, cur.ids, this.height) : select({ ...initialList }, cur.ids, this.height, 0)));
  }

  /** Puts back a tab's selection and scroll as they were (esc while typing `/`). */
  restoreList(tab: TabId, list: ListState): void {
    this.setList(tab, list);
    this.sync();
  }

  /** Re-settles the selection on the rows now shown. */
  resync(): void {
    this.sync();
  }

  /** The daemon's today as a day number (the local date until the counts load). */
  today(): number {
    const today = this.store.getCounts().today;
    return today ? dayOf(today) : localDay(this.now());
  }

  /** The current mode, for the modes' own handlers. */
  get state(): UiState {
    return this.ui.getState();
  }

  setMode(mode: Mode): void {
    this.ui.setState((s) => ({ ...s, mode }));
    // o does nothing in the pane (or its command line): no "(o opens it)".
    const pane = mode.kind === "suggestions" || mode.kind === "answer" || (mode.kind === "command" && mode.back !== undefined);
    hints.openKey = pane ? undefined : this.keyFor("open_remote");
  }

  /**
   * After an action failed: the keys queued behind it that would act are
   * dropped, since they were meant for the state a success would have
   * left; the error toast says how many. Navigation keys queued first
   * (j, G, 2, …) still run: navigation keeps working through an outage
   * (Decision 6). In quick-add, text typed behind a failed capture is kept
   * as lines to capture next (typed text is never lost).
   */
  failed(text: string, opts: ToastOptions = {}): void {
    const queued = this.queue.take();
    let dropped = queued.length;
    const { mode } = this.state;
    if (mode.kind === "quickAdd" && queued.length) {
      const typed = typedLines(queued);
      dropped = typed.dropped;
      if (typed.lines.length) this.setMode({ ...mode, rest: [...(mode.rest ?? []), ...typed.lines] });
    } else if (mode.kind === "normal" && !mode.pending.length) {
      // They run now, before the toast, which the next key clears.
      const moves = this.leadingMoves(queued);
      for (const key of moves) void this.handle(key);
      dropped -= moves.length;
    }
    this.toast("error", dropped ? `${text} · ${dropped} key${dropped === 1 ? "" : "s"} dropped` : text, opts);
  }

  /** The keys at the start of `inputs` that only navigate, up to the first that would do anything else. */
  private leadingMoves(inputs: readonly Input[]): Input[] {
    let pending: KeyToken[] = [];
    let kept = 0;
    for (const [i, input] of inputs.entries()) {
      if (typeof input !== "string") break;
      const r = step(this.tries.normal, pending, input);
      if (r.kind === "pending") {
        pending = r.pending;
        continue;
      }
      if (r.kind !== "run" || !NAVIGATION.has(r.binding.action.type)) break;
      pending = [];
      kept = i + 1;
    }
    return inputs.slice(0, kept);
  }

  /**
   * A typed character and the ones queued right behind it, as one run of
   * text: a text mode inserts a burst (or a paste without bracketed
   * paste) at once, with one preview request.
   */
  charRun(first: KeyToken): string {
    const run = [first, ...this.queue.takeWhile((i) => typeof i === "string" && isChar(i))];
    return run.map((k) => (k === "space" ? " " : k)).join("");
  }

  /** The keys queued behind an action that kept its mode open (a conflict): dropped, with a notice when there were any. */
  dropQueued(): void {
    const dropped = this.queue.take().length;
    if (dropped) this.toast("info", `${dropped} key${dropped === 1 ? "" : "s"} dropped`);
  }

  /**
   * An action's toast (design 2.8): the undo entry's description, when the
   * top of the undo stack is this action's op, and how to undo it. When
   * another op landed on top first, `fallback` says what was done, and u
   * is not offered: it would undo that other op. `more` goes at the end.
   */
  toastOp(opId: string | undefined, fallback: string, more = ""): void {
    const top = this.store.undoState.getSnapshot().undo;
    const undoKey = this.keyFor("undo");
    const offer = undoKey ? ` · ${undoKey} undo` : "";
    this.toast("info", `${top && opId !== undefined && top.opId === opId ? `${singleLine(top.description)}${offer}` : fallback}${more}`);
  }

  /** A plain edit's toast: only when the Item left the current tab. */
  toastIfLeft(id: string, opId: string | undefined, fallback: string): void {
    if (!this.currentIds().includes(id)) this.toastOp(opId, fallback);
  }

  /** Shows a toast on the message line: info for 4 s, an error for 8 s or until the next key. */
  toast(level: "info" | "error", text: string, opts: ToastOptions = {}): void {
    const id = ++this.toastSeq;
    this.ui.setState((s) => ({ ...s, toast: { id, level, text, ...(opts.keepEnd && { keepEnd: true }) } }));
    if (this.toastTimer) clearTimeout(this.toastTimer);
    this.toastTimer = setTimeout(
      () => {
        this.toastTimer = undefined;
        this.ui.setState((s) => (s.toast?.id === id ? { ...s, toast: undefined } : s));
      },
      level === "error" ? ERROR_TOAST_MS : INFO_TOAST_MS,
    );
  }

  /** Quits; with an action in flight, once it settles or a second has passed. */
  async quit(): Promise<void> {
    if (this.state.quitting) return;
    this.ui.setState((s) => ({ ...s, quitting: true }));
    if (this.queue.inFlight) {
      let timer: ReturnType<typeof setTimeout> | undefined;
      await Promise.race([this.queue.settled(), new Promise<void>((resolve) => (timer = setTimeout(resolve, this.timing.quitMs)))]);
      clearTimeout(timer);
    }
    this.onQuit?.();
  }

  /**
   * The midnight poll: once the local date passes the daemon's today,
   * re-read the views and the counts, once per today (design 4.4). The new
   * today then moves Today's rows and the relative date labels.
   */
  midnight(): void {
    const today = this.store.getCounts().today;
    if (!today) return;
    const day = dayOf(today);
    if (localDay(this.now()) <= day || this.refreshedFor === day) return;
    this.refreshedFor = day;
    this.store.refresh();
  }

  // --- state ---

  /** The list's height, without the rows the mode takes. */
  private get height(): number {
    const { size, mode } = this.state;
    return layout(size.columns, size.rows, mode.kind).bodyHeight;
  }

  /** The detail pane's height: the list's, less the calendar's when it is shown under the detail. */
  private get detailHeight(): number {
    const { size, mode } = this.state;
    return layout(size.columns, size.rows, mode.kind).detailHeight;
  }

  /** A tab's selection and scroll. */
  listState(tab: TabId): ListState {
    return this.state.lists.get(tab) ?? initialList;
  }

  private setList(tab: TabId, list: ListState): void {
    this.ui.setState((s) => ({ ...s, lists: new Map(s.lists).set(tab, list) }));
  }

  private rows(tab: TabId, narrow?: string): { tab: TabId; snap: ViewSnapshot; ids: readonly string[] } {
    const snap = this.store.view(tabQuery(tab, narrow)).getSnapshot();
    let ids = this.idsCache.get(snap);
    if (!ids) this.idsCache.set(snap, (ids = snap.items.map((i) => i.id)));
    return { tab, snap, ids };
  }

  /** The current tab and the rows it shows: narrowed, while `/` narrows it, and folded (design 2.2). */
  private current(): { tab: TabId; snap: ViewSnapshot; ids: readonly string[] } | undefined {
    const { tab, narrow } = this.state;
    if (tab === undefined) return undefined;
    const { snap } = this.rows(tab, narrow?.shown);
    return { tab, snap, ids: this.folded(tab, snap).ids };
  }

  /** A tab's rows as shown: subtasks under their parent, folded unless `/` narrows it or it is a search. */
  folded(tab: TabId, snap: ViewSnapshot): Folded {
    const narrowed = this.state.tab === tab ? this.state.narrow?.shown : undefined;
    return shownRows(snap.items, { expanded: this.state.expanded, today: this.today(), fold: foldsIn(tab, narrowed) });
  }

  /** The current tab's own rows, never narrowed or folded: the marks follow these. */
  private base(): { tab: TabId; snap: ViewSnapshot; ids: readonly string[] } | undefined {
    const { tab } = this.state;
    return tab === undefined ? undefined : this.rows(tab);
  }

  /**
   * After any store change: keeps the tab one that exists, observes its
   * view, drops the marks whose Item left it, and pins its selection, so
   * that a later change starts from where this one left it and background
   * changes never move the selection. An open repeat prompt previews
   * again when the day it resolves against (the due date, else today)
   * moved.
   */
  private sync(): void {
    this.applyConfig();
    this.prompts.sync();
    // A Suggestion that arrived since (a refine done): Claude's start ticked.
    const ids = new Set(this.store.suggestions.getSnapshot().suggestions.map((s) => s.id));
    if ([...ids].some((id) => !this.knownSuggestions.has(id))) this.suggestions.arrived(this.knownSuggestions);
    this.knownSuggestions = ids;
    const { views } = this.store.getViews();
    const { tab } = this.state;
    const first = views[0];
    if (first && (tab === undefined || (searchQuery(tab) === undefined && !views.some((v) => v.id === tab)))) {
      this.narrowing.release();
      this.ui.setState((s) => ({ ...s, ...leftTab(s), tab: first.id }));
    } else if (!first && this.store.getViews().status === "ready" && tab !== undefined && searchQuery(tab) === undefined) {
      // Every view deleted: no tab, until :view new makes one.
      this.narrowing.release();
      this.ui.setState((s) => ({ ...s, ...leftTab(s), tab: undefined }));
    }
    const current = this.state.tab;
    if (this.watched?.tab !== current) {
      this.watched?.stop();
      // A Search tab's view goes as soon as the tab closes, as `/`'s do.
      const grace = current !== undefined && searchQuery(current) !== undefined ? { graceMs: 0 } : {};
      this.watched = current === undefined ? undefined : { tab: current, stop: this.store.view(tabQuery(current), grace).subscribe(() => {}) };
    }
    this.prune();
    const cur = this.current();
    // A view still loading (after a tab switch, say) has no rows yet; its selection waits for them.
    if (!cur || cur.snap.status !== "ready") return;
    const list = this.listState(cur.tab);
    const next = listOf(reconcile(list, cur.ids, this.height));
    if (!sameList(list, next)) this.setList(cur.tab, next);
  }

  /** Drops the marks whose Item the tab's own rows no longer hold (not those `/` only hides). */
  private prune(): void {
    const { marks, visual } = this.state;
    if (!marks.size && !visual) return;
    const base = this.base();
    if (!base || base.snap.status !== "ready") return;
    let present = this.idSets.get(base.snap);
    if (!present) this.idSets.set(base.snap, (present = new Set(base.ids)));
    const kept = pruneMarks(marks, present);
    const keptBase = visual && pruneMarks(visual.base, present);
    if (kept === marks && keptBase === visual?.base) return;
    this.ui.setState((s) => ({ ...s, marks: kept, ...(visual && keptBase && { visual: { ...visual, base: keptBase } }) }));
  }

  // --- keys ---

  /**
   * NOT_MINE (design 5.9): asks "PLAT-412 is assigned to Alex: change it in
   * Jira? y", the mode the action ran from kept to return to. Resolves to
   * the answer once a key answers it; the keys queued behind the action
   * wait, as for any action.
   */
  askNotMine(err: unknown, targets: readonly string[] | undefined): Promise<boolean> {
    // Quitting: no question, the action fails as refused.
    if (this.state.quitting) return Promise.resolve(false);
    const id = errorItemId(err);
    const item = id === undefined ? undefined : this.store.getItem(id);
    const others = targets?.filter((t) => {
      const i = this.store.getItem(t);
      return i?.remoteLink !== undefined && !i.isMine;
    }).length;
    const back = this.state.mode;
    this.setMode({ kind: "confirm", action: "not_mine", text: notMineText(item, others, this.store.people), back });
    return new Promise<boolean>((resolve) => (this.notMine = resolve));
  }

  /** The NOT_MINE question's key: y changes it; anything else does not. */
  private notMineKey(mode: Extract<Mode, { kind: "confirm"; action: "not_mine" }>, key: KeyToken): void {
    this.setMode(mode.back ?? normalMode);
    const answer = this.notMine;
    this.notMine = undefined;
    answer?.(key === "y");
  }

  private handle(input: Input): void | Promise<void> {
    if (this.state.quitting) return;
    if (this.state.toast?.level === "error") this.clearToast();
    const { mode } = this.state;
    if (typeof input !== "string") return this.onPaste(mode, input.paste);
    const alt = altKey(input);
    if (alt !== undefined) {
      // alt+X (Ink's meta): a word edit in a line being typed, never an esc
      // that would throw the line away (Alt+Left, Alt+Backspace); ESC then X
      // typed within Ink's 20 ms elsewhere, and for a character (hard case 3).
      const inLine = TEXT_MODES.has(mode.kind) || (mode.kind === "help" && mode.line) ? altInLine(input) : "esc";
      if (inLine === "ignore") return;
      if (inLine === "esc") {
        this.queue.unshift([alt]);
        return this.handle("esc");
      }
    }
    switch (mode.kind) {
      case "normal":
        return this.normalKey(mode.pending, input);
      case "help":
        if (mode.line) return this.helpSearchKey(mode, mode.line, input);
        return this.overlayKey(mode, input);
      case "report":
      case "suggestions":
        return this.overlayKey(mode, input);
      case "command":
        return this.commandKey(mode, input);
      case "answer":
        return this.suggestions.answerKey(mode, input);
      case "quickAdd":
        return this.quickAdd.key(mode, input);
      case "prompt":
        return this.prompts.key(mode, input);
      case "picker":
        return this.actions.pickerKey(mode, input);
      case "confirm":
        if (mode.action === "not_mine") return this.notMineKey(mode, input);
        return mode.action === "delete_view" ? this.viewEdits.confirmKey(mode, input) : this.actions.confirmKey(mode, input);
      case "query":
        return this.viewEdits.key(mode, input);
      case "search":
        return this.narrowing.key(mode, input);
    }
  }

  private normalKey(pending: readonly KeyToken[], key: KeyToken): void | Promise<void> {
    if (pending.length && (key === "esc" || key === "ctrl+c")) return this.setMode(normalMode);
    const r = step(this.tries.normal, pending, key);
    if (r.kind === "pending") return this.setMode({ kind: "normal", pending: r.pending });
    if (pending.length) this.setMode(normalMode);
    if (r.kind === "unbound") {
      const help = this.keyFor("help");
      return this.toast("info", `${r.keys.map(keyLabel).join(" ")}: not bound${help ? ` · ${help} for help` : ""}`);
    }
    return this.runBinding(r.binding);
  }

  /** Help's, the report's and the Suggestions pane's keys, through their own trie: a prefix (g) waits for the next key, and esc drops it. */
  private overlayKey(mode: Extract<Mode, { kind: "help" | "report" | "suggestions" }>, key: KeyToken): void | Promise<void> {
    const pending = mode.pending ?? [];
    const settled: Mode = { ...mode, pending: undefined };
    if (pending.length && (key === "esc" || key === "ctrl+c")) return this.setMode(settled);
    const r = step(this.tries[mode.kind], pending, key);
    if (r.kind === "pending") return this.setMode({ ...settled, pending: r.pending });
    if (pending.length) this.setMode(settled);
    if (r.kind === "run") return this.runBinding(r.binding);
  }

  /** A key on the help's search line (`/` in the help). */
  private helpSearchKey(mode: HelpMode, line: LineState, key: KeyToken): void {
    const next = helpSearchKey(mode, line, key, () => this.charRun(key));
    if (next) this.setMode(next);
  }

  /** The command line's keys; leaving it goes back to the pane it was opened from, if any. */
  private commandKey(mode: Extract<Mode, { kind: "command" }>, key: KeyToken): void | Promise<void> {
    const { line } = mode;
    const back = mode.back ?? normalMode;
    const keep = (next: LineState) => this.setMode({ kind: "command", line: next, ...(mode.back && { back: mode.back }) });
    switch (key) {
      case "esc":
      case "ctrl+c":
        return this.setMode(back);
      case "enter":
        this.setMode(back);
        return this.runCommand(line.text);
      case "tab":
        return keep(lineOf(completeCommand(line.text, this.store.getViews().views.map((v) => v.name))));
      case "backspace":
        // As in vim, backspace on an empty command line leaves it.
        if (line.text === "") return this.setMode(back);
    }
    const next = isChar(key) ? insert(line, this.charRun(key)) : editLine(line, key);
    if (next) keep(next);
  }

  private onPaste(mode: Mode, text: string): void | Promise<void> {
    switch (mode.kind) {
      case "command":
      case "answer":
        return this.setMode({ ...mode, line: insert(mode.line, singleLine(text)) });
      case "quickAdd":
        return this.quickAdd.paste(mode, text);
      case "prompt":
        return this.prompts.paste(mode, text);
      case "query":
        return this.viewEdits.paste(mode, text);
      case "search":
        return this.narrowing.paste(mode, text);
      case "help":
        if (mode.line) return this.setMode(typedHelp(mode, insert(mode.line, singleLine(text))));
        return;
      case "confirm":
        // Anything but y cancels.
        return this.setMode(normalMode);
      case "normal":
        // Never keys: a pasted "xxdd" must not run.
        return this.toast("info", `Paste ignored${this.keyFor("quick_add") ? `: press ${this.keyFor("quick_add")} to add` : ""}`);
    }
  }

  /**
   * Rebuilds the keymap when the daemon's config changes: the defaults with
   * its [keymap] overrides. An override that would break the keymap is
   * skipped, and each new config's warnings are toasted once. A pending
   * prefix is dropped, since its keys may mean something else now.
   */
  private applyConfig(): void {
    const { config } = this.store.getConfig();
    // By content: a reconnect reads the same config again as a new object.
    const from = config && create(ConfigSnapshotSchema, { ...config, loadedAt: undefined });
    if (from === this.keymapFrom || (from && this.keymapFrom && equals(ConfigSnapshotSchema, from, this.keymapFrom))) return;
    this.keymapFrom = from;
    const applied = applyOverrides(this.defaults, config?.keymap ?? {});
    // [meetings] provider = "none" unbinds M (design 2.9), after the
    // overrides, so an `"M" = ""` there is no warning; :meet says why.
    const meetingsOff = config?.meetings?.provider === "none";
    // Without [assistant] provider, space r is no key at all (design 2.5:
    // the Claude actions are hidden); :refine says why.
    const assistantOff = !config?.assistant?.provider;
    const off = (id: string) => (id === "schedule_meeting" && meetingsOff) || (id === "refine" && assistantOff);
    const effective =
      meetingsOff || assistantOff ? { ...applied, bindings: applied.bindings.map((b) => (off(b.id) ? { ...b, keys: [] } : b)) } : applied;
    this.tries = triesOf(effective.bindings);
    hints.openKey = keyFor(effective.bindings, "open_remote", sequenceLabel);
    this.ui.setState((s) => ({
      ...s,
      keymap: effective,
      ...(s.mode.kind === "normal" && s.mode.pending.length && { mode: normalMode }),
    }));
    const count = (config?.warnings.length ?? 0) + effective.warnings.length;
    if (count) this.toast("error", `config: ${count} ${count === 1 ? "warning" : "warnings"} · :config`);
  }

  /** :config: the file, and each warning about it (the daemon's, then the keymap's). */
  private showConfig(): void {
    const { config } = this.store.getConfig();
    if (!config) return this.toast("info", "The daemon has not sent its config");
    // The keymap's own first: only this TUI can tell them; `todo config
    // check` lists the daemon's.
    const warnings = [
      ...this.state.keymap.warnings.map((w) => `keymap ${JSON.stringify(w.keys)}: ${w.message}`),
      ...config.warnings.map((w) => (w.key ? `${w.key}: ${w.message}` : w.message)),
    ];
    const file = config.exists ? config.path : `${config.path} (none; the defaults apply)`;
    if (!warnings.length) return this.toast("info", `${file} · no warnings`);
    const more = warnings.length - 1;
    const where = config.warnings.length ? "todo config check" : "the help (?)";
    return this.toast("error", `${warnings.join(" · ")}${more ? ` · ${more + 1} warnings: ${where}` : ""}`);
  }

  private runCommand(text: string): void | Promise<void> {
    const r = resolveCommand(text);
    if (r.kind === "message") return this.toast(r.level, r.text);
    if (r.kind === "none") return;
    switch (r.command) {
      case "quit":
        return this.quit();
      case "help":
        return this.setMode({ kind: "help", scroll: 0 });
      case "refresh":
        this.store.refresh();
        void this.store.undoState.reload();
        return this.toast("info", "Refreshed");
      case "search":
        return this.openSearch(r.args);
      case "config":
        return this.showConfig();
      case "view":
        return this.viewEdits.run(r.args);
      case "export":
        return this.exporter.run(r.args);
      case "l48":
        return this.openReport(r.args);
      case "meet":
        return this.meetings.start();
      case "sync":
        return this.syncing.run(r.args);
      case "suggestions":
        return this.suggestions.open();
      case "refine":
        return this.refine.start();
      case "claude":
        return this.claudePane.open();
      case "promote":
        return this.link.promote(r.args);
      case "link":
        return this.link.attach(r.args);
      case "apply":
        return this.suggestions.applyFromCommand();
    }
  }

  /** :l48 [since]: the daemon's L48 / N48 report in a panel (design 6.6). */
  private async openReport(args: string): Promise<void> {
    const typed = args.trim();
    let report;
    try {
      report = await this.pipeline.call(({ timeoutMs }) =>
        getActivityReport(this.items, { ...(timeoutMs !== undefined && { timeoutMs }), since: typed }),
      );
    } catch (err) {
      return this.failed(`No report: ${errorText(err)}`);
    }
    this.setMode({ kind: "report", scroll: 0, text: report.text });
  }

  /** y in the report: the text on the clipboard. */
  private copyReport(): void {
    const { mode } = this.state;
    if (mode.kind !== "report") return;
    const how = this.clipboard(mode.text);
    this.toast(how ? "info" : "error", how ? `Copied L48 / N48 (${how})` : "Could not copy: no pbcopy, wl-copy or xclip");
  }

  /**
   * :search q: the "Search: q" tab after the views (Decision 9), over
   * everything but deleted Items, most recently changed first. A new
   * search replaces it; leaving it closes it.
   */
  private openSearch(text: string): void {
    const query = matchText(text);
    if (query === undefined) return this.toast("info", "Search for what? :search <words>");
    if (Buffer.byteLength(query, "utf8") > 1024) return this.toast("error", "Search text is limited to 1024 bytes");
    const { tab, search } = this.state;
    const from = tab !== undefined && searchQuery(tab) !== undefined ? search?.from : tab;
    this.switchTab(searchTab(query), { query, ...(from !== undefined && { from }) });
  }

  private runBinding(b: Binding): void | Promise<void> {
    if (!isAvailable(b)) return this.toast("info", `${b.help}: not available yet`);
    return this.run(b.action);
  }

  private run(action: Action): void | Promise<void> {
    const h = this.height;
    const half = Math.max(1, Math.floor(h / 2));
    switch (action.type) {
      case "move":
        return this.navigate((s) => s + action.by, (l, ids) => move(l, ids, h, action.by));
      case "top":
        return this.navigate(() => 0, (l, ids) => select(l, ids, h, 0));
      case "bottom":
        return this.navigate((_, max) => max, (l, ids) => select(l, ids, h, ids.length - 1));
      case "half_page":
        return this.navigate((s) => s + half * action.dir, (l, ids) => halfPage(l, ids, h, action.dir));
      case "view":
        return this.switchTab(this.store.getViews().views[action.position - 1]?.id);
      case "view_step": {
        const tabs = this.tabs();
        const at = tabs.findIndex((t) => t === this.state.tab);
        return this.switchTab(tabs[(at + action.by + tabs.length) % tabs.length]);
      }
      case "focus_toggle":
        if (layout(this.state.size.columns, this.state.size.rows).wide) {
          return this.ui.setState((s) => ({ ...s, focus: s.focus === "list" ? "detail" : "list" }));
        }
        return this.state.overlay.kind === "detail" ? this.closeOverlay() : this.openDetail();
      case "open_detail":
        return this.openDetail();
      case "back":
        return this.back();
      case "help":
        return this.setMode({ kind: "help", scroll: 0 });
      case "help_close":
        return this.setMode(normalMode);
      case "suggestions":
        return this.suggestions.open();
      case "refine":
        return this.refine.start();
      case "claude_pane":
        return this.claudePane.open();
      case "suggestion_toggle":
        return this.suggestions.toggle();
      case "suggestion_apply":
        return this.suggestions.apply();
      case "suggestion_reject":
        return this.suggestions.reject();
      case "suggestion_answer":
        return this.suggestions.ask();
      case "copy_report":
        return this.copyReport();
      case "open_remote":
        return this.syncing.openRemote();
      case "sync_now":
        return this.syncing.now();
      case "command":
        return this.setMode({ kind: "command", line: emptyLine, ...(this.state.mode.kind === "suggestions" && { back: this.state.mode }) });
      case "quit":
        return this.quit();
      case "suspend":
        return this.suspendJob();
      case "toggle_fold":
        return this.toggleFold();
      case "toggle_fold_all":
        return this.toggleFoldAll();
      case "narrow":
        // In the help, `/` searches it.
        return this.state.mode.kind === "help" ? this.setMode(openHelpSearch(this.state.mode)) : this.narrowing.open();
      case "mark":
        return this.mark();
      case "visual":
        return this.visual();
      case "edit_description":
        return this.editor.edit();
      case "quick_add":
        return action.child ? this.quickAdd.openChild() : this.quickAdd.open();
      case "prompt":
        return this.prompts.open(action.prompt);
      case "status_picker":
        return this.actions.openPicker();
      case "set_status":
        return this.actions.setStatus(action.status);
      case "set_priority":
        return this.actions.setPriority(action.priority);
      case "set_energy":
        return this.actions.setEnergy(action.energy);
      case "clear_waiting":
        return this.actions.clearWaiting();
      case "archive_toggle":
        return this.actions.toggleArchive();
      case "delete":
        return this.actions.confirmDelete();
      case "undo":
        return this.actions.undo(false);
      case "redo":
        return this.actions.undo(true);
    }
  }

  /**
   * A navigation key: scrolls the help, or the detail pane when it has
   * focus (`scroll` maps the offset and the largest one to the new
   * offset), or else moves the list's selection.
   */
  private navigate(scroll: (offset: number, max: number) => number, list: (l: ListState, ids: readonly string[]) => Resolved): void {
    const { mode } = this.state;
    if (mode.kind === "help") {
      const max = Math.max(0, helpLines(this.state.keymap.bindings, mode.query).length - this.height);
      const { pending: _, ...rest } = mode;
      return this.setMode({ ...rest, scroll: clamp(scroll(mode.scroll, max), 0, max) });
    }
    if (mode.kind === "report") {
      const max = Math.max(0, mode.text.trimEnd().split("\n").length - this.height);
      return this.setMode({ ...mode, scroll: clamp(scroll(mode.scroll, max), 0, max) });
    }
    if (mode.kind === "suggestions") return this.suggestions.move(scroll(0, 1) > 0 ? 1 : -1);
    if (this.state.focus === "detail") {
      const id = this.selectedId();
      return this.ui.setState((s) => {
        const max = Math.max(0, s.detail.lines - this.detailHeight);
        const from = s.detail.id === id ? s.detail.scroll : 0;
        return { ...s, detail: { ...s.detail, id, scroll: clamp(scroll(from, max), 0, max) } };
      });
    }
    const cur = this.current();
    if (!cur || cur.snap.status !== "ready") return;
    const next = list(this.listState(cur.tab), cur.ids);
    this.setList(cur.tab, listOf(next));
    // V: the range follows the selection.
    const { visual } = this.state;
    if (visual) this.ui.setState((s) => ({ ...s, marks: rangeMarks(visual, cur.ids, next.index) }));
  }

  /** m: marks the selected Item, or unmarks it, and moves down (ending a V range, keeping its marks). */
  private mark(): void {
    const cur = this.current();
    const id = this.selectedId();
    if (!cur || id === undefined) return;
    this.ui.setState((s) => ({ ...s, visual: undefined, marks: toggleMark(s.marks, id) }));
    this.setList(cur.tab, listOf(move(this.listState(cur.tab), cur.ids, this.height, 1)));
  }

  /**
   * f: folds or unfolds the selected parent's subtasks; on a subtask
   * shown under its parent, folds the parent and selects it. Only where
   * the rows fold (not under `/` or on a search, which show every match).
   */
  private toggleFold(): void {
    const cur = this.current();
    const id = this.selectedId();
    if (!cur || id === undefined) return;
    if (!foldsIn(cur.tab, this.state.narrow?.shown)) return this.toast("info", "Every match is shown here: nothing folds");
    const rows = this.folded(cur.tab, cur.snap).rows;
    const at = rows.findIndex((r) => r.item.id === id);
    const row = rows[at];
    if (!row) return;
    if (row.kids) return this.setExpanded(row.open ? [] : [id], row.open ? [id] : []);
    if (!row.depth) return this.toast("info", "No subtasks here to fold");
    // The parent is the nearest row above, one level up.
    const parent = rows.slice(0, at).findLast((r) => r.depth === row.depth - 1);
    if (!parent) return;
    this.setExpanded([], [parent.item.id]);
    this.selectId(parent.item.id);
  }

  /** F: unfolds every parent in the tab, or, when every one is open already, folds them all. */
  private toggleFoldAll(): void {
    const cur = this.current();
    if (!cur || !foldsIn(cur.tab, this.state.narrow?.shown)) return;
    const heads = groupHeads(foldRows(cur.snap.items, { expanded: new Set(cur.snap.items.map((i) => i.id)), today: this.today(), fold: true }).rows);
    if (!heads.length) return this.toast("info", "No subtasks here to fold");
    const selected = this.selectedId();
    const allOpen = heads.every((id) => this.state.expanded.has(id));
    this.setExpanded(allOpen ? [] : heads, allOpen ? heads : []);
    // Folding hides rows: the selection goes up to the parent it was under.
    if (allOpen && selected !== undefined && !this.currentIds().includes(selected)) {
      const parents = new Map(cur.snap.items.map((i) => [i.id, i.parentId]));
      for (let p = parents.get(selected); p !== undefined; p = parents.get(p)) {
        if (this.currentIds().includes(p)) return this.selectId(p);
      }
    }
  }

  /** Expands `open` and collapses `close`, and saves the set (folds.json). */
  private setExpanded(open: readonly string[], close: readonly string[]): void {
    this.ui.setState((s) => {
      const expanded = new Set(s.expanded);
      for (const id of close) expanded.delete(id);
      // Re-added last, so the newest are the ones kept past MAX_EXPANDED.
      for (const id of open) {
        expanded.delete(id);
        expanded.add(id);
      }
      return { ...s, expanded };
    });
    this.folds.save(this.state.expanded);
    this.sync();
  }

  /** Unfolds `id` (A adding a subtask under it, so the new one shows). */
  expand(id: string): void {
    if (!this.state.expanded.has(id)) this.setExpanded([id], []);
  }

  /** V: starts marking the rows between here and the selection as it moves; V again ends it, keeping the marks. */
  private visual(): void {
    if (this.state.visual) return this.ui.setState((s) => ({ ...s, visual: undefined }));
    const cur = this.current();
    const id = this.selectedId();
    if (!cur || id === undefined) return;
    const visual = { anchorId: id, anchor: cur.ids.indexOf(id), base: this.state.marks };
    this.ui.setState((s) => ({ ...s, visual, marks: rangeMarks(visual, cur.ids, anchorIndex(visual, cur.ids)) }));
  }

  /**
   * esc in normal mode steps back one level per press (Decision 5): the
   * detail, then a V range (its marks kept), then the narrowing, then the
   * marks; on the Search tab with nothing else to undo, back to the tab it
   * was opened from.
   */
  private back(): void {
    const s = this.state;
    if (s.overlay.kind === "detail" || s.focus === "detail") return this.closeOverlay();
    if (s.visual) return this.ui.setState((st) => ({ ...st, visual: undefined }));
    if (s.narrow) return this.narrowing.clear();
    if (s.marks.size) return this.clearMarks();
    if (s.tab !== undefined && searchQuery(s.tab) !== undefined && s.search?.from !== undefined) this.switchTab(s.search.from);
  }

  /**
   * ctrl-z: stops the TUI as a shell job, the terminal handed back; fg
   * resumes it, redrawn, and the stream catches up. With no job control
   * nothing stops it, and it takes the terminal back at once.
   */
  private async suspendJob(): Promise<void> {
    const suspend = this.suspendTerminal;
    if (!suspend) return this.toast("info", "Cannot suspend here");
    let stopped = false;
    await suspend(async () => {
      stopped = await this.stopProcess();
    });
    if (!stopped) this.toast("info", "Cannot suspend: no job control here");
  }

  /** Focuses the detail pane: beside the list when wide, else as the full-screen overlay. */
  private openDetail(): void {
    if (this.selectedId() === undefined) return;
    const { columns, rows } = this.state.size;
    const wide = layout(columns, rows).wide;
    this.ui.setState((s) => ({ ...s, focus: "detail", overlay: wide ? s.overlay : { kind: "detail" } }));
  }

  private closeOverlay(): void {
    this.ui.setState((s) => ({ ...s, focus: "list", overlay: { kind: "none" } }));
  }

  /**
   * Goes to `tab`, with its own selection. The marks and the narrowing
   * belong to the tab left, and go; so does the Search tab, when left.
   */
  private switchTab(tab: TabId | undefined, search?: UiState["search"]): void {
    if (tab === undefined || (tab === this.state.tab && !search)) return;
    this.narrowing.release();
    this.ui.setState((s) => {
      const left = leftTab(s);
      // A new search starts from its first row.
      const lists = search && left.lists.has(tab) ? new Map([...left.lists].filter(([t]) => t !== tab)) : left.lists;
      return { ...s, ...left, lists, tab, focus: "list", overlay: { kind: "none" }, search };
    });
    this.sync();
  }

  /**
   * Goes to the saved view `id` (a view just created), waiting up to a
   * second for the change stream to bring it.
   */
  async goToView(id: string | undefined): Promise<void> {
    if (id === undefined) return;
    for (let waited = 0; !this.store.getSavedView(id) && waited < 1_000; waited += 20) await new Promise((r) => setTimeout(r, 20));
    if (this.store.getSavedView(id)) this.switchTab(id);
  }

  /** The tabs, in order: the views, then the Search tab while open. */
  private tabs(): TabId[] {
    const { search } = this.state;
    return [...this.store.getViews().views.map((v) => v.id), ...(search ? [searchTab(search.query)] : [])];
  }

  private clearToast(): void {
    if (this.toastTimer) clearTimeout(this.toastTimer);
    this.toastTimer = undefined;
    this.ui.setState((s) => ({ ...s, toast: undefined }));
  }
}

/** What leaving a tab clears: its marks, its V range and its narrowing; a Search tab's selection too, as the tab closes. */
function leftTab(s: UiState): Pick<UiState, "lists" | "marks" | "visual" | "narrow"> {
  const lists = s.tab !== undefined && searchQuery(s.tab) !== undefined ? new Map([...s.lists].filter(([t]) => t !== s.tab)) : s.lists;
  return { lists, marks: noMarks, visual: undefined, narrow: undefined };
}
