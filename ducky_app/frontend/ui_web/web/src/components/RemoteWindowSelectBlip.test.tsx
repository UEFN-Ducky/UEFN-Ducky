// @vitest-environment jsdom
import { act, cleanup, render } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

// One failed window list (a phone's network blip) must not end the stream.
const api = vi.hoisted(() => ({ list_window_views: vi.fn() }));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => true }));
vi.mock("../contexts/ConfirmModalContext", () => ({
  useConfirmModal: () => ({ confirm: async () => false, alert: async () => undefined }),
}));

import { RemoteWindowSelect } from "./RemoteWindowView";

afterEach(cleanup);

it("a failed window list keeps the window on screen", async () => {
  const uefn = { id: "42", title: "UEFN - Island", kind: "uefn" };
  api.list_window_views.mockResolvedValueOnce([uefn]).mockRejectedValue(new Error("network"));
  const onChange = vi.fn();
  render(<RemoteWindowSelect value="42" onChange={onChange} />);
  await act(async () => {
    await new Promise((r) => setTimeout(r, 0));
  });
  // Next poll fails.
  await act(async () => {
    await new Promise((r) => setTimeout(r, 2100));
  });
  expect(api.list_window_views.mock.calls.length).toBeGreaterThan(1);
  expect(onChange).not.toHaveBeenCalledWith("");
}, 10_000);
