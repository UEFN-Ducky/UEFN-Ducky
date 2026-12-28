// @vitest-environment jsdom
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { ChatMessage } from "../types/panel";
import type { ChatRow } from "../utils/chatMessageGroups";

vi.mock("./MessageBubble", () => ({ MessageBubble: (p: { text: string }) => <div>{p.text}</div> }));
vi.mock("./EditableUserMessage", () => ({ EditableUserMessage: (p: { text: string }) => <div>{p.text}</div> }));
vi.mock("./ToolExecutionCard", () => ({ ToolExecutionCard: () => <div data-tool /> }));
vi.mock("./AgentActivityPanel", () => ({ AgentActivityPanel: () => null }));
vi.mock("./ChatPlanPopup", () => ({ ChatPlanPopup: () => null }));
vi.mock("../ask-user", () => ({ AskUserForm: () => null, settleAskUser: vi.fn() }));

import { findChatMatch, findMatchRange, requestChatMatch, type ChatMatchTarget } from "../navigation/chatMatch";
import { TURN_ROW_PAGE, VirtualChatMessageList } from "./VirtualChatMessageList";

const STEP = 2 ** 32;
const bubble = (seq: number, role: "user" | "assistant", text: string, n = 0): ChatRow =>
  ({ kind: "bubble", id: String(seq * STEP + n), role, text });
const target = (seq: number, query: string, preview = ""): ChatMatchTarget => ({ seq, query, preview, serial: 1, at: Date.now() });
/** Message 2t asks, message 2t+1 answers. */
const history = (from: number, to: number): ChatRow[] =>
  Array.from({ length: to - from }, (_, i) => from + i).flatMap((t) => [bubble(2 * t, "user", `q${t}`), bubble(2 * t + 1, "assistant", `answer ${t} Threadripper`)]);

describe("finding a search hit among the rows", () => {
  it("picks the row the preview came from, not the message's first row", () => {
    const rows = [bubble(1, "assistant", "Threadripper is one option"), bubble(3, "assistant", "Reading.", 0), bubble(3, "assistant", "| 65 | 9-12 |\n| Threadripper 9970X | 256 GB |", 4)];
    expect(findChatMatch(rows, target(3, "threadripper", "…9-12 | | Threadripper 9970X | 256…"))).toEqual({ rowId: String(3 * STEP + 4), tool: undefined });
  });
  it("asks for older rows until the message is loaded, and waits while nothing is", () => {
    expect(findChatMatch([bubble(5, "user", "threadripper")], target(2, "threadripper"))).toBe("older");
    expect(findChatMatch([], target(2, "threadripper"))).toBeNull();
  });
  it("finds words inside a tool call", () => {
    const intent = { id: 2 * STEP, role: "tool", text: "", tool: { id: "t1", name: "web_search", arguments: { query: "threadripper price" } } } as ChatMessage;
    const rows: ChatRow[] = [{ kind: "activity", id: `activity-${2 * STEP}`, items: [{ kind: "tool", id: String(2 * STEP), intent, result: null }] }];
    expect(findChatMatch(rows, target(2, "threadripper"))).toMatchObject({ rowId: `activity-${2 * STEP}`, tool: { id: "t1" } });
  });
  it("ranges the drawn words: the whole word first, across bold and any case", () => {
    const root = document.createElement("div");
    root.innerHTML = "<p>Going</p><p>so <b>GO</b> bigger</p>";
    expect(findMatchRange(root, "go")?.toString()).toBe("GO");
    expect(findMatchRange(root, "go bigger")?.toString()).toBe("GO bigger");
    expect(findMatchRange(root, "nothing")).toBeNull();
  });
});

