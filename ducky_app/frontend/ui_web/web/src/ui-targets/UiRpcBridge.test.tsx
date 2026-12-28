// @vitest-environment jsdom
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { AgentEvent } from "../types/panel";

let batched: ((event: AgentEvent) => void) | null = null;
let immediate: ((event: AgentEvent) => void) | null = null;
/** An event as the bus hands it on: at once, then again with the next frame. */
const handler = (event: AgentEvent) => { immediate?.(event); batched?.(event); };
vi.mock("../hooks/useAgentEventBus", () => ({
  installAgentEventBus: vi.fn(),
  subscribeAgentEvents: (fn: (event: AgentEvent) => void) => {
    batched = fn;
    return () => { batched = null; };
  },
  subscribeAgentEventsImmediate: (fn: (event: AgentEvent) => void) => {
    immediate = fn;
    return () => { immediate = null; };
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
  handler({ type: "ui_rpc_request", request_id: id, method, params } as unknown as AgentEvent);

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
    handler({ type: "ui_rpc_settled", request_id: "r7" } as unknown as AgentEvent);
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
    handler(event);
    await waitFor(() => expect(countAskUserSessionsForConv("restored")).toBe(1));
    expect(api.ui_rpc_respond).not.toHaveBeenCalledWith("replayed", expect.anything());
    handler({ type: "ui_rpc_settled", request_id: "replayed" } as unknown as AgentEvent);
    await waitFor(() => expect(countAskUserSessionsForConv("restored")).toBe(0));
  });

  it("does not restore a question answered while replay was loading", async () => {
    cleanup();
    let release!: (events: AgentEvent[]) => void;
    api.ui_rpc_pending_questions.mockReturnValueOnce(new Promise((resolve) => { release = resolve; }));
    render(<UiRpcBridge />);
    handler({ type: "ui_rpc_settled", request_id: "already-answered" } as unknown as AgentEvent);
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
    handler({ type: "remote_resync" } as unknown as AgentEvent);
    await waitFor(() => expect(countAskUserSessionsForConv("slept")).toBe(0));
    await waitFor(() => expect(countAskUserSessionsForConv("asked-meanwhile")).toBe(1));
  });

  it("answers the backend's browser pane requests from the launcher, in the main desktop window only", async () => {
    // Dec 10 2026: the Browser's pages live in the launcher, so the backend asked itself and saw none.
    const { registerOpenPluginUiTab } = await import("../plugin-ui/openPluginUiTab");
    const pane = "plugin:browser:browser::t1";
    let agents = true;
    const list = vi.fn(async () => ({ ok: true, panes: [{ pane_id: pane, url: "https://example.com", agents }] }));
    const state = vi.fn(async () => ({ ok: true, pane_id: pane, url: "https://example.com", agents }));
    const command = vi.fn(async () => ({ ok: true, reply: { data: "png" } }));
    Object.assign(api, { browser_pane_list: list, browser_pane_state: state, browser_pane_command: command });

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
    agents = false;
    request("p4", "browser_pane", { fn: "browser_pane_command", args: [pane, "devtools", shot] });
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("p4", { ok: false, error: expect.stringContaining("lets agents use") }));
    expect(command).not.toHaveBeenCalled();
    request("p6", "browser_pane", { fn: "browser_pane_command", args: [pane, "reload"] });  // plain commands still pass
    await waitFor(() => expect(command).toHaveBeenCalledWith(pane, "reload"));
    unregister();
  });
});

describe("a minimized window", () => {
  it("answers for the browser before any frame, and only once", async () => {
    // Dec 27 2026: minimized, the page heard "read_ready" with the next frame, up to a minute
    // later; the search had gone on without the browser and found nothing.
    const { registerOpenPluginUiTab } = await import("../plugin-ui/openPluginUiTab");
    const unregister = registerOpenPluginUiTab(() => {});
    const command = vi.fn(async () => ({ ok: true }));
    Object.assign(api, { browser_pane_command: command });
    const hello = { type: "ui_rpc_request", request_id: "m1", method: "browser_pane", params: { fn: "browser_pane_command", args: ["", "read_ready"] } } as unknown as AgentEvent;
    immediate?.(hello);
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("m1", { ok: true }));
    batched?.(hello);  // the window is shown again
    // What belongs in the order of the agents' events waits for its frame, and comes once too.
    const list = { type: "ui_rpc_request", request_id: "m2", method: "list_targets", params: { route: "workflows" } } as unknown as AgentEvent;
    immediate?.(list);
    await new Promise((r) => setTimeout(r, 30));
    expect(command).toHaveBeenCalledTimes(1);
    expect(api.ui_rpc_respond).toHaveBeenCalledTimes(1);
    batched?.(list);
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("m2", expect.anything()));
    unregister();
  });
});

