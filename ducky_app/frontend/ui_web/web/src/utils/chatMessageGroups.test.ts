import { describe, expect, it } from "vitest";
import {
  appendStreamRow,
  buildCommittedChatRows,
  coalesceActivityRows,
  groupChatRowsIntoTurns,
  reconcileTurns,
  unansweredSteerIndex,
  userTurnRowIndices,
  type ChatRow,
} from "./chatMessageGroups";
import type { ChatMessage } from "../types/panel";

describe("coalesceActivityRows", () => {
  const tool = (id: string, name?: string): ChatRow => ({
    kind: "tool",
    id,
    intent: {
      id,
      role: "tool",
      text: "",
      tool: { name: name ?? `search_${id}`, arguments: {}, status: "success" },
    },
    result: { id: `${id}-r`, role: "success", text: "ok" },
  });
  const thought = (id: string, extra: Partial<Extract<ChatRow, { kind: "bubble" }>> = {}): ChatRow => ({
    kind: "bubble",
    id,
    role: "assistant",
    text: "",
    thinking: `thinking ${id}`,
    ...extra,
  });
  /** Each row as its item ids (a group) or its own id (anything else). */
  const shape = (rows: ChatRow[]) => rows.map((r) => (r.kind === "activity" ? r.items.map((i) => i.id) : r.id));

  it("wraps a lone tool in a 1-tool accordion", () => {
    const rows = coalesceActivityRows([tool("1")]);
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ kind: "activity", id: "activity-1" });
    if (rows[0].kind !== "activity") throw new Error("expected activity");
    expect(rows[0].items.map((i) => i.id)).toEqual(["1"]);
  });

  it("groups consecutive search tools into one activity accordion", () => {
    const rows = coalesceActivityRows([tool("1"), tool("2"), tool("3")]);
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ kind: "activity", id: "activity-1" });
    if (rows[0].kind !== "activity") throw new Error("expected activity");
    expect(rows[0].items.map((i) => i.id)).toEqual(["1", "2", "3"]);
  });

  it("keeps only file writes standalone; reads/bash fold into the accordion", () => {
    const rows = coalesceActivityRows([
      tool("1", "workspace_write_file"),
      tool("2", "Bash"),
      tool("3", "Read"),
      tool("4", "search_assets"),
      tool("5", "Grep"),
    ]);
    // Write stays visible; everything else collapses into one "N tools" group.
    expect(rows.map((r) => r.kind)).toEqual(["tool", "activity"]);
    if (rows[1].kind !== "activity") throw new Error("expected activity");
    expect(rows[1].items.map((i) => i.id)).toEqual(["2", "3", "4", "5"]);
  });

  it("pictures the agent looked at stay inside the tools list with the tools around them", () => {
    // Nov 12 2026: two renders then two Look at picture calls showed as "2 tools" plus two
    // open picture cards under it.
    const rows = coalesceActivityRows([
      tool("1", "blender_render"),
      tool("2", "blender_render"),
      tool("3", "mcp__uefn__view_image"),
      tool("4", "view_image"),
      tool("5", "Read"),
    ]);
    expect(rows.map((r) => r.kind)).toEqual(["activity"]);
    if (rows[0].kind !== "activity") throw new Error("expected activity");
    expect(rows[0].items.map((i) => i.id)).toEqual(["1", "2", "3", "4", "5"]);
  });

  it("a quick helper stands on its own, never inside a tools list", () => {
    const sent = tool("h", "Agent") as Extract<ChatRow, { kind: "tool" }>;
    sent.intent.tool = { ...sent.intent.tool!, helper: { id: "h1", call_id: "h", task: "Look", state: "working" } };
    const rows = coalesceActivityRows([tool("1"), tool("2"), sent, tool("3")]);
    expect(shape(rows)).toEqual([["1", "2"], "h", ["3"]]);
  });

  it("keeps any tool with fileEdit meta outside the accordion", () => {
    const editWithDiff: ChatRow = {
      kind: "tool",
      id: "edit",
      intent: {
        id: "edit",
        role: "tool",
        text: "",
        tool: { name: "mystery_patch", arguments: {}, status: "success" },
      },
      result: {
        id: "edit-r",
        role: "success",
        text: "ok",
        tool: {
          name: "mystery_patch",
          arguments: {},
          status: "success",
          fileEdit: {
            path: "Content/Verse/Demo.verse",
            before: "a\n",
            after: "b\n",
            linesAdded: 1,
            linesRemoved: 1,
            kind: "write",
          },
        },
      },
    };
    const rows = coalesceActivityRows([tool("1"), editWithDiff, tool("2")]);
    expect(rows.map((r) => r.kind)).toEqual(["activity", "tool", "activity"]);
    expect(rows[1]).toMatchObject({ kind: "tool", id: "edit" });
  });

  describe("a command's file edits", () => {
    const changed = { path: "C:/repo/a.txt", before: "a\n", after: "b\n", linesAdded: 1, linesRemoved: 1, kind: "write" as const };
    const unchanged = { ...changed, path: "C:/repo/crlf.txt", before: "x\r\n", after: "x\n", linesAdded: 0, linesRemoved: 0 };
    const run = (id: string, name: string, extra: Partial<NonNullable<ChatMessage["tool"]>>): ChatRow => ({
      kind: "tool",
      id,
      intent: { id, role: "tool", text: "", tool: { name, arguments: {}, status: "success" } },
      result: { id: `${id}-r`, role: "success", text: "ok", tool: { name, arguments: {}, status: "success", ...extra } },
    });
    const kinds = (row: ChatRow) => coalesceActivityRows([tool("1"), row, tool("2")]).map((r) => r.kind);

    it.each(["ducky_terminal_run", "Bash"])("%s whose edits changed nothing stays in the accordion", (name) => {
      expect(kinds(run("x", name, { fileEdits: [unchanged, { ...unchanged, path: "C:/repo/b.txt" }] }))).toEqual(["activity"]);
    });

    it("an authoritative empty list wins over a legacy fileEdit", () => {
      expect(kinds(run("x", "ducky_terminal_run", { fileEdit: changed, fileEdits: [] }))).toEqual(["activity"]);
    });

    it.each([
      ["a changed line", { fileEdits: [unchanged, changed] }],
      ["a new empty file", { fileEdits: [{ ...unchanged, kind: "create" as const }] }],
      ["a legacy single edit", { fileEdit: changed }],
    ])("%s stays standalone", (_label, extra) => {
      expect(kinds(run("x", "ducky_terminal_run", extra))).toEqual(["activity", "tool", "activity"]);
    });
  });

  it("keeps an interrupted thinking bubble out of the accordion", () => {
    const rows = coalesceActivityRows([
      tool("1"),
      {
        kind: "bubble",
        id: "th",
        role: "assistant",
        text: "",
        thinking: "halfway",
        incomplete: true,
        error: "Reached max turns (25)",
      },
    ]);
    expect(rows.map((r) => r.kind)).toEqual(["activity", "bubble"]);
    expect(rows[1]).toMatchObject({ incomplete: true, error: "Reached max turns (25)" });
  });

  it("folds thinking-only bubbles into the tool run", () => {
    const rows = coalesceActivityRows([
      {
        kind: "bubble",
        id: "th",
        role: "assistant",
        text: "",
        thinking: "considering mesh",
      },
      tool("1"),
      tool("2"),
    ]);
    expect(rows).toHaveLength(1);
    expect(rows[0].kind).toBe("activity");
    if (rows[0].kind !== "activity") throw new Error("expected activity");
    expect(rows[0].items.map((i) => i.kind)).toEqual(["thinking", "tool", "tool"]);
  });

  it("breaks the group on assistant text but still accordion-wraps the next tool", () => {
    const rows = coalesceActivityRows([
      tool("1"),
      tool("2"),
      { kind: "bubble", id: "a", role: "assistant", text: "done with that" },
      tool("3"),
    ]);
    expect(rows.map((r) => r.kind)).toEqual(["activity", "bubble", "activity"]);
  });

  it("starts a new group at a thought that follows tools", () => {
    // Dec 10 2026: a turn that thought before each batch of tools and wrote no text
    // was one folded row reading "46".
    const rows = coalesceActivityRows([tool("1"), tool("2"), thought("th"), tool("3")]);
    expect(shape(rows)).toEqual([["1", "2"], ["th", "3"]]);
    expect(rows.map((r) => r.id)).toEqual(["activity-1", "activity-th"]);
  });

  it("gives each thought the tools that follow it", () => {
    const rows = coalesceActivityRows([
      thought("a"), tool("1"), tool("2"), tool("3"),
      thought("b"), thought("c"), tool("4"), tool("5"),
    ]);
    expect(shape(rows)).toEqual([["a", "1", "2", "3"], ["b", "c", "4", "5"]]);
  });

  it("a live thought after tools is its own group and leaves the finished group as it was", () => {
    const base = coalesceActivityRows([tool("1"), tool("2")]);
    const withStream = coalesceActivityRows([...base, thought("stream", { thinking: "next…", isStreaming: true })]);
    expect(withStream).toHaveLength(2);
    // Same object: the finished accordion does not render again on each thinking delta.
    expect(withStream[0]).toBe(base[0]);
    expect(withStream[1]).toMatchObject({ kind: "activity", id: "activity-stream" });
    if (withStream[1].kind !== "activity") throw new Error("expected activity");
    expect(withStream[1].items[0]).toMatchObject({ kind: "thinking", text: "next…", isStreaming: true });
  });

  it("a thought, the agent's words, then tools: the words first, the thought heads its tools", () => {
    // Dec 10 2026: "Thought for 2s" sat alone under the last group and its tools were a
    // group titled "2 tools". Live the thought and words are two rows; saved they are one.
    const words: ChatRow = { kind: "bubble", id: "w", role: "assistant", text: "Let me read the cache." };
    const live = coalesceActivityRows([tool("1"), thought("th"), words, tool("2"), tool("3")]);
    expect(shape(live)).toEqual([["1"], "w", ["th", "2", "3"]]);
    const saved = coalesceActivityRows([tool("1"), { ...words, thinking: "thinking th", thinkingDurationMs: 2000 }, tool("2"), tool("3")]);
    expect(shape(saved)).toEqual([["1"], "w", ["w-thought", "2", "3"]]);
    expect(saved[1]).toMatchObject({ kind: "bubble", text: "Let me read the cache." });
    expect("thinking" in saved[1]).toBe(false);
    if (saved[2].kind !== "activity") throw new Error("expected activity");
    expect(saved[2].items[0]).toMatchObject({ kind: "thinking", text: "thinking th", durationMs: 2000 });
  });

  it("keeps a reply's thought with it when no tools follow, and rows already grouped as they were", () => {
    const reply: ChatRow = { kind: "bubble", id: "r", role: "assistant", text: "Done.", thinking: "wrap up" };
    const rows = coalesceActivityRows([tool("1"), reply]);
    expect(rows[1]).toBe(reply);
    const again = coalesceActivityRows(rows);
    expect(again[0]).toBe(rows[0]);
    expect(again[1]).toBe(reply);
  });

  it("rows grouped earlier still take a tool, and split at the next thought", () => {
    const base = coalesceActivityRows([thought("a"), tool("1")]);
    const grown = coalesceActivityRows([...base, tool("2")]);
    expect(shape(grown)).toEqual([["a", "1", "2"]]);
    const next = coalesceActivityRows([...grown, thought("b"), tool("3")]);
    expect(shape(next)).toEqual([["a", "1", "2"], ["b", "3"]]);
    expect(next[0]).toBe(grown[0]);
  });
});

