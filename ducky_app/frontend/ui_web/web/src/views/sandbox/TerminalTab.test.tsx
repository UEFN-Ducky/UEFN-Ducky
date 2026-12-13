// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const settings = vi.hoisted(() => ({ enabled: true }));

vi.mock("../../terminal/TerminalPane", () => ({
  TerminalPane: (p: { sessionId: string; wsUrl: string; visible: boolean }) => (
    <div data-testid="pane" data-session={p.sessionId} data-visible={String(p.visible)} />
  ),
}));

vi.mock("../../contexts/TerminalsSettingsContext", () => ({
  useTerminalsSettings: () => ({ enabled: settings.enabled, loaded: true, setEnabled: async () => {} }),
}));

import {
  forgetSandboxShells,
  TerminalTab,
  type OpenSandboxShell,
  type SandboxShellReply,
  type TerminalTabProps,
} from "./TerminalTab";

const rowA: TerminalTabProps["row"] = { id: "shop/api", name: "shop › api", kind: "container", state: "running" };
const rowB: TerminalTabProps["row"] = { id: "shop/db", name: "shop › db", kind: "container", state: "running" };

let counter = 0;
function shellOpener(extra: Partial<SandboxShellReply> = {}) {
  return vi.fn<OpenSandboxShell>(async (rowId) => {
    counter += 1;
    return { ok: true, session_id: `${rowId}#${counter}`, ws_url: `ws://127.0.0.1/t/${counter}`, ...extra } as SandboxShellReply;
  });
}

beforeEach(() => {
  counter = 0;
  settings.enabled = true;
  forgetSandboxShells();
});

afterEach(() => {
  cleanup();
});

it("asks for a shell once and shows the terminal", async () => {
  const open = shellOpener();
  const kill = vi.fn(async () => ({}));
  const { rerender } = render(<TerminalTab row={rowA} visible openShell={open} killTerminal={kill} />);
  const pane = await screen.findByTestId("pane");
  expect(pane.dataset.session).toBe("shop/api#1");
  expect(pane.dataset.visible).toBe("true");
  rerender(<TerminalTab row={rowA} visible={false} openShell={open} killTerminal={kill} />);
  expect(screen.getByTestId("pane").dataset.visible).toBe("false");
  rerender(<TerminalTab row={rowA} visible openShell={open} killTerminal={kill} />);
  expect(open).toHaveBeenCalledTimes(1);
  expect(open).toHaveBeenCalledWith("shop/api");
});

it("waits until the tab first shows", () => {
  const open = shellOpener();
  render(<TerminalTab row={rowA} visible={false} openShell={open} />);
  expect(open).not.toHaveBeenCalled();
});

it("keeps one shell per row", async () => {
  const open = shellOpener();
  const kill = vi.fn(async () => ({}));
  const { rerender, unmount } = render(<TerminalTab row={rowA} visible openShell={open} killTerminal={kill} />);
  await waitFor(() => expect(screen.getByTestId("pane").dataset.session).toBe("shop/api#1"));
  rerender(<TerminalTab row={rowB} visible openShell={open} killTerminal={kill} />);
  await waitFor(() => expect(screen.getByTestId("pane").dataset.session).toBe("shop/db#2"));
  rerender(<TerminalTab row={rowA} visible openShell={open} killTerminal={kill} />);
  await waitFor(() => expect(screen.getByTestId("pane").dataset.session).toBe("shop/api#1"));
  // Logs, then Terminal again: the tab remounts.
  unmount();
  render(<TerminalTab row={rowA} visible openShell={open} killTerminal={kill} />);
  expect((await screen.findByTestId("pane")).dataset.session).toBe("shop/api#1");
  expect(open).toHaveBeenCalledTimes(2);
  expect(kill).not.toHaveBeenCalled();
});

it("asks once when two views mount together", async () => {
  const open = shellOpener();
  render(
    <>
      <TerminalTab row={rowA} visible openShell={open} />
      <TerminalTab row={rowA} visible openShell={open} />
    </>,
  );
  await waitFor(() => expect(screen.getAllByTestId("pane")).toHaveLength(2));
  expect(open).toHaveBeenCalledTimes(1);
});

