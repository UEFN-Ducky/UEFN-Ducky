// @vitest-environment jsdom
import { expect, it } from "vitest";
import { attachInput } from "./RemoteWindowView";

// A key or button held when the picture loses focus or the stream ends is let go on the PC.
function setup() {
  const sent: Record<string, unknown>[] = [];
  const video = document.createElement("video");
  const viewport = document.createElement("div");
  const overlay = document.createElement("div");
  document.body.append(viewport, overlay);
  viewport.append(video);
  const detach = attachInput(video, (p) => sent.push(p), viewport, overlay);
  return { sent, video, detach };
}

function pointer(type: string, init: Record<string, unknown>): Event {
  return Object.assign(new Event(type, { bubbles: true, cancelable: true }), init);
}

it("a key held when the picture loses focus gets its keyup", () => {
  const { sent, video, detach } = setup();
  video.dispatchEvent(new KeyboardEvent("keydown", { key: "w" }));
  video.dispatchEvent(new Event("blur"));
  expect(sent.filter((p) => p.type === "keyup")).toEqual([{ type: "keyup", key: "w" }]);
  detach();
  expect(sent.filter((p) => p.type === "keyup")).toHaveLength(1); // released once
});

it("a mouse drag or a held key cut off by the stream ending is let go", () => {
  const { sent, video, detach } = setup();
  video.dispatchEvent(new KeyboardEvent("keydown", { key: "Shift" }));
  video.dispatchEvent(pointer("pointerdown", { pointerType: "mouse", button: 2, pointerId: 1, clientX: 5, clientY: 5 }));
  detach();
  expect(sent).toContainEqual({ type: "keyup", key: "Shift" });
  expect(sent.some((p) => p.type === "up" && p.button === 2 && !("touch" in p))).toBe(true);
});
