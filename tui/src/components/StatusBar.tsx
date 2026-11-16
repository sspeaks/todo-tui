import { type ConnectionSnapshot, type SyncStatus, useConnection, useSuggestions, useSyncStatus, useUndoState } from "@todo-tui/client";
import { Box, Text } from "ink";
import { useEffect, useMemo, useState } from "react";
import { stateColor, stateWord } from "../controller/sync.js";
import { displayWidth, singleLine, truncate } from "../format/text.js";
import { helpLines, searchWords } from "../keys/help.js";
import { keyFor, keyPair } from "../keys/overrides.js";
import { sequenceLabel } from "../keys/tokenize.js";
import type { UiState } from "../state/types.js";
import { tabQuery } from "../state/tabs.js";
import { useController, useOptionalView, useUi } from "./hooks.js";

const describe = (err: unknown) => (err instanceof Error ? err.message : String(err));

/** "● live", or "◌ reconnecting (3)". */
function connectionState({ state, attempt }: ConnectionSnapshot): string {
  if (state === "live") return "● live";
  const tries = state === "reconnecting" && attempt > 1 ? ` (${attempt})` : "";
  return `◌ ${state}${tries}`;
}

/** Why it is not live, when known. */
const connectionError = ({ state, error }: ConnectionSnapshot): string =>
  state !== "live" && error !== undefined ? ` · ${singleLine(describe(error))}` : "";

function modeLabel(s: UiState): string {
  switch (s.mode.kind) {
    case "normal":
      if (s.focus === "detail") return "DETAIL";
      return s.visual ? "VISUAL" : "NORMAL";
    case "help":
      return "HELP";
    case "report":
      return "L48";
    case "suggestions":
      return "SUGGESTIONS";
    case "command":
      return "COMMAND";
    case "answer":
      return "ANSWER";
    case "quickAdd":
      return "ADD";
    case "prompt":
    case "query":
      return "EDIT";
    case "picker":
      return "STATUS";
    case "confirm":
      return "CONFIRM";
    case "search":
      return "SEARCH";
  }
}

/** "? help" for the key the keymap in effect binds `id` to; empty when it binds none. */
function hint(s: UiState, id: string, text: string): string {
  const key = keyFor(s.keymap.bindings, id, sequenceLabel);
  return key ? `${key} ${text}` : "";
}

/** "j/k scroll" for a down and an up action. */
function pair(s: UiState, down: string, up: string, text: string): string {
  const keys = keyPair(s.keymap.bindings, down, up, sequenceLabel);
  return keys ? `${keys} ${text}` : "";
}

const joined = (...parts: string[]) => parts.filter(Boolean).join(" · ");

/** The keys for the mode in effect; `asks`: a Suggestion with Claude's questions waits (a answers them). */
function hints(s: UiState, asks: boolean): string {
  switch (s.mode.kind) {
    case "help":
      if (s.mode.line) return "enter keep · esc clear";
      return joined(pair(s, "help_down", "help_up", "scroll"), hint(s, "help_search", "search"), hint(s, "help_close", "close"));
    case "report":
      return joined(hint(s, "report_copy", "copy"), pair(s, "report_down", "report_up", "scroll"), hint(s, "report_close", "close"));
    case "suggestions":
      return joined(
        hint(s, "suggestion_toggle", "tick"),
        hint(s, "suggestion_apply", "apply"),
        asks ? hint(s, "suggestion_answer", "answer") : "",
        hint(s, "suggestion_reject", "reject"),
        hint(s, "suggestion_close", "close"),
      );
    case "command":
      return "enter run · tab complete · esc cancel";
    case "answer":
      return s.mode.answers.length + 1 < s.mode.questions.length ? "enter next · empty skips · esc cancel" : "enter send · empty skips · esc cancel";
    case "quickAdd":
      return "enter add · enter on empty closes · esc discard";
    case "prompt":
      return s.mode.prompt === "waiting" ? "enter save · tab complete · esc cancel" : "enter save · esc cancel";
    case "picker":
      return "letter or j/k enter · esc cancel";
    case "confirm":
      return "y yes · any other key no";
    case "search":
      return "enter keep · esc clear";
    case "query":
      return "enter save · esc cancel";
    default:
      if (s.visual) return "move to mark · V or esc ends";
      return s.focus === "detail"
        ? joined(pair(s, "move_down", "move_up", "scroll"), hint(s, "back", "back"), hint(s, "quit", "quit"))
        : joined(hint(s, "help", "help"), hint(s, "command", "command"), hint(s, "quit", "quit"));
  }
}

/** "3 marked", or "3 marked (1 hidden)" while `/` or a folded parent hides some. */
function marksLabel(marks: ReadonlySet<string>, shown: readonly string[]): string {
  if (!marks.size) return "";
  const hidden = marks.size - shown.filter((id) => marks.has(id)).length;
  return `${marks.size} marked${hidden ? ` (${hidden} hidden)` : ""}`;
}

