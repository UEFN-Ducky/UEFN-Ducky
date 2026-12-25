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

it("switches between two shells without closing one", async () => {
  const open = shellOpener();
  const kill = vi.fn(async () => ({}));
  render(<TerminalTab row={rowA} visible openShell={open} killTerminal={kill} />);
  await screen.findByTestId("pane");
  fireEvent.click(screen.getByRole("button", { name: "New terminal" }));
  await waitFor(() => expect(screen.getByTestId("pane").dataset.session).toBe("shop/api#2"));
  expect(open).toHaveBeenLastCalledWith("shop/api", { another: true });
  expect(screen.getAllByRole("tab").map((chip) => chip.textContent)).toEqual(["api 1", "api 2"]);
  fireEvent.click(screen.getByRole("tab", { name: "api 1" }));
  expect(screen.getByTestId("pane").dataset.session).toBe("shop/api#1");
  expect(screen.getByRole("tab", { name: "api 1" }).getAttribute("aria-selected")).toBe("true");
  expect(kill).not.toHaveBeenCalled();
  // Close ends the shown one only; the other keeps its number.
  fireEvent.click(screen.getByRole("button", { name: "Close terminal" }));
  await waitFor(() => expect(screen.getByTestId("pane").dataset.session).toBe("shop/api#2"));
  expect(kill.mock.calls).toEqual([["shop/api#1"]]);
  expect(screen.getAllByRole("tab").map((chip) => chip.textContent)).toEqual(["api 2"]);
});

it("opens a shell as root with a folder and variables", async () => {
  const open = shellOpener();
  render(<TerminalTab row={rowA} visible openShell={open} />);
  await screen.findByTestId("pane");
  fireEvent.click(screen.getByRole("button", { name: "New terminal with options" }));
  fireEvent.change(screen.getByLabelText("User"), { target: { value: "root" } });
  fireEvent.change(screen.getByLabelText("Folder"), { target: { value: "/srv" } });
  fireEvent.change(screen.getByLabelText("Variables"), { target: { value: "not a variable" } });
  fireEvent.click(screen.getByRole("button", { name: "Open" }));
  expect(screen.getByRole("alert").textContent).toContain("NAME=value");
  expect(open).toHaveBeenCalledTimes(1);
  fireEvent.change(screen.getByLabelText("Variables"), { target: { value: "MODE=a=b\n\nEMPTY=" } });
  fireEvent.click(screen.getByRole("button", { name: "Open" }));
  await screen.findByRole("tab", { name: "api 2 (root)" });
  expect(open).toHaveBeenLastCalledWith("shop/api", { another: true, user: "root", workdir: "/srv", env: { MODE: "a=b", EMPTY: "" } });
  await waitFor(() => expect(screen.queryByLabelText("User")).toBeNull());
});

it("offers no user or folder for the sandbox's own shell", async () => {
  render(<TerminalTab row={{ ...rowA, kind: "sandbox" }} visible openShell={shellOpener()} />);
  await screen.findByTestId("pane");
  expect(screen.queryByRole("button", { name: "New terminal with options" })).toBeNull();
});

it("shows the shells that are already open instead of opening one", async () => {
  const open = shellOpener();
  const list = vi.fn(async () => [
    { session_id: "s1", ws_url: "ws://1" },
    { session_id: "s2", ws_url: "ws://2", user: "root" },
    { session_id: "s3", ws_url: "ws://3", debug: true },
  ]);
  render(<TerminalTab row={rowA} visible openShell={open} listShells={list} />);
  await screen.findByTestId("pane");
  expect(screen.getAllByRole("tab").map((chip) => chip.textContent)).toEqual(["api 1", "api 2 (root)", "debug"]);
  expect(open).not.toHaveBeenCalled();
});

it("drops a shell that ended while the tab was hidden", async () => {
  const open = shellOpener();
  const list = vi.fn(async () => [{ session_id: "s1", ws_url: "ws://1" }, { session_id: "s2", ws_url: "ws://2" }]);
  const { rerender } = render(<TerminalTab row={rowA} visible openShell={open} listShells={list} />);
  await screen.findByRole("tab", { name: "api 2" });
  list.mockResolvedValue([{ session_id: "s1", ws_url: "ws://1" }]);
  rerender(<TerminalTab row={rowA} visible={false} openShell={open} listShells={list} />);
  rerender(<TerminalTab row={rowA} visible openShell={open} listShells={list} />);
  await waitFor(() => expect(screen.queryByRole("tab", { name: "api 2" })).toBeNull());
  expect((await screen.findByTestId("pane")).dataset.session).toBe("s1");
});

it("offers a debug shell when the container has none", async () => {
  const open = vi.fn<OpenSandboxShell>(async () => ({ ok: false, code: "unsupported", reason: "no_shell", error: "This container has no shell." }));
  const debug = vi.fn(async (): Promise<SandboxShellReply> => ({ ok: true, session_id: "d1", ws_url: "ws://d" }));
  render(<TerminalTab row={rowA} visible openShell={open} openDebug={debug} />);
  await screen.findByText("This container has no shell.");
  expect(screen.getByText(/\/proc\/1\/root/)).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Open a debug shell" }));
  await screen.findByRole("tab", { name: "debug" });
  expect(debug).toHaveBeenCalledWith("shop/api");
  expect((await screen.findByTestId("pane")).dataset.session).toBe("d1");
  expect(screen.getByText(/\/proc\/1\/root/)).toBeTruthy();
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
