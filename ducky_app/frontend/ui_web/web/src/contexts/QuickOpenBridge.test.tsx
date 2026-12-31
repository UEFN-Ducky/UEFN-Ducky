// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

const palette = vi.hoisted(() => ({ loads: 0 }));
vi.mock("../components/quick-open/QuickOpenPalette", async () => {
  palette.loads += 1;
  const { useQuickOpenBridge } = await import("./QuickOpenBridge");
  return {
    QuickOpenPalette: () => {
      const { paletteOpen, seedQuery, closePalette } = useQuickOpenBridge();
      return paletteOpen ? <button onClick={closePalette}>{`palette ${seedQuery ?? ""}`}</button> : null;
    },
  };
});

import { QuickOpenBridgeProvider } from "./QuickOpenBridge";

afterEach(cleanup);

it("loads the palette the first time a shortcut opens it, and once", async () => {
  render(<QuickOpenBridgeProvider><p>app</p></QuickOpenBridgeProvider>);
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(palette.loads).toBe(0);
  fireEvent.keyDown(window, { key: "P", ctrlKey: true, shiftKey: true });
  fireEvent.click(await screen.findByRole("button", { name: "palette >" }));
  expect(screen.queryByRole("button")).toBeNull();
  fireEvent.keyDown(window, { key: "o", ctrlKey: true, shiftKey: true });
  expect(await screen.findByRole("button", { name: "palette @" })).toBeTruthy();
  expect(palette.loads).toBe(1);
});
