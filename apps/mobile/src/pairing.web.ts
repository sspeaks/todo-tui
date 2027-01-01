// The paired server and token on web, where there is no Keychain: the
// page's localStorage. An installed home-screen app has storage of its own,
// apart from Safari's, so it pairs once in its own window.
import type { Pairing } from "@todo-tui/client/portable";

const KEY = "todo-tui.pairing";

function storage(): Storage | undefined {
  try {
    return globalThis.localStorage;
  } catch {
    return undefined;
  }
}

export async function loadPairing(): Promise<Pairing | undefined> {
  const raw = storage()?.getItem(KEY);
  if (!raw) return undefined;
  try {
    const p = JSON.parse(raw) as Partial<Pairing>;
    return typeof p.url === "string" && typeof p.token === "string" ? { url: p.url, token: p.token } : undefined;
  } catch {
    return undefined;
  }
}

export async function savePairing(p: Pairing): Promise<void> {
  storage()?.setItem(KEY, JSON.stringify(p));
}

export async function clearPairing(): Promise<void> {
  storage()?.removeItem(KEY);
}
