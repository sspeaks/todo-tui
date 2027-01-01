// The list and an Item in two panes, as on an unfolded iPhone Duo.
import { Status } from "@todo-tui/client/portable";
import { act, fireEvent, screen, waitFor, within } from "@testing-library/react-native";
import { router } from "expo-router";
import { Alert, useWindowDimensions } from "react-native";
import { sideBarFor, splitFor } from "../../panes";
import { Home } from "../Home";
import { renderOn, stopStores } from "./render";

const WIDE = { width: 951, height: 669 };
const TALL = { width: 669, height: 951 };
const FOLDED = { width: 466, height: 678 };
const windowIs = (size: { width: number; height: number }) => jest.mocked(useWindowDimensions).mockReturnValue({ ...size, scale: 3, fontScale: 1 });

afterEach(async () => {
  await stopStores();
  windowIs({ width: 390, height: 844 });
});

const MILK = "01JB0000000000000000000001";
const items = [
  { id: MILK, title: "buy milk", status: Status.INBOX },
  { id: "01JB0000000000000000000002", title: "call dentist", status: Status.INBOX },
];
const pane = () => within(screen.getByTestId("item-pane", { includeHiddenElements: true }));
const row = (name: string) => screen.findByRole("button", { name });

test("two panes only where both fit, by the window's shape", () => {
  expect(splitFor(WIDE)).toBe("beside");
  expect(splitFor(TALL)).toBe("stacked");
  expect(splitFor(FOLDED)).toBeUndefined();
  // A large phone on its side, and half of the Duo in Split View.
  expect(splitFor({ width: 956, height: 440 })).toBeUndefined();
  expect(splitFor({ width: 475, height: 669 })).toBeUndefined();
});

test("the side tab bar fills the system's strip, on whichever edge it is", () => {
  expect(sideBarFor({ left: 0, right: 70 })).toEqual({ edge: "right", width: 70 });
  expect(sideBarFor({ left: 70, right: 0 })).toEqual({ edge: "left", width: 70 });
  // Never too narrow for the tabs.
  expect(sideBarFor({ left: 0, right: 48 })).toEqual({ edge: "right", width: 56 });
  // An iPad has no strip: the bar keeps its own width.
  expect(sideBarFor({ left: 0, right: 0 })).toEqual({ edge: "right", width: undefined });
});

test.each([WIDE, TALL])("a row opens in the other pane at $width wide, and shows as selected", async (size) => {
  windowIs(size);
  jest.mocked(router.push).mockClear();
  await renderOn(items, <Home />);
  expect(await screen.findByText("Nothing selected.")).toBeTruthy();
  await fireEvent.press(await row("buy milk"));
  expect(await pane().findByDisplayValue("buy milk")).toBeTruthy();
  expect((await row("buy milk")).props.accessibilityState).toMatchObject({ selected: true });
  await fireEvent.press(await row("call dentist"));
  expect(await pane().findByDisplayValue("call dentist")).toBeTruthy();
  expect((await row("buy milk")).props.accessibilityState).toMatchObject({ selected: false });
  expect(router.push).not.toHaveBeenCalled();
});

test("deleting the Item empties its pane, and goes nowhere", async () => {
  windowIs(WIDE);
  jest.mocked(router.back).mockClear();
  const { daemon } = await renderOn(items, <Home />);
  await fireEvent.press(await row("buy milk"));
  await pane().findByDisplayValue("buy milk");
  jest.spyOn(Alert, "alert").mockImplementation((_title, _msg, buttons) => {
    void buttons?.find((b) => b.style === "destructive")?.onPress?.();
  });
  await fireEvent.press(pane().getByText("Delete"));
  await waitFor(() => expect(daemon.items.get(MILK)?.deletedAt).toBeDefined());
  expect(await screen.findByText("Nothing selected.")).toBeTruthy();
  expect(router.back).not.toHaveBeenCalled();
});

test("folding keeps what was being typed, and a row then opens a screen", async () => {
  windowIs(WIDE);
  jest.mocked(router.push).mockClear();
  const { store } = await renderOn(items, <Home />);
  await fireEvent.press(await row("buy milk"));
  await fireEvent.changeText(await pane().findByLabelText("Notes"), "oat, not soy");
  // The mock does not tell React of a new size: changing tabs renders again.
  const resize = async (size: typeof WIDE) => {
    windowIs(size);
    await fireEvent.press(screen.getByRole("tab", { name: /^Next/ }));
    await fireEvent.press(screen.getByRole("tab", { name: /^Inbox/ }));
    await act(async () => store.refresh());
  };
  await resize(FOLDED);
  expect(screen.queryByDisplayValue("oat, not soy")).toBeNull();
  await fireEvent.press(await row("call dentist"));
  expect(router.push).toHaveBeenCalledWith({ pathname: "/item/[id]", params: { id: "01JB0000000000000000000002" } });
  await resize(WIDE);
  expect(screen.getByDisplayValue("oat, not soy")).toBeTruthy();
});
