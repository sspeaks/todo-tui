// A browser date input: DateTimePicker draws nothing on web. On an iPhone
// it opens Safari's own date wheel.
import { civil } from "@todo-tui/present";
import { dayOfDate } from "../../dates";
import { useTheme } from "../../theme";

const pad = (n: number) => String(n).padStart(2, "0");

export function WebDateInput({ value, onPick }: { value: number; onPick: (day: number) => void }) {
  const t = useTheme();
  const { year, month, day } = civil(value);
  return (
    <input
      type="date"
      aria-label="Pick a date"
      value={`${year}-${pad(month)}-${pad(day)}`}
      onChange={(e: { target: { value: string } }) => {
        const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(e.target.value);
        if (m) onPick(dayOfDate(new Date(Number(m[1]), Number(m[2]) - 1, Number(m[3]))));
      }}
      style={{
        font: "inherit",
        fontSize: 16,
        padding: 12,
        marginTop: 8,
        borderRadius: 8,
        border: `1px solid ${t.border}`,
        background: t.surface,
        color: t.text,
        accentColor: t.accent,
      }}
    />
  );
}
