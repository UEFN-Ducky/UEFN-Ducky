import { afterEach, beforeEach, expect, it, vi } from "vitest";

vi.mock("../monaco/decorations", () => ({ applyDecoration: () => ["d"], clearAllDecorations: () => undefined }));

import type { EditorActionQueue } from "../queue/EditorActionQueue";
import { ReplayController } from "./ReplayController";

const edit = { path: "abs:C:/box/a.ts", before: "a\nold", after: "a\nnew", linesAdded: 1, linesRemoved: 1, kind: "write" as const };
beforeEach(() => { vi.useFakeTimers(); });
afterEach(() => { vi.useRealTimers(); });

it("plays once the file's editor is there, and says when none comes", async () => {
  const shown = { revealLineInCenter: vi.fn() };
  let editor: unknown;
  const open = vi.fn();
  const controller = new ReplayController({ getEditor: () => editor } as unknown as EditorActionQueue, open);

  const none = controller.startFromEdit(edit);
  await vi.advanceTimersByTimeAsync(6000);
  expect(await none).toBe(false);
  expect(open).toHaveBeenCalledWith("abs:C:/box/a.ts", "a.ts", { activate: true });
  expect(controller.getState().active).toBe(false); // no bar left over a file that never opened

  const plays = controller.startFromEdit(edit);
  editor = shown;
  await vi.advanceTimersByTimeAsync(100);
  expect(await plays).toBe(true);
  expect(shown.revealLineInCenter).toHaveBeenCalled();
  expect(controller.getState()).toMatchObject({ active: true, playing: true });
  controller.stop();
});
