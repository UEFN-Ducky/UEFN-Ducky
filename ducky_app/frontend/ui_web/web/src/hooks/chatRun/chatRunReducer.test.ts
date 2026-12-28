import { describe, expect, it } from "vitest";
import type { AgentEvent, ChatMessage } from "../../types/panel";
import { agentStepText } from "../../utils/agentActivity";
import { appendStreamRow, buildCommittedChatRows, coalesceActivityRows, type ChatRow } from "../../utils/chatMessageGroups";
import {
  chatRunReducer,
  initialRunState,
  isRunActive,
  isUserTwin,
  type RunAction,
  type RunState,
} from "./chatRunReducer";

function run(state: RunState, ...actions: RunAction[]): RunState {
  return actions.reduce(chatRunReducer, state);
}

function ev(event: AgentEvent): RunAction {
  return { type: "agentEvent", event };
}

const lastRole = (s: RunState) => s.messages[s.messages.length - 1]?.role;
const texts = (s: RunState) => s.messages.map((m) => m.text);

describe("chatRunReducer — send / accept / stream lifecycle", () => {
  it("send appends the user row and enters 'sending' with the stream cleared", () => {
    const s = run(initialRunState, { type: "send", text: "hello" });
    expect(s.status).toBe("sending");
    expect(s.runId).toBeNull();
    expect(s.stopped).toBe(false);
    expect(lastRole(s)).toBe("user");
    expect(s.messages.at(-1)?.text).toBe("hello");
    expect(s.stream).toBe("");
    expect(isRunActive(s)).toBe(true);
  });

  it("send carries attachments only when present", () => {
    const withAtt = run(initialRunState, {
      type: "send",
      text: "hi",
      attachments: [{ kind: "file", name: "a.txt", text: "x" }],
    });
    expect(withAtt.messages.at(-1)?.attachments).toHaveLength(1);
    const without = run(initialRunState, { type: "send", text: "hi", attachments: [] });
    expect(without.messages.at(-1)?.attachments).toBeUndefined();
  });

  it("sendAccepted moves to 'running' and records the run id", () => {
    const s = run(initialRunState, { type: "send", text: "hi" }, { type: "sendAccepted", runId: "r1" });
    expect(s.status).toBe("running");
    expect(s.runId).toBe("r1");
  });

  it("stopOptimistic (send rejected, no run id) returns to idle", () => {
    const s = run(initialRunState, { type: "send", text: "hi" }, { type: "stopOptimistic" });
    expect(s.status).toBe("idle");
    expect(isRunActive(s)).toBe(false);
  });

  it("text_delta accumulates the answer stream and stays running", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "text_delta", text: "Hel" }),
      ev({ type: "text_delta", text: "lo" }),
    );
    expect(s.status).toBe("running");
    expect(s.stream).toBe("Hello");
  });

  it("thinking accumulates separately from the answer", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      ev({ type: "thinking", text: "reason " }),
      ev({ type: "thinking", text: "more" }),
    );
    expect(s.thinking).toBe("reason more");
    expect(s.stream).toBe("");
  });
});

describe("chatRunReducer — tool interleaving (Cursor-style flush)", () => {
  it("a tool flushes streamed thinking+answer into committed rows above the tool row", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "thinking", text: "let me look" }),
      ev({ type: "text_delta", text: "checking" }),
      ev({ type: "tool", text: "read_file", tool: { name: "workspace_read_file", arguments: {} } }),
    );
    // user, flushed-thinking(assistant), flushed-answer(assistant), tool
    const roles = s.messages.map((m) => m.role);
    expect(roles).toEqual(["user", "assistant", "assistant", "tool"]);
    expect(s.messages[1].thinking).toBe("let me look");
    expect(s.messages[2].text).toBe("checking");
    expect(s.stream).toBe("");
    expect(s.thinking).toBe("");
  });

  it("tool with nothing buffered appends only the tool row", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      ev({ type: "tool", text: "t", tool: { name: "ping", arguments: {} } }),
    );
    expect(s.messages.map((m) => m.role)).toEqual(["user", "tool"]);
  });

  it("tool_done appends a success or error result row", () => {
    const ok = run(
      initialRunState,
      { type: "send", text: "hi" },
      ev({ type: "tool", text: "t", tool: { name: "ping", arguments: {} } }),
      ev({ type: "tool_done", success: true, text: "done", tool: { name: "ping", arguments: {} } }),
    );
    expect(lastRole(ok)).toBe("success");
    const bad = run(
      initialRunState,
      { type: "send", text: "hi" },
      ev({ type: "tool_done", success: false, text: "boom" }),
    );
    expect(lastRole(bad)).toBe("error");
  });

  it("mints unique ids across a multi-row tool flush", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      ev({ type: "thinking", text: "a" }),
      ev({ type: "text_delta", text: "b" }),
      ev({ type: "tool", text: "t", tool: { name: "ping", arguments: {} } }),
    );
    const ids = s.messages.map((m) => String(m.id));
    expect(new Set(ids).size).toBe(ids.length);
  });
});

