import { describe, expect, it, beforeEach } from "vitest";
import {
  appendPrompt,
  removePrompt,
  updatePromptText,
  movePromptToFront,
  shiftPrompt,
  makeQueuedPrompt,
  enqueuePrompt,
  takeNextPrompt,
  takePromptForEdit,
  subscribePromptQueue,
  takeNextPromptForDrain,
  releasePromptDrainLock,
  isPromptDrainLocked,
  getPromptQueue,
  queuedPromptStillOwed,
  steerQueuedPrompt,
  _resetPromptQueuesForTests,
  type QueuedPrompt,
} from "./promptQueue";

describe("queuedPromptStillOwed", () => {
  it("skips a queued prompt the stopped turn already took in, after that turn is idle", async () => {
    const calls: string[] = [];
    const api = {
      wait_for_agent_idle: async () => {
        calls.push("idle");
        return true;
      },
      steer_message: async (_c: string, id: string, text: string) => {
        calls.push(`steer:${id}:${text}`);
        return { ok: false, delivered: id === "taken" };
      },
    };
    expect(await queuedPromptStillOwed(api, "c1", "taken")).toBe(false);
    expect(await queuedPromptStillOwed(api, "c1", "fresh")).toBe(true);
    expect(calls).toEqual(["idle", "steer:taken:", "idle", "steer:fresh:"]);
    expect(await queuedPromptStillOwed({}, "c1", "old-backend")).toBe(true);
  });

  it("asks again when the check fails, instead of sending a taken prompt twice", async () => {
    let tries = 0;
    const api = {
      steer_message: async () => {
        tries += 1;
        if (tries === 1) throw new Error("blip");
        return { ok: false, delivered: true };
      },
    };
    expect(await queuedPromptStillOwed(api, "c1", "taken")).toBe(false);
    expect(tries).toBe(2);
  });
});

describe("steerQueuedPrompt", () => {
  beforeEach(() => _resetPromptQueuesForTests());

  it("offers the text with the AI it was written for, and marks one another AI's turn can't take", async () => {
    // Dec 13 2026: sent with Claude Code picked, the text went into a running Codex turn.
    const sent: unknown[][] = [];
    let other = true;
    const api = {
      steer_message: async (...args: unknown[]) => {
        sent.push(args);
        return { ok: !other, delivered: false, other_ai: other };
      },
    };
    const item = makeQueuedPrompt("fix it", {
      id: "p1", mode: "agent", model: "claude-fable-5-2", codingAgent: "claude_code", aiLabel: "Claude Code · Fable 5.2",
    })!;
    enqueuePrompt("c1", item);
    expect(await steerQueuedPrompt(api, "c1", item)).toBe(true);
    expect(sent[0]).toEqual(["c1", "p1", "fix it", "claude_code", "claude-fable-5-2"]);
    expect(getPromptQueue("c1")[0]).toMatchObject({ id: "p1", otherAi: true, aiLabel: "Claude Code · Fable 5.2" });
    // A later turn is its own AI's: Send now steers it, and the mark goes.
    other = false;
    expect(await steerQueuedPrompt(api, "c1", getPromptQueue("c1")[0])).toBe(false);
    expect(getPromptQueue("c1")[0].otherAi).toBe(false);
    // A backend that answers nothing changes nothing.
    expect(await steerQueuedPrompt({}, "c1", item)).toBe(false);
    expect(await steerQueuedPrompt(null, "c1", item)).toBe(false);
  });
});

function q(text: string, id: string): QueuedPrompt {
  return makeQueuedPrompt(text, { mode: "agent", model: "m", id })!;
}

