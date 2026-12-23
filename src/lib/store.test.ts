/**
 * Multi-server selection logic in the real store, with the Tauri boundary mocked.
 * Run: npm test  (vitest, node environment, no DOM).
 */
import { beforeEach, describe, expect, it, vi } from "vitest";

// Node has no DOM; i18n's setLanguage touches document.documentElement.
vi.stubGlobal("document", { documentElement: { lang: "" } });

vi.mock("@tauri-apps/api/webview", () => ({
  getCurrentWebview: () => ({ onDragDropEvent: () => () => {} }),
}));

const { saveSettings, getSettings } = vi.hoisted(() => ({
  saveSettings: vi.fn(),
  getSettings: vi.fn(),
}));
vi.mock("./api", () => ({
  api: { saveSettings, getSettings },
  errorText: (e: unknown) => String(e),
}));

import { emptyProfile, store } from "./store.svelte";
import type { AppSettings, ServerStats, StreamState } from "../types";

const profile = (id: number, name: string) => ({ ...emptyProfile(), id, name });

/** Minimal AppSettings; only selected_profile_ids matters here. */
const settingsWith = (ids: number[]): AppSettings =>
  ({ ...store.settings, selected_profile_ids: ids }) as AppSettings;

beforeEach(() => {
  saveSettings.mockReset();
  getSettings.mockReset();
  // save_settings echoes what it was given, like the Tauri command does.
  saveSettings.mockImplementation(async (s: AppSettings) => s);
  store.profiles = [profile(10, "A"), profile(20, "B"), profile(30, "C")];
  store.settings = settingsWith([20, 10]);
});

describe("multi-server selection", () => {
  it("selectedProfiles follows selection order, not profile-list order", () => {
    expect(store.selectedProfiles.map((p) => p.id)).toEqual([20, 10]);
    expect(store.primaryProfile?.id).toBe(20);
  });

  it("selectedProfiles drops ids whose profile no longer exists", () => {
    store.settings = settingsWith([99, 30]);
    expect(store.selectedProfiles.map((p) => p.id)).toEqual([30]);
  });

  it("toggleProfile appends on select and removes on deselect, keeping order", async () => {
    await store.toggleProfile(30); // add -> [20, 10, 30]
    expect(saveSettings).toHaveBeenLastCalledWith(settingsWith([20, 10, 30]));
    expect(store.settings.selected_profile_ids).toEqual([20, 10, 30]);

    await store.toggleProfile(20); // remove -> [10, 30]
    expect(store.settings.selected_profile_ids).toEqual([10, 30]);
  });

  it("toggleProfile to empty is allowed; primaryProfile becomes null", async () => {
    await store.toggleProfile(20);
    await store.toggleProfile(10);
    expect(store.settings.selected_profile_ids).toEqual([]);
    expect(store.primaryProfile).toBeNull();
  });

  it("selectProfile replaces the whole selection with one id", async () => {
    await store.selectProfile(30);
    expect(store.settings.selected_profile_ids).toEqual([30]);
    expect(store.selectedProfiles.map((p) => p.id)).toEqual([30]);
  });

  it("a failed save reloads settings from the backend instead of keeping local state", async () => {
    saveSettings.mockRejectedValueOnce(new Error("db locked"));
    getSettings.mockResolvedValueOnce(settingsWith([10]));
    const ok = await store.saveSettings({ selected_profile_ids: [30] }, true);
    expect(ok).toBe(false);
    expect(store.settings.selected_profile_ids).toEqual([10]);
  });
});

describe("per-server status mapping", () => {
  it("serverStates Map is keyed by id and carries the server's own StreamState", () => {
    const s = (id: number, state: StreamState): ServerStats =>
      ({ id, name: `srv${id}`, state, bytes_sent: 0, dropped_frames: 0 }) as ServerStats;
    store.status.stats.servers = [
      s(10, { type: "Live", payload: { dropped_frames: 0 } }),
      s(20, { type: "Error", payload: { reason: " refused" } }),
      s(30, { type: "Reconnecting", payload: { attempt: 2 } }),
    ];
    // Same expression ServersPage.svelte derives from the store.
    const serverStates = new Map(store.status.stats.servers.map((x) => [x.id, x.state]));
    expect(serverStates.get(10)?.type).toBe("Live");
    expect(serverStates.get(20)?.type).toBe("Error");
    expect(serverStates.get(30)).toEqual({ type: "Reconnecting", payload: { attempt: 2 } });
    expect(serverStates.has(99)).toBe(false);
  });
});
