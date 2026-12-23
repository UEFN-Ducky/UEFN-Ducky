import { expect, it } from "vitest";
import type { ChatRow } from "./chatMessageGroups";
import { turnEndLabel } from "./turnEnd";

const asked: ChatRow = { kind: "bubble", id: "1", role: "user", text: "hi" };
const reply = (over: Partial<Extract<ChatRow, { kind: "bubble" }>>): ChatRow => ({ kind: "bubble", id: "2", role: "assistant", text: "a", ...over });

it("a turn an error cut off ends in Interrupted, one the person stopped in Stopped", () => {
  // Dec 23 2026: "Interrupted: no model answered" stood right above a row that said "Done".
  expect(turnEndLabel([asked, reply({ incomplete: true, error: "HTTP 500" })])).toBe("Interrupted");
  expect(turnEndLabel([asked, reply({ incomplete: true, error: "Cancelled" })])).toBe("Stopped");
  expect(turnEndLabel([asked, reply({})])).toBe("Done");
});

it("only the last turn counts: an older interrupted reply says nothing about it", () => {
  const old = reply({ incomplete: true, error: "HTTP 500" });
  expect(turnEndLabel([asked, old, asked, reply({})])).toBe("Done");
  expect(turnEndLabel([asked, old, asked])).toBe("Done");
  expect(turnEndLabel([])).toBe("Done");
});
