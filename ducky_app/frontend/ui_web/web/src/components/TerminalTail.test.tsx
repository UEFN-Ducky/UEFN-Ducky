// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { registerOpenTerminalTab } from "../navigation/openTerminalTab";
import { FinishedTerminalTail, terminalRunOutput, terminalRunSession } from "./TerminalTail";

afterEach(() => cleanup());

const run = { ok: true, exit_code: 0, output_tail: "__DUCKY_BEGIN_ab12__\n12 passed in 64.52s\n__DUCKY_DONE_ab12__0__" };

it("reads a finished run's output from its result: object, JSON text or MCP content blocks", () => {
  expect(terminalRunOutput(run)).toContain("12 passed");
  expect(terminalRunOutput(JSON.stringify(run))).toContain("12 passed");
  expect(terminalRunOutput([{ type: "text", text: JSON.stringify(run) }])).toContain("12 passed");
  expect(terminalRunOutput({ ok: true, status: "running" })).toBe("");
  expect(terminalRunOutput("not json")).toBe("");
});

it("Open terminal opens the session, and says so when that terminal was closed", async () => {
  const open = vi.fn(async (id: string) => id === "here");
  const stop = registerOpenTerminalTab(open);
  const view = render(<FinishedTerminalTail output="ok" sessionId="here" />);
  fireEvent.click(screen.getByText("Open terminal"));
  await vi.waitFor(() => expect(open).toHaveBeenCalledWith("here"));
  expect(screen.getByText("Open terminal")).toBeTruthy();
  view.rerender(<FinishedTerminalTail output="ok" sessionId="gone" />);
  fireEvent.click(screen.getByText("Open terminal"));
  expect((await screen.findByText("Terminal closed")).closest("button")?.disabled).toBe(true);
  stop();
  expect(terminalRunSession('{"ok":true,"session_id":"s7"}')).toBe("s7");
  expect(terminalRunSession("text")).toBe("");
});

it("a finished test run keeps its output on the card, open, without Ducky's markers", () => {
  render(<FinishedTerminalTail output={run.output_tail} sessionId="s1" />);
  const pre = screen.getByLabelText("Terminal output");
  expect(pre.textContent).toBe("12 passed in 64.52s");
  expect(screen.getByText("Output")).toBeTruthy();
  expect(screen.getByText("Open terminal")).toBeTruthy();
});
