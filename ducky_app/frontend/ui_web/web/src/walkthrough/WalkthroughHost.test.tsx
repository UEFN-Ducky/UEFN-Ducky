// @vitest-environment jsdom
import { cleanup, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const start = vi.hoisted(() => vi.fn(() => Promise.resolve(true)));

vi.mock("../hooks/usePluginContributions", () => ({ usePluginContributions: () => ({ ready: false }) }));
vi.mock("../hooks/useAgentEventBus", () => ({ installAgentEventBus: () => {}, subscribeAgentEvents: () => () => {} }));
vi.mock("./persistence", () => ({ installWalkthroughPersistence: () => () => {}, whenWalkthroughHydrated: () => Promise.resolve() }));
vi.mock("./firstPick", () => ({ installFirstPickTours: () => () => {} }));
vi.mock("./firstRunSetup", () => ({
  didFirstRunSetupShow: () => false,
  FIRST_RUN_TOUR_ID: "first.run",
  whenFirstRunSetupDone: () => Promise.resolve(),
}));
vi.mock("./WalkthroughOverlay", () => ({ WalkthroughOverlay: () => null }));
vi.mock("./WalkthroughService", () => ({
  isCompleted: () => false,
  registerTour: () => {},
  startAppShellIfNeeded: start,
  unregisterTour: () => {},
}));

const { WalkthroughHost } = await import("./WalkthroughHost");

const at = (address: string) => window.history.replaceState(null, "", address);

beforeEach(() => start.mockClear());

afterEach(() => {
  cleanup();
  at("/");
});

it("starts the Welcome tour on this Ducky's first open", async () => {
  at("/");
  render(<WalkthroughHost />);
  await waitFor(() => expect(start).toHaveBeenCalledTimes(1), { timeout: 3000 });
});

it("starts no tour in a window that shows another PC's Ducky", async () => {
  at("/remote-ducky/?direct=ducky&to=key_2&name=Laptop");
  render(<WalkthroughHost />);
  await new Promise((r) => setTimeout(r, 700));
  expect(start).not.toHaveBeenCalled();
});
