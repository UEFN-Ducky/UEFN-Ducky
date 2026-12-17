// @vitest-environment jsdom
import { act, renderHook, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";

// A setting switch whose save fails goes back to what it was, and says so.
const api = vi.hoisted(() => ({
  get_settings: vi.fn(async () => ({ chat_auto_title: true })),
  save_agent_settings: vi.fn(async () => ({ ok: false, error: "disk full" })),
}));
vi.mock("../../hooks/usePanelApi", async (original) => ({
  ...(await original<typeof import("../../hooks/usePanelApi")>()),
  getApi: () => api,
}));
vi.mock("../../hooks/onApiReady", () => ({
  onApiReady: (fn: (a: typeof api) => void) => {
    fn(api);
    return () => {};
  },
}));

import { useSavedToggle } from "./AgentTab";

it("a failed save puts the switch back and says why", async () => {
  const { result } = renderHook(() => useSavedToggle("chat_auto_title", true));
  await waitFor(() => expect(result.current.loaded).toBe(true));
  act(() => result.current.change(false));
  expect(result.current.value).toBe(false);
  await waitFor(() => expect(result.current.value).toBe(true));
  expect(result.current.error).toContain("disk full");
});

it("a failed load still leaves the switch usable", async () => {
  api.get_settings.mockRejectedValueOnce(new Error("offline"));
  const { result } = renderHook(() => useSavedToggle("freeze_prompt_prefix", true));
  await waitFor(() => expect(result.current.loaded).toBe(true));
  expect(result.current.error).toBe("Couldn't read this setting.");
});
