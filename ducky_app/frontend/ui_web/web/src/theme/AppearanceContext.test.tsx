// @vitest-environment jsdom
import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

const contrib = vi.hoisted(() => ({ ready: false, enabled_ids: [] as string[], appearance_profiles: [], appearance_skins: [], appearance_effects: [] }));
vi.mock("../hooks/usePluginContributions", () => ({ usePluginContributions: () => contrib }));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => undefined, isRemote: () => false }));
vi.mock("../hooks/onApiReady", () => ({ onApiReady: () => () => {} }));
vi.mock("../hooks/usePanelPushBus", () => ({ installPanelPushBus: () => {}, isMainWindow: () => true, subscribePanelPush: () => () => {} }));

import { AppearanceProvider, useAppearance, useAppearanceSaveStatus } from "./AppearanceContext";

afterEach(cleanup);

it("a save redraws who shows its status, not who reads the look", async () => {
  let looks = 0;
  let appearance!: ReturnType<typeof useAppearance>;
  const Look = () => {
    appearance = useAppearance();
    looks += 1;
    return null;
  };
  const Status = () => <p role="status">{useAppearanceSaveStatus().saveMsg}</p>;
  render(<AppearanceProvider><Look /><Status /></AppearanceProvider>);
  await act(async () => { await appearance.save(); });
  expect(screen.getByRole("status").textContent).toBe("Saved");
  const afterSave = looks;
  vi.useFakeTimers();
  try {
    await act(async () => { await appearance.save(); });
    act(() => { vi.advanceTimersByTime(3000); });
  } finally {
    vi.useRealTimers();
  }
  expect(looks).toBe(afterSave);
  act(() => appearance.setFoundation("bg" as never, "#123456"));
  expect(looks).toBe(afterSave + 1);
});
