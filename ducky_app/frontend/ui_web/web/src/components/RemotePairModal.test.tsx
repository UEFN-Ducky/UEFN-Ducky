// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import type { AgentEvent } from "../types/panel";

let handler: ((e: AgentEvent) => void) | null = null;
let remote = false;
const api = {
  remote_devices_list: vi.fn(async () => ({ ok: true, pending: [] as { id: string; label: string; code: string }[] })),
  remote_pair_decide: vi.fn(async (_id: string, _allow: boolean): Promise<{ ok: boolean; error?: string }> => ({ ok: true })),
};
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => remote }));
vi.mock("../hooks/useAgentEventBus", () => ({
  subscribeAgentEvents: (h: (e: AgentEvent) => void) => {
    handler = h;
    return () => {
      handler = null;
    };
  },
}));

import { RemotePairModal } from "./RemotePairModal";

beforeEach(() => {
  remote = false;
  api.remote_pair_decide.mockClear();
});
afterEach(() => cleanup());

async function ask() {
  render(<RemotePairModal />);
  await act(async () => {});
  await act(async () => {
    handler?.({ type: "remote_pair_request", id: "v1", label: "Pixel", code: "K7Q2MX" } as unknown as AgentEvent);
  });
}

it("shows the code with Deny focused, and Enter never approves", async () => {
  await ask();
  expect(screen.getByText("K7Q2MX")).toBeTruthy();
  const deny = screen.getByRole("button", { name: "Deny" });
  expect(document.activeElement).toBe(deny);
  const allow = screen.getByRole("button", { name: "Allow" });
  allow.focus();
  fireEvent.keyDown(allow, { key: "Enter" });
  expect(api.remote_pair_decide).not.toHaveBeenCalled();
  await act(async () => {
    fireEvent.click(allow);
  });
  expect(api.remote_pair_decide).toHaveBeenCalledWith("v1", true);
  expect(screen.queryByText("K7Q2MX")).toBeNull();
});

it("Deny and Escape deny", async () => {
  await ask();
  await act(async () => {
    fireEvent.keyDown(document, { key: "Escape" });
  });
  expect(api.remote_pair_decide).toHaveBeenCalledWith("v1", false);
});

it("Deny during a waiting Allow leaves the next request on screen, without the first one's error", async () => {
  await ask();
  await act(async () => {
    handler?.({ type: "remote_pair_request", id: "v2", label: "Laptop", code: "ABCDEF" } as unknown as AgentEvent);
  });
  let answer: (r: { ok: boolean; error?: string }) => void = () => {};
  api.remote_pair_decide.mockImplementationOnce(() => new Promise((resolve) => (answer = resolve)));
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "Allow" }));
  });
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "Deny" }));
  });
  expect(api.remote_pair_decide.mock.calls).toEqual([["v1", true], ["v1", false]]);
  expect(screen.getByText("ABCDEF")).toBeTruthy();
  await act(async () => answer({ ok: false, error: "That request expired." }));
  expect(screen.getByText("ABCDEF")).toBeTruthy();
  expect(screen.queryByRole("alert")).toBeNull();
});

it("a failed Allow says why and can be pressed again", async () => {
  await ask();
  api.remote_pair_decide.mockResolvedValueOnce({ ok: false, error: "Unlock the keyring, then try again." });
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "Allow" }));
  });
  expect(screen.getByRole("alert").textContent).toBe("Unlock the keyring, then try again.");
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "Allow" }));
  });
  expect(screen.queryByText("K7Q2MX")).toBeNull();
});

it("a waiting request from before the window opened shows too", async () => {
  api.remote_devices_list.mockResolvedValueOnce({ ok: true, pending: [{ id: "v2", label: "Laptop", code: "ABCDEF" }] });
  render(<RemotePairModal />);
  await act(async () => {});
  expect(screen.getByText("ABCDEF")).toBeTruthy();
});

it("never shows in a remote view: the device asking can't approve itself", async () => {
  remote = true;
  await ask();
  expect(screen.queryByText("K7Q2MX")).toBeNull();
});
