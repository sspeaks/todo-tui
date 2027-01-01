// The tab bar: the list, search and settings. Without a pairing, pairing
// comes first.
import { Ionicons } from "@expo/vector-icons";
import { Redirect, Tabs } from "expo-router";
import { ActivityIndicator, View } from "react-native";
import { useSession } from "../../session";
import { useSideBar, useSplit } from "../../panes";
import { useTheme } from "../../theme";

export default function TabsLayout() {
  const t = useTheme();
  const { session } = useSession();
  const split = useSplit();
  const bar = useSideBar();
  const strip = split === "beside" && bar.width !== undefined;
  if (session.state === "unpaired") return <Redirect href="/pair" />;
  if (session.state === "loading")
    return (
      <View style={{ flex: 1, alignItems: "center", justifyContent: "center", backgroundColor: t.bg }}>
        <ActivityIndicator color={t.accent} />
      </View>
    );
  return (
    <Tabs
      screenOptions={{
        tabBarActiveTintColor: t.accent,
        tabBarInactiveTintColor: t.dim,
        // Beside each other, the panes get the height and the bar goes to the side, as iOS puts its own on an unfolded iPhone.
        ...(split === "beside" && { tabBarPosition: bar.edge, tabBarVariant: "material", tabBarLabelPosition: "below-icon" }),
        tabBarStyle: {
          backgroundColor: t.bg,
          borderColor: t.border,
          borderTopColor: t.border,
          // In the strip, rather than next to it as the bar's own padding would have it.
          ...(strip && { width: bar.width, paddingStart: 0, paddingEnd: 0 }),
        },
        ...(strip && { tabBarItemStyle: { paddingHorizontal: 0 } }),
        // The labels stay in the system font: the tab bar gives them a fixed height that JetBrains Mono's tall metrics overflow.
        headerStyle: { backgroundColor: t.bg },
        headerTintColor: t.text,
        headerTitleStyle: t.monoBold,
        // Navigation's default hairline is its light theme's, stark in dark mode; the tab strip under Home has its own.
        headerShadowVisible: false,
        sceneStyle: { backgroundColor: t.bg },
      }}
    >
      <Tabs.Screen
        name="index"
        options={{
          title: "todo",
          // With two panes, the list's has the title (components/Panes.tsx).
          headerShown: split === undefined,
          tabBarLabel: "List",
          // The tabs go to the bottom of the strip, clear of the status bar and camera at its top.
          ...(strip && { tabBarItemStyle: { paddingHorizontal: 0, marginTop: "auto" } }),
          tabBarIcon: ({ color, size, focused }) => <Ionicons name={focused ? "list" : "list-outline"} size={size} color={String(color)} />,
        }}
      />
      <Tabs.Screen
        name="search"
        options={{
          title: "Search",
          headerShown: split === undefined,
          tabBarIcon: ({ color, size, focused }) => <Ionicons name={focused ? "search" : "search-outline"} size={size} color={String(color)} />,
        }}
      />
      <Tabs.Screen
        name="settings"
        options={{
          title: "Settings",
          tabBarIcon: ({ color, size, focused }) => <Ionicons name={focused ? "settings" : "settings-outline"} size={size} color={String(color)} />,
        }}
      />
    </Tabs>
  );
}
