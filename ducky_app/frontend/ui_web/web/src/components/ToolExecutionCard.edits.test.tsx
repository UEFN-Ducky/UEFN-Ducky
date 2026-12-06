// @vitest-environment jsdom
import { cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import type { ChatMessage, FileEditData } from "../types/panel";
import { ToolExecutionCard } from "./ToolExecutionCard";
import { ChatCollapseScopeProvider } from "../hooks/useChatCollapseState";

afterEach(cleanup);

const edit: FileEditData = {
  path: "abs:C:/repo/first.txt", before: "before\n", after: "after\n",
  linesAdded: 1, linesRemoved: 1, kind: "write",
};

it.each([
  ["file_change", 0],
  ["command_execution", 1],
  ["Edit", 0],
  ["mcp__uefn__workspace_edit_file", 0],
])("shows %s changes as file cards, with the tool row only for a command", (name, shells) => {
  const intent: ChatMessage = { id: 1, role: "tool", text: "", tool: { name, arguments: {}, status: "pending" } };
  const done: ChatMessage = { id: 2, role: "success", text: "", tool: {
    name, arguments: {}, status: "success", fileEdit: edit,
    fileEdits: [edit, { ...edit, path: "abs:C:/repo/second.txt" }],
  } };
  const { container } = render(<ChatCollapseScopeProvider scope={`edits-${name}`}>
    <ToolExecutionCard intent={intent} result={done} externalAgent />
  </ChatCollapseScopeProvider>);
  expect(container.querySelectorAll(".tool-execution-card-wrap")).toHaveLength(1);
  // A second "Edit file" row under the file cards says nothing new.
  expect(container.querySelectorAll(".tool-execution-card-shell")).toHaveLength(shells);
  expect(container.querySelectorAll(".tool-file-edit-diff")).toHaveLength(2);
  expect(container.textContent).toContain("first.txt");
  expect(container.textContent).toContain("second.txt");
  expect(container.querySelector(".tool-file-edit-diff-stats")?.textContent).toBe("+1-1");
  fireEvent.click(container.querySelector(".tool-file-edit-diff-header-toggle")!);
  // The diff opens in a popup over the chat, not inside the card.
  const popup = document.querySelector("[role=dialog] .tool-file-edit-diff-code");
  expect(popup?.textContent).toContain("before");
  expect(popup?.textContent).toContain("after");
});

it("preserves legacy single-file cards", () => {
  const row: ChatMessage = { id: 1, role: "success", text: "", tool: { name: "Edit", arguments: {}, fileEdit: edit } };
  const { container } = render(<ToolExecutionCard intent={{ ...row, role: "tool" }} result={row} />);
  expect(container.querySelectorAll(".tool-file-edit-diff")).toHaveLength(1);
});

function terminalRun(fileEdits: FileEditData[], scope: string) {
  const intent: ChatMessage = { id: 1, role: "tool", text: "", tool: { name: "ducky_terminal_run", arguments: {}, status: "pending" } };
  const done: ChatMessage = { id: 2, role: "success", text: "", tool: { name: "ducky_terminal_run", arguments: {}, status: "success", fileEdits } };
  return render(<ChatCollapseScopeProvider scope={scope}>
    <ToolExecutionCard intent={intent} result={done} />
  </ChatCollapseScopeProvider>);
}

it("shows no card for edits that changed nothing (CRLF churn, a checkout)", () => {
  const unchanged = ["a", "b", "c", "d", "e"].map((p) => ({ ...edit, path: `abs:C:/repo/${p}.txt`, linesAdded: 0, linesRemoved: 0 }));
  const { container } = terminalRun(unchanged, "edits-unchanged");
  expect(container.querySelectorAll(".tool-file-edit-diff")).toHaveLength(0);
  expect(container.querySelector(".tool-bulk-file-edits")).toBeNull();
  expect(container.textContent).not.toContain("unchanged");
});

it("folds a command that changed many files into one bar that opens to every card", () => {
  const many = Array.from({ length: 6 }, (_, i) => ({ ...edit, path: `abs:C:/repo/f${i}.txt`, linesAdded: i + 1, linesRemoved: 1 }));
  const { container } = terminalRun(many, "edits-bulk");
  const bar = container.querySelector<HTMLButtonElement>(".tool-bulk-file-edits-toggle")!;
  expect(bar.textContent).toContain("6 files changed");
  expect(bar.querySelector(".tool-file-edit-diff-stat--add")?.textContent).toBe("+21");
  expect(bar.querySelector(".tool-file-edit-diff-stat--remove")?.textContent).toBe("-6");
  expect(bar.getAttribute("aria-expanded")).toBe("false");
  expect(container.querySelectorAll(".tool-file-edit-diff")).toHaveLength(0);
  fireEvent.click(bar);
  expect(container.querySelectorAll(".tool-file-edit-diff")).toHaveLength(6);
  fireEvent.click(bar);
  expect(container.querySelectorAll(".tool-file-edit-diff")).toHaveLength(0);
});

it("does not fabricate a card when authoritative snapshots found no changed file", () => {
  const row: ChatMessage = { id: 1, role: "success", text: "", tool: { name: "Edit", arguments: {}, fileEdit: edit, fileEdits: [] } };
  const { container } = render(<ToolExecutionCard intent={{ ...row, role: "tool" }} result={row} />);
  expect(container.querySelectorAll(".tool-file-edit-diff")).toHaveLength(0);
});
