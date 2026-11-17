import {
  ArchiveReason,
  type Item,
  ItemField,
  LinkState,
  Operator,
  type Relation,
  RelationKind,
  type ViewQuery,
  useItem,
  usePeople,
} from "@todo-tui/client";
import { type DOMElement, Box, Text, useBoxMetrics } from "ink";
import { type ReactNode, useEffect, useRef } from "react";
import { dayOf, localTime, longDay, relativeDays, shortDay } from "../format/dates.js";
import {
  createdViaName,
  energyGlyph,
  energyName,
  personEmail,
  personName,
  priorityName,
  shortId,
  statusGlyph,
  statusName,
} from "../format/item.js";
import { repeatsLine } from "../format/recurrence.js";
import { sanitize, singleLine } from "../format/text.js";
import { useController, useDebounced, useOptionalView, useToday, useUi } from "./hooks.js";

/** Selection changes settle this long before the parent, subtasks and relations are fetched (holding j fetches nothing). */
export const DETAIL_FETCH_MS = 80;

const LABEL = 10;

/** Why sync archived an Item; the others (a person's z, auto_done) say nothing. */
const ARCHIVE_WHY: Partial<Record<ArchiveReason, string>> = {
  [ArchiveReason.LEFT_SCOPE]: "no longer in a synced scope",
  [ArchiveReason.REMOTE_UNAVAILABLE]: "its Jira issue is unavailable",
};

/** "the title and the status wait to reach Jira": what waits to push, a status's two fields once. */
export function pendingText(fields: readonly ItemField[]): string {
  const word = (f: ItemField) =>
    f === ItemField.TITLE
      ? "the title"
      : f === ItemField.DESCRIPTION
        ? "the description"
        : f === ItemField.PRIORITY
          ? "the priority"
          : f === ItemField.LABELS
            ? "the labels"
            : f === ItemField.DUE_DATE
              ? "the due date"
              : f === ItemField.STATUS_CATEGORY || f === ItemField.RESOLUTION_KIND
                ? "the status"
                : "a field";
  const words = [...new Set(fields.map(word))];
  const list = words.length > 1 ? `${words.slice(0, -1).join(", ")} and ${words.at(-1)}` : (words[0] ?? "");
  return `${list} ${words.length > 1 ? "wait" : "waits"} to reach Jira`;
}

/** Direct children, whatever their status (Decision 4). */
const subtasksOf = (id: string): ViewQuery => ({
  filter: {
    allOf: [
      {
        kind: {
          case: "predicate",
          value: { target: ItemField.PARENT_ID, op: Operator.EQ, operands: [{ kind: { case: "value", value: { kind: { case: "itemId", value: id } } } }] },
        },
      },
    ],
    includeDone: true,
    includeArchived: true,
    includeDeferred: true,
  },
});

function Field({ label, children, dim }: { label: string; children: ReactNode; dim?: boolean }) {
  return (
    <Box>
      <Box width={LABEL} flexShrink={0}>
        <Text dimColor>{label}</Text>
      </Box>
      <Box flexGrow={1} flexShrink={1}>
        <Text wrap="wrap" dimColor={dim ?? false}>
          {children}
        </Text>
      </Box>
    </Box>
  );
}

/**
 * A description, Jira formatting with no Markdown form dimmed: the lines of
 * a ```wiki block and a line that is one `wiki:` span (ADR-0009). They are
 * kept for Jira, not meant to be read.
 */
