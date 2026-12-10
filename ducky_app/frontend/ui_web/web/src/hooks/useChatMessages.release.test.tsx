// @vitest-environment jsdom
import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { ChatMessage } from "../types/panel";

const api = {
  load_messages: vi.fn<(chatId: string) => Promise<ChatMessage[]>>(),
  list_running_agents: vi.fn<() => Promise<string[]>>(),
};
vi.mock("./usePanelApi", () => ({ getApi: () => api }));
vi.mock("./useAgentEventBus", () => ({ useAgentEventSubscription: () => {}, subscribeAgentEvents: () => () => {} }));

import { clearCachedChatMessages } from "./chatMessagesCache";
import { HIDDEN_RELEASE_MS, useChatMessages } from "./useChatMessages";

const rows: ChatMessage[] = [
  { id: 1, role: "user", text: "make the lobby" },
  { id: 2, role: "assistant", text: "The lobby is placed." },
];

/** A pane shown, loaded, then hidden for `ms`. */
async function hiddenFor(chatId: string, ms: number, running = false) {
  api.load_messages.mockResolvedValue(rows);
  api.list_running_agents.mockResolvedValue(running ? [chatId] : []);
  const view = renderHook(({ visible }) => useChatMessages(chatId, visible, running), { initialProps: { visible: true } });
  await waitFor(() => expect(view.result.current.messages).toEqual(rows));
  vi.useFakeTimers();
  view.rerender({ visible: false });
  act(() => { vi.advanceTimersByTime(ms); });
  vi.useRealTimers();
  return view;
}

describe("a chat tab hidden for a while lets go of its rows", () => {
  beforeEach(() => {
    api.load_messages.mockReset();
    api.list_running_agents.mockReset();
  });
  afterEach(() => { cleanup(); vi.useRealTimers(); });

  it("keeps them for a short hide and lets go after HIDDEN_RELEASE_MS", async () => {
    api.load_messages.mockResolvedValue(rows);
    api.list_running_agents.mockResolvedValue([]);
    const view = renderHook(({ visible }) => useChatMessages("short-hide", visible, false), { initialProps: { visible: true } });
    await waitFor(() => expect(view.result.current.messages).toEqual(rows));
    vi.useFakeTimers();
    view.rerender({ visible: false });
    act(() => { vi.advanceTimersByTime(HIDDEN_RELEASE_MS - 1000); });
    expect(view.result.current.messages).toEqual(rows);
    act(() => { vi.advanceTimersByTime(1000); });
    vi.useRealTimers();
    expect(view.result.current.messages).toEqual([]);
    expect(view.result.current.hydrated).toBe(false);
  });

  it("shows the cache's copy at once when shown again, then refreshes", async () => {
    const view = await hiddenFor("back-from-cache", HIDDEN_RELEASE_MS);
    expect(view.result.current.messages).toEqual([]);
    const loads = api.load_messages.mock.calls.length;
    view.rerender({ visible: true });
    expect(view.result.current.messages).toEqual(rows);
    expect(view.result.current.hydrated).toBe(true);
    await waitFor(() => expect(api.load_messages.mock.calls.length).toBe(loads + 1));
  });

  it("loads the newest page when the cache no longer has the chat", async () => {
    const view = await hiddenFor("back-from-disk", HIDDEN_RELEASE_MS);
    clearCachedChatMessages("back-from-disk");
    view.rerender({ visible: true });
    await waitFor(() => expect(view.result.current.messages).toEqual(rows));
    expect(view.result.current.hydrated).toBe(true);
  });

  it("never lets go of a chat whose turn is running", async () => {
    const view = await hiddenFor("running", 0, true);
    act(() => {
      view.result.current.appendUserMessage("keep going");
      view.result.current.setActiveRunId("run-1");
    });
    vi.useFakeTimers();
    act(() => { vi.advanceTimersByTime(HIDDEN_RELEASE_MS * 2); });
    vi.useRealTimers();
    expect(view.result.current.messages.length).toBeGreaterThan(rows.length);
  });

  it("keeps a scrolled-up reader's rows and place", async () => {
    api.load_messages.mockResolvedValue(rows);
    api.list_running_agents.mockResolvedValue([]);
    const view = renderHook(({ visible }) => useChatMessages("reading", visible, false), { initialProps: { visible: true } });
    await waitFor(() => expect(view.result.current.messages).toEqual(rows));
    act(() => view.result.current.onAtBottomChange(false));
    vi.useFakeTimers();
    view.rerender({ visible: false });
    act(() => { vi.advanceTimersByTime(HIDDEN_RELEASE_MS * 2); });
    vi.useRealTimers();
    expect(view.result.current.messages).toEqual(rows);
  });
});