it("New terminal ends the old one first", async () => {
  const calls: string[] = [];
  const open = vi.fn<OpenSandboxShell>(async (rowId) => {
    counter += 1;
    calls.push(`open ${counter}`);
    return { ok: true, session_id: `${rowId}#${counter}`, ws_url: "ws://x" };
  });
  const kill = vi.fn(async (id: string) => {
    calls.push(`kill ${id}`);
    return {};
  });
  render(<TerminalTab row={rowA} visible openShell={open} killTerminal={kill} />);
  await screen.findByTestId("pane");
  fireEvent.click(screen.getByRole("button", { name: "New terminal" }));
  await waitFor(() => expect(screen.getByTestId("pane").dataset.session).toBe("shop/api#2"));
  expect(calls).toEqual(["open 1", "kill shop/api#1", "open 2"]);
});

it("Close terminal ends the shell and offers to open one", async () => {
  const open = shellOpener();
  const kill = vi.fn(async () => ({}));
  render(<TerminalTab row={rowA} visible openShell={open} killTerminal={kill} />);
  await screen.findByTestId("pane");
  fireEvent.click(screen.getByRole("button", { name: "Close terminal" }));
  await screen.findByText("Terminal closed.");
  expect(kill).toHaveBeenCalledWith("shop/api#1");
  expect(screen.queryByTestId("pane")).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Open terminal" }));
  expect((await screen.findByTestId("pane")).dataset.session).toBe("shop/api#2");
});

it("shows a refusal with its fix", async () => {
  const open = vi.fn<OpenSandboxShell>(async () => ({
    ok: false,
    code: "invalid",
    reason: "stopped",
    error: "shop › api is stopped.",
    fix: "Start it, then open the terminal.",
  }));
  const onStart = vi.fn();
  const stopped = { ...rowA, state: "stopped" as const };
  render(<TerminalTab row={stopped} visible openShell={open} onStart={onStart} />);
  await screen.findByText("shop › api is stopped.");
  expect(screen.getByText("Start it, then open the terminal.")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Start" }));
  expect(onStart).toHaveBeenCalledTimes(1);
  expect(screen.queryByTestId("pane")).toBeNull();
});

it("shows the walls badge's buttons when walls are missing", async () => {
  const open = vi.fn<OpenSandboxShell>(async () => ({
    ok: false,
    code: "unsupported",
    reason: "no_walls",
    error: "This PC has no sandbox walls.",
    fix: "Turn on the Linux VM.",
  }));
  render(<TerminalTab row={rowA} visible openShell={open} wallsFix={<button type="button">Set up walls</button>} />);
  await screen.findByText("This PC has no sandbox walls.");
  expect(screen.getByRole("button", { name: "Set up walls" })).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
});

it("says terminals are off", async () => {
  settings.enabled = false;
  const open = shellOpener();
  render(<TerminalTab row={rowA} visible openShell={open} />);
  expect(screen.getByText("Terminals are turned off in Settings.")).toBeTruthy();
  expect(open).not.toHaveBeenCalled();
});

it("says terminals are off when the shell is refused for it", async () => {
  const open = vi.fn<OpenSandboxShell>(async () => ({
    ok: false,
    code: "forbidden",
    reason: "terminals_off",
    error: "terminals are off",
  }));
  render(<TerminalTab row={rowA} visible openShell={open} />);
  expect(await screen.findByText("Terminals are turned off in Settings.")).toBeTruthy();
});

it("does not end the shell on unmount", async () => {
  const open = shellOpener();
  const kill = vi.fn(async () => ({}));
  const { unmount } = render(<TerminalTab row={rowA} visible openShell={open} killTerminal={kill} />);
  await screen.findByTestId("pane");
  unmount();
  forgetSandboxShells();
  expect(kill).not.toHaveBeenCalled();
});

it("marks a VM sandbox as Linux", async () => {
  const open = shellOpener({ wall: "linux_vm" });
  render(<TerminalTab row={rowA} visible openShell={open} />);
  await screen.findByTestId("pane");
  expect(screen.getByText("Linux")).toBeTruthy();
});

it("does not mark a native sandbox as Linux", async () => {
  const open = shellOpener({ wall: "native" });
  render(<TerminalTab row={rowA} visible openShell={open} />);
  await screen.findByTestId("pane");
  expect(screen.queryByText("Linux")).toBeNull();
});
