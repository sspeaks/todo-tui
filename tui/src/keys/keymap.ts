// The keymap (design 2.5, plan Decision 5): one declarative table with
// stable snake_case action ids, which M6's overrides will name. The
// dispatcher compiles it to a trie per mode and the help overlay is
// generated from it, so the two cannot disagree.

import { Energy, Priority, Status } from "@todo-tui/client";
import type { KeyToken } from "./tokenize.js";

export type PromptKind = "title" | "labels" | "due" | "defer" | "waiting" | "repeat" | "meeting" | "promote" | "link";

export type Action =
  | { type: "move"; by: 1 | -1 }
  | { type: "top" }
  | { type: "bottom" }
  | { type: "half_page"; dir: 1 | -1 }
  | { type: "view"; position: number }
  | { type: "view_step"; by: 1 | -1 }
  | { type: "focus_toggle" }
  | { type: "open_detail" }
  | { type: "back" }
  | { type: "help" }
  | { type: "command" }
  | { type: "quit" }
  | { type: "suspend" }
  | { type: "narrow" }
  | { type: "toggle_fold" }
  | { type: "toggle_fold_all" }
  | { type: "quick_add"; child: boolean }
  | { type: "prompt"; prompt: PromptKind }
  | { type: "edit_description" }
  | { type: "set_priority"; priority: Priority }
  | { type: "set_energy"; energy: Energy }
  | { type: "status_picker" }
  | { type: "set_status"; status: Status }
  | { type: "clear_waiting" }
  | { type: "archive_toggle" }
  | { type: "delete" }
  | { type: "mark" }
  | { type: "visual" }
  | { type: "undo" }
  | { type: "redo" }
  | { type: "help_close" }
  | { type: "copy_report" }
  | { type: "open_remote" }
  | { type: "sync_now" }
  | { type: "suggestions" }
  | { type: "refine" }
  | { type: "claude_pane" }
  | { type: "suggestion_toggle" }
  | { type: "suggestion_apply" }
  | { type: "suggestion_reject" }
  | { type: "suggestion_answer" };

/** The modes with a keymap; the text modes (command, quick-add, prompts, search) take their keys from the line editor. */
export type KeymapMode = "normal" | "help" | "report" | "suggestions";

export type Section = "Navigation" | "Views" | "Items" | "Marks" | "Undo" | "Claude" | "App" | "Help" | "Report" | "Suggestions";

export interface Binding {
  /** Stable snake_case id, e.g. "set_priority_1". */
  readonly id: string;
  /** Alternative key sequences, the tokens of each separated by spaces: "j", "g g", "ctrl+d". */
  readonly keys: readonly string[];
  readonly action: Action;
  /** The modes it is bound in (default normal). */
  readonly modes?: readonly KeymapMode[];
  /** With marks in the tab, it acts on every marked Item (Decision 8). */
  readonly markAware?: boolean;
  readonly section: Section;
  readonly help: string;
  /** Help lists bindings that share this key label once, under it ("1–9"). */
  readonly helpKeys?: string;
  /** Whether it can run now: help leaves it out otherwise, and pressing it says so. */
  readonly available?: () => boolean;
}

const priorities: readonly [string, Priority][] = [
  ["1", Priority.HIGHEST],
  ["2", Priority.HIGH],
  ["3", Priority.MEDIUM],
  ["4", Priority.LOW],
  ["5", Priority.LOWEST],
];

const energies: readonly [string, string, Energy][] = [
  ["l", "low", Energy.LOW],
  ["m", "medium", Energy.MEDIUM],
  ["h", "high", Energy.HIGH],
];