describe("chatRunReducer — turn completion", () => {
  it("assistant_done commits the buffered answer+thinking into one bubble", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "thinking", text: "hmm" }),
      ev({ type: "text_delta", text: "Answer" }),
      ev({ type: "assistant_done" }),
    );
    const last = s.messages.at(-1)!;
    expect(last.role).toBe("assistant");
    expect(last.text).toBe("Answer");
    expect(last.thinking).toBe("hmm");
    expect(s.stream).toBe("");
    expect(s.thinking).toBe("");
  });

  it("a group note is its own row: an idle group stays idle and a live reply keeps streaming", () => {
    const note = ev({ type: "assistant_done", note: true, text: "*Assignment from Lead:* go\n\nDone.", author: { name: "Builder" } });
    const idle = run(initialRunState, note);
    expect(idle.status).toBe("idle");
    expect(isRunActive(idle)).toBe(false);
    expect(idle.messages.at(-1)?.author?.name).toBe("Builder");
    const live = run(initialRunState, { type: "send", text: "hi" }, { type: "sendAccepted", runId: "r1" },
      ev({ type: "text_delta", text: "Half a repl" }), note);
    expect(live.stream).toBe("Half a repl");
    expect(live.status).toBe("running");
    expect(texts(live).at(-1)).toContain("Done.");
  });

  it("assistant_done shows the pictures the turn's tools made, also with no words", () => {
    const picture = { kind: "image", name: "gen_1.png", mime: "image/png", generated: "gen_1.png" } as never;
    const start = [{ type: "send", text: "draw" } as const, { type: "sendAccepted", runId: "r1" } as const];
    const said = run(initialRunState, ...start, ev({ type: "text_delta", text: "Here." }), ev({ type: "assistant_done", attachments: [picture] }));
    expect(said.messages.at(-1)).toMatchObject({ role: "assistant", text: "Here.", attachments: [picture] });
    const quiet = run(initialRunState, ...start, ev({ type: "assistant_done", attachments: [picture] }));
    expect(quiet.messages.at(-1)).toMatchObject({ role: "assistant", attachments: [picture] });
  });

  it("assistant_done with nothing buffered commits no row", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      ev({ type: "assistant_done" }),
    );
    expect(s.messages.map((m) => m.role)).toEqual(["user"]);
  });

  it("assistant_done commits event.text when stream was empty", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "assistant_done", text: "Artist here!", author: { name: "Artist" } }),
    );
    const last = s.messages.at(-1)!;
    expect(last.role).toBe("assistant");
    expect(last.text).toBe("Artist here!");
    expect(last.author?.name).toBe("Artist");
  });

  it("delegation_warning commits a visible error-styled row", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "do it" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "delegation_warning", text: "No specialist was started." }),
    );
    expect(s.messages.map((m) => m.role)).toEqual(["user", "error"]);
    expect(s.messages[1].text).toContain("No specialist was started.");
  });

  it("agent_stopped(done) at bottom clears the run and requests a reload", () => {
    const before = run(initialRunState, { type: "send", text: "hi" }, { type: "sendAccepted", runId: "r1" });
    const s = run(before, ev({ type: "agent_stopped", reason: "done" }));
    expect(s.status).toBe("idle");
    expect(s.runId).toBeNull();
    expect(s.reloadToken).toBe(before.reloadToken + 1);
  });

  it("agent_stopped(done) when scrolled up flags new-below instead of reloading", () => {
    const before = run(
      initialRunState,
      { type: "atBottom", atBottom: false },
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
    );
    const s = run(before, ev({ type: "agent_stopped", reason: "done" }));
    expect(s.status).toBe("idle");
    expect(s.hasNewBelow).toBe(true);
    expect(s.reloadToken).toBe(before.reloadToken);
  });

  it("agent_stopped(cancelled) commits partial stream and does not reload", () => {
    const before = run(
      initialRunState,
      { type: "atBottom", atBottom: false },
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "thinking", text: "planning folders" }),
    );
    const s = run(before, ev({ type: "agent_stopped", reason: "cancelled" }));
    expect(s.reloadToken).toBe(before.reloadToken);
    expect(s.messages.at(-1)?.role).toBe("assistant");
    expect(s.messages.at(-1)?.thinking).toBe("planning folders");
    expect(s.messages.at(-1)?.incomplete).toBe(true);
  });
});

describe("chatRunReducer — errors", () => {
  it("a crash folds the partial answer into an interrupted assistant bubble", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "text_delta", text: "half" }),
      ev({ type: "error", text: "network blew up" }),
    );
    const last = s.messages.at(-1)!;
    expect(last.role).toBe("assistant");
    expect(last.text).toBe("half");
    expect(last.incomplete).toBe(true);
    expect(last.error).toBe("network blew up");
    expect(s.status).toBe("idle");
  });

  it("continue strips the interrupt and starts a turn without a new user row", () => {
    const crashed = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "text_delta", text: "half" }),
      ev({ type: "thinking", text: "hmm" }),
      ev({ type: "error", text: "Reached max turns (25)" }),
    );
    const tsKeep = crashed.messages.at(-1);
    const s = run(crashed, { type: "continue" });
    expect(s.status).toBe("sending");
    expect(s.messages.filter((m) => m.role === "user")).toHaveLength(1);
    const last = s.messages.at(-1)!;
    expect(last.role).toBe("assistant");
    expect(last.text).toBe("half");
    expect(last.thinking).toBe("hmm");
    expect(last.incomplete).toBeUndefined();
    expect(last.error).toBeUndefined();
    expect(last.id).toBe(tsKeep?.id);
    expect(s.messages).toHaveLength(crashed.messages.length);
  });

  it("continue drops an empty error-only bubble", () => {
    const crashed = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "error", text: "Reached max turns (25)" }),
    );
    const s = run(crashed, { type: "continue" });
    expect(s.status).toBe("sending");
    expect(s.messages.at(-1)?.role).toBe("user");
    expect(s.messages.some((m) => m.incomplete)).toBe(false);
  });

  it("a crash with nothing streamed appends an interrupted assistant bubble", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "error", text: "boom" }),
    );
    const last = s.messages.at(-1)!;
    expect(last.role).toBe("assistant");
    expect(last.incomplete).toBe(true);
    expect(last.error).toBe("boom");
    expect(s.status).toBe("idle");
  });

  it("error 'Cancelled' keeps partial stream/thinking and does not reload", () => {
    const before = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "thinking", text: "hmm" }),
      ev({ type: "text_delta", text: "partial" }),
    );
    const s = run(before, ev({ type: "error", text: "Cancelled" }));
    expect(s.status).toBe("idle");
    expect(s.stopped).toBe(true);
    expect(s.reloadToken).toBe(before.reloadToken);
    const last = s.messages.at(-1)!;
    expect(last.role).toBe("assistant");
    expect(last.text).toBe("partial");
    expect(last.thinking).toBe("hmm");
    expect(last.incomplete).toBe(true);
  });
});

