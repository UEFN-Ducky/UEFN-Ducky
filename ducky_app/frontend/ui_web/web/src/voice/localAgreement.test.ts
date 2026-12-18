import { expect, it } from "vitest";

import { agree, liveText, words } from "./localAgreement";

it("keeps the words two passes agree on, ignoring case and punctuation", () => {
  const prev = words("so the camera");
  const next = words("So the Camera, should");
  const agreed = agree([], prev, next);
  expect(agreed).toEqual(["So", "the", "Camera,"]);
  expect(liveText(agreed, next)).toBe("So the Camera, should");
});

it("never takes back an agreed word when a later pass disagrees", () => {
  const agreed = words("the camera should");
  expect(agree(agreed, words("the camera should"), words("a camera"))).toBe(agreed);
  expect(liveText(agreed, words("a camera"))).toBe("the camera should");
});

it("handles empty passes and text without spaces", () => {
  expect(agree([], [], words("hola"))).toEqual([]);
  expect(words("   ")).toEqual([]);
  expect(agree([], words("こんにちは。"), words("こんにちは"))).toEqual(["こんにちは"]);
});