describe("promptQueue helpers", () => {
  it("appends and shifts FIFO", () => {
    const a = q("first", "a");
    const b = q("second", "b");
    const items = appendPrompt(appendPrompt([], a), b);
    expect(shiftPrompt(items)).toEqual({ next: a, rest: [b] });
  });

  it("edit / delete / move-to-front", () => {
    const items = [q("one", "a"), q("two", "b"), q("three", "c")];
    expect(updatePromptText(items, "b", "  two-edited  ").map((p) => p.text)).toEqual([
      "one",
      "two-edited",
      "three",
    ]);
    expect(updatePromptText(items, "b", "   ").map((p) => p.id)).toEqual(["a", "c"]);
    expect(removePrompt(items, "b").map((p) => p.id)).toEqual(["a", "c"]);
    expect(movePromptToFront(items, "c").map((p) => p.id)).toEqual(["c", "a", "b"]);
    expect(movePromptToFront(items, "a")).toBe(items);
  });

  it("makeQueuedPrompt rejects blank", () => {
    expect(makeQueuedPrompt("  ", { mode: "agent", model: "m" })).toBeNull();
  });

  it("makeQueuedPrompt allows image-only", () => {
    const item = makeQueuedPrompt("", {
      mode: "agent",
      model: "m",
      attachments: [{ kind: "image", name: "shot.png", mime: "image/png", data_base64: "x" }],
    });
    expect(item).not.toBeNull();
    expect(item!.text).toBe("");
    expect(item!.attachments).toHaveLength(1);
  });

  it("updatePromptText keeps image-only when text cleared", () => {
    const items = [
      makeQueuedPrompt("caption", {
        mode: "agent",
        model: "m",
        id: "img",
        attachments: [{ kind: "image", name: "shot.png", mime: "image/png", data_base64: "x" }],
      })!,
    ];
    expect(updatePromptText(items, "img", "   ")).toEqual([
      expect.objectContaining({ id: "img", text: "", attachments: expect.any(Array) }),
    ]);
  });
});

describe("promptQueue store", () => {
  beforeEach(() => _resetPromptQueuesForTests());

  it("removes an edited prompt before notifying subscribers so it cannot auto-send", () => {
    const edited = makeQueuedPrompt("revise me", {
      id: "edit",
      mode: "plan",
      model: "queued-model",
      attachments: [{ kind: "file", name: "notes.txt", text: "keep this" }],
    })!;
    const remaining = q("still queued", "next");
    enqueuePrompt("c1", edited);
    enqueuePrompt("c1", remaining);
    enqueuePrompt("c2", q("other chat", "edit"));
    const observed: QueuedPrompt[][] = [];
    subscribePromptQueue("c1", () => observed.push(getPromptQueue("c1")));

    expect(takePromptForEdit("c1", "edit")).toBe(edited);
    expect(observed).toEqual([[remaining]]);
    expect(takePromptForEdit("c1", "edit")).toBeNull();
    expect(takeNextPromptForDrain("c1")).toBe(remaining);
    releasePromptDrainLock("c1");
    expect(takeNextPromptForDrain("c1")).toBeNull();
    expect(getPromptQueue("c2")).toHaveLength(1);

    // Only an explicit resend puts the edited payload back in the queue.
    enqueuePrompt("c1", { ...edited, text: "revised" });
    expect(takeNextPromptForDrain("c1")?.text).toBe("revised");
  });

  it("does not restore a stale item that has already started draining", () => {
    enqueuePrompt("c1", q("running now", "1"));
    takeNextPromptForDrain("c1");
    expect(takePromptForEdit("c1", "1")).toBeNull();
    expect(isPromptDrainLocked("c1")).toBe(true);
  });

  it("drains one at a time per chat", () => {
    enqueuePrompt("c1", q("a", "1"));
    enqueuePrompt("c1", q("b", "2"));
    enqueuePrompt("c2", q("x", "9"));
    expect(takeNextPrompt("c1")?.text).toBe("a");
    expect(getPromptQueue("c1").map((p) => p.text)).toEqual(["b"]);
    expect(getPromptQueue("c2").map((p) => p.text)).toEqual(["x"]);
    expect(takeNextPrompt("c1")?.text).toBe("b");
    expect(takeNextPrompt("c1")).toBeNull();
  });

  it("drain lock blocks a second take until released", () => {
    enqueuePrompt("c1", q("a", "1"));
    enqueuePrompt("c1", q("b", "2"));
    expect(takeNextPromptForDrain("c1")?.text).toBe("a");
    expect(isPromptDrainLocked("c1")).toBe(true);
    expect(takeNextPromptForDrain("c1")).toBeNull();
    releasePromptDrainLock("c1");
    expect(isPromptDrainLocked("c1")).toBe(false);
    expect(takeNextPromptForDrain("c1")?.text).toBe("b");
  });
});