describe("chatRunReducer — stop latch & run identity", () => {
  it("invalidate latches 'stopped' so later events are ignored", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      { type: "invalidate" },
      ev({ type: "text_delta", text: "late" }),
      ev({ type: "assistant_done" }),
    );
    expect(s.stream).toBe("");
    expect(s.messages.map((m) => m.role)).toEqual(["user"]);
  });

  it("a user stop beats a still-live global running-set (wedged backend thread)", () => {
    // Repro: backend thread is stuck in a blocking tool call, so it stays in the
    // global running-set and externalRunning never drops. Before the fix, isRunActive
    // OR'd in externalRunning and the Stop button never cleared no matter how many
    // times it was pressed. The stop latch must win.
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      { type: "externalRunning", running: true },
      { type: "invalidate" }, // user presses Stop
      { type: "stopOptimistic" },
    );
    expect(s.stopped).toBe(true);
    expect(s.externalRunning).toBe(true); // backend still churning
    expect(isRunActive(s)).toBe(false); // ...but the UI honors the stop
  });

  it("the next send releases the stop latch", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "one" },
      { type: "invalidate" },
      { type: "send", text: "two" },
      ev({ type: "text_delta", text: "ok" }),
    );
    expect(s.stopped).toBe(false);
    expect(s.stream).toBe("ok");
  });

  it("events for a different run id are dropped once we know our id", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "text_delta", text: "mine", run_id: "r1" }),
      ev({ type: "text_delta", text: "theirs", run_id: "r2" }),
    );
    expect(s.stream).toBe("mine");
  });

  it("events with no run id are accepted before we learn ours", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      ev({ type: "text_delta", text: "early" }),
    );
    expect(s.stream).toBe("early");
  });

  it("stop commits partial stream/thinking and latches stopped", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "thinking", text: "working" }),
      ev({ type: "text_delta", text: "half" }),
      { type: "stop" },
    );
    expect(s.status).toBe("idle");
    expect(s.stopped).toBe(true);
    expect(s.stream).toBe("");
    const last = s.messages.at(-1)!;
    expect(last.role).toBe("assistant");
    expect(last.text).toBe("half");
    expect(last.thinking).toBe("working");
    expect(last.incomplete).toBe(true);
    expect(isRunActive(s)).toBe(false);
  });

  it("stop closes an in-flight tool with a cancelled result so its card stops spinning", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "tool", text: "", tool: { name: "run_tool", arguments: { a: 1 }, status: "pending" } }),
      { type: "stop" },
    );
    const last = s.messages.at(-1)!;
    expect(last.role).toBe("error");
    expect(last.tool?.status).toBe("cancelled");
    expect(last.tool?.name).toBe("run_tool");
    expect(last.tool?.arguments).toEqual({ a: 1 });
  });

  it("stop with no tool in flight mints no synthetic cancelled row", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "text_delta", text: "answer" }),
      { type: "stop" },
    );
    expect(s.messages.some((m) => m.tool?.status === "cancelled")).toBe(false);
  });

  it("a backend 'Cancelled' error also closes an in-flight tool", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "tool", text: "", tool: { name: "run_tool", arguments: {}, status: "pending" } }),
      ev({ type: "error", text: "Cancelled" }),
    );
    expect(s.messages.at(-1)?.tool?.status).toBe("cancelled");
    expect(s.stopped).toBe(true);
  });

  it("agent_stopped(cancelled) closes an in-flight tool", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "tool", text: "", tool: { name: "run_tool", arguments: {}, status: "pending" } }),
      ev({ type: "agent_stopped", reason: "cancelled" }),
    );
    expect(s.messages.at(-1)?.tool?.status).toBe("cancelled");
    expect(s.status).toBe("idle");
  });
});