export const BINDINGS: readonly Binding[] = [
  { id: "move_down", keys: ["j", "down"], action: { type: "move", by: 1 }, section: "Navigation", help: "Next row (detail focused: scroll)" },
  { id: "move_up", keys: ["k", "up"], action: { type: "move", by: -1 }, section: "Navigation", help: "Previous row (detail focused: scroll)" },
  { id: "top", keys: ["g g", "home"], action: { type: "top" }, section: "Navigation", help: "First row" },
  { id: "bottom", keys: ["G", "end"], action: { type: "bottom" }, section: "Navigation", help: "Last row" },
  { id: "half_page_down", keys: ["ctrl+d", "pagedown"], action: { type: "half_page", dir: 1 }, section: "Navigation", help: "Half a page down" },
  { id: "half_page_up", keys: ["ctrl+u", "pageup"], action: { type: "half_page", dir: -1 }, section: "Navigation", help: "Half a page up" },
  { id: "focus_toggle", keys: ["tab"], action: { type: "focus_toggle" }, section: "Navigation", help: "Focus list ↔ detail" },
  { id: "open_detail", keys: ["enter"], action: { type: "open_detail" }, section: "Navigation", help: "Open the detail" },
  { id: "toggle_fold", keys: ["f"], action: { type: "toggle_fold" }, section: "Navigation", help: "Fold or unfold this parent's subtasks (on a subtask: fold its parent)" },
  { id: "toggle_fold_all", keys: ["F"], action: { type: "toggle_fold_all" }, section: "Navigation", help: "Unfold every parent here, or fold them all if all are open" },
  { id: "back", keys: ["esc"], action: { type: "back" }, section: "Navigation", help: "Back: close the detail, end V, clear /, the marks" },
  ...Array.from({ length: 9 }, (_, i): Binding => ({
    id: `view_${i + 1}`,
    keys: [String(i + 1)],
    action: { type: "view", position: i + 1 },
    section: "Views",
    help: "Go to view N",
    helpKeys: "1–9",
  })),
  { id: "view_prev", keys: ["[", "h"], action: { type: "view_step", by: -1 }, section: "Views", help: "Previous view" },
  { id: "view_next", keys: ["]", "l"], action: { type: "view_step", by: 1 }, section: "Views", help: "Next view" },
  { id: "narrow", keys: ["/"], action: { type: "narrow" }, section: "Views", help: "Narrow this view (enter keeps, esc clears)" },

  { id: "quick_add", keys: ["a"], action: { type: "quick_add", child: false }, section: "Items", help: "Quick-add" },
  { id: "quick_add_child", keys: ["A"], action: { type: "quick_add", child: true }, section: "Items", help: "Quick-add a subtask of this Item" },
  { id: "edit_title", keys: ["i"], action: { type: "prompt", prompt: "title" }, section: "Items", help: "Edit the title" },
  { id: "edit_description", keys: ["E"], action: { type: "edit_description" }, section: "Items", help: "Edit the description in $EDITOR" },
  ...priorities.map(
    ([key, priority]): Binding => ({
      id: `set_priority_${key}`,
      keys: [`p ${key}`],
      action: { type: "set_priority", priority },
      markAware: true,
      section: "Items",
      help: "Set the priority",
      helpKeys: "p1–p5",
    }),
  ),
  { id: "clear_priority", keys: ["p 0"], action: { type: "set_priority", priority: Priority.NONE }, markAware: true, section: "Items", help: "Clear the priority" },
  ...energies.map(
    ([key, name, energy]): Binding => ({
      id: `set_energy_${name}`,
      keys: [`e ${key}`],
      action: { type: "set_energy", energy },
      markAware: true,
      section: "Items",
      help: "Set the energy: low, medium, high",
      helpKeys: "el em eh",
    }),
  ),
  { id: "clear_energy", keys: ["e 0"], action: { type: "set_energy", energy: Energy.NONE }, markAware: true, section: "Items", help: "Clear the energy" },
  { id: "set_due", keys: ["^"], action: { type: "prompt", prompt: "due" }, markAware: true, section: "Items", help: "Set the due date" },
  { id: "set_repeat", keys: ["@"], action: { type: "prompt", prompt: "repeat" }, markAware: true, section: "Items", help: "Set or stop the repeat rule" },
  { id: "defer", keys: ["D"], action: { type: "prompt", prompt: "defer" }, markAware: true, section: "Items", help: "Defer until…" },
  { id: "set_waiting", keys: ["w"], action: { type: "prompt", prompt: "waiting" }, markAware: true, section: "Items", help: "Waiting on…" },
  { id: "clear_waiting", keys: ["W"], action: { type: "clear_waiting" }, markAware: true, section: "Items", help: "Clear waiting" },
  { id: "set_status", keys: ["s"], action: { type: "status_picker" }, markAware: true, section: "Items", help: "Set the status" },
  { id: "mark_done", keys: ["x"], action: { type: "set_status", status: Status.DONE }, markAware: true, section: "Items", help: "Mark done" },
  { id: "mark_cancelled", keys: ["X"], action: { type: "set_status", status: Status.CANCELLED }, markAware: true, section: "Items", help: "Mark cancelled" },
  { id: "edit_labels", keys: ["t"], action: { type: "prompt", prompt: "labels" }, markAware: true, section: "Items", help: "Edit the labels" },
  { id: "toggle_archive", keys: ["z"], action: { type: "archive_toggle" }, markAware: true, section: "Items", help: "Archive / unarchive" },
  { id: "open_remote", keys: ["o"], action: { type: "open_remote" }, section: "Items", help: "Open its Jira issue in the browser" },
  { id: "promote", keys: ["P"], action: { type: "prompt", prompt: "promote" }, section: "Items", help: "Make it a Jira issue (the project to create in)" },
  { id: "link_issue", keys: ["L"], action: { type: "prompt", prompt: "link" }, section: "Items", help: "Link it to a Jira issue by key" },
  { id: "schedule_meeting", keys: ["M"], action: { type: "prompt", prompt: "meeting" }, markAware: true, section: "Items", help: "Schedule a Teams meeting about it (Teams opens, prefilled)" },
  { id: "delete", keys: ["d d"], action: { type: "delete" }, markAware: true, section: "Items", help: "Delete (confirm)" },

  { id: "mark", keys: ["m"], action: { type: "mark" }, section: "Marks", help: "Mark / unmark, and move down" },
  { id: "visual_mark", keys: ["V"], action: { type: "visual" }, section: "Marks", help: "Mark a range as you move; V or esc ends it" },

  { id: "undo", keys: ["u"], action: { type: "undo" }, section: "Undo", help: "Undo" },
  { id: "redo", keys: ["ctrl+r"], action: { type: "redo" }, section: "Undo", help: "Redo" },

  { id: "command", keys: [":"], action: { type: "command" }, section: "App", help: "Command line" },
  { id: "sync_now", keys: ["g s"], action: { type: "sync_now" }, section: "App", help: "Sync with Jira now" },
  { id: "suggestions", keys: ["S"], action: { type: "suggestions" }, section: "App", help: "Suggestions: what Jira or Claude left to review" },
  { id: "refine", keys: ["space r"], action: { type: "refine" }, markAware: true, section: "Claude", help: "Ask Claude to refine it (proposals land in S)" },
  { id: "claude_pane", keys: ["space a"], action: { type: "claude_pane" }, section: "Claude", help: "Claude Code in a tmux or Rex pane beside, to help address it" },
  { id: "help", keys: ["?", "fkey"], action: { type: "help" }, section: "App", help: "This help" },
  { id: "quit", keys: ["q", "ctrl+c"], action: { type: "quit" }, section: "App", help: "Quit" },
  { id: "suspend", keys: ["ctrl+z"], action: { type: "suspend" }, section: "App", help: "Suspend to the shell (fg resumes)" },

  // In help, the navigation actions scroll it, and narrow searches it.
  { id: "help_down", keys: ["j", "down"], action: { type: "move", by: 1 }, modes: ["help"], section: "Help", help: "Scroll down" },
  { id: "help_up", keys: ["k", "up"], action: { type: "move", by: -1 }, modes: ["help"], section: "Help", help: "Scroll up" },
  { id: "help_half_page_down", keys: ["ctrl+d", "pagedown", "space"], action: { type: "half_page", dir: 1 }, modes: ["help"], section: "Help", help: "Half a page down" },
  { id: "help_half_page_up", keys: ["ctrl+u", "pageup"], action: { type: "half_page", dir: -1 }, modes: ["help"], section: "Help", help: "Half a page up" },
  { id: "help_top", keys: ["g g", "home"], action: { type: "top" }, modes: ["help"], section: "Help", help: "Top" },
  { id: "help_bottom", keys: ["G", "end"], action: { type: "bottom" }, modes: ["help"], section: "Help", help: "Bottom" },
  { id: "help_search", keys: ["/"], action: { type: "narrow" }, modes: ["help"], section: "Help", help: "Search the help (enter keeps, esc clears)" },
  { id: "help_close", keys: ["esc", "q", "?", "fkey", "ctrl+c"], action: { type: "help_close" }, modes: ["help"], section: "Help", help: "Close" },

  // :l48's panel (design 6.6).
  { id: "report_down", keys: ["j", "down"], action: { type: "move", by: 1 }, modes: ["report"], section: "Report", help: "Scroll down" },
  { id: "report_up", keys: ["k", "up"], action: { type: "move", by: -1 }, modes: ["report"], section: "Report", help: "Scroll up" },
  { id: "report_copy", keys: ["y"], action: { type: "copy_report" }, modes: ["report"], section: "Report", help: "Copy the report" },
  { id: "report_close", keys: ["esc", "q", "ctrl+c"], action: { type: "help_close" }, modes: ["report"], section: "Report", help: "Close" },

  // The Suggestions pane (design 2.6).
  { id: "suggestion_down", keys: ["j", "down"], action: { type: "move", by: 1 }, modes: ["suggestions"], section: "Suggestions", help: "Next row" },
  { id: "suggestion_up", keys: ["k", "up"], action: { type: "move", by: -1 }, modes: ["suggestions"], section: "Suggestions", help: "Previous row" },
  { id: "suggestion_toggle", keys: ["enter", "space"], action: { type: "suggestion_toggle" }, modes: ["suggestions"], section: "Suggestions", help: "Tick or untick (a heading: all its changes)" },
  { id: "suggestion_apply", keys: ["ctrl+s"], action: { type: "suggestion_apply" }, modes: ["suggestions"], section: "Suggestions", help: "Apply what is ticked" },
  { id: "suggestion_reject", keys: ["r"], action: { type: "suggestion_reject" }, modes: ["suggestions"], section: "Suggestions", help: "Reject the Suggestion: Jira's value stays" },
  { id: "suggestion_answer", keys: ["a"], action: { type: "suggestion_answer" }, modes: ["suggestions"], section: "Suggestions", help: "Answer Claude's questions: Claude asks again with them" },
  { id: "suggestion_command", keys: [":"], action: { type: "command" }, modes: ["suggestions"], section: "Suggestions", help: "Command line (:w applies)" },
  { id: "suggestion_close", keys: ["esc", "q", "S", "ctrl+c"], action: { type: "help_close" }, modes: ["suggestions"], section: "Suggestions", help: "Close" },
];

export const isAvailable = (b: Binding): boolean => b.available?.() ?? true;

export const bindingModes = (b: Binding): readonly KeymapMode[] => b.modes ?? ["normal"];

/** A binding's key sequences as tokens. */
export const sequences = (b: Binding): KeyToken[][] => b.keys.map((k) => k.split(" "));
