// The list and one Item side by side, where the window has the room: an
// unfolded iPhone Duo, an iPad. Each pane is half the window, so that they
// meet at the fold: beside each other when it is wide, the list above the
// Item when it is tall. Anywhere smaller (folded, or half of a Split View)
// the list has the screen and an Item opens as a screen of its own. The
// panes themselves are components/Panes.tsx.
import { router } from "expo-router";
import { createContext, useContext } from "react";
import { useWindowDimensions } from "react-native";
import { type EdgeInsets, useSafeAreaInsets } from "react-native-safe-area-context";

/** Two panes `beside` each other or `stacked`; undefined for one. */
export type Split = "beside" | "stacked" | undefined;

/** The window's shorter side that two panes need: the unfolded Duo has 669, the largest phone under 480. */
const TWO_PANES = 600;

export function splitFor({ width, height }: { width: number; height: number }): Split {
  if (Math.min(width, height) < TWO_PANES) return undefined;
  return width > height ? "beside" : "stacked";
}

/** From the window, not the device or its orientation: it changes as the phone folds, turns or shares the screen. */
export const useSplit = (): Split => splitFor(useWindowDimensions());

/** The side tab bar: its edge, and its width where it fills the system's strip (undefined: its own width). */
export interface SideBar {
  edge: "left" | "right";
  width: number | undefined;
}

/** The narrowest side inset taken for the strip, and the narrowest the tabs fit in. */
const STRIP = 44;
const TABS = 56;

/**
 * On its side, the unfolded Duo has the status bar and camera in a strip down
 * one edge, UIKit's "vertical bar", and insets the window by it. UIKit puts its
 * own tab bar in there; ours has to go by itself. An iPad has no strip.
 */
export function sideBarFor({ left, right }: Pick<EdgeInsets, "left" | "right">): SideBar {
  const edge = left > right ? "left" : "right";
  const inset = Math.max(left, right);
  return { edge, width: inset >= STRIP ? Math.max(inset, TABS) : undefined };
}

export const useSideBar = (): SideBar => sideBarFor(useSafeAreaInsets());

export interface PanesApi {
  /** The Item in the other pane, for its row to show as selected; undefined with one pane. */
  selected: string | undefined;
  open(id: string): void;
  /** Empties the Item's pane, if it shows `id`. */
  close(id: string): void;
  /** Within <Panes>, where an Item has no screen (and header) of its own. */
  inPane: boolean;
}

export const pushItem = (id: string) => router.push({ pathname: "/item/[id]", params: { id } });

/** Outside <Panes> (an Item's own screen), an Item is a screen: opened on top, closed by going back. */
const SCREENS: PanesApi = { selected: undefined, open: pushItem, close: () => router.back(), inPane: false };

export const PanesContext = createContext<PanesApi>(SCREENS);

/** How an Item opens and closes here. */
export const usePanes = (): PanesApi => useContext(PanesContext);
