// @vitest-environment jsdom
import { cleanup, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const api = vi.hoisted(() => ({ load_chat_turns: vi.fn() }));
vi.mock("./usePanelApi", () => ({ getApi: () => api }));

import { useChatTurnIndex } from "./useChatTurnIndex";

const TURNS = [{ id: 0, text: "a" }, { id: 10, text: "b" }, { id: 20, text: "c" }, { id: 90, text: "d" }];

beforeEach(() => api.load_chat_turns.mockReset().mockResolvedValue(TURNS));
afterEach(cleanup);

it("gives the messages above the loaded part, asked for once while older rows come in", async () => {
  const view = renderHook(({ oldest }) => useChatTurnIndex("c1", oldest, true), { initialProps: { oldest: 50 } });
  await waitFor(() => expect(view.result.current.map((t) => t.id)).toEqual([0, 10, 20]));
  view.rerender({ oldest: 15 });
  expect(view.result.current.map((t) => t.id)).toEqual([0, 10]);
  view.rerender({ oldest: 0 });
  expect(view.result.current).toEqual([]);
  expect(api.load_chat_turns).toHaveBeenCalledTimes(1);
  // The chat was loaded anew and now starts later than that answer reached.
  view.rerender({ oldest: 200 });
  await waitFor(() => expect(api.load_chat_turns).toHaveBeenCalledTimes(2));
});

it("asks nothing for a chat that is loaded from its start, or hidden", () => {
  renderHook(() => useChatTurnIndex("c2", 0, true));
  renderHook(() => useChatTurnIndex("c3", 50, false));
  renderHook(() => useChatTurnIndex("c4", undefined, true));
  expect(api.load_chat_turns).not.toHaveBeenCalled();
});