export function rawLines(text: string): { line: string; raw: boolean }[] {
  // The fence the line is inside, and whether it is a ```wiki one: a code
  // block's body is code, even a line of it that reads like a raw span.
  let fence: { ticks: number; raw: boolean } | undefined;
  return text.split("\n").map((line) => {
    if (fence !== undefined) {
      const raw = fence.raw;
      const ticks = /^(`+)\s*$/.exec(line)?.[1]?.length ?? 0;
      if (ticks >= fence.ticks) fence = undefined;
      return { line, raw };
    }
    const open = /^(`{3,})([^`]*)$/.exec(line);
    if (open) {
      fence = { ticks: open[1]!.length, raw: open[2]!.trim() === "wiki" };
      return { line, raw: fence.raw };
    }
    return { line, raw: /^`wiki:[^`]*`$/.test(line) };
  });
}

function Description({ text }: { text: string }) {
  return (
    <Box flexDirection="column">
      {rawLines(text).map(({ line, raw }, i) => (
        <Text key={i} wrap="wrap" dimColor={raw}>
          {line || " "}
        </Text>
      ))}
    </Box>
  );
}

function Heading({ children }: { children: ReactNode }) {
  return (
    <Box marginTop={1}>
      <Text bold>{children}</Text>
    </Box>
  );
}

const minutes = (d: { seconds: bigint } | undefined) => {
  if (!d) return "";
  const m = Math.round(Number(d.seconds) / 60);
  return m >= 60 ? `${Math.floor(m / 60)}h${m % 60 ? ` ${m % 60}m` : ""}` : `${m}m`;
};

/** "Blocks", "Blocked by", …, read from `item`'s end of the relation. */
function relationWord(kind: RelationKind, outgoing: boolean): string {
  switch (kind) {
    case RelationKind.BLOCKS:
      return outgoing ? "Blocks" : "Blocked by";
    case RelationKind.DUPLICATES:
      return outgoing ? "Duplicates" : "Duplicated by";
    default:
      return "Related to";
  }
}

/** One relation; its other end comes from the store, or is fetched once `fetch` (the selection has settled). */
function RelationLine({ item, relation, fetch }: { item: Item; relation: Relation; fetch: boolean }) {
  const outgoing = relation.fromId === item.id;
  const otherId = outgoing ? relation.toId : relation.fromId;
  const other = useItem(otherId, { fetch });
  const deleted = other?.deletedAt !== undefined;
  return (
    <Text wrap="truncate-end" dimColor={!other || deleted}>
      {"  "}
      {relationWord(relation.kind, outgoing)}{" "}
      {other ? `${statusGlyph(other.status)} ${singleLine(other.title)}` : shortId(otherId)}
      {deleted ? " (deleted)" : ""}
    </Text>
  );
}

/**
 * The read-only detail of one Item (Decision 4), scrolled when focused.
 * Its fields show at once, and so do a parent or a relation's other end
 * that the store holds; what it lacks, and the subtasks, are fetched once
 * the selection settles.
 */
export function DetailPane({ id, width, height, focused }: { id: string | undefined; width: number; height: number; focused: boolean }) {
  const controller = useController();
  const item = useItem(id);
  const settledId = useDebounced(id, DETAIL_FETCH_MS);
  const settled = settledId === id && item !== undefined;
  const parent = useItem(item?.parentId, { fetch: settled });
  const subtasks = useOptionalView(settled && item ? subtasksOf(item.id) : undefined);
  const scroll = useUi((s) => (s.detail.id === id ? s.detail.scroll : 0));
  const today = useToday();
  const people = usePeople().people;
  const content = useRef<DOMElement>(null);
  const { height: lines, hasMeasured } = useBoxMetrics(content);
  useEffect(() => {
    if (hasMeasured) controller.setDetailLines(id, lines);
  }, [controller, id, lines, hasMeasured]);

  if (!item) {
    return (
      <Box width={width} height={height} paddingLeft={1}>
        <Text dimColor>{id === undefined ? "Nothing selected" : "Loading…"}</Text>
      </Box>
    );
  }
  const day = (d: { year: number; month: number; day: number } | undefined, overdue = false) => {
    if (!d) return "—";
    const n = dayOf(d);
    return `${longDay(n)} (${relativeDays(n, today)}${overdue ? ", overdue" : ""})`;
  };
  const waiting = item.waiting;
  const repeats = repeatsLine(item, today);
  const override = item.localPriorityOverride;
  const kids = subtasks?.items ?? [];
  return (
    <Box width={width} height={height} overflow="hidden" flexDirection="column" paddingLeft={1} contentOffsetY={scroll}>
      <Box ref={content} flexDirection="column" flexShrink={0}>
        <Text bold wrap="wrap" color={focused ? "cyan" : undefined}>
          {singleLine(item.title)}
        </Text>
        {item.remoteLink ? (
          <Field label="Jira">
            {singleLine(item.remoteLink.key)}
            {item.remoteLink.linkState === LinkState.BROKEN ? <Text color="red"> (unavailable: deleted, or no access)</Text> : null}
            <Text dimColor> · {singleLine(item.remoteLink.url)}</Text>
          </Field>
        ) : null}
        {item.pendingFields.length ? (
          <Field label="To Jira">
            <Text color="yellow">↑ {pendingText(item.pendingFields)}</Text>
          </Field>
        ) : null}
        {item.hasConflict || item.hasPushFailure ? (
          <Field label="Jira">
            <Text color="red">! {item.hasPushFailure ? "Jira refused a change" : "Jira changed what you changed"}: S to review</Text>
          </Field>
        ) : null}
        {item.hasSuggestion ? (
          <Field label="Claude">
            <Text color="cyan">✦ Claude proposes changes, or asks: S to review</Text>
          </Field>
        ) : null}
        <Field label="Status">
          {statusGlyph(item.status)} {item.remoteStatusName ? singleLine(item.remoteStatusName) : statusName(item.status)}
        </Field>
        <Field label="Priority">
          {priorityName(item.effectivePriority)}
          {override !== undefined ? ` (local override; field ${priorityName(item.priority)})` : ""}
        </Field>
        <Field label="Energy" dim={!energyGlyph(item.energy)}>
          {energyGlyph(item.energy) ? `${energyGlyph(item.energy)} ${energyName(item.energy)}` : "—"}
        </Field>
        <Field label="Due" dim={!item.dueDate}>
          <Text color={item.isOverdue ? "red" : undefined}>{day(item.dueDate, item.isOverdue)}</Text>
        </Field>
        <Field label="Defer" dim={!item.deferUntil}>
          {day(item.deferUntil)}
        </Field>
        {repeats !== undefined ? <Field label="Repeats">{repeats}</Field> : null}
        <Field label="Waiting" dim={!waiting}>
          {waiting
            ? [
                // Each person with their address: "Kaily Collins <kcollins3@…>, Jon".
                [waiting.on, ...waiting.others]
                  .map((p) => {
                    const name = personName(p, people) || "someone";
                    const email = personEmail(p, people);
                    return email ? `${name} <${email}>` : name;
                  })
                  .join(", "),
                waiting.since ? `since ${shortDay(dayOf(waiting.since), today)} (${Math.max(0, today - dayOf(waiting.since))}d)` : "",
                waiting.followUpOn ? `follow up ${shortDay(dayOf(waiting.followUpOn), today)}` : "",
                singleLine(waiting.reason),
              ]
                .filter(Boolean)
                .join(" · ")
            : "—"}
        </Field>
        <Field label="Labels" dim={!item.labels.length}>
          {item.labels.length ? item.labels.map((l) => `#${singleLine(l)}`).join(" ") : "—"}
        </Field>
        {item.parentId !== undefined ? (
          <Field label="Parent" dim={parent?.deletedAt !== undefined}>
            {parent
              ? `${statusGlyph(parent.status)} ${singleLine(parent.title)}${parent.deletedAt ? " (deleted)" : ""}`
              : item.parentTitle !== undefined
                ? singleLine(item.parentTitle)
                : shortId(item.parentId)}
          </Field>
        ) : null}
        {item.itemType && item.itemType !== "task" ? <Field label="Type">{singleLine(item.itemType)}</Field> : null}
        {item.storyPoints !== undefined ? <Field label="Points">{String(item.storyPoints)}</Field> : null}
        {item.originalEstimate || item.remainingEstimate ? (
          <Field label="Estimate">
            {[minutes(item.originalEstimate), item.remainingEstimate ? `${minutes(item.remainingEstimate)} left` : ""].filter(Boolean).join(" · ")}
          </Field>
        ) : null}
        {item.assignee ? <Field label="Assignee">{personName(item.assignee, people)}</Field> : null}
        {item.reporter ? <Field label="Reporter">{personName(item.reporter, people)}</Field> : null}
        {item.components.length ? <Field label="Component">{item.components.map(singleLine).join(", ")}</Field> : null}
        {item.fixVersions.length ? <Field label="Fix ver.">{item.fixVersions.map(singleLine).join(", ")}</Field> : null}
        {item.sprint ? <Field label="Sprint">{singleLine(item.sprint)}</Field> : null}
        {item.archived ? (
          <Field label="Archived">
            {item.archived.at ? localTime(item.archived.at) : "yes"}
            {ARCHIVE_WHY[item.archived.reason] ? ` (${ARCHIVE_WHY[item.archived.reason]})` : ""}
          </Field>
        ) : null}
        {item.deletedAt ? <Field label="Deleted">{localTime(item.deletedAt)}</Field> : null}
        <Field label="Created">
          {item.createdAt ? localTime(item.createdAt) : "—"}
          {createdViaName(item.createdVia) ? ` via ${createdViaName(item.createdVia)}` : ""}
        </Field>
        <Field label="Updated">{item.updatedAt ? localTime(item.updatedAt) : "—"}</Field>
        <Field label="Id">{shortId(item.id)}</Field>
        {kids.length ? (
          <>
            <Heading>Subtasks ({kids.length})</Heading>
            {kids.map((k) => (
              <Text key={k.id} wrap="truncate-end" dimColor={k.archived !== undefined}>
                {"  "}
                {statusGlyph(k.status)} {singleLine(k.title)}
              </Text>
            ))}
          </>
        ) : null}
        {item.relations.length ? (
          <>
            <Heading>Relations</Heading>
            {item.relations.map((r) => (
              <RelationLine key={`${r.kind}:${r.fromId}:${r.toId}`} item={item} relation={r} fetch={settled} />
            ))}
          </>
        ) : null}
        <Heading>Description</Heading>
        {item.description ? (
          <Description text={sanitize(item.description, { multiline: true })} />
        ) : (
          <Text dimColor>—</Text>
        )}
        {item.privateNotes ? (
          <>
            <Heading>Private notes</Heading>
            <Text wrap="wrap">{sanitize(item.privateNotes, { multiline: true })}</Text>
          </>
        ) : null}
      </Box>
    </Box>
  );
}