describe("the answer to a message sent into the turn", () => {
  const call = (id: string): ChatMessage[] => [
    { id, role: "tool", text: "", tool: { name: "Read", arguments: {}, status: "success" } },
    { id: `${id}-r`, role: "success", text: "ok", tool: { name: "Read", arguments: {}, status: "success" } },
  ];
  const think = (id: string): ChatMessage => ({ id, role: "assistant", text: "", thinking: `The user asks. ${id}` });
  const say = (id: string, text: string): ChatMessage => ({ id, role: "assistant", text });
  const start: ChatMessage[] = [{ id: "u", role: "user", text: "build it" }, think("t0"), ...call("a")];
  const eta: ChatMessage = { id: "s", role: "user", text: "eta?", steered: true };
  const answer = "About 10 minutes: 6 of 10 files are read.";
  /** Bubbles as their text; a group as its items, a quiet thought in brackets. */
  const shape = (rows: ChatRow[]) =>
    rows.map((r) =>
      r.kind === "activity" ? r.items.map((i) => (i.kind === "thinking" && i.quiet ? `(${i.id})` : i.id)) : r.kind === "bubble" ? r.text : r.id,
    );

  it("message, thought, answer, tools: the answer is a plain reply and the thought stays quiet, live and saved", () => {
    const turn = [...start, eta, think("t1"), say("w", answer), ...call("b"), ...call("c"), think("t2"), ...call("d")];
    const expected = ["build it", ["t0", "a"], "eta?", answer, ["(t1)", "b", "c"], ["t2", "d"]];
    const saved = buildCommittedChatRows(turn, [], false);
    expect(shape(saved)).toEqual(expected);
    expect(shape(buildCommittedChatRows([], turn, true))).toEqual(expected);
    expect(saved[3]).toMatchObject({ kind: "bubble", role: "assistant", text: answer });
  });

  it("an answer saved with its thought in one row keeps that thought quiet too", () => {
    const rows = buildCommittedChatRows([...start, eta, { ...say("w", answer), thinking: "Hm." }, ...call("b")], [], false);
    expect(shape(rows).slice(2)).toEqual(["eta?", answer, ["(w-thought)", "b"]]);
  });

  it("every thought is quiet until the answer comes, also with tools in between", () => {
    const rows = buildCommittedChatRows([], [...start, eta, think("t1"), ...call("b"), think("t2"), ...call("c")], true);
    expect(shape(rows).slice(2)).toEqual(["eta?", ["(t1)", "b"], ["(t2)", "c"]]);
    expect(unansweredSteerIndex(rows)).toBe(2);
  });

  it("an answer that comes in pieces is a reply from its first piece, and rows above keep their identity", () => {
    const base = buildCommittedChatRows([], [...start, eta, think("t1"), ...call("b")], true);
    const thinking = coalesceActivityRows(appendStreamRow(base, "", true, "The user wants"));
    expect(thinking.at(-1)).toMatchObject({ kind: "activity", items: [{ kind: "thinking", quiet: true, isStreaming: true }] });
    for (const piece of ["About", "About 10 minutes", answer]) {
      const rows = coalesceActivityRows(appendStreamRow(base, piece, true, "The user wants"));
      expect(rows.at(-1)).toMatchObject({ kind: "bubble", role: "assistant", text: piece, isStreaming: true });
      expect(rows.slice(0, -1).every((row, i) => row === base[i])).toBe(true);
      expect(unansweredSteerIndex(rows)).toBe(-1);
    }
  });

  it("a normal message and one from Ducky or another agent change nothing", () => {
    for (const other of [
      { id: "s", role: "user", text: "eta?" },
      { id: "s", role: "user", text: "[Team plan] Writer B completed step b1.", steered: true },
    ] as ChatMessage[]) {
      const rows = buildCommittedChatRows([...start, other, think("t1"), ...call("b")], [], false);
      expect(shape(rows).at(-1)).toEqual(["t1", "b"]);
      expect(unansweredSteerIndex(rows)).toBe(-1);
    }
  });

  /** The texts marked as the answer. */
  const answers = (rows: ChatRow[]) => rows.flatMap((r) => (r.kind === "bubble" && r.answer ? [r.text] : []));

  it("marks the first reply as the answer, live and saved alike; the notes after it stay notes", () => {
    const note = "The cache is written twice.";
    const turn = [...start, say("n0", "Reading on."), ...call("b"), eta, think("t1"), say("w", answer), ...call("c"), say("n1", note), ...call("d"), say("end", "Done.")];
    const saved = buildCommittedChatRows(turn, [], false);
    expect(answers(saved)).toEqual([answer]);
    expect(answers(buildCommittedChatRows([], turn, true))).toEqual([answer]);
    expect(shape(saved)).toContain(note);
  });

  it("an answer in pieces is marked from its first piece; what it says on going on never is", () => {
    const asked = buildCommittedChatRows([], [...start, eta, think("t1"), ...call("b")], true);
    for (const piece of ["About", "About 10", "About 10 minutes."]) {
      expect(answers(coalesceActivityRows(appendStreamRow(asked, piece, true)))).toEqual([piece]);
    }
    // Claude Code: the answer, Ducky's hidden "go on", then a note before the next call, with or without a thought.
    for (const between of [[], [think("t2")]]) {
      const base = buildCommittedChatRows([], [...start, eta, say("w", answer), ...between], true);
      for (const piece of ["Now", "Now file 7."]) {
        const rows = coalesceActivityRows(appendStreamRow(base, piece, true));
        expect(answers(rows)).toEqual([answer]);
        expect(rows.slice(0, -1).every((row, i) => row === base[i])).toBe(true);
      }
      const turn = [...start, eta, say("w", answer), ...between, say("n", "Now file 7."), ...call("c")];
      expect(answers(buildCommittedChatRows(turn, [], false))).toEqual([answer]);
    }
    const working = buildCommittedChatRows([], [...start, eta, say("w", answer), ...call("b")], true);
    expect(answers(coalesceActivityRows(appendStreamRow(working, "Now file 7.", true)))).toEqual([answer]);
  });

  it("two messages before one answer mark that one answer", () => {
    const blue: ChatMessage = { id: "s2", role: "user", text: "and use blue", steered: true };
    const rows = buildCommittedChatRows([...start, eta, think("t1"), ...call("b"), blue, say("w", answer), ...call("c"), say("n", "Now file 7.")], [], false);
    expect(answers(rows)).toEqual([answer]);
  });

  it("marks nothing in a normal turn, nor after a message from Ducky or another agent", () => {
    const told: ChatMessage = { id: "s", role: "user", text: "[Team plan] Writer B completed step b1.", steered: true };
    expect(answers(buildCommittedChatRows([...start, say("w", answer)], [], false))).toEqual([]);
    expect(answers(buildCommittedChatRows([...start, told, say("w", answer)], [], false))).toEqual([]);
    // It ends an answer, and it does not take the person's question away.
    expect(answers(buildCommittedChatRows([...start, eta, say("w", answer), told, say("n", "Noted.")], [], false))).toEqual([answer]);
    expect(answers(buildCommittedChatRows([...start, eta, told, say("w", answer)], [], false))).toEqual([answer]);
  });
});

