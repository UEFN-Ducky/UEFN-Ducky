// @vitest-environment jsdom
import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { useEffect, useState } from "react";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../hooks/graphActivity", () => ({ requestFocusGraph: vi.fn() }));
vi.mock("../components/rich-content/MarkdownContent", () => ({ MarkdownContent: ({ text }: { text: string }) => <p>{text}</p> }));
const glow = vi.hoisted(() => vi.fn(async (on: boolean) => ({ ok: true, drawn: on })));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => ({ screen_glow: glow }), isRemote: () => false }));

import { registerOpenSettingsEditorTab, registerSettingsTabConsumer, resolveSettingsTab, takePendingSettingsSection } from "../navigation/openSettingsTab";
import { openPanelRoute } from "../navigation/openPanelRoute";
import { registerTarget, unregisterTarget } from "../ui-targets/registry";
import { ShowMeLayer } from "./ShowMeLayer";
import { _resetShowMeForTests, closeShowMe, getShowMeState, playShowMe, type ShowMeRequest } from "./ShowMeService";

/** jsdom lays nothing out: an element has a box unless it is in a folded group or hidden. */
function layOut() {
  Element.prototype.getBoundingClientRect = function box(this: Element) {
    const fold = this.closest("details");
    const folded = !!fold && !fold.open && !fold.querySelector("summary")?.contains(this);
    const w = folded || this.closest("[hidden]") ? 0 : 80;
    return { x: 10, y: 10, left: 10, top: 10, width: w, height: w / 4, right: 10 + w, bottom: 10 + w / 4, toJSON: () => ({}) } as DOMRect;
  };
}
const realBox = Element.prototype.getBoundingClientRect;

/** Settings as SettingsView behaves: its page switches a moment after it is asked. */
function FakeSettings() {
  const [tab, setTab] = useState("General");
  const [section, setSection] = useState("app_data");
  useEffect(() => registerSettingsTabConsumer((t) => { setTimeout(() => setTab(t), 60); }), []);
  useEffect(() => {
    const apply = (d: { section?: string } | null) => { if (d?.section) setTimeout(() => setSection(d.section!), 60); };
    const on = (e: Event) => { takePendingSettingsSection(); apply((e as CustomEvent).detail); };
    apply(takePendingSettingsSection());
    window.addEventListener("ducky:settings-section", on);
    return () => window.removeEventListener("ducky:settings-section", on);
  }, []);
  const toggle = (id: string, label: string) => <div className="general-tab-toggle-row" data-testid={id}><label htmlFor={id}>{label}</label><input type="checkbox" id={id} /></div>;
  return (
    <div className="settings-view" data-settings-tab={tab.toLowerCase()} data-settings-section={section}>
      <nav><button>Audio</button><button>Volume</button></nav>
      <div className="settings-view-main">
        {tab === "General" ? <p>The volume of old pages</p> : null}
        {tab === "General" && section === "permissions" ? toggle("allow_see_uefn", "Allow AI to see UEFN") : null}
        {tab === "Audio" && section === "output" ? <label className="appearance-sounds-row"><span>SFX volume</span></label> : null}
        {tab === "Audio" && section === "voice" ? toggle("toggle-voice-enable", "Enable spoken replies") : null}
        {tab === "Appearance" ? (
          <details>
            <summary><div className="appearance-tab-details-title">Chat</div></summary>
            {toggle("toggle-chat-sticky-questions", "Sticky questions")}
          </details>
        ) : null}
      </div>
    </div>
  );
}

function App({ open }: { open: boolean }) {
  return (
    <>
      <div className="virtual-chat-message-list-root"><p>Where is the SFX volume? Enable spoken replies</p><button>Save</button></div>
      {open ? <FakeSettings /> : null}
      <ShowMeLayer />
    </>
  );
}

const play = async (request: ShowMeRequest, quiet = true) => {
  const out = await playShowMe(request, { quiet });
  await new Promise((r) => setTimeout(r, 20));
  return out;
};
const ringed = () => getShowMeState().phase;

