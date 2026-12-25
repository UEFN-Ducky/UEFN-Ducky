// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";

const openChat = vi.fn((_id: string) => true);
const openSettings = vi.fn();
const openSandbox = vi.fn();
let sandboxReady = true;
let pushed: ((event: Record<string, unknown>) => void) | null = null;

vi.mock("../hooks/usePanelApi", () => ({ isRemote: () => false }));
vi.mock("../hooks/usePanelPushBus", () => ({
  subscribePanelPush: (fn: (event: Record<string, unknown>) => void) => {
    pushed = fn;
    return () => {
      pushed = null;
    };
  },
}));
vi.mock("../navigation/openChatReference", () => ({ requestOpenChatTab: (id: string) => openChat(id) }));
vi.mock("../hooks/graphActivity", () => ({ requestFocusGraph: vi.fn() }));
vi.mock("../navigation/openWorkflowsTab", () => ({ requestOpenWorkflowsTab: vi.fn() }));
vi.mock("../navigation/openSandboxTab", () => ({ canOpenSandboxTab: () => sandboxReady, requestOpenSandboxTab: (target?: unknown) => openSandbox(target) }));
vi.mock("../navigation/openSettingsTab", () => ({ requestOpenSettings: (tab: string) => openSettings(tab) }));

import { installOpenFromNotification } from "./openFromParent";

afterEach(() => {
  openChat.mockClear();
  openSettings.mockClear();
  openSandbox.mockClear();
  sandboxReady = true;
  vi.useRealTimers();
});

describe("a clicked notification", () => {
  it("opens its chat in the window it opened, and never again at a later reload", () => {
    const stop = installOpenFromNotification();
    const ago = (seconds: number) => Date.now() / 1000 - seconds;
    pushed?.({ type: "open_target", kind: "chat", id: "old", at: ago(3600), replayed: true });
    expect(openChat).not.toHaveBeenCalled();
    pushed?.({ type: "open_target", kind: "chat", id: "now", at: ago(4), replayed: true });
    expect(openChat).toHaveBeenCalledWith("now");
    stop();
  });

  it("opens the chat it names", () => {
    const stop = installOpenFromNotification();
    pushed?.({ type: "open_target", kind: "chat", id: "c1" });
    expect(openChat).toHaveBeenCalledWith("c1");
    expect(openSettings).not.toHaveBeenCalled();
    stop();
  });

  it("opens Settings > General for a PC memory warning, Support for a kept crash report, and no other tab", () => {
    const stop = installOpenFromNotification();
    pushed?.({ type: "open_target", kind: "settings", id: "General" });
    expect(openSettings).toHaveBeenCalledWith("General");
    pushed?.({ type: "open_target", kind: "settings", id: "Support" });
    expect(openSettings).toHaveBeenLastCalledWith("Support");
    pushed?.({ type: "open_target", kind: "settings", id: "Account" });
    expect(openSettings).toHaveBeenCalledTimes(2);
    expect(openChat).not.toHaveBeenCalled();
    stop();
  });

  it("opens the Sandbox tab for a sandbox notice: on the row it is about, or plainly for a job", () => {
    const stop = installOpenFromNotification();
    pushed?.({ type: "open_target", kind: "sandbox", id: "row:chat-1/worker" });
    expect(openSandbox).toHaveBeenLastCalledWith({ conv_id: "chat-1", name: "worker", pane: "logs" });
    pushed?.({ type: "open_target", kind: "sandbox", id: "job:42" });
    expect(openSandbox).toHaveBeenLastCalledWith(undefined);
    expect(openChat).not.toHaveBeenCalled();
    stop();
  });

  it("waits for a window that is still loading before it opens the Sandbox tab", () => {
    vi.useFakeTimers();
    sandboxReady = false;
    const stop = installOpenFromNotification();
    pushed?.({ type: "open_target", kind: "sandbox", id: "row:chat-1/web" });
    expect(openSandbox).not.toHaveBeenCalled();
    sandboxReady = true;
    vi.advanceTimersByTime(300);
    expect(openSandbox).toHaveBeenCalledTimes(1);
    stop();
  });
});