describe("groupChatRowsIntoTurns", () => {
  it("wraps user query + following AI rows in one turn", () => {
    const rows: ChatRow[] = [
      { kind: "bubble", id: "1", role: "user", text: "hi" },
      { kind: "tool", id: "2", intent: { id: 2, role: "tool", text: "" }, result: null },
      { kind: "bubble", id: "3", role: "assistant", text: "hello" },
      { kind: "bubble", id: "4", role: "user", text: "again" },
      { kind: "bubble", id: "5", role: "assistant", text: "ok" },
    ];
    const turns = groupChatRowsIntoTurns(rows);
    expect(turns).toHaveLength(2);
    expect(turns[0].id).toBe("turn-1");
    expect(turns[0].query?.id).toBe("1");
    expect(turns[0].responses.map((r) => r.id)).toEqual(["2", "3"]);
    expect(turns[1].query?.id).toBe("4");
    expect(turns[1].responses.map((r) => r.id)).toEqual(["5"]);
  });

  it("keeps leading assistant content in a query-less turn", () => {
    const rows: ChatRow[] = [
      { kind: "bubble", id: "a", role: "assistant", text: "solo" },
      { kind: "bubble", id: "u", role: "user", text: "q" },
    ];
    const turns = groupChatRowsIntoTurns(rows);
    expect(turns).toHaveLength(2);
    expect(turns[0].query).toBeNull();
    expect(turns[0].responses.map((r) => r.id)).toEqual(["a"]);
    expect(turns[1].query?.id).toBe("u");
    expect(turns[1].responses).toEqual([]);
  });
});