// Show me waits for the page to change; inside act() React changes nothing until act ends.
beforeAll(() => { (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = false; });
beforeEach(async () => {
  layOut();
  _resetShowMeForTests(1500);
  glow.mockClear();
  await new Promise((r) => setTimeout(r, 520));  // the same page asked for twice within half a second is one request
});
afterEach(() => {
  act(() => closeShowMe());
  cleanup();
  Element.prototype.getBoundingClientRect = realBox;
  localStorage.clear();
});

describe("Show me a setting", () => {
  it("opens the setting's own page and section, whatever page came with it", async () => {
    render(<App open />);
    const out = await play({ target: "settings.item.toggle-voice-enable", navigate: "settings.general", title: "Spoken replies", body: "" });
    expect(out).toMatchObject({ shown: true, where: "Settings › Audio › AI Voice", found: "Enable spoken replies" });
    expect(document.querySelector(".settings-view")?.getAttribute("data-settings-section")).toBe("voice");
  });

  it("opens the setting's section also when another section of its page came with it", async () => {
    render(<App open />);
    const out = await play({ target: "settings.item.toggle-voice-enable", navigate: "settings.audio", item_id: "input", title: "Spoken replies", body: "" });
    expect(out).toMatchObject({ shown: true, where: "Settings › Audio › AI Voice" });
  });

  it("by its words: the setting, never the same words in the chat or on the page before", async () => {
    render(<App open />);
    const out = await play({ target: { text: "SFX volume" }, navigate: "settings.audio", title: "Volume", body: "" });
    expect(out).toMatchObject({ shown: true, found: "SFX volume", where: "Settings › Audio › Output" });
  });

  it("the section asked for while Settings was closed is the one it opens on", async () => {
    const view = render(<App open={false} />);
    const stop = registerOpenSettingsEditorTab(() => view.rerender(<App open />));
    const out = await play({ target: "settings.item.allow_see_uefn", title: "UEFN", body: "" });
    expect(out).toMatchObject({ shown: true, where: "Settings › General › Permissions and rules" });
    stop();
  });

  it("unfolds the group a setting is in and rings its whole row", async () => {
    render(<App open />);
    const out = await play({ target: "settings.item.toggle-chat-sticky-questions", title: "Sticky", body: "" });
    expect(out).toMatchObject({ shown: true, found: "Sticky questions", where: "Settings › Appearance › Chat" });
    expect(document.querySelector("details")?.open).toBe(true);
  });

  it("what isn't there closes again and comes back with the closest settings", async () => {
    render(<App open />);
    _resetShowMeForTests(200);
    const out = await play({ target: "settings.audio.microphone", title: "Microphone", body: "" });
    expect(out).toMatchObject({ shown: false, missing: true });
    expect(out.suggestions?.map((s) => s.id)).toContain("settings.item.input.microphone");
    expect(screen.queryByRole("dialog")).toBeNull();
    // The person's own press says it on screen instead.
    await play({ target: "settings.audio.microphone", title: "Microphone", body: "" }, false);
    expect(ringed()).toBe("missing");
  });

  it("does not ring what an open dialog covers", async () => {
    render(<><App open={false} /><div role="dialog" aria-label="Unsaved changes"><button>Keep</button></div></>);
    const el = document.createElement("button");
    el.textContent = "Run";
    document.body.append(el);
    registerTarget("demo.run", el);
    const dialog = screen.getByRole("dialog", { name: "Unsaved changes" });
    document.elementsFromPoint = () => [dialog, el];
    const out = await play({ target: "demo.run", title: "Run", body: "" });
    expect(out.reason).toContain("Unsaved changes");
    delete (document as { elementsFromPoint?: unknown }).elementsFromPoint;
    unregisterTarget("demo.run");
    el.remove();
  });
});

describe("the monitor's glow", () => {
  it("is on for as long as a Show me has the screen", async () => {
    render(<App open />);
    await play({ target: "settings.item.toggle-voice-enable", title: "Spoken replies", body: "" });
    expect(glow).toHaveBeenCalledWith(true);
    expect(glow).not.toHaveBeenCalledWith(false);
    act(() => closeShowMe());
    await waitFor(() => expect(glow).toHaveBeenLastCalledWith(false));
    expect(document.documentElement.dataset.duckyGlow).toBeUndefined();
  });

  it("is the window's own edge where the app can't draw it", async () => {
    glow.mockResolvedValue({ ok: true, drawn: false });
    render(<App open />);
    await play({ target: "settings.item.toggle-voice-enable", title: "Spoken replies", body: "" });
    await waitFor(() => expect(document.documentElement.dataset.duckyGlow).toBe("1"));
    act(() => closeShowMe());
    await waitFor(() => expect(document.documentElement.dataset.duckyGlow).toBeUndefined());
    glow.mockImplementation(async (on: boolean) => ({ ok: true, drawn: on }));
  });
});

describe("Settings pages by name", () => {
  const plugins = [{ id: "Discord", label: "Discord", plugin_id: "discord" }, { id: "media", label: "Island Media Kit", plugin_id: "island-media-kit" }];
  it("in any letter case, by id, label or plugin", () => {
    expect(resolveSettingsTab("discord", plugins)).toBe("Discord");
    expect(resolveSettingsTab("island media kit", plugins)).toBe("media");
    expect(resolveSettingsTab("island-media-kit", plugins)).toBe("media");
    expect(resolveSettingsTab("AUDIO", plugins)).toBe("Audio");
    expect(resolveSettingsTab("Feedback", plugins)).toBe("Support");
    expect(resolveSettingsTab("nothing", plugins)).toBeNull();
  });
  it("a page inside a tab, and a section by item", () => {
    expect(openPanelRoute("settings.tab", "Memory")).toMatchObject({ ok: true, tab: "LLMs", section: "entries" });
    expect(openPanelRoute("settings.audio", "output")).toMatchObject({ tab: "Audio", section: "output" });
    expect(openPanelRoute("settings.llms", "anthropic")).toMatchObject({ tab: "LLMs", item_id: "anthropic" });
  });
});
