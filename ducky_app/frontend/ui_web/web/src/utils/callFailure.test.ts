import { expect, it } from "vitest";
import { callFailure } from "./callFailure";

it("says why a call failed, and nothing when it worked", async () => {
  expect(await callFailure(async () => ({ ok: true }))).toBe("");
  expect(await callFailure(async () => undefined)).toBe("");
  expect(await callFailure(async () => ({ ok: false, error: "locked" }))).toBe("locked");
  expect(await callFailure(async () => ({ ok: false }))).toBe("It didn't work.");
  expect(await callFailure(async () => Promise.reject(new Error("offline")))).toBe("offline");
});
