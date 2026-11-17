// The text the t and w prompts edit, both ways: labels as "#a #b", and
// waiting as "<person> [^date]" (Decision 5).

/** "#a #b": the prefill of `t`. */
export const formatLabels = (labels: readonly string[]): string => labels.map((l) => `#${l}`).join(" ");

/**
 * The labels typed into `t`: words, each without the one # in front of it
 * (as capture reads #label: "##a" is the label "#a", which formatLabels
 * gives back as typed), the first of each kept.
 */
export function parseLabels(text: string): string[] {
  const out: string[] = [];
  for (const word of text.split(/\s+/)) {
    const label = word.replace(/^#/, "");
    if (label && !out.includes(label)) out.push(label);
  }
  return out;
}

/** Bulk `t`'s text: the labels to add and to remove. */
export interface LabelEdits {
  readonly add: readonly string[];
  readonly remove: readonly string[];
}

/** "+a -b #c d": -word removes a label, any other word (+, # optional, as in parseLabels) adds one; the last word for a label wins. */
export function parseLabelEdits(text: string): LabelEdits {
  const edits = new Map<string, boolean>();
  for (const word of text.split(/\s+/)) {
    const remove = word.startsWith("-");
    const label = word.replace(/^[-+]/, "").replace(/^#/, "");
    if (!label) continue;
    edits.delete(label);
    edits.set(label, !remove);
  }
  const all = [...edits];
  return { add: all.filter(([, add]) => add).map(([l]) => l), remove: all.filter(([, add]) => !add).map(([l]) => l) };
}

/** An Item's labels after `edits`: its own, minus those removed, then those added it lacked. */
export function applyLabelEdits(labels: readonly string[], edits: LabelEdits): string[] {
  const kept = labels.filter((l) => !edits.remove.includes(l));
  return [...kept, ...edits.add.filter((l) => !kept.includes(l))];
}

/** Whether two label lists hold the same set. */
export const sameLabels = (a: readonly string[], b: readonly string[]): boolean => a.length === b.length && a.every((l) => b.includes(l));

/** What `w` was given: the person, and the follow-up date text after a trailing ^ (with the ^). */
export interface WaitingText {
  readonly person: string;
  readonly date?: string;
}

/** "dana ^fri" is dana, follow up ^fri; the person may hold spaces; only a last word that starts with ^ is a date. */
export function parseWaiting(text: string): WaitingText {
  const m = /(?:^|\s)(\^\S*)\s*$/u.exec(text);
  if (!m?.[1]) return { person: text.trim() };
  return { person: text.slice(0, m.index).trim(), date: m[1] };
}

/** The person part of `w`'s text, up to a ^date, for completion. */
export const waitingPrefix = (text: string): string => {
  const at = text.search(/(?:^|\s)\^/u);
  return at < 0 ? text : text.slice(0, at);
};

/**
 * `w`'s people: "Kaily, Jon Smith" is two, comma-separated; empty names
 * dropped. A name that holds a comma itself ("Speaks, Seth", as Data
 * Center writes names) stays one when `isName` knows it whole: pieces are
 * joined back, longest first.
 */
export function waitingNames(person: string, isName: (name: string) => boolean = () => false): string[] {
  const pieces = person.split(",").map((n) => n.trim());
  const out: string[] = [];
  for (let i = 0; i < pieces.length; ) {
    let end = i + 1;
    for (let j = pieces.length; j > i + 1; j -= 1) {
      if (isName(pieces.slice(i, j).join(", "))) {
        end = j;
        break;
      }
    }
    const name = pieces.slice(i, end).join(", ");
    if (name) out.push(name);
    i = end;
  }
  return out;
}

/**
 * Where each name being typed could start in `w`'s person part, longest
 * first: after each comma from the first (so "Speaks, Se" can be one name
 * being typed), the last always.
 */
export function nameStarts(prefix: string): number[] {
  const starts: number[] = [];
  for (let at = prefix.indexOf(","); at >= 0; at = prefix.indexOf(",", at + 1)) {
    let s = at + 1;
    while (prefix[s] === " ") s += 1;
    starts.push(s);
  }
  return [0, ...starts];
}

/** Where the name being typed starts: after the last comma (and its space). */
export function lastNameStart(prefix: string): number {
  return nameStarts(prefix).at(-1) ?? 0;
}

/** The longest prefix `names` share, compared without case. */
export function commonPrefix(names: readonly string[]): string {
  const [first, ...rest] = names;
  if (first === undefined) return "";
  let cps = [...first];
  for (const n of rest) {
    const other = [...n.toLowerCase()];
    let i = 0;
    while (i < cps.length && cps[i]?.toLowerCase() === other[i]) i++;
    cps = cps.slice(0, i);
  }
  return cps.join("");
}
