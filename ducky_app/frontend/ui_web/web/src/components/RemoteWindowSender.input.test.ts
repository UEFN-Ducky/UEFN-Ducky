import { expect, it } from "vitest";

import { inputEvent } from "./RemoteWindowSender";

it("only the input channel's {type} objects reach window_input", () => {
  const move = JSON.stringify({ type: "move", x: 1, y: 2 });
  expect(inputEvent("input", move)).toEqual({ type: "move", x: 1, y: 2 });
  expect(inputEvent("other", move)).toBeNull();
  expect(inputEvent("input", JSON.stringify({ x: 1 }))).toBeNull();
  expect(inputEvent("input", JSON.stringify([{ type: "move" }]))).toBeNull();
  expect(inputEvent("input", "not json")).toBeNull();
  expect(inputEvent("input", new ArrayBuffer(4))).toBeNull();
});