describe("userTurnRowIndices", () => {
  it("returns indices of user bubble rows only", () => {
    const rows: ChatRow[] = [
      { kind: "bubble", id: "1", role: "user", text: "hi" },
      { kind: "bubble", id: "2", role: "assistant", text: "hello" },
      { kind: "tool", id: "3", intent: { id: 3, role: "tool", text: "" }, result: null },
      { kind: "bubble", id: "4", role: "user", text: "again" },
    ];
    expect(userTurnRowIndices(rows)).toEqual([0, 3]);
  });

  it("returns empty when no user rows", () => {
    const rows: ChatRow[] = [{ kind: "bubble", id: "1", role: "assistant", text: "solo" }];
    expect(userTurnRowIndices(rows)).toEqual([]);
  });
});

describe("buildCommittedChatRows + appendStreamRow", () => {
  const msgs: ChatMessage[] = [
    { id: 1, role: "user", text: "hi" },
    { id: 2, role: "assistant", text: "hello" },
  ];

  it("renders standalone LLM crash errors as interrupted bubbles", () => {
    const rows = buildCommittedChatRows(
      [
        { id: 1, role: "user", text: "hi" },
        { id: 2, role: "error", text: "LLM request timed out after 180s" },
      ],
      [],
      false,
    );
    expect(rows).toHaveLength(2);
    expect(rows[1]).toMatchObject({
      kind: "bubble",
      role: "assistant",
      incomplete: true,
      error: "LLM request timed out after 180s",
    });
  });

  it("groups history without stream text", () => {
    const rows = buildCommittedChatRows(msgs, [], true);
    expect(rows).toHaveLength(2);
    expect(rows.map((r) => r.id)).toEqual(["1", "2"]);
  });

  it("appends a stream row without regrouping prior ids", () => {
    const committed = buildCommittedChatRows(msgs, [], true);
    const withStream = appendStreamRow(committed, "partial…", true, "thinking");
    expect(withStream).toHaveLength(3);
    expect(withStream[0]).toBe(committed[0]);
    expect(withStream[1]).toBe(committed[1]);
    expect(withStream[2]).toMatchObject({
      kind: "bubble",
      id: "stream",
      text: "partial…",
      thinking: "thinking",
      isStreaming: true,
    });
  });

  it("disambiguates duplicate message ids so row ids stay unique", () => {
    // Optimistic tails around a disconnect can mint the same id twice; duplicate
    // keys crash the virtualized list, so grouping must keep every row id unique.
    const dupes: ChatMessage[] = [
      { id: "opt-0", role: "user", text: "q" },
      { id: "opt-0", role: "assistant", text: "a" },
      { id: "opt-0", role: "assistant", text: "b" },
    ];
    const rows = buildCommittedChatRows(dupes, [], false);
    const ids = rows.map((r) => r.id);
    expect(ids).toEqual(["opt-0", "opt-0#1", "opt-0#2"]);
    expect(new Set(ids).size).toBe(ids.length);
  });
});

