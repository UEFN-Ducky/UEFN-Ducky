// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const api = {
  get_settings: vi.fn(),
  save_agent_settings: vi.fn(),
};

vi.mock("../../hooks/usePanelApi", () => ({ getApi: () => api }));
vi.mock("../../hooks/onApiReady", () => ({
  onApiReady: (fn: (a: typeof api) => void) => {
    fn(api);
    return () => undefined;
  },
}));

import { AgentApiKeyToggle } from "./AgentApiKeyToggle";

const box = () => screen.getByLabelText("Let agents start chats on this key") as HTMLInputElement;

beforeEach(() => {
  api.get_settings.mockReset();
  api.save_agent_settings.mockReset();
});
afterEach(cleanup);

it("a failed settings read says so instead of a silent disabled switch", async () => {
  api.get_settings.mockRejectedValue(new Error("offline"));
  render(<AgentApiKeyToggle providerId="openai" />);
  expect((await screen.findByRole("alert")).textContent).toContain("offline");
  expect(box().disabled).toBe(true);
});

it("a failed save flips the switch back and says why", async () => {
  api.get_settings.mockResolvedValue({ agent_api_keys: [] });
  api.save_agent_settings.mockRejectedValue(new Error("disk full"));
  render(<AgentApiKeyToggle providerId="openai" />);
  await waitFor(() => expect(box().disabled).toBe(false));
  await act(async () => {
    fireEvent.click(box());
  });
  expect(api.save_agent_settings).toHaveBeenCalledWith({ agent_api_keys: ["openai"] });
  await waitFor(() => expect(box().checked).toBe(false));
  expect(screen.getByRole("alert").textContent).toContain("disk full");
});
