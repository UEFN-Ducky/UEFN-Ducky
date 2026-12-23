// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

// Every other bridge call answers empty (lists and loads [], everything else {}): the pane renders offline.
const overrides = vi.hoisted(() => ({
  get_models_catalog: async () => ({
    models: [{ id: "claude-opus-5-5", name: "Claude Opus", provider: "anthropic", provider_key: "anthropic" }],
    default_model: "claude-opus-5-5",
  }),
  get_key_status: async () => ({ anthropic: true }),
  send_message: (async () => ({ run_id: "r1" })) as (...args: unknown[]) => Promise<unknown>,
}));
const api = vi.hoisted(() => new Proxy({} as Record<string, unknown>, {
  get: (_t, key) => {
    if (key === "then") return undefined;
    if (key in overrides) return overrides[key as keyof typeof overrides];
    return async () => (/^(list|load)_/.test(String(key)) ? [] : {});
  },
}));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => false, requireApi: () => api }));
vi.mock("../remote/directTransport", () => ({ getDirectTransport: () => null }));

import { ChatPane } from "./ChatPane";
import { ConfirmModalProvider } from "../contexts/ConfirmModalContext";
import { loadModelsCatalog } from "../hooks/modelsCatalogCache";
import { setCachedChatComposer } from "../hooks/chatComposerCache";
import { pushLocalAgentEvent } from "../hooks/useAgentEventBus";
import type { ChatTab, MessageAttachmentDto } from "../types/panel";

const WHY = "Model 'eyeless' does not support images — pick a vision model or remove images.";
const PICTURE: MessageAttachmentDto = { kind: "image", name: "shot.png", mime: "image/png", data_base64: "aGk=" };
// Not in the gateways' list: the window lets its picture go and the backend decides.
const UNLISTED = "brand-new-model";

function chatOn(id: string, model: string): ChatTab {
  return { id, name: "Builder", title: "Builder", codingAgent: "ducky", model } as unknown as ChatTab;
}

function withDraft(tab: ChatTab, text: string, attachments: MessageAttachmentDto[]) {
  setCachedChatComposer(tab.id, {
    inputText: text, agentMode: "agent", selectedModel: String(tab.model), selectedModelDisplayName: String(tab.model),
    codingAgent: "ducky", attachments,
  });
}

function Pane({ tab }: { tab: ChatTab }) {
  return (
    <ConfirmModalProvider>
      <ChatPane chat={tab} visible allChats={[tab]} onOpenChat={() => {}} isAgentRunning={false} />
    </ConfirmModalProvider>
  );
}

/** The backend's refusal: its `error` event first, then the reply. */
function refusing() {
  return vi.fn(async (convId: unknown) => {
    pushLocalAgentEvent({ type: "error", conv_id: String(convId), text: WHY });
    return { run_id: "", refused: WHY };
  });
}

beforeEach(async () => {
  vi.stubGlobal("matchMedia", () => ({ matches: false, addEventListener() {}, removeEventListener() {} }));
  vi.stubGlobal("ResizeObserver", class { observe() {} unobserve() {} disconnect() {} });
  await loadModelsCatalog({ force: true });
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

it("a refused send goes back in the box with its picture, its bubble goes, and the reason shows once", async () => {
  const tab = chatOn("chat-refused", UNLISTED);
  withDraft(tab, "look at this", [PICTURE]);
  const refuse = refusing();
  overrides.send_message = refuse;
  render(<Pane tab={tab} />);
  const box = screen.getByRole("textbox");
  await act(async () => {});
  expect(box.textContent).toBe("look at this");

  fireEvent.click(screen.getByTitle("Send"));
  await waitFor(() => expect(refuse).toHaveBeenCalledTimes(1));
  expect((refuse.mock.calls[0] as unknown[])[5]).toEqual([PICTURE]);
  await waitFor(() => expect(box.textContent).toBe("look at this"));
  // The bubble and the event's own row are gone: the reason is said once, under the box.
  await waitFor(() => expect(screen.getAllByText(WHY)).toHaveLength(1));
  expect(screen.queryAllByText("look at this").every((el) => box === el || box.contains(el))).toBe(true);

  // Sent again, the same text and the same picture go.
  const send = vi.fn(async () => ({ run_id: "r2" }));
  overrides.send_message = send;
  fireEvent.click(screen.getByTitle("Send"));
  await waitFor(() => expect(send).toHaveBeenCalledTimes(1));
  const again = send.mock.calls[0] as unknown[];
  expect(again[1]).toBe("look at this");
  expect(again[5]).toEqual([PICTURE]);
});

it("a refusal never writes over what the person typed meanwhile", async () => {
  const tab = chatOn("chat-refused-typed", UNLISTED);
  withDraft(tab, "look at this", [PICTURE]);
  let reply: (value: unknown) => void = () => {};
  const held = vi.fn(() => new Promise((resolve) => { reply = resolve; }));
  overrides.send_message = held;
  render(<Pane tab={tab} />);
  const box = screen.getByRole("textbox");
  await act(async () => {});
  fireEvent.click(screen.getByTitle("Send"));
  await waitFor(() => expect(held).toHaveBeenCalledTimes(1));
  box.focus();
  box.textContent = "and this too";
  fireEvent.input(box);
  await act(async () => {});
  await act(async () => {
    pushLocalAgentEvent({ type: "error", conv_id: tab.id, text: WHY });
    reply({ run_id: "", refused: WHY });
  });
  await waitFor(() => expect(box.textContent).toMatch(/^look at this\s*and this too$/));
  expect(screen.getAllByText(WHY)).toHaveLength(1);
});

it("a listed model that can't see holds a picture back; a model the list doesn't know lets it go", async () => {
  const blind = chatOn("chat-listed-blind", "claude-opus-5-5");
  withDraft(blind, "look", [PICTURE]);
  const first = render(<Pane tab={blind} />);
  await act(async () => {});
  expect(first.container.querySelector(".composer-attach-warning.is-vision-blocked")).not.toBeNull();
  first.unmount();

  const unknown = chatOn("chat-unlisted", UNLISTED);
  withDraft(unknown, "look", [PICTURE]);
  const send = vi.fn(async () => ({ run_id: "r3" }));
  overrides.send_message = send;
  const second = render(<Pane tab={unknown} />);
  await act(async () => {});
  expect(second.container.querySelector(".is-vision-blocked")).toBeNull();
  fireEvent.click(screen.getByTitle("Send"));
  await waitFor(() => expect(send).toHaveBeenCalledTimes(1));
  expect((send.mock.calls[0] as unknown[])[5]).toEqual([PICTURE]);
});