describe("coalesceActivityRows — group speakers", () => {
  const authored = (id: string, member: string, name: string): ChatRow => ({
    kind: "tool",
    id,
    intent: {
      id,
      role: "tool",
      text: "",
      tool: { name: `search_${id}`, arguments: {}, status: "success" },
      author: { name, member_conv_id: member },
    },
    result: { id: `${id}-r`, role: "success", text: "ok" },
  });

  it("keeps consecutive tools from the same speaker in one block", () => {
    const rows = coalesceActivityRows([
      authored("1", "a", "Rigging Ducky"),
      authored("2", "a", "Rigging Ducky"),
    ]);
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ kind: "activity", author: { member_conv_id: "a" } });
    if (rows[0].kind !== "activity") throw new Error("expected activity");
    expect(rows[0].items.map((i) => i.id)).toEqual(["1", "2"]);
  });

  it("splits the accordion when the speaker changes", () => {
    const rows = coalesceActivityRows([
      authored("1", "a", "Rigging Ducky"),
      authored("2", "a", "Rigging Ducky"),
      authored("3", "b", "Material Artist"),
      authored("4", "a", "Rigging Ducky"),
    ]);
    expect(rows.map((r) => (r.kind === "activity" ? r.author?.member_conv_id : r.kind))).toEqual([
      "a",
      "b",
      "a",
    ]);
    if (rows[0].kind !== "activity" || rows[1].kind !== "activity" || rows[2].kind !== "activity") {
      throw new Error("expected three activity blocks");
    }
    expect(rows[0].items.map((i) => i.id)).toEqual(["1", "2"]);
    expect(rows[1].items.map((i) => i.id)).toEqual(["3"]);
    expect(rows[2].items.map((i) => i.id)).toEqual(["4"]);
  });

  it("splits at a speaker's own thought and still at the next speaker", () => {
    const a = { name: "Rigging Ducky", member_conv_id: "a" };
    const rows = coalesceActivityRows([
      authored("1", "a", "Rigging Ducky"),
      { kind: "bubble", id: "th", role: "assistant", text: "", thinking: "next", author: a },
      authored("2", "a", "Rigging Ducky"),
      authored("3", "b", "Material Artist"),
    ]);
    expect(
      rows.map((r) => (r.kind === "activity" ? [r.author?.member_conv_id, ...r.items.map((i) => i.id)] : r.kind)),
    ).toEqual([["a", "1"], ["a", "th", "2"], ["b", "3"]]);
  });
});

