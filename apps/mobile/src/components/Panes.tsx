// The list's pane and the Item's, as src/panes.ts has them for the window.
import { type ReactNode, useCallback, useMemo, useState } from "react";
import { StyleSheet, Text, View, useWindowDimensions } from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";
import { PanesContext, pushItem, useSideBar, useSplit } from "../panes";
import { space, type Theme, useTheme } from "../theme";
import { EmptyState } from "./EmptyState";
import { ItemDetail } from "./ItemDetail";

/** `children` is the list's pane, under `title` (and `right`) when there are two: the navigator's header would cross both. */
export function Panes({ title, right, children }: { title: string; right?: ReactNode; children: ReactNode }) {
  const t = useTheme();
  const s = styles(t);
  const split = useSplit();
  const window = useWindowDimensions();
  const insets = useSafeAreaInsets();
  const bar = useSideBar();
  // A tab bar in a strip on the left has the inset, and its width comes out of the list's half.
  const barLeft = bar.edge === "left" ? bar.width : undefined;
  const [id, setId] = useState<string>();
  const open = useCallback((next: string) => (split ? setId(next) : pushItem(next)), [split]);
  const close = useCallback((gone: string) => setId((now) => (now === gone ? undefined : now)), []);
  const api = useMemo(() => ({ selected: split ? id : undefined, open, close, inPane: true }), [split, id, open, close]);
  const beside = split === "beside";
  return (
    <PanesContext.Provider value={api}>
      <View style={[s.panes, beside && s.beside]}>
        <View style={[s.list, split === undefined ? s.fill : beside ? { width: window.width / 2 - (barLeft ?? 0), paddingLeft: barLeft === undefined ? insets.left : 0 } : { height: window.height / 2 }]}>
          {split ? (
            <View style={[s.header, { marginTop: insets.top }]}>
              <Text style={s.title} numberOfLines={1} accessibilityRole="header">
                {title}
              </Text>
              {right}
            </View>
          ) : null}
          {children}
        </View>
        {/* Kept while folded, out of sight, so that what was being typed is there on unfolding. */}
        {split || id !== undefined ? (
          <View style={[s.item, beside ? [s.edgeLeft, { paddingTop: insets.top }] : s.edgeTop, split === undefined && s.hidden]} testID="item-pane">
            {id === undefined ? <EmptyState icon="reader-outline" text="Nothing selected." hint="Tap an item to see it here" /> : <ItemDetail key={id} id={id} />}
          </View>
        ) : null}
      </View>
    </PanesContext.Provider>
  );
}

const styles = (t: Theme) =>
  StyleSheet.create({
    panes: { flex: 1, backgroundColor: t.bg },
    beside: { flexDirection: "row" },
    // A row swiped away slides out under the pane's edge, not over the Item.
    list: { overflow: "hidden", backgroundColor: t.bg },
    fill: { flex: 1 },
    header: { flexDirection: "row", alignItems: "center", justifyContent: "space-between", minHeight: 48, paddingLeft: space.l },
    title: { ...t.monoBold, color: t.text, fontSize: 20, flexShrink: 1 },
    item: { flex: 1, backgroundColor: t.grouped },
    edgeLeft: { borderLeftWidth: StyleSheet.hairlineWidth, borderColor: t.border },
    edgeTop: { borderTopWidth: StyleSheet.hairlineWidth, borderColor: t.border },
    hidden: { display: "none" },
  });
