// Native-only modules the screens import, replaced for Jest.
jest.mock("react-native-safe-area-context", () => jest.requireActual<{ default: unknown }>("react-native-safe-area-context/jest/mock").default);
jest.mock("@react-native-community/datetimepicker", () => ({ __esModule: true, default: () => null }));
// A phone's window; the default is wide enough for two panes.
jest.mock("react-native/Libraries/Utilities/useWindowDimensions", () => ({
  __esModule: true,
  default: jest.fn(() => ({ width: 390, height: 844, scale: 3, fontScale: 1 })),
}));
// One navigation object, as a screen's is: its setOptions records the headers set.
const mockNavigation = { setOptions: jest.fn() };
jest.mock("expo-router", () => ({
  Stack: { Screen: () => null },
  usePathname: () => "/",
  useFocusEffect: (effect: () => void) => jest.requireActual<typeof import("react")>("react").useEffect(effect, [effect]),
  router: { push: jest.fn(), back: jest.fn(), replace: jest.fn() },
  useNavigation: () => mockNavigation,
}));
jest.mock("expo-haptics", () => ({
  selectionAsync: jest.fn(async () => {}),
  impactAsync: jest.fn(async () => {}),
  notificationAsync: jest.fn(async () => {}),
  ImpactFeedbackStyle: { Light: "light" },
  NotificationFeedbackType: { Success: "success" },
}));
jest.mock("@react-native-async-storage/async-storage", () => jest.requireActual("@react-native-async-storage/async-storage/jest/async-storage-mock"));
