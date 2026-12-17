// @vitest-environment jsdom
import { expect, it } from "vitest";
import { fileToBase64 } from "./StoreTab";

it("a plugin zip is read as base64 without a byte-by-byte string", async () => {
  const bytes = new Uint8Array([0x50, 0x4b, 0x03, 0x04, 0xff, 0x00]);
  const b64 = await fileToBase64(new Blob([bytes]));
  expect(b64).toBe(btoa(String.fromCharCode(...bytes)));
});