describe("chatRunReducer — reconcile (the send-race guard)", () => {
  it("never clears while status is 'sending', even on repeated confirmations", () => {
    let s = run(initialRunState, { type: "send", text: "hi" });
    for (let i = 0; i < 5; i++) s = chatRunReducer(s, { type: "reconcile", running: false });
    expect(s.status).toBe("sending");
    expect(isRunActive(s)).toBe(true);
  });

  it("a confirmed 'not running' clears a running turn and requests a reload", () => {
    const before = run(initialRunState, { type: "send", text: "hi" }, { type: "sendAccepted", runId: "r1" });
    const s = chatRunReducer(before, { type: "reconcile", running: false });
    expect(s.status).toBe("idle");
    expect(s.runId).toBeNull();
    expect(s.reloadToken).toBe(before.reloadToken + 1);
  });

  it("a short prompt inside an earlier one is not its saved copy", () => {
    const user = (text: string) => ({ id: "1", role: "user", text }) as ChatMessage;
    expect(isUserTwin(user("please check the build is ok now"), user("ok"))).toBe(false);
    expect(isUserTwin(user("look\n[Attached: C:/shots/a.png]"), user("look"))).toBe(true);
    expect(isUserTwin(user("fix  the   road"), user("fix the road"))).toBe(true);
  });

  it("after a Stop, another run of the same chat shows live again", () => {
    let s = run(initialRunState, { type: "send", text: "hi" }, { type: "sendAccepted", runId: "rA" }, { type: "stop" });
    expect(s.stopped).toBe(true);
    s = chatRunReducer(s, ev({ type: "text_delta", text: "late A", run_id: "rA" } as AgentEvent));
    expect(s.stream).toBe(""); // the stopped run stays quiet
    s = chatRunReducer(s, ev({ type: "text_delta", text: "B says hi", run_id: "rB" } as AgentEvent));
    expect(s.stopped).toBe(false);
    expect(s.runId).toBe("rB");
    expect(s.stream).toContain("B says hi");
    expect(isRunActive(s)).toBe(true);
  });

  it("a 'still running' confirmation leaves the run untouched", () => {
    const before = run(initialRunState, { type: "send", text: "hi" }, { type: "sendAccepted", runId: "r1" });
    const s = chatRunReducer(before, { type: "reconcile", running: true });
    expect(s).toBe(before);
  });

  it("is a no-op when there is no running turn to reconcile", () => {
    const s = chatRunReducer(initialRunState, { type: "reconcile", running: false });
    expect(s).toBe(initialRunState);
  });
});

describe("chatRunReducer — loaded merge vs replace", () => {
  const backend: ChatMessage[] = [
    { id: 1, role: "user", text: "hi" },
    { id: 2, role: "assistant", text: "hey" },
  ];

  it("keeps what is shown when a load brings nothing (a phone's dropped connection)", () => {
    const shown = chatRunReducer(initialRunState, { type: "loaded", rows: backend });
    const s = chatRunReducer(shown, { type: "loaded", rows: undefined as unknown as ChatMessage[] });
    expect(s).toBe(shown);
  });

  it("replaces the whole tail when idle", () => {
    const s = chatRunReducer(initialRunState, { type: "loaded", rows: backend });
    expect(texts(s)).toEqual(["hi", "hey"]);
    expect(s.stream).toBe("");
    expect(s.hasNewBelow).toBe(false);
  });

  it("keeps the optimistic tail and folds in only missing rows while in flight", () => {
    const inflight = run(initialRunState, { type: "send", text: "new question" });
    const s = chatRunReducer(inflight, { type: "loaded", rows: backend });
    // optimistic user row survives; backend rows it didn't have are prepended.
    expect(s.messages.some((m) => m.text === "new question")).toBe(true);
    expect(s.messages.some((m) => m.text === "hey")).toBe(true);
  });

  it("treats the global running-set as in-flight for merge purposes", () => {
    const s = run(
      initialRunState,
      { type: "externalRunning", running: true },
      { type: "loaded", rows: backend },
    );
    // externalRunning => inFlight => merge (prepend), not replace-and-clear.
    expect(s.messages).toHaveLength(2);
    expect(isRunActive(s)).toBe(true);
  });

  it("merges instead of replacing after a user stop", () => {
    const stopped = run(
      initialRunState,
      { type: "send", text: "hi" },
      ev({ type: "tool", text: "read", tool: { name: "read", arguments: {} } }),
      { type: "stop" },
    );
    const s = chatRunReducer(stopped, { type: "loaded", rows: backend });
    expect(s.messages.some((m) => m.role === "tool")).toBe(true);
  });

  it("does not add a second user bubble when a mid-run reload carries the just-sent message", () => {
    // send() mints an optimistic user row (opt-N); the backend then persists the
    // same message under a numeric id and a context_changed fires a reload while
    // still in flight. The canonical twin must NOT be folded in as a duplicate.
    const inflight = run(initialRunState, { type: "send", text: "new question" });
    const canonical: ChatMessage[] = [
      { id: 1, role: "user", text: "hi" },
      { id: 2, role: "assistant", text: "hey" },
      { id: 3, role: "user", text: "new question" },
    ];
    const s = chatRunReducer(inflight, { type: "loaded", rows: canonical });
    const questionCount = s.messages.filter((m) => m.text === "new question").length;
    expect(questionCount).toBe(1);
    // older backend history it genuinely lacked is still folded in.
    expect(s.messages.some((m) => m.text === "hey")).toBe(true);
  });

  it("does not show the message twice when the saved copy's text or attachments differ", () => {
    // Tab closed and reopened mid-run: the backend saved the message with extra lines and
    // its own attachment list, plus the turn's checkpoint rows.
    const inflight = run(initialRunState, {
      type: "send",
      text: "fix the  tree\n",
      attachments: [{ name: "a.png" }, { name: "b.png" }] as never,
    });
    const canonical: ChatMessage[] = [
      { id: 1, role: "user", text: "hi" },
      { id: 2, role: "user", text: "Capture file: C:/x.png\nfix the tree" },
      { id: 3, role: "tool", text: "read", tool: { name: "read", arguments: {} } },
    ];
    const s = chatRunReducer(inflight, { type: "loaded", rows: canonical });
    expect(s.messages.filter((m) => m.role === "user" && (m.text ?? "").includes("fix the")).length).toBe(1);
  });

  it("still folds in a genuinely new user turn that differs in text", () => {
    const inflight = run(initialRunState, { type: "send", text: "question B" });
    const canonical: ChatMessage[] = [{ id: 9, role: "user", text: "question A" }];
    const s = chatRunReducer(inflight, { type: "loaded", rows: canonical });
    expect(s.messages.some((m) => m.text === "question A")).toBe(true);
    expect(s.messages.some((m) => m.text === "question B")).toBe(true);
  });
});

