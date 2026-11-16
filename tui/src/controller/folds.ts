// The parents the person expanded (f, F; design 2.2), kept across runs in
// <state dir>/folds.json: {"expanded": [ids, oldest first]}. Read once at
// start; written a moment after a change, beside the file and renamed into
// place. This machine's TUI alone reads it. A missing or unreadable file
// is an empty one: folding is a convenience, never a reason not to start.

import { mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { join } from "node:path";

/** The files folds.json needs (tests replace them). */
export interface FoldsFs {
  readFileSync(path: string, encoding: "utf8"): string;
  writeFileSync(path: string, text: string): void;
  renameSync(from: string, to: string): void;
  mkdirSync(path: string, opts: { recursive: true }): unknown;
}

const nodeFs: FoldsFs = { readFileSync, writeFileSync, renameSync, mkdirSync };

/** A FoldsFs in memory, for tests and --smoke: never the person's own folds.json. */
export function memoryFoldsFs(files = new Map<string, string>()): FoldsFs & { files: Map<string, string> } {
  return {
    files,
    readFileSync: (path) => {
      const text = files.get(path);
      if (text === undefined) throw Object.assign(new Error(`ENOENT: ${path}`), { code: "ENOENT" });
      return text;
    },
    writeFileSync: (path, text) => void files.set(path, text),
    renameSync: (from, to) => {
      const text = files.get(from);
      if (text === undefined) throw new Error(`ENOENT: ${from}`);
      files.delete(from);
      files.set(to, text);
    },
    mkdirSync: () => undefined,
  };
}

/** The most ids kept; the oldest go first. */
export const MAX_EXPANDED = 1000;

/** How long after a change folds.json is written, so a run of f writes once. */
export const SAVE_DELAY_MS = 500;

/** Reads, and writes a while after each change, the expanded parents. */
export class FoldsFile {
  private timer: ReturnType<typeof setTimeout> | undefined;
  private pending: readonly string[] | undefined;

  constructor(
    private readonly dir: () => string,
    private readonly fs: FoldsFs = nodeFs,
    private readonly delayMs = SAVE_DELAY_MS,
  ) {}

  private get path(): string {
    return join(this.dir(), "folds.json");
  }

  /** The ids saved, oldest first; none when there is no file or it is not ours. */
  load(): string[] {
    try {
      const data: unknown = JSON.parse(this.fs.readFileSync(this.path, "utf8"));
      const ids = (data as { expanded?: unknown } | null)?.expanded;
      return Array.isArray(ids) ? ids.filter((id): id is string => typeof id === "string").slice(-MAX_EXPANDED) : [];
    } catch {
      return [];
    }
  }

  /** Saves `ids` (oldest first) a moment from now, replacing a save that has not run yet. */
  save(ids: Iterable<string>): void {
    this.pending = [...ids].slice(-MAX_EXPANDED);
    if (this.timer) clearTimeout(this.timer);
    this.timer = setTimeout(() => this.flush(), this.delayMs);
  }

  /** Writes a pending save now (at quit). A failure is dropped: the next save tries again. */
  flush(): void {
    if (this.timer) clearTimeout(this.timer);
    this.timer = undefined;
    const ids = this.pending;
    if (!ids) return;
    this.pending = undefined;
    try {
      this.fs.mkdirSync(this.dir(), { recursive: true });
      const tmp = `${this.path}.tmp`;
      this.fs.writeFileSync(tmp, `${JSON.stringify({ expanded: ids })}\n`);
      this.fs.renameSync(tmp, this.path);
    } catch {
      // A read-only or full disk: the folds still work for this run.
    }
  }
}