/**
 * "⇅ work-jira 2m" for each synced instance, with its colour; "↑3" while
 * pushes wait, "!1" when Jira refused one (design 2.2, 5.11). A refusal
 * is red: it waits for the person.
 */
function syncLabels(all: ReadonlyMap<string, SyncStatus>, now: Date): { id: string; text: string; color: "red" | "yellow" | undefined }[] {
  return [...all.values()].map((s) => {
    const outbox = [s.pendingOps ? `↑${s.pendingOps}` : "", s.failedOps ? `!${s.failedOps}` : ""].filter(Boolean).join(" ");
    const text = `⇅ ${truncate(singleLine(s.instanceId), 16)} ${stateWord(s, now)}${outbox ? ` ${outbox}` : ""}`;
    return { id: s.instanceId, text, color: s.failedOps ? "red" : stateColor(s.state) };
  });
}

/** The controller's clock, re-read every 30 s so that "2m" ages. */
function useClock(now: () => Date): Date {
  const [at, setAt] = useState(now);
  useEffect(() => {
    const t = setInterval(() => setAt(now()), 30_000);
    t.unref?.();
    return () => clearInterval(t);
  }, [now]);
  return at;
}

/**
 * Mode · connection · ⇅ sync (↑ waiting, ! refused) · ✦ Suggestions · saving… · marks · pending prefix · the narrowing ·
 * the undo hint, and the keys for this mode on the right. The undo hint
 * and the error detail are cut first; the key hints give way when the
 * essentials would not fit beside them.
 */
export function StatusBar({ width }: { width: number }) {
  const controller = useController();
  const state = useUi((s) => s);
  const connection = useConnection();
  const undo = useUndoState().undo;
  const clock = useClock(controller.now);
  const syncs = syncLabels(useSyncStatus(), clock);
  const open = useSuggestions().suggestions;
  const waiting = open.length;
  const asks = open.some((s) => s.questions.length > 0);
  const suggestions = [waiting ? `✦ ${waiting}` : "", state.refining ? "✦ refining…" : ""].filter(Boolean).join(" ");
  const undoKey = keyFor(state.keymap.bindings, "undo", sequenceLabel);
  const listed = useOptionalView(state.tab === undefined ? undefined : tabQuery(state.tab, state.narrow?.shown));
  const mode = modeLabel(state);
  const conn = connectionState(connection);
  const pending = state.mode.kind === "normal" && state.mode.pending.length ? controller.whichKey(state.mode.pending) : "";
  const busy = state.busy ?? "";
  const narrowed = state.narrow?.shown;
  const rows = listed?.items ?? [];
  // The rows shown, folded: `listed` above re-renders this as they change.
  const marks = marksLabel(state.marks, state.marks.size ? controller.currentIds() : []);
  // In the help, its own search (the list's / is not what is on screen).
  const helpQuery = state.mode.kind === "help" ? state.mode.query : undefined;
  const helpFound = useMemo(
    () => (helpQuery === undefined || !searchWords(helpQuery).length ? undefined : helpLines(state.keymap.bindings, helpQuery).filter((l) => l.kind === "row").length),
    [helpQuery, state.keymap.bindings],
  );
  const narrow =
    state.mode.kind === "help"
      ? helpFound === undefined
        ? ""
        : `/${truncate(singleLine(helpQuery!.trim()), 24)} · ${helpFound}`
      : narrowed === undefined
        ? ""
        : `/${truncate(singleLine(narrowed), 24)} · ${rows.length}`;
  const keys = ` ${hints(state, asks)}`;
  const essential = [mode, conn, ...syncs.map((s) => s.text), suggestions, busy, marks, pending, narrow].filter(Boolean).join(" · ");
  const showKeys = displayWidth(essential) + displayWidth(keys) <= width;
  const live = connection.state === "live";
  const error = connectionError(connection);
  return (
    <Box width={width} height={1}>
      <Box flexGrow={1} flexShrink={1}>
        <Text wrap="truncate-end">
          <Text bold>{mode}</Text>
          <Text dimColor> · </Text>
          <Text color={live ? "green" : "yellow"}>{conn}</Text>
          {syncs.map((s) => (
            <Text key={s.id} color={s.color} dimColor={s.color === undefined}>
              {" · "}
              {s.text}
            </Text>
          ))}
          {suggestions ? <Text color="magenta"> · {suggestions}</Text> : null}
          {busy ? <Text color="yellow"> · {busy}</Text> : null}
          {marks ? <Text color="magenta"> · {marks}</Text> : null}
          {pending ? <Text color="cyan"> · {pending}</Text> : null}
          {narrow ? <Text color="cyan"> · {narrow}</Text> : null}
          {error ? <Text color="yellow">{error}</Text> : null}
          {undo && undoKey ? <Text dimColor> · {undoKey}: {singleLine(undo.description)}</Text> : null}
        </Text>
      </Box>
      {showKeys ? (
        <Box flexShrink={0}>
          <Text dimColor>{keys}</Text>
        </Box>
      ) : null}
    </Box>
  );
}