describe("chatRunReducer — scroll signal", () => {
  it("scrolling to bottom clears the new-below flag", () => {
    const s = run(
      initialRunState,
      { type: "atBottom", atBottom: false },
      { type: "send", text: "hi" },
      ev({ type: "text_delta", text: "x" }),
    );
    expect(s.hasNewBelow).toBe(true);
    const back = chatRunReducer(s, { type: "atBottom", atBottom: true });
    expect(back.hasNewBelow).toBe(false);
  });
});

describe("chatRunReducer — status / thinking footer", () => {
  it("keeps statusText from status events until content arrives", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "status", text: "Starting Cursor…" }),
    );
    expect(s.statusText).toBe("Starting Cursor…");
    const withThink = chatRunReducer(s, ev({ type: "thinking", text: "hmm" }));
    expect(withThink.thinking).toBe("hmm");
    expect(withThink.statusText).toBe("");
  });

  it("copies event.author onto tool and tool_done rows", () => {
    const author = { name: "Rigging Ducky", member_conv_id: "m1", color: "#f59e0b" };
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({
        type: "tool",
        text: "inspect",
        tool: { name: "inspect_verse_device", arguments: {} },
        author,
      }),
      ev({
        type: "tool_done",
        success: true,
        text: "ok",
        tool: { name: "inspect_verse_device", arguments: {} },
        author,
      }),
    );
    expect(s.messages[1].author).toEqual(author);
    expect(s.messages[2].author).toEqual(author);
  });

  it("keeps statusAuthor on status events until content arrives", () => {
    const author = { name: "Material Artist", member_conv_id: "m2" };
    const s = run(
      initialRunState,
      { type: "send", text: "hi" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "status", text: "Starting Cursor…", author }),
    );
    expect(s.statusText).toBe("Starting Cursor…");
    expect(s.statusAuthor).toEqual(author);
    const withThink = chatRunReducer(s, ev({ type: "thinking", text: "hmm" }));
    expect(withThink.statusAuthor).toBeNull();
  });

  it("tracks thinking duration across streaming and preserves focusText across tools", () => {
    const start = chatRunReducer(initialRunState, { type: "send", text: "inspect" });
    const withFocus = chatRunReducer(
      start,
      ev({ type: "status", text: "Inspecting Verse project checker", focus: true }),
    );
    expect(withFocus.focusText).toBe("Inspecting Verse project checker");

    const withThink = chatRunReducer(
      withFocus,
      ev({ type: "thinking", text: "checking `Header.tsx`", duration_ms: 6200 }),
    );
    expect(withThink.thinkingStartedAt).not.toBeNull();
    expect(withThink.thinkingDurationMs).toBe(6200);
    expect(withThink.focusText).toBe("Inspecting Verse project checker");

    const afterTool = chatRunReducer(
      withThink,
      ev({ type: "tool", text: "Read", tool: { name: "workspace_read_file", arguments: { path: "Header.tsx" } } }),
    );
    expect(afterTool.messages[1].thinkingDurationMs).toBe(6200);
    expect(afterTool.thinkingStartedAt).toBeNull();
    expect(afterTool.thinkingDurationMs).toBeNull();
    // Persistent phase/focus survives tool calls!
    expect(afterTool.focusText).toBe("Inspecting Verse project checker");

    // update_steps tool call updates focusText to the active in_progress step
    const afterSteps = chatRunReducer(
      afterTool,
      ev({
        type: "tool",
        text: "update_steps",
        tool: {
          name: "update_steps",
          arguments: {
            steps: [
              { title: "Done step", status: "done" },
              { title: "Wiring header dropdown", status: "in_progress" },
            ],
          },
        },
      }),
    );
    expect(afterSteps.focusText).toBe("Wiring header dropdown");

    // Turn end clears focusText
    const ended = chatRunReducer(afterSteps, ev({ type: "agent_stopped", reason: "done" }));
    expect(ended.focusText).toBe("");
  });

  it("a tool input's Writing progress line never becomes the tools group's title", () => {
    const start = chatRunReducer(initialRunState, { type: "send", text: "look" });
    for (const text of ["Writing workspace_search · 0 chars", "Writing ducky_terminal_run · 87 chars", "Writing workspace_write_file · 2.0 KB"]) {
      const s = chatRunReducer(start, ev({ type: "status", text }));
      expect(s.statusText).toBe(text);
      expect(s.focusText).toBe("");
    }
  });

  it("a coding agent's start-up line is never the live line or a group's title", () => {
    // Dec 10 2026: "Claude Code initialized · claude-opus-5-5" read as the live line for
    // minutes and titled a running group (the CLI sends it again after each compaction).
    const start = chatRunReducer(initialRunState, { type: "send", text: "go" });
    for (const text of ["Claude Code initialized · claude-opus-5-5", "Claude Code initialized…"]) {
      const s = chatRunReducer(start, ev({ type: "status", text }));
      expect(s.statusText).toBe("");
      expect(s.focusText).toBe("");
    }
    const focused = chatRunReducer(start, ev({ type: "status", text: "Inspecting the cache", focus: true }));
    const again = chatRunReducer(focused, ev({ type: "status", text: "Claude Code initialized · claude-opus-5-5" }));
    expect(again.focusText).toBe("Inspecting the cache");
    expect(agentStepText({ type: "status", text: "Claude Code initialized · claude-opus-5-5" })).toBeUndefined();
    expect(agentStepText({ type: "status", text: "Starting Cursor…" })).toBe("Starting Cursor…");
  });
});