describe("reconcileTurns", () => {
  const history: ChatRow[] = [
    { kind: "bubble", id: "1", role: "user", text: "hi" },
    { kind: "bubble", id: "2", role: "assistant", text: "hello" },
    { kind: "bubble", id: "3", role: "user", text: "more" },
    { kind: "bubble", id: "4", role: "assistant", text: "sure" },
  ];

  it("returns the previous array when nothing changed", () => {
    const prev = groupChatRowsIntoTurns(history);
    const next = groupChatRowsIntoTurns(history);
    expect(next).not.toBe(prev);
    expect(reconcileTurns(prev, next)).toBe(prev);
  });

  it("keeps every untouched turn identity while the last turn streams", () => {
    const prev = reconcileTurns([], groupChatRowsIntoTurns(history));
    const streaming = appendStreamRow(history, "partial answer", true);
    const next = reconcileTurns(prev, groupChatRowsIntoTurns(streaming));
    expect(next).toHaveLength(2);
    expect(next[0]).toBe(prev[0]);
    expect(next[1]).not.toBe(prev[1]);
    expect(next[1].responses.map((r) => r.id)).toEqual(["4", "stream"]);

    // Next delta: only the stream row changes, turn 0 still keeps its identity.
    const streaming2 = appendStreamRow(history, "partial answer grew", true);
    const next2 = reconcileTurns(next, groupChatRowsIntoTurns(streaming2));
    expect(next2[0]).toBe(prev[0]);
    expect(next2[1]).not.toBe(next[1]);
  });

  it("reuses turns after a new user turn is appended", () => {
    const prev = reconcileTurns([], groupChatRowsIntoTurns(history));
    const extended: ChatRow[] = [...history, { kind: "bubble", id: "5", role: "user", text: "again" }];
    const next = reconcileTurns(prev, groupChatRowsIntoTurns(extended));
    expect(next).toHaveLength(3);
    expect(next[0]).toBe(prev[0]);
    expect(next[1]).toBe(prev[1]);
    expect(next[2].query?.id).toBe("5");
  });

  it("drops reuse when a row inside a turn is replaced", () => {
    const prev = reconcileTurns([], groupChatRowsIntoTurns(history));
    const edited = history.map((r) => (r.id === "2" ? { ...r, text: "edited" } : r));
    const next = reconcileTurns(prev, groupChatRowsIntoTurns(edited));
    expect(next[0]).not.toBe(prev[0]);
    expect(next[1]).toBe(prev[1]);
  });
});