describe("clicking a search hit", () => {
  let top = 0;
  const marked: string[] = [];
  beforeEach(() => {
    vi.useFakeTimers();
    top = 999_999;
    marked.length = 0;
    vi.stubGlobal("CSS", { highlights: { set: (_: string, h: { range: Range }) => marked.push(h.range.startContainer.nodeValue ?? ""), delete: () => {} } });
    vi.stubGlobal("Highlight", class { constructor(public range: Range) {} });
    Object.defineProperty(HTMLElement.prototype, "scrollTo", { value: () => {}, configurable: true });
    // The words sit at 8,100 px (turn 10, 800 px a turn); the view is 600 px high.
    Object.defineProperty(Range.prototype, "getBoundingClientRect", { value: () => ({ top: 8_100 - top, height: 20 }), configurable: true });
  });
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.unstubAllGlobals();
    delete (Range.prototype as { getBoundingClientRect?: unknown }).getBoundingClientRect;
  });

  function open(convId: string, rows: ChatRow[]) {
    const noop = () => {};
    const props = {
      rows, convId, showActivityPanel: false, activityHeaderOnly: false, isWaitingOnLinked: false, waitingLinked: [],
      isAtBottom: true, hasNewBelow: false, editableRowId: null, composerMode: "agent" as const, composerModel: "m",
      setComposerModel: noop, composerCodingAgent: "ducky", setComposerCodingAgent: noop, onResend: noop,
      onAtBottomChange: vi.fn(), onReachTop: vi.fn(), onJumpToLatest: noop, onOpenChat: noop, onStopLinked: noop,
      allChats: [], linkedAgents: [], activityLines: [], chatPlan: null, chatPlanProgress: null, planAllDone: false,
    };
    const view = render(<VirtualChatMessageList {...props} />);
    const scroller = document.querySelector<HTMLElement>(".virtual-chat-message-list-scroller")!;
    Object.defineProperties(scroller, {
      clientHeight: { value: 600, configurable: true },
      scrollTop: { get: () => top, set: (v: number) => { top = v; }, configurable: true },
    });
    // One act per frame: the list draws between frames, as in the browser.
    const frames = () => { for (let i = 0; i < 30; i++) act(() => { vi.advanceTimersByTime(17); }); };
    return { view, props, scroller, frames };
  }
  const click = (convId: string, seq: number, query = "threadripper") =>
    act(() => requestChatMatch(convId, { message_id: seq, preview: "" }, query));

  it("mounts the message far above the tail and puts its words mid-view", () => {
    const { props, frames } = open("a", history(0, 100));
    expect(document.body.textContent).not.toContain("answer 10 ");
    click("a", 21);
    frames();
    expect(marked.at(-1)).toBe("answer 10 Threadripper");
    expect(top).toBe(8_110 - 300);
    expect(props.onAtBottomChange).toHaveBeenLastCalledWith(false);
  });

  it("loads older pages until the message is there", () => {
    const { view, props, frames } = open("b", history(50, 100));
    click("b", 21);
    expect(props.onReachTop).toHaveBeenCalledTimes(1);
    act(() => view.rerender(<VirtualChatMessageList {...props} rows={history(30, 100)} />));
    expect(props.onReachTop).toHaveBeenCalledTimes(2);
    expect(marked).toEqual([]);
    act(() => view.rerender(<VirtualChatMessageList {...props} rows={history(0, 100)} />));
    frames();
    expect(marked.at(-1)).toBe("answer 10 Threadripper");
  });

  it("shows a row hidden above the tail of a long reply", () => {
    const long = [bubble(0, "user", "q"), ...Array.from({ length: TURN_ROW_PAGE + 40 }, (_, i) => bubble(1 + i, "assistant", i === 5 ? "the Threadripper line" : `step ${i}`))];
    const { frames } = open("c", long);
    expect(document.body.textContent).not.toContain("the Threadripper line");
    click("c", 6);
    frames();
    expect(marked.at(-1)).toBe("the Threadripper line");
  });

  it("a scroll by the reader ends the jump, and a title hit starts none", () => {
    const { scroller, frames } = open("d", history(0, 100));
    act(() => requestChatMatch("d", { message_id: "title", preview: "" }, "threadripper"));
    frames();
    expect(marked).toEqual([]);
    click("d", 21);
    fireEvent.wheel(scroller, { deltaY: -50 });
    top = 1_234;
    frames();
    expect(top).toBe(1_234);
  });
});
