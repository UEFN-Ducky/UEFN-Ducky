import { afterEach, expect, it, vi } from "vitest";

const api = vi.hoisted(() => ({ stat_project_file: vi.fn(), open_path_in_explorer: vi.fn() }));
const say = vi.hoisted(() => vi.fn(async () => undefined));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => false }));
vi.mock("../contexts/ConfirmModalContext", () => ({ alertFromHost: say }));

import { openProjectFileAt } from "./openProjectFileAt";

const OUTSIDE = "C:/box/web/uwindow.js";
const settle = () => new Promise((resolve) => setTimeout(resolve, 0));
afterEach(() => vi.clearAllMocks());

function press(path: string, line?: number) {
  const open = vi.fn();
  const reveal = vi.fn();
  openProjectFileAt(path, "x", open, reveal, line ? { line } : undefined);
  return { open, reveal };
}

it("a project file opens at once, at its line", () => {
  const { open, reveal } = press("Verse/a.verse", 12);
  expect(open).toHaveBeenCalledWith("Content/Verse/a.verse", "a.verse", { activate: true });
  expect(reveal).toHaveBeenCalledWith("Content/Verse/a.verse", 12, 1);
  expect(api.stat_project_file).not.toHaveBeenCalled();
});

it("a file outside the project opens when it is there", async () => {
  api.stat_project_file.mockResolvedValue({ exists: true });
  const { open } = press(OUTSIDE);
  await settle();
  expect(open).toHaveBeenCalledWith(`abs:${OUTSIDE}`, "x", { activate: true });
});

it("a file that is gone is said, and one in a folder Ducky doesn't open shows in File Explorer", async () => {
  api.stat_project_file.mockResolvedValue({ exists: false });
  const gone = press(OUTSIDE);
  await settle();
  expect(gone.open).not.toHaveBeenCalled();
  expect(say).toHaveBeenCalledWith({ title: "This file is gone", message: OUTSIDE });
  api.stat_project_file.mockRejectedValue(new Error("Path escapes workspace folders"));
  const refused = press(OUTSIDE);
  await settle();
  expect(refused.open).not.toHaveBeenCalled();
  expect(api.open_path_in_explorer).toHaveBeenCalledWith(OUTSIDE);
});