describe("historical tool state", () => {
  const user = (id: string): ChatMessage => ({ id, role: "user", text: "go" });
  const pending = (id: string): ChatMessage => ({ id, role: "tool", text: "", tool: { name: "Read", arguments: {}, status: "pending" } });
  it("settles old gaps while retaining only the latest live turn", () => {
    const committed = [user("u1"), pending("old"), user("u2")];
    const rows = buildCommittedChatRows(committed, [pending("live")], true);
    const items = rows.flatMap((row) => row.kind === "activity" ? row.items : row.kind === "tool" ? [row] : []);
    expect(items).toHaveLength(2);
    expect(items[0]).toMatchObject({ intent: { tool: { status: "cancelled" } } });
    expect(items[1]).toMatchObject({ intent: { tool: { status: "pending" } } });
    const stopped = buildCommittedChatRows([...committed, pending("live")], [], false);
    const ended = stopped.flatMap((row) => row.kind === "activity" ? row.items : row.kind === "tool" ? [row] : []);
    expect(ended.every((item) => item.kind === "tool" && item.intent.tool?.status === "cancelled")).toBe(true);
    expect(committed[1].tool?.status).toBe("pending");
  });
  it("a message sent into the running turn leaves the calls above it running, until the turn ends", () => {
    const helper = pending("helper");
    helper.tool = { ...helper.tool!, name: "Agent", helper: { id: "h1", call_id: "helper", task: "Look", state: "working" } };
    const messages = [user("u1"), pending("old"), user("u2"), pending("read"), helper, { ...user("u3"), steered: true }];
    const states = (live: boolean) => buildCommittedChatRows(messages, [], live)
      .flatMap((row) => row.kind === "activity" ? row.items : row.kind === "tool" ? [row] : [])
      .map((item) => item.kind === "tool" && item.intent.tool?.status);
    expect(states(true)).toEqual(["cancelled", "pending", "pending"]);
    expect(states(false)).toEqual(["cancelled", "cancelled", "cancelled"]);
  });
});

