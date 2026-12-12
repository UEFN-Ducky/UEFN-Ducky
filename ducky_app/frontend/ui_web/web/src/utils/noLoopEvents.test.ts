// @vitest-environment jsdom
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { afterEach, expect, it, vi } from "vitest";
import { installNoLoopEvents } from "./noLoopEvents";

afterEach(() => installNoLoopEvents()());

it("never registers a listener for animationiteration, and leaves every other event alone", () => {
  installNoLoopEvents();
  const loops = vi.fn();
  const ends = vi.fn();
  // Where React listens: its root element (both phases) and the document.
  document.body.addEventListener("animationiteration", loops);
  document.body.addEventListener("animationiteration", loops, true);
  document.addEventListener("animationiteration", loops);
  document.body.addEventListener("animationend", ends);
  document.body.dispatchEvent(new Event("animationiteration", { bubbles: true }));
  document.body.dispatchEvent(new Event("animationend"));
  document.body.removeEventListener("animationend", ends);
  expect(loops).not.toHaveBeenCalled();
  expect(ends).toHaveBeenCalledTimes(1);
});

it("registers it again once uninstalled", () => {
  installNoLoopEvents()();
  const loops = vi.fn();
  document.body.addEventListener("animationiteration", loops);
  document.body.dispatchEvent(new Event("animationiteration"));
  document.body.removeEventListener("animationiteration", loops);
  expect(loops).toHaveBeenCalledTimes(1);
});

it("nothing in the app handles animationiteration (remove the wrapper before it does)", () => {
  const src = join(process.cwd(), "src");
  const own = [join("utils", "noLoopEvents.ts"), join("utils", "noLoopEvents.test.ts")];
  const files = (dir: string): string[] =>
    readdirSync(dir).flatMap((name) => {
      const path = join(dir, name);
      if (statSync(path).isDirectory()) return name === "node_modules" ? [] : files(path);
      return /\.(ts|tsx)$/.test(name) ? [path] : [];
    });
  const users = files(src)
    .filter((file) => !own.some((mine) => file.endsWith(mine)))
    .filter((file) => /animationiteration/i.test(readFileSync(file, "utf8")))
    .map((file) => file.slice(src.length + 1));
  expect(users).toEqual([]);
});
