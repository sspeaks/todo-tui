// space a and :claude: Claude Code, interactive, in a tmux or Rex pane split
// off the TUI's own, asked to help address the selected Item. The new pane
// takes the focus and the TUI carries on beside it; the conversation is
// the person's own (their `claude`, their MCP servers), so Claude reads
// the Item through `todo mcp` by its short id. Nothing is written here.

import { spawn } from "node:child_process";
import { accessSync, constants } from "node:fs";
import { delimiter, isAbsolute, join } from "node:path";
import { shortId } from "../format/item.js";
import type { Controller } from "./controller.js";

/** Runs `argv[0] argv[1…]` (tmux or rex); rejects with what it said when it fails (tests replace it). */
export type PaneRunner = (argv: readonly string[]) => Promise<void>;

/** What the pane needs from the environment the TUI runs in. */
export interface PaneEnv {
  /** $TMUX_PANE: the pane the TUI runs in, unset outside tmux. */
  readonly pane: string | undefined;
  /** $REX_BLOCK: the Rex pane the TUI runs in, unset outside Rex. tmux wins when both are set: it is the nearer pane. */
  readonly rexBlock: string | undefined;
  /** Where Claude starts: the TUI's working directory. */
  readonly cwd: string;
  /** The claude binary's path, or undefined when there is none on $PATH. */
  readonly claude: string | undefined;
  /** TODO_TUI_HOME, passed on so that Claude's `todo mcp` reaches this daemon. */
  readonly todoTuiHome: string | undefined;
}

/** The prompt Claude starts with. */
export const addressPrompt = (id: string): string => `Help me address todo item ${shortId(id)}`;

/** The first executable `name` on `path`. */
export function which(name: string, path: string | undefined = process.env.PATH): string | undefined {
  for (const dir of (path ?? "").split(delimiter)) {
    if (!dir || !isAbsolute(dir)) continue;
    const file = join(dir, name);
    try {
      accessSync(file, constants.X_OK);
      return file;
    } catch {
      // Not here.
    }
  }
  return undefined;
}

const processEnv = (): PaneEnv => ({
  pane: process.env.TMUX ? process.env.TMUX_PANE : undefined,
  rexBlock: process.env.REX_BLOCK || undefined,
  cwd: process.cwd(),
  claude: which("claude"),
  todoTuiHome: process.env.TODO_TUI_HOME || undefined,
});

/**
 * tmux's arguments: split the TUI's pane side by side and run claude in the
 * new one. The binary and the prompt go as separate arguments, so tmux runs
 * them without a shell and the title needs no quoting.
 */
export function splitArgs(env: PaneEnv & { claude: string; pane: string }, prompt: string): string[] {
  return [
    "split-window",
    "-h",
    "-t",
    env.pane,
    "-c",
    env.cwd,
    ...(env.todoTuiHome !== undefined ? ["-e", `TODO_TUI_HOME=${env.todoTuiHome}`] : []),
    "--",
    env.claude,
    prompt,
  ];
}

/**
 * rex's arguments: split the TUI's block, the new one on its right, and run
 * claude there. Rex starts it in the login shell's environment, as a new
 * terminal would have, with TODO_TUI_HOME set over it.
 */
export function rexSplitArgs(env: PaneEnv & { claude: string; rexBlock: string }, prompt: string): string[] {
  return [
    "split",
    "-b",
    env.rexBlock,
    "--split=right",
    "-c",
    env.cwd,
    ...(env.todoTuiHome !== undefined ? ["--env", `TODO_TUI_HOME=${env.todoTuiHome}`] : []),
    "--",
    env.claude,
    prompt,
  ];
}

/** The command that opens the pane: tmux inside tmux, else rex inside Rex, else none. */
export function paneCommand(env: PaneEnv & { claude: string }, prompt: string): string[] | undefined {
  if (env.pane !== undefined) return ["tmux", ...splitArgs({ ...env, pane: env.pane }, prompt)];
  if (env.rexBlock !== undefined) return ["rex", ...rexSplitArgs({ ...env, rexBlock: env.rexBlock }, prompt)];
  return undefined;
}

/** `tmux args…` or `rex args…`, waited for: both exit once the pane is made. */
export const systemPane: PaneRunner = ([bin, ...args]) =>
  new Promise((resolve, reject) => {
    const child = spawn(bin!, args, { stdio: ["ignore", "ignore", "pipe"] });
    let stderr = "";
    child.stderr.on("data", (chunk: Buffer) => (stderr += chunk.toString("utf8")));
    child.once("error", (err) => reject(new Error(`${bin}: ${err.message}`)));
    child.once("exit", (code) => (code === 0 ? resolve() : reject(new Error(stderr.trim() || `${bin} exited ${code}`))));
  });

export class ClaudePane {
  constructor(
    private readonly c: Controller,
    private readonly run: PaneRunner = systemPane,
    private readonly env: () => PaneEnv = processEnv,
  ) {}

  /** space a on the selected Item: Claude in a pane beside the TUI. */
  async open(): Promise<void> {
    const id = this.c.target(false)?.ids[0];
    if (id === undefined) return;
    const prompt = addressPrompt(id);
    const env = this.env();
    if (env.pane === undefined && env.rexBlock === undefined) return this.c.toast("info", `Not in tmux or Rex: run claude "${prompt}"`);
    if (env.claude === undefined) return this.c.failed("No claude on $PATH: install Claude Code");
    const argv = paneCommand({ ...env, claude: env.claude }, prompt)!;
    try {
      await this.run(argv);
    } catch (err) {
      return this.c.failed(`Could not open a pane (${err instanceof Error ? err.message : String(err)})`);
    }
    this.c.toast("info", `Claude is on ${shortId(id)} in the pane beside`);
  }
}
