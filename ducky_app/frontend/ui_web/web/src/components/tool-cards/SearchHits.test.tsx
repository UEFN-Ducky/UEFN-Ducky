// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { SearchHits, searchHits } from "./SearchHits";

afterEach(() => cleanup());

const FOUND = "complete: 2 matches in 1 file Paths are relative to C:/repo/src/\nui/a.tsx:12: const x = 1;\nui/a.tsx-13- context\nno file here: 5";

it("a hit opens its file at the line found, in the folder the search ran in", () => {
  const open = vi.fn();
  render(<SearchHits text={FOUND} onOpenFile={open} />);
  const links = screen.getAllByRole("button");
  expect(links.map((el) => el.textContent)).toEqual(["ui/a.tsx:12"]);
  fireEvent.click(links[0]);
  expect(open).toHaveBeenCalledWith("C:/repo/src/ui/a.tsx", "a.tsx", { line: 12 });
  expect(document.querySelector("pre")?.textContent?.trimEnd()).toBe(FOUND); // every word still there
});

it("knows a list of files and full paths, and leaves plain sentences alone", () => {
  expect(searchHits("src/app.py  3\nC:\\repo\\b.ts:7:x\nFound 3 files.").map(({ path, line }) => [path, line])).toEqual([
    ["src/app.py", undefined],
    ["C:\\repo\\b.ts", 7],
    [undefined, undefined],
  ]);
});
