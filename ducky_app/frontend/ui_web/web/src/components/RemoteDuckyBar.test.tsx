// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { RemoteDuckyBar } from "./RemoteDuckyBar";
import { setRemotePicture } from "../remote/remotePicture";

type Host = Window & { chrome?: { webview?: { postMessage: (m: unknown) => void } } };
type Call = { t: string; id: string; name: string; args: unknown[] };
let posted: Call[];

beforeEach(() => {
  posted = [];
  // The launcher reads text messages only.
  (window as Host).chrome = { webview: { postMessage: (m) => posted.push(JSON.parse(m as string) as Call) } };
});

afterEach(() => {
  cleanup();
  delete (window as Host).chrome;
  document.documentElement.className = "";
  act(() => setRemotePicture(null));
});

const chromeCalls = () => posted.filter((m) => m.t === "call" && m.name === "window_chrome").map((m) => m.args);

it("is this window's own title bar: its buttons reach this window, not the other Ducky", () => {
  render(<RemoteDuckyBar name="Ashins" />);
  fireEvent.click(screen.getByTitle("Minimize"));
  fireEvent.click(screen.getByTitle("Maximize"));
  fireEvent.click(screen.getByTitle("Full screen (F11)"));
  fireEvent.click(screen.getByTitle("Close"));
  expect(chromeCalls()).toEqual([["minimize"], ["maximize", true], ["fullscreen", true], ["close"]]);
});

it("leaves the buttons to the system on a Mac, except in full screen, which has none", async () => {
  Object.assign(window, { pywebview: { platform: "cocoa" } });
  const { container } = render(<RemoteDuckyBar name="Ashins" />);
  const bar = container.querySelector(".remote-ducky-bar")!;
  const shown = () => ["Minimize", "Maximize", "Close"].filter((title) => screen.queryByTitle(title));
  expect([shown(), bar.classList.contains("has-system-buttons")]).toEqual([[], true]);
  await act(async () => document.documentElement.classList.add("window-fullscreen"));
  expect([shown(), bar.classList.contains("has-system-buttons")]).toEqual([["Close"], false]);
  delete (window as { pywebview?: unknown }).pywebview;
});

it("F11 toggles full screen before a stream can send it to the PC", async () => {
  render(<RemoteDuckyBar name="Ashins" />);
  // The focused picture: it sends every key it gets to the PC.
  const picture = document.createElement("video");
  document.body.appendChild(picture);
  const toPc = vi.fn();
  picture.addEventListener("keydown", toPc);
  fireEvent.keyDown(picture, { key: "F11" });
  // The window marks the page once it is full screen.
  await act(async () => document.documentElement.classList.add("window-fullscreen"));
  fireEvent.keyDown(picture, { key: "F11" });
  picture.remove();
  expect(chromeCalls()).toEqual([["fullscreen", true], ["fullscreen", false]]);
  expect(toPc).not.toHaveBeenCalled();
  expect(screen.getByTitle("Exit full screen (F11)")).toBeTruthy();
  expect(screen.queryByTitle("Minimize")).toBeNull();
});

it("offers Fit only while a PC picture shows, sized to it", () => {
  render(<RemoteDuckyBar name="Ashins" />);
  expect(screen.queryByLabelText("Fit to screen")).toBeNull();
  const area = document.createElement("div");
  area.className = "remote-window-screen";
  document.body.appendChild(area);
  act(() => setRemotePicture({ w: 1920, h: 1080 }));
  fireEvent.click(screen.getByLabelText("Fit to screen"));
  area.remove();
  const [op, w, h] = chromeCalls()[0];
  expect([op, w, h]).toEqual(["fit", 1920, 1080]);
});
