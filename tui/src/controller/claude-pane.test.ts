import { afterEach, describe, expect, it, vi } from "vitest";
import { fakeDaemon, item } from "../fake.test-util.js";
import { type PaneEnv, addressPrompt, splitArgs } from "./claude-pane.js";
import { setup, stopControllers } from "./setup.test-util.js";

afterEach(async () => {
  await stopControllers();
});

const inTmux: PaneEnv = { pane: "%5", cwd: "/work", claude: "/bin/claude", todoTuiHome: undefined };

describe("space a and :claude", () => {
  it("splits the TUI's pane and starts claude asking about the selected Item, writing nothing", async () => {
    const calls: (readonly string[])[] = [];
    const fd = fakeDaemon([item("Plan the offsite"), item("budget")]);
    const t = await setup(fd, { controller: { tmux: async (a) => void calls.push(a), paneEnv: () => inTmux } });
    const id = t.byTitle("budget")!.id;
    await t.c.press("j<space>a");
    await vi.waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0]).toEqual(["split-window", "-h", "-t", "%5", "-c", "/work", "--", "/bin/claude", `Help me address todo item ${id.slice(-8)}`]);
    expect(t.toast()).toBe(`Claude is on ${id.slice(-8)} in the pane beside`);
    await t.c.press("k:claude<enter>");
    await vi.waitFor(() => expect(calls).toHaveLength(2));
    expect(calls[1]?.at(-1)).toBe(addressPrompt(t.byTitle("Plan the offsite")!.id));
    expect(t.userOps()).toEqual([]);
  });

  it("outside tmux says how to ask by hand, and with no claude says so", async () => {
    const calls: (readonly string[])[] = [];
    let env: PaneEnv = { ...inTmux, pane: undefined };
    const t = await setup(fakeDaemon([item("a")]), { controller: { tmux: async (a) => void calls.push(a), paneEnv: () => env } });
    const short = t.byTitle("a")!.id.slice(-8);
    await t.c.press("<space>a");
    await vi.waitFor(() => expect(t.toast()).toBe(`Not in tmux: run claude "Help me address todo item ${short}"`));
    env = { ...inTmux, claude: undefined };
    await t.c.press("<space>a");
    await vi.waitFor(() => expect(t.toast()).toBe("No claude on $PATH: install Claude Code"));
    expect(calls).toEqual([]);
  });

  it("says what tmux said when the split fails", async () => {
    const t = await setup(fakeDaemon([item("a")]), {
      controller: { tmux: async () => Promise.reject(new Error("no space for new pane")), paneEnv: () => inTmux },
    });
    await t.c.press("<space>a");
    await vi.waitFor(() => expect(t.toast()).toBe("Could not open a pane (no space for new pane)"));
  });

  it("does nothing on an empty view", async () => {
    const calls: (readonly string[])[] = [];
    const t = await setup(fakeDaemon([]), { controller: { tmux: async (a) => void calls.push(a), paneEnv: () => inTmux } });
    await t.c.press("<space>a");
    expect(calls).toEqual([]);
  });
});

describe("splitArgs", () => {
  it("passes TODO_TUI_HOME on, so that Claude's todo mcp reaches the same daemon", () => {
    expect(splitArgs({ ...inTmux, pane: "%1", claude: "/bin/claude", todoTuiHome: "/tmp/tt" }, "p")).toEqual([
      "split-window",
      "-h",
      "-t",
      "%1",
      "-c",
      "/work",
      "-e",
      "TODO_TUI_HOME=/tmp/tt",
      "--",
      "/bin/claude",
      "p",
    ]);
  });
});