describe("chatRunReducer — Send now into a running turn", () => {
  it("user_steered commits the stream, adds the user bubble and keeps running", () => {
    const s = run(
      initialRunState,
      { type: "send", text: "build it" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "text_delta", text: "Working on" }),
      ev({ type: "user_steered", text: "use blue too", steer_id: "q1", run_id: "r1" }),
      ev({ type: "text_delta", text: "Blue it is" }),
    );
    expect(s.status).toBe("running");
    expect(isRunActive(s)).toBe(true);
    expect(texts(s)).toEqual(["build it", "Working on", "use blue too"]);
    expect(s.messages.at(-1)?.steered).toBe(true);
    expect(s.stream).toBe("Blue it is");
    expect(s.messages.some((m) => m.error)).toBe(false);
  });

  it("a live reload keeps the turn's prompt as its anchor, not the steered row", () => {
    const live = run(
      initialRunState,
      { type: "send", text: "build it" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "user_steered", text: "use blue too" }),
    );
    const rows: ChatMessage[] = [
      { id: 0, role: "user", text: "build it" },
      { id: 1, role: "user", text: "use blue too", steered: true },
    ];
    const s = chatRunReducer(live, { type: "loaded", rows });
    expect(texts(s)).toEqual(["build it", "use blue too"]);
  });
});

describe("chatRunReducer — a thought after the answer to the person's message", () => {
  const think = (text: string) => ev({ type: "thinking", text });
  const words = (text: string) => ev({ type: "text_delta", text });
  const read = (id: string): RunAction[] => {
    const tool = { id, name: "Read", arguments: {} };
    return [ev({ type: "tool", text: "", tool }), ev({ type: "tool_done", success: true, text: "ok", tool: { ...tool, status: "success" } })];
  };
  const eta = (text = "eta?") => ev({ type: "user_steered", text });
  const live = (...actions: RunAction[]) =>
    run(initialRunState, { type: "send", text: "build it" }, { type: "sendAccepted", runId: "r1" }, ...actions);
  /** Rows as they read: words, `*` for the answer; a group as its thoughts (quiet in brackets) and tools. */
  const asText = (rows: ChatRow[]) =>
    rows.map((r) =>
      r.kind === "activity"
        ? r.items.map((i) => (i.kind === "tool" ? "tool" : i.quiet ? `(${i.text})` : i.text))
        : r.kind === "bubble" ? `${r.answer ? "*" : ""}${r.text}` : "tool",
    );
  const shown = (s: RunState) =>
    asText(coalesceActivityRows(appendStreamRow(buildCommittedChatRows([], s.messages, true), s.stream, true, s.thinking)));

  // The turn as the backend saves it: each thought and each text its own row, in order.
  const said = (id: number, text: string): ChatMessage => ({ id, role: "assistant", text });
  const thought = (id: number, thinking: string): ChatMessage => ({ id, role: "assistant", text: "", thinking });
  const saved = (id: number): ChatMessage[] => [
    { id, role: "tool", text: "", tool: { id: `t${id}`, name: "Read", arguments: {}, status: "success" } },
    { id: id + 1, role: "success", text: "ok", tool: { id: `t${id}`, name: "Read", arguments: {}, status: "success" } },
  ];

  it("stays after the answer and folded, the same live and from the saved chat", () => {
    const s = live(...read("a"), eta(), think("They ask."), words("About "), words("10 minutes left."), think("Now "), think("file 7."), ...read("b"));
    const rows: ChatMessage[] = [
      { id: 0, role: "user", text: "build it" }, ...saved(1), { id: 3, role: "user", text: "eta?", steered: true },
      thought(4, "They ask."), said(5, "About 10 minutes left."), thought(6, "Now file 7."), ...saved(7),
    ];
    const expected = ["build it", ["tool"], "eta?", ["(They ask.)"], "*About 10 minutes left.", ["(Now file 7.)", "tool"]];
    expect(shown(s)).toEqual(expected);
    expect(asText(buildCommittedChatRows(rows, [], false))).toEqual(expected);
  });

  it("words after the answer, with a thought between them, keep their order too", () => {
    const s = live(eta(), words("About 10 minutes."), think("Count."), words("6 of 10 are read."), think("Now file 7."));
    expect(shown(s)).toEqual(["build it", "eta?", "*About 10 minutes.", ["(Count.)"], "6 of 10 are read.", ["(Now file 7.)"]]);
    const ended = run(s, ev({ type: "assistant_done" }));
    expect(ended.messages.map((m) => m.text || m.thinking)).toEqual(["build it", "eta?", "About 10 minutes.", "Count.", "6 of 10 are read.", "Now file 7."]);
  });

  it("a duration that comes late does not cut the answer", () => {
    const s = live(eta(), think("They ask."), words("About 10"), ev({ type: "thinking", text: "", duration_ms: 900 }), words(" minutes."));
    expect(s.stream).toBe("About 10 minutes.");
    expect(s.thinkingDurationMs).toBe(900);
  });

  it("a turn without a message from the person, and one past its answer, draw what they always drew", () => {
    const steps = [think("One."), words("Reading on."), think("Two."), ...read("b")];
    const joined = ["Reading on.", ["One.Two.", "tool"]];
    expect(shown(live(...steps))).toEqual(["build it", ...joined]);
    expect(shown(live(eta("[Team plan] Writer B completed step b1."), ...steps)).slice(2)).toEqual(joined);
    expect(shown(live(eta(), words("10 minutes."), ...read("a"), ...steps)).slice(4)).toEqual(joined);
  });
});

