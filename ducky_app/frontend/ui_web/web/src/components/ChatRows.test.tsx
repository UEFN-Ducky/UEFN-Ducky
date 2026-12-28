// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
vi.mock("./DuckyParade", () => ({ DuckyParadeOverlay: ({ label }: { label: string }) => <div>{label}</div> }));
vi.mock("./VirtualChatMessageList", () => ({ VirtualChatMessageList: () => <div>message list</div> }));
vi.mock("./ChatPaneEmptyState", () => ({ ChatPaneEmptyState: () => <div>empty chat</div> }));
import type { ChatMessage } from "../types/panel";
import { chatRunReducer, initialRunState } from "../hooks/chatRun/chatRunReducer";
import { ChatRows, PARK_HIDDEN_MS, useChatRowModel, type ChatRowsProps } from "./ChatRows";

const base = {
  chatId: "rows-chat",
  isFocus: false,
  isPopup: false,
  hydrated: true,
  loadError: null,
  messageCount: 0,
  onRetry: () => {},
  isEmpty: false,
  showEmptyState: false,
  emptyState: {},
  onZoomChange: () => {},
  listRef: null,
  list: {},
} as unknown as ChatRowsProps;

afterEach(cleanup);

it("shows Loading until the chat is loaded, then the list", () => {
  const { rerender } = render(<ChatRows {...base} hydrated={false} />);
  expect(screen.getByText("Loading")).toBeTruthy();
  rerender(<ChatRows {...base} />);
  expect(screen.getByText("message list")).toBeTruthy();
});

it("offers Retry on a load error and the empty state for an empty chat", () => {
  const onRetry = vi.fn();
  const { rerender } = render(<ChatRows {...base} loadError="Could not load" onRetry={onRetry} />);
  expect(screen.getByRole("alert").textContent).toContain("Could not load");
  fireEvent.click(screen.getByRole("button", { name: "Retry" }));
  expect(onRetry).toHaveBeenCalledTimes(1);
  rerender(<ChatRows {...base} isEmpty showEmptyState />);
  expect(screen.getByText("empty chat")).toBeTruthy();
});

it("unmounts the message list of a tab hidden for 5 minutes and remounts it when shown", () => {
  vi.useFakeTimers();
  try {
    const { rerender } = render(<ChatRows {...base} visible={false} />);
    act(() => { vi.advanceTimersByTime(PARK_HIDDEN_MS - 1000); });
    expect(screen.queryByText("message list")).toBeTruthy();
    act(() => { vi.advanceTimersByTime(1000); });
    expect(screen.queryByText("message list")).toBeNull();
    rerender(<ChatRows {...base} visible />);
    expect(screen.queryByText("message list")).toBeTruthy();
  } finally {
    vi.useRealTimers();
  }
});

// Row ids are message index * 1000 + row index (chat_rows.ROW_ID_STEP), so they have gaps.
const gapped: ChatMessage[] = [
  { id: 3000, role: "user", text: "build it" },
  { id: 3001, role: "assistant", text: "on it" },
  { id: 4000, role: "user", text: "thanks" },
];

const rowModel = (messages: ChatMessage[]) =>
  renderHook(() =>
    useChatRowModel({ messages, agentRunning: false, activeRunId: null, streamBuffer: "", streamThinking: "" }),
  ).result.current;

it("ids 3000, 3001, 4000 render as three rows in order", () => {
  const { rows, editableRowId } = rowModel(gapped);
  expect(rows.map((r) => r.id)).toEqual(["3000", "3001", "4000"]);
  expect(editableRowId).toBe("4000");
});

it("a message sent into the running turn shows last at once and is never the editable one", () => {
  const waiting = [{ id: "q1", text: "use blue too" }];
  const model = (agentRunning: boolean) =>
    renderHook(() =>
      useChatRowModel({ messages: gapped, agentRunning, activeRunId: null, streamBuffer: "", streamThinking: "", waiting }),
    ).result.current;
  const running = model(true);
  expect(running.rows.at(-1)).toMatchObject({ kind: "bubble", id: "waiting-q1", role: "user", text: "use blue too", waiting: true });
  expect(running.editableRowId).toBe("4000");
  // The turn ended before taking it: the idle drain sends it as a normal message instead.
  expect(model(false).rows.some((r) => r.id === "waiting-q1")).toBe(false);
});

it("a message the running turn took in says it has no answer yet, until the first words of one", () => {
  const messages: ChatMessage[] = [...gapped, { id: 4001, role: "assistant", text: "on it" }, { id: 4002, role: "user", text: "eta?", steered: true }];
  const view = renderHook(
    (p: { agentRunning: boolean; streamBuffer: string; streamThinking: string }) =>
      useChatRowModel({ messages, activeRunId: null, ...p }),
    { initialProps: { agentRunning: true, streamBuffer: "", streamThinking: "The user" } },
  );
  const eta = () => view.result.current.rows.find((r) => r.id === "4002");
  const first = eta();
  expect(first).toMatchObject({ unanswered: true });
  view.rerender({ agentRunning: true, streamBuffer: "", streamThinking: "The user asks" });
  expect(eta()).toBe(first); // the bubble is not drawn again on every piece of a thought
  view.rerender({ agentRunning: true, streamBuffer: "About", streamThinking: "The user asks" });
  expect(eta()).not.toHaveProperty("unanswered");
  view.rerender({ agentRunning: false, streamBuffer: "", streamThinking: "" });
  expect(eta()).not.toHaveProperty("unanswered");
});

it("loading the same gapped rows again keeps one row per id", () => {
  const once = chatRunReducer({ ...initialRunState }, { type: "loaded", rows: gapped });
  const twice = chatRunReducer(once, { type: "loaded", rows: gapped });
  expect(twice.messages.map((m) => m.id)).toEqual([3000, 3001, 4000]);
  expect(rowModel(twice.messages).rows).toHaveLength(3);
});
