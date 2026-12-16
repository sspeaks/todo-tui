// space a and :claude: Claude Code, interactive, in a tmux pane split off
// the TUI's own, asked to help address the selected Item. The new pane
// takes the focus and the TUI carries on beside it; the conversation is
// the person's own (their `claude`, their MCP servers), so Claude reads
// the Item through `todo mcp` by its short id. Nothing is written here.

import { spawn } from "node:child_process";
import { accessSync, constants } from "node:fs";
import { delimiter, isAbsolute, join } from "node:path";
import { shortId } from "../format/item.js";
import type { Controller } from "./controller.js";

/** Runs `tmux args…`; rejects with what tmux said when it fails (tests replace it). */
export type TmuxRunner = (args: readonly string[]) => Promise<void>;

/** What the pane needs from the environment the TUI runs in. */
export interface PaneEnv {
  /** $TMUX_PANE: the pane the TUI runs in, unset outside tmux. */
  readonly pane: string | undefined;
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

/** `tmux args…`, waited for: tmux exits once the pane is made. */
export const systemTmux: TmuxRunner = (args) =>
  new Promise((resolve, reject) => {
    const child = spawn("tmux", [...args], { stdio: ["ignore", "ignore", "pipe"] });
    let stderr = "";
    child.stderr.on("data", (chunk: Buffer) => (stderr += chunk.toString("utf8")));
    child.once("error", (err) => reject(new Error(`tmux: ${err.message}`)));
    child.once("exit", (code) => (code === 0 ? resolve() : reject(new Error(stderr.trim() || `tmux exited ${code}`))));
  });

export class ClaudePane {
  constructor(
    private readonly c: Controller,
    private readonly tmux: TmuxRunner = systemTmux,
    private readonly env: () => PaneEnv = processEnv,
  ) {}

  /** space a on the selected Item: Claude in a pane beside the TUI. */
  async open(): Promise<void> {
    const id = this.c.target(false)?.ids[0];
    if (id === undefined) return;
    const prompt = addressPrompt(id);
    const env = this.env();
    if (env.pane === undefined) return this.c.toast("info", `Not in tmux: run claude "${prompt}"`);
    if (env.claude === undefined) return this.c.failed("No claude on $PATH: install Claude Code");
    try {
      await this.tmux(splitArgs({ ...env, pane: env.pane, claude: env.claude }, prompt));
    } catch (err) {
      return this.c.failed(`Could not open a pane (${err instanceof Error ? err.message : String(err)})`);
    }
    this.c.toast("info", `Claude is on ${shortId(id)} in the pane beside`);
  }
}