describe("what a plugin backend sees of the person's pages", () => {
  // Dec 23 2026: any plugin backend read the full address and title of every open page, and an
  // address can hold a reset link or a sign-in code.
  const pane = "plugin:browser:browser::t1";
  const mail = {
    pane_id: pane, url: "https://mail.google.com/mail/u/0/#inbox/FMfcg?code=secret", title: "Your reset link",
    cert_error: "ERR_CERT_DATE_INVALID", failed: "https://mail.google.com/reset?token=1", ready: true,
  };
  const docs = { pane_id: `${pane}2`, url: "http://localhost:5199/docs?x=1", title: "Docs", cert_error: "", failed: "", agents: true };
  let unregister: () => void = () => {};
  beforeEach(async () => {
    const { registerOpenPluginUiTab } = await import("../plugin-ui/openPluginUiTab");
    unregister = registerOpenPluginUiTab(() => {});
  });
  afterEach(() => unregister());

  const answer = async (id: string, fn: string, args: unknown[] = []) => {
    request(id, "browser_pane", { fn, args });
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith(id, expect.anything()));
    return (api.ui_rpc_respond.mock.calls as unknown[][]).find((c) => c[0] === id)![1] as Record<string, unknown>;
  };

  it("a page agents may use: everything, as the launcher said it", async () => {
    Object.assign(api, { browser_pane_state: vi.fn(async () => ({ ok: true, ...docs })) });
    expect(await answer("s1", "browser_pane_state", [docs.pane_id])).toEqual({ ok: true, ...docs });
  });

  it("a page agents may not use: only its site", async () => {
    Object.assign(api, { browser_pane_state: vi.fn(async () => ({ ok: true, ...mail, agents: false })) });
    expect(await answer("s2", "browser_pane_state", [pane])).toEqual({
      ok: true, pane_id: pane, url: "https://mail.google.com/", title: "", cert_error: "", failed: "",
      ready: true, agents: false, limited: true,
    });
  });

  it("a list with both: each row on its own", async () => {
    Object.assign(api, { browser_pane_list: vi.fn(async () => ({ ok: true, panes: [mail, docs] })) });
    const out = await answer("s3", "browser_pane_list");
    const [first, second] = out.panes as Record<string, unknown>[];
    expect(first).toMatchObject({ url: "https://mail.google.com/", title: "", limited: true });  // no agents key: limited
    expect(second).toEqual(docs);
    const blank = { ...mail, url: "about:blank" };
    Object.assign(api, { browser_pane_list: vi.fn(async () => ({ ok: true, panes: [blank] })) });
    expect(((await answer("s4", "browser_pane_list")).panes as Record<string, unknown>[])[0].url).toBe("");
  });

  it("the padlock: cookie names only on pages agents may use, the count always", async () => {
    const cookies = [{ name: "SID", domain: ".google.com" }, { name: "HSID", domain: ".google.com" }];
    const site = { url: mail.url, title: mail.title, host: "mail.google.com", cookies, cookie_count: 2 };
    let agents = false;
    Object.assign(api, {
      browser_site_security: vi.fn(async () => ({ ok: true, pane_id: pane, site })),
      browser_pane_state: vi.fn(async () => ({ ok: true, ...mail, agents })),
    });
    const limited = await answer("c1", "browser_site_security", [pane]);
    expect(limited.site).toMatchObject({ url: "https://mail.google.com/", title: "", cookies: [], cookie_count: 2, limited: true });
    agents = true;
    expect((await answer("c2", "browser_site_security", [pane])).site).toEqual(site);
  });
});

describe("Python asks for sites and private windows", () => {
  let unregister: () => void = () => {};
  const opened = vi.fn();
  beforeEach(async () => {
    const { registerOpenPluginUiTab } = await import("../plugin-ui/openPluginUiTab");
    unregister = registerOpenPluginUiTab(opened);
  });
  afterEach(() => unregister());

  it("browser_sites lists, asks and removes through the app", async () => {
    const sites = { ok: true, all_until: 0, sites: [{ host: "example.com", at: 1, chat: "c1" }], pending: [] };
    const list = vi.fn(async () => sites);
    const askSite = vi.fn(async () => ({ ok: true, pending: true }));
    const remove = vi.fn(async () => ({ ok: true }));
    Object.assign(api, { browser_sites_list: list, browser_site_ask: askSite, browser_site_remove: remove });
    request("b1", "browser_sites", { action: "list" });
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("b1", sites));
    request("b2", "browser_sites", { action: "ask", host: " Mail.Google.com ", conv_id: "c9" });
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("b2", { ok: true, pending: true }));
    expect(askSite).toHaveBeenCalledWith("mail.google.com", "c9");
    request("b3", "browser_sites", { action: "remove", host: "*" });
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("b3", { ok: true }));
    expect(remove).toHaveBeenCalledWith("*");
    request("b4", "browser_sites", { action: "ask" });  // no host: nothing is asked
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("b4", expect.objectContaining({ ok: false })));
    expect(askSite).toHaveBeenCalledTimes(1);
  });

  it("open_plugin_panel opens one more window of a panel by its instance", async () => {
    request("o1", "open_plugin_panel", { plugin_id: "browser", panel_id: "browser", instance: "privateagent" });
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("o1", { ok: true, tab: "plugin:browser:browser~privateagent", background: false }));
    expect(opened).toHaveBeenCalledWith("browser", "browser", undefined, { background: false, instance: "privateagent" });
    request("o2", "open_plugin_panel", { plugin_id: "browser", panel_id: "browser", instance: "../plugin:discord" });
    await waitFor(() => expect(api.ui_rpc_respond).toHaveBeenCalledWith("o2", { error: expect.stringContaining("instance") }));
    expect(opened).toHaveBeenCalledTimes(1);
  });
});

describe("unchanged", () => {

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