describe("live checkpoints and failed commands", () => {
  const checkpoint: ChatMessage = { id: 1, role: "assistant", text: "partial", checkpoint: true, run_id: "run-1", live_run: true };
  it("renders the matching checkpoint live, then interrupted when the chat stops", () => {
    expect(buildCommittedChatRows([], [checkpoint], true, "run-1")[0]).toMatchObject({ kind: "bubble", incomplete: false, isStreaming: true });
    expect(buildCommittedChatRows([checkpoint], [], false)[0]).toMatchObject({ kind: "bubble", incomplete: true });
  });
  it("suppresses interruption during a different active run without streaming the old reply", () => {
    expect(buildCommittedChatRows([checkpoint], [], true, "run-2")[0]).toMatchObject({ incomplete: false, isStreaming: false });
  });
  it("keeps orphaned failed tool results in tool rows, including paged history", () => {
    const failed: ChatMessage = { id: 2, role: "error", text: "command failed", tool: { name: "Bash", arguments: {}, status: "error", exitCode: 1 } };
    for (const live of [true, false]) {
      const rows = buildCommittedChatRows([failed, checkpoint], [], live, "run-1");
      expect(rows[0].kind).toBe("activity");
      if (rows[0].kind !== "activity") throw new Error("expected tool activity");
      expect(rows[0].items[0]).toMatchObject({ kind: "tool", result: { tool: { status: "error", exitCode: 1 } } });
      expect(rows[1]).toMatchObject({ kind: "bubble", error: undefined });
    }
  });
});

describe("a tool result finds its own call", () => {
  it("a result that arrives after other rows completes its call's card, never a second card", () => {
    const ask = { id: "toolu_ask", name: "ducky_ask_user", arguments: {} };
    const rows = buildCommittedChatRows([
      { id: 0, role: "user", text: "go" },
      { id: 1, role: "tool", text: "", tool: { ...ask, status: "pending" } },
      { id: 2, role: "assistant", text: "", thinking: "waiting" },
      { id: "opt-1", role: "success", text: "answer", tool: { ...ask, status: "success" } },
    ], [], false);
    const cards = rows.filter((r) => r.kind === "tool");
    expect(cards).toHaveLength(1);
    expect(cards[0]).toMatchObject({ result: { text: "answer" } });
  });
});