describe("chatRunReducer — a quick helper is one row that its events update", () => {
  const told = (call: string, state: "working" | "done" | "stopped", steps = 0): RunAction => ev({
    type: "helper", run_id: "r1",
    helper: { id: `h-${call}`, call_id: call, task: `Look ${call}`, state, steps },
    tool: { id: call, name: "Agent", arguments: { description: `Look ${call}` }, status: state === "working" ? "pending" : state === "done" ? "success" : "cancelled" },
  });
  const rows = (s: RunState) => s.messages.map((m) => `${m.role}:${m.tool?.id ?? m.text}`);

  it("two side by side keep their own rows, and each ends with a result as a saved call has", () => {
    let s = run(
      initialRunState,
      { type: "send", text: "where?" },
      { type: "sendAccepted", runId: "r1" },
      ev({ type: "text_delta", text: "Looking." }),
      told("c1", "working"),
      told("c2", "working"),
      told("c1", "working", 3),
    );
    expect(rows(s)).toEqual(["user:where?", "assistant:Looking.", "tool:c1", "tool:c2"]);
    expect([s.messages[2].tool?.helper?.steps, s.messages[3].tool?.helper?.steps]).toEqual([3, 0]);
    // The second ends first; an event told twice adds nothing.
    s = run(s, told("c2", "done", 2), told("c2", "done", 2), told("c1", "stopped", 4), ev({ type: "text_delta", text: "There." }));
    expect(rows(s)).toEqual(["user:where?", "assistant:Looking.", "tool:c1", "error:c1", "tool:c2", "success:c2"]);
    expect(s.messages.map((m) => m.tool?.helper?.state).filter(Boolean)).toEqual(["stopped", "stopped", "done", "done"]);
    expect([s.status, s.stream]).toEqual(["running", "There."]);
  });

  it("a chat opened mid-turn goes on with the saved row", () => {
    const saved: ChatMessage[] = [
      { id: 0, role: "user", text: "where?" },
      { id: 1, role: "tool", text: "", tool: { id: "c1", name: "Agent", arguments: {}, status: "pending", helper: { id: "h-c1", call_id: "c1", task: "Look c1", state: "working", steps: 1 } } },
    ];
    const s = run(initialRunState, { type: "loaded", rows: saved }, told("c1", "working", 5), told("c1", "done", 6));
    expect(rows(s)).toEqual(["user:where?", "tool:c1", "success:c1"]);
    expect(s.messages[1].tool?.helper?.steps).toBe(6);
  });
});

describe("chatRunReducer — a turn that ended takes its saved copy", () => {
  const saved: ChatMessage[] = [
    { id: 0, role: "user", text: "hi" },
    { id: 4294967296, role: "assistant", text: "the real reply" },
  ];

  it("replaces the rows even while the app's running list still names the chat", () => {
    // A chat that got no live text (docked in a plugin panel, a background tab): only the
    // person's own bubble is live. The app still lists the run for a moment after it ends.
    const sent = run({ ...initialRunState, externalRunning: true }, { type: "send", text: "hi" }, { type: "sendAccepted", runId: "r1" });
    const ended = run(sent, ev({ type: "agent_stopped", reason: "done", run_id: "r1" } as AgentEvent));
    expect(ended.status).toBe("idle");
    expect(ended.settling).toBe(true);
    const loaded = run(ended, { type: "loaded", rows: saved });
    expect(texts(loaded)).toEqual(["hi", "the real reply"]); // was ["hi"]: "Done" with no answer
    expect(loaded.settling).toBe(false);
    expect(loaded.messages.every((m) => typeof m.id === "number")).toBe(true);
  });

  it("still merges when another turn is already live on screen", () => {
    const sent = run({ ...initialRunState, externalRunning: true }, { type: "send", text: "hi" }, { type: "sendAccepted", runId: "r1" });
    const ended = run(sent, ev({ type: "agent_stopped", reason: "done", run_id: "r1" } as AgentEvent));
    const next = run(ended, ev({ type: "text_delta", text: "next turn", run_id: "r2" } as AgentEvent));
    expect(next.settling).toBe(false);
    const loaded = run(next, { type: "loaded", rows: saved });
    expect(loaded.stream).toBe("next turn"); // the live text of the new turn stays
  });

  it("a new send from this pane keeps its own bubble through the load", () => {
    const sent = run({ ...initialRunState, externalRunning: true }, { type: "send", text: "hi" }, { type: "sendAccepted", runId: "r1" });
    const ended = run(sent, ev({ type: "agent_stopped", reason: "done", run_id: "r1" } as AgentEvent));
    const again = run(ended, { type: "send", text: "and another thing" });
    expect(again.settling).toBe(false);
    const loaded = run(again, { type: "loaded", rows: saved });
    expect(texts(loaded).at(-1)).toBe("and another thing");
  });

  it("scrolled up, the turn's end still marks the next load as its saved copy", () => {
    const sent = run({ ...initialRunState, externalRunning: true, atBottom: false }, { type: "send", text: "hi" }, { type: "sendAccepted", runId: "r1" });
    const ended = run(sent, ev({ type: "agent_stopped", reason: "done", run_id: "r1" } as AgentEvent));
    expect(ended.hasNewBelow).toBe(true);
    expect(ended.reloadToken).toBe(sent.reloadToken); // no load pulled under a reader
    expect(texts(run(ended, { type: "loaded", rows: saved }))).toEqual(["hi", "the real reply"]);
  });
});

