// @vitest-environment jsdom
import { cleanup, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const api = vi.hoisted(() => ({
  is_verse_editor_enabled: vi.fn(),
  get_project_info: vi.fn(),
  read_project_file: vi.fn(),
}));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => false }));
vi.mock("../hooks/onApiReady", () => ({
  onApiReady: (cb: (given: typeof api) => void) => {
    cb(api);
    return () => {};
  },
}));
vi.mock("../hooks/useWatchProjectFile", () => ({ useWatchProjectFile: () => {} }));
vi.mock("../hooks/usePluginContributions", () => ({ usePluginContributions: () => ({}), resolvePluginEditorForFile: () => null }));
vi.mock("../verse-editor/hooks/useContentRoot", () => ({ useContentRoot: () => "" }));
vi.mock("../plugin-ui/PluginFilePane", () => ({ PluginFilePane: () => null }));
vi.mock("../verse-editor/TextEditorHost", () => ({
  TextEditorHost: ({ readOnly }: { readOnly: boolean }) => <div data-testid="editor" data-read-only={String(readOnly)} />,
}));
vi.mock("../verse-editor/VerseEditorHost", () => ({ VerseEditorHost: () => <div data-testid="verse" /> }));

import { FileEditorPane } from "./FileEditorPane";

const LOG = "abs:C:/base/sandboxes/chat1/work/log/times.txt";

beforeEach(() => {
  api.is_verse_editor_enabled.mockResolvedValue(true);
  api.get_project_info.mockResolvedValue({ path: "" });
  api.read_project_file.mockResolvedValue({ path: LOG, content: "phrase 12 s", kind: "text", mime: "text/plain" });
});
afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

it.each([LOG, LOG.replace("times.txt", "a.verse"), "ext:C%3A/notes.txt"])("%s opens without a project, and not in an editor", async (path) => {
  const view = render(<FileEditorPane relativePath={path} />);
  await waitFor(() => expect(view.queryByText("phrase 12 s")).not.toBeNull());
  expect(api.read_project_file).toHaveBeenCalledWith(path);
  expect(view.queryByTestId("editor")).toBeNull();
  expect(view.queryByTestId("verse")).toBeNull();
});

it("a refused file says why instead of loading forever", async () => {
  api.read_project_file.mockRejectedValue(new Error("No project selected."));
  const view = render(<FileEditorPane relativePath="abs:C:/base/keys.txt" />);
  await waitFor(() => expect(view.queryByText("No project selected.")).not.toBeNull());
});

it("while the project is still being asked for, nothing is read", () => {
  api.get_project_info.mockReturnValue(new Promise(() => {}));
  const view = render(<FileEditorPane relativePath={LOG} />);
  expect(view.queryByText("Loading")).not.toBeNull();
  expect(api.read_project_file).not.toHaveBeenCalled();
});

it("with a project a sandbox file opens in the editor, read-only", async () => {
  api.get_project_info.mockResolvedValue({ path: "C:/repo" });
  const view = render(<FileEditorPane relativePath={LOG} />);
  await waitFor(() => expect(view.queryByTestId("editor")).not.toBeNull());
  expect(view.getByTestId("editor").dataset.readOnly).toBe("true");
});
