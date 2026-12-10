// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ChatMessage, FileEditData } from "../types/panel";

const api = vi.hoisted(() => ({ load_tool_file_edits: vi.fn() }));
vi.mock("../hooks/usePanelApi", async (orig) => ({ ...(await orig<object>()), getApi: () => api }));
vi.mock("../verse-editor/VerseEditorProvider", () => ({ useVerseEditorOptional: () => null }));
const { ToolExecutionCard } = await import("./ToolExecutionCard");
const { ChatCollapseScopeProvider } = await import("../hooks/useChatCollapseState");

const whole: FileEditData = { path: "big.verse", before: "same\nold", after: "same\nnew", linesAdded: 1, linesRemoved: 1, kind: "write" };
const stub: FileEditData = { ...whole, before: "", after: "", contentOmitted: true };

// A running turn's card: its rows have no saved (numeric) id yet.
function openLiveDiff(scope: string) {
  const tool = { id: "call-7", name: "Edit", arguments: {}, status: "success", fileEdit: stub, fileEdits: [stub] };
  const intent: ChatMessage = { id: "live-1" as unknown as number, role: "tool", text: "", tool: { ...tool, status: "pending" } };
  const done: ChatMessage = { id: "live-2" as unknown as number, role: "success", text: "", tool };
  const view = render(<ChatCollapseScopeProvider scope={scope}>
    <ToolExecutionCard intent={intent} result={done} convId="chat1" />
  </ChatCollapseScopeProvider>);
  fireEvent.click(view.container.querySelector(".tool-file-edit-diff-header-toggle")!);
}

beforeEach(() => api.load_tool_file_edits.mockReset());
afterEach(() => { cleanup(); vi.useRealTimers(); });

it("a live card's diff is read by its tool call id", async () => {
  api.load_tool_file_edits.mockResolvedValue({ ok: true, fileEdits: [whole] });
  openLiveDiff("live-edit");
  await waitFor(() => expect(screen.getByRole("dialog").querySelector(".tool-file-edit-diff-code")?.textContent).toContain("new"));
  expect(api.load_tool_file_edits).toHaveBeenCalledWith("chat1", null, "call-7");
});

it("asks again while the checkpoint has yet to store the edit, never showing an empty diff", async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  api.load_tool_file_edits
    .mockResolvedValueOnce({ ok: false, error: "No file edit in that row" })
    .mockResolvedValue({ ok: true, fileEdits: [whole] });
  openLiveDiff("live-edit-retry");
  expect(screen.getByRole("status").textContent).toBe("Loading the changes…");
  await vi.advanceTimersByTimeAsync(1_000);
  await waitFor(() => expect(screen.getByRole("dialog").querySelector(".tool-file-edit-diff-code")?.textContent).toContain("old"));
  expect(api.load_tool_file_edits).toHaveBeenCalledTimes(2);
});