describe("chatRunReducer — a saved tool call never shows twice", () => {
  const ask = { id: "toolu_ask", name: "mcp__uefn__ducky_ask_user", arguments: { questions: [] } };
  const savedTurn: ChatMessage[] = [
    { id: 0, role: "user", text: "go" },
    { id: 1, role: "tool", text: "", tool: { ...ask, status: "pending" } },
    { id: 2, role: "success", text: "answer", tool: { ...ask, status: "success" } },
  ];

  it("a run this pane didn't send: the live result of a saved call drops out on reload", () => {
    const shown = run({ ...initialRunState, externalRunning: true }, { type: "loaded", rows: savedTurn });
    const answered = run(shown, ev({ type: "tool_done", success: true, text: "answer", tool: { ...ask, status: "success" } } as AgentEvent));
    const reloaded = run(answered, { type: "loaded", rows: savedTurn });
    expect(reloaded.messages.filter((m) => m.tool?.id === "toolu_ask")).toHaveLength(2); // one call, one result
  });

  it("after a stop the saved call and its live copy merge into one", () => {
    const sent = run(initialRunState, { type: "send", text: "go" }, { type: "sendAccepted", runId: "r1" },
      ev({ type: "tool", text: "", tool: { ...ask, status: "pending" } } as AgentEvent));
    const stopped = run(sent, { type: "stop" });
    const reloaded = run(stopped, { type: "loaded", rows: [{ id: 9, role: "user", text: "earlier" }, ...savedTurn.slice(1)] });
    expect(reloaded.messages.filter((m) => m.role === "tool" && m.tool?.id === "toolu_ask")).toHaveLength(1);
  });
});

describe("chatRunReducer — a chat opened mid-turn shows each text and tool once", () => {
  const read = { id: "toolu_read", name: "workspace_read_file", arguments: { path: "a.rs" } };
  const savedTurn: ChatMessage[] = [
    { id: 0, role: "user", text: "go" },
    { id: 1, role: "assistant", text: "", thinking: "plan it" },
    { id: 2, role: "assistant", text: "Reading a.rs." },
    { id: 3, role: "tool", text: "", tool: { ...read, status: "pending" } },
    { id: 4, role: "success", text: "fn main", tool: { ...read, status: "success" } },
  ];
  // What the app held for the chat while no window showed it, sent as it opens.
  const held: AgentEvent[] = [
    { type: "thinking", text: "plan it", run_id: "r1" },
    { type: "text_delta", text: "Reading a.rs.", run_id: "r1" },
    { type: "tool", text: "", tool: { ...read, status: "pending" }, run_id: "r1" },
    { type: "tool_done", success: true, text: "fn main", tool: { ...read, status: "success" }, run_id: "r1" },
  ] as AgentEvent[];
  const after: AgentEvent = { type: "text_delta", text: "Done reading.", run_id: "r1" } as AgentEvent;
  const opened = { ...initialRunState, externalRunning: true };
  const shownOnce = (s: RunState) => {
    const all = [...s.messages.flatMap((m) => [m.text ?? "", m.thinking ?? ""]), s.stream, s.thinking].join("\n");
    expect(all.split("Reading a.rs.").length - 1).toBe(1);
    expect(all.split("plan it").length - 1).toBe(1);
    expect(s.messages.filter((m) => m.role === "tool" && m.tool?.id === "toolu_read")).toHaveLength(1);
    expect(s.messages.filter((m) => m.role === "success" && m.tool?.id === "toolu_read")).toHaveLength(1);
    expect(s.stream).toBe("Done reading.");
  };

  it("the saved copy lands first, then the held events", () => {
    const s = run(opened, { type: "loaded", rows: savedTurn }, ...held.map(ev), ev(after));
    shownOnce(s);
    expect(s.messages.map((m) => m.id)).toEqual([0, 1, 2, 3, 4]);
  });

  it("the held events land first, then the saved copy", () => {
    shownOnce(run(opened, ...held.map(ev), ev(after), { type: "loaded", rows: savedTurn }));
  });

  it("a live tool row of this pane's own still shows", () => {
    const s = run(opened, ev(held[2]), ev(held[3]));
    expect(s.messages.map((m) => m.role)).toEqual(["tool", "success"]);
  });
});
