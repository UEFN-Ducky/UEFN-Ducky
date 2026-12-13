// @vitest-environment jsdom
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { AgentEvent } from "../types/panel";

let handler: ((event: AgentEvent) => void) | null = null;
vi.mock("../hooks/useAgentEventBus", () => ({
  installAgentEventBus: vi.fn(),
  subscribeAgentEvents: (fn: (event: AgentEvent) => void) => {
    handler = fn;
    return () => { handler = null; };
  },
}));
const api = {
  ui_rpc_respond: vi.fn(async () => true),
  ui_rpc_ack: vi.fn(async () => true),
  ui_rpc_active: vi.fn(async () => true),
  ui_rpc_claim: vi.fn(async () => true),
  ui_rpc_pending_questions: vi.fn(async (): Promise<AgentEvent[]> => []),
  get_settings: vi.fn(async () => ({})),
};
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => false }));
vi.mock("../hooks/onApiReady", () => ({
  onApiReady: (fn: (ready: typeof api) => void) => { fn(api); return () => {}; },
}));

import { UI_CLIENT_ID, UiRpcBridge } from "./UiRpcBridge";

const request = (id: string, method: string, params: Record<string, unknown>) =>
  handler?.({ type: "ui_rpc_request", request_id: id, method, params } as unknown as AgentEvent);

beforeEach(() => render(<UiRpcBridge />));
afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

describe("which window answers", () => {
  it("only the window the request is for takes a navigate / show / tour, and says so", async () => {
    request("r1", "list_targets", { route: "workflows", _for_client: "another-window" });
    await new Promise((r) => setTimeout(r, 30));
    expect(api.ui_rpc_ack).not.toHaveBeenCalled();
    expect(api.ui_rpc_respond).not.toHaveBeenCalled();

    request("r2", "list_targets", { route: "workflows", _for_client: UI_CLIENT_ID });
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("r2", expect.objectContaining({ targets: expect.any(Array), actions: expect.any(Array) })));
    expect(api.ui_rpc_ack).toHaveBeenCalledWith("r2");

    request("r3", "list_targets", { route: "workflows" });  // no window named: the first to claim it
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("r3", expect.anything()));
    expect(api.ui_rpc_claim).toHaveBeenCalledWith("r3");

    api.ui_rpc_claim.mockResolvedValueOnce(false);  // another window claimed it first
    request("r5", "list_targets", { route: "workflows" });
    await new Promise((r) => setTimeout(r, 30));
    expect(api.ui_rpc_respond).not.toHaveBeenCalledWith("r5", expect.anything());
  });

  it("closes an approval card here when another window or the phone answered it", async () => {
    const { countAskUserSessionsForConv } = await import("../ask-user");
    request("r7", "ask_user", { conv_id: "c1", questions: [{ id: "agent_permission", prompt: "Allow?", options: [{ id: "once", label: "Allow once" }] }] });
    await waitFor(() => expect(countAskUserSessionsForConv("c1")).toBe(1));
    handler?.({ type: "ui_rpc_settled", request_id: "r7" } as unknown as AgentEvent);
    await waitFor(() => expect(countAskUserSessionsForConv("c1")).toBe(0));
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("r7", { error: "answered in another window" }));
  });

  it("restores unanswered questions after reload and deduplicates live requests", async () => {
    cleanup();
    const event = {
      type: "ui_rpc_request", request_id: "replayed", method: "ask_user",
      params: { conv_id: "restored", questions: [{ id: "q", prompt: "Continue?" }] },
    } as unknown as AgentEvent;
    api.ui_rpc_pending_questions.mockResolvedValueOnce([event]);
    render(<UiRpcBridge />);
    const { countAskUserSessionsForConv } = await import("../ask-user");
    await waitFor(() => expect(countAskUserSessionsForConv("restored")).toBe(1));
    handler?.(event);
    await waitFor(() => expect(countAskUserSessionsForConv("restored")).toBe(1));
    expect(api.ui_rpc_respond).not.toHaveBeenCalledWith("replayed", expect.anything());
    handler?.({ type: "ui_rpc_settled", request_id: "replayed" } as unknown as AgentEvent);
    await waitFor(() => expect(countAskUserSessionsForConv("restored")).toBe(0));
  });

  it("does not restore a question answered while replay was loading", async () => {
    cleanup();
    let release!: (events: AgentEvent[]) => void;
    api.ui_rpc_pending_questions.mockReturnValueOnce(new Promise((resolve) => { release = resolve; }));
    render(<UiRpcBridge />);
    handler?.({ type: "ui_rpc_settled", request_id: "already-answered" } as unknown as AgentEvent);
    release([{
      type: "ui_rpc_request", request_id: "already-answered", method: "ask_user",
      params: { conv_id: "race", questions: [{ id: "q", prompt: "Continue?" }] },
    } as unknown as AgentEvent]);
    await new Promise((resolve) => setTimeout(resolve, 0));
    const { countAskUserSessionsForConv } = await import("../ask-user");
    expect(countAskUserSessionsForConv("race")).toBe(0);
  });

  it("phone back after a drop: closes questions answered meanwhile and shows ones asked meanwhile", async () => {
    // Nov 1 2026: the phone's Waiting for you kept a question answered on the PC while it slept.
    const { countAskUserSessionsForConv } = await import("../ask-user");
    request("old", "ask_user", { conv_id: "slept", questions: [{ id: "q", prompt: "Answered on the PC?" }] });
    await waitFor(() => expect(countAskUserSessionsForConv("slept")).toBe(1));
    api.ui_rpc_pending_questions.mockResolvedValueOnce([{
      type: "ui_rpc_request", request_id: "new", method: "ask_user",
      params: { conv_id: "asked-meanwhile", questions: [{ id: "q", prompt: "New?" }] },
    } as unknown as AgentEvent]);
    handler?.({ type: "remote_resync" } as unknown as AgentEvent);
    await waitFor(() => expect(countAskUserSessionsForConv("slept")).toBe(0));
    await waitFor(() => expect(countAskUserSessionsForConv("asked-meanwhile")).toBe(1));
  });

  it("answers the backend's browser pane requests from the launcher, in the main desktop window only", async () => {
    // Dec 10 2026: the Browser's pages live in the launcher, so the backend asked itself and saw none.
    const { registerOpenPluginUiTab } = await import("../plugin-ui/openPluginUiTab");
    const pane = "plugin:browser:browser::t1";
    let url = "https://example.com";
    const list = vi.fn(async () => ({ ok: true, panes: [{ pane_id: pane, url }] }));
    const state = vi.fn(async () => ({ ok: true, pane_id: pane, url }));
    const command = vi.fn(async () => ({ ok: true, reply: { data: "png" } }));
    Object.assign(api, { browser_pane_list: list, browser_pane_state: state, browser_pane_command: command });
    const { pluginPrefsKey } = await import("../hooks/pluginPrefsStorage");
    localStorage.setItem(pluginPrefsKey(), JSON.stringify({ browser: { agentSites: "example.com" } }));

    request("p0", "browser_pane", { fn: "browser_pane_list", args: [] });  // a popped-out window: not its to answer
    await new Promise((r) => setTimeout(r, 30));
    expect(api.ui_rpc_respond).not.toHaveBeenCalled();

    const unregister = registerOpenPluginUiTab(() => {});
    request("p1", "browser_pane", { fn: "browser_pane_list", args: [] });
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("p1", expect.objectContaining({ ok: true, panes: expect.any(Array) })));
    const shot = { method: "Page.captureScreenshot", params: {} };
    request("p2", "browser_pane", { fn: "browser_pane_command", args: [pane, "devtools", shot] });
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("p2", { ok: true, reply: { data: "png" } }));
    expect(command).toHaveBeenCalledWith(pane, "devtools", shot);

    request("p3", "browser_pane", { fn: "get_settings", args: [] });  // nothing but the pane calls goes through
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("p3", expect.objectContaining({ ok: false })));
    expect(api.get_settings).not.toHaveBeenCalled();

    // Dec 13 2026: the allowed-sites rule lived only in launcher_panes.py, so plugin code calling
    // panel_rpc itself could script or picture any page the person was signed in to.
    command.mockClear();
    url = "https://mail.google.com/mail/u/0/";
    request("p4", "browser_pane", { fn: "browser_pane_command", args: [pane, "devtools", shot] });
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("p4", expect.objectContaining({ ok: false })));
    localStorage.setItem(pluginPrefsKey(), JSON.stringify({ browser: { agentSites: "*" } }));
    url = "https://accounts.google.com/signin";  // account pages stay the person's, even with every site allowed
    request("p5", "browser_pane", { fn: "browser_pane_command", args: [pane, "devtools", shot] });
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("p5", expect.objectContaining({ ok: false })));
    expect(command).not.toHaveBeenCalled();
    request("p6", "browser_pane", { fn: "browser_pane_command", args: [pane, "reload"] });  // plain commands still pass
    await waitFor(() => expect(command).toHaveBeenCalledWith(pane, "reload"));
    localStorage.clear();
    unregister();
  });

  it("claims active when the user clicks or types here", () => {
    api.ui_rpc_active.mockClear();
    fireEvent.pointerDown(document.body);
    expect(api.ui_rpc_active).toHaveBeenCalledWith(UI_CLIENT_ID, true);
  });

  it("with Let Ducky show me things off, the AI's Show me only leaves its button", async () => {
    api.get_settings.mockResolvedValueOnce({ show_me_autoplay: false });
    request("r4", "show", { target: "workflows.toolbar.run", title: "Test" });
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("r4", expect.objectContaining({ deferred: true, shown: false })));
  });
});
