/** @vitest-environment jsdom */
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import FileEditor, { withLineEnds, type FileEditorApi, type OpenedFile, type SavedFile } from "./FileEditor";

afterEach(cleanup);

const CONF = "/etc/nginx/nginx.conf";

const textFile = (over: Partial<Extract<OpenedFile, { kind: "text" }>> = {}): OpenedFile => ({
  kind: "text",
  path: CONF,
  text: "workers 1;",
  size: 10,
  seen: "print-1",
  read_only: null,
  ...over,
});

function fakeApi(over: Partial<FileEditorApi> = {}) {
  const open: FileEditorApi["open"] = over.open ?? (async () => textFile());
  const save: FileEditorApi["save"] = over.save ?? (async () => ({ ok: true, seen: "print-2" }));
  return { open: vi.fn(open), save: vi.fn(save) };
}

const box = () => screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Text of nginx.conf" });
const press = (name: string) => fireEvent.click(screen.getByRole("button", { name }));

async function edit(api: FileEditorApi, typed: string, onClose = vi.fn()) {
  const view = render(<FileEditor api={api} rowId="web" path={CONF} onClose={onClose} plain />);
  await screen.findByRole("textbox", { name: "Text of nginx.conf" });
  fireEvent.change(box(), { target: { value: typed } });
  return { ...view, onClose };
}

describe("FileEditor", () => {
  it("saves with the print it was opened with, then with the new one", async () => {
    const api = fakeApi();
    await edit(api, "workers 4;");
    expect(screen.getByTestId("unsaved")).toBeTruthy();
    press("Save");
    await waitFor(() => expect(screen.queryByTestId("unsaved")).toBeNull());
    expect(api.save).toHaveBeenLastCalledWith("web", CONF, "workers 4;", "print-1");
    fireEvent.change(box(), { target: { value: "workers 8;" } });
    fireEvent.keyDown(box(), { key: "s", ctrlKey: true });
    await waitFor(() => expect(api.save).toHaveBeenLastCalledWith("web", CONF, "workers 8;", "print-2"));
  });

  it("reverts to the file's text", async () => {
    await edit(fakeApi(), "oops");
    press("Revert");
    expect(box().value).toBe("workers 1;");
    expect(screen.queryByTestId("unsaved")).toBeNull();
  });

  it("asks before leaving with unsaved text", async () => {
    const { onClose } = await edit(fakeApi(), "workers 4;");
    press("Close");
    expect(onClose).not.toHaveBeenCalled();
    press("Cancel");
    expect(box().value).toBe("workers 4;");
    press("Close");
    press("Don't save");
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("leaves without asking when nothing was typed", async () => {
    const { onClose } = await edit(fakeApi(), "workers 1;");
    press("Close");
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("asks before another file replaces unsaved text", async () => {
    const api = fakeApi();
    const onStay = vi.fn();
    const at = (path: string) => <FileEditor api={api} rowId="web" path={path} onClose={vi.fn()} onStay={onStay} plain />;
    const { rerender } = render(at(CONF));
    await screen.findByRole("textbox", { name: "Text of nginx.conf" });
    fireEvent.change(box(), { target: { value: "workers 4;" } });
    rerender(at("/etc/motd"));
    press("Cancel");
    expect(onStay).toHaveBeenCalledWith("web", CONF);
    expect(box().value).toBe("workers 4;");
    expect(api.open).toHaveBeenCalledTimes(1);
    rerender(at(CONF));
    rerender(at("/etc/motd"));
    press("Don't save");
    await screen.findByRole("textbox", { name: "Text of motd" });
    expect(api.open.mock.calls[1][1]).toBe("/etc/motd");
  });

  it("offers Reload on a conflict and keeps the typed text to copy", async () => {
    const api = fakeApi({ save: async (): Promise<SavedFile> => ({ ok: false, code: "conflict", error: "changed" }) });
    await edit(api, "mine");
    press("Save");
    expect(await screen.findByText("nginx.conf changed in the container since you opened it. Reload?")).toBeTruthy();
    expect(box().value).toBe("mine");
    api.open.mockResolvedValueOnce(textFile({ text: "theirs", seen: "print-9" }));
    press("Reload");
    await waitFor(() => expect(box().value).toBe("theirs"));
    expect(screen.getByTestId("kept-text").textContent).toBe("mine");
    const writeText = vi.fn(async () => undefined);
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    press("Copy");
    await screen.findByRole("button", { name: "Copied" });
    expect(writeText).toHaveBeenCalledWith("mine");
    vi.unstubAllGlobals();
  });

  it("keeps the text and says why when a save fails", async () => {
    const api = fakeApi({ save: async (): Promise<SavedFile> => ({ ok: false, code: "unknown", error: "The disk is full." }) });
    await edit(api, "mine");
    press("Save");
    expect((await screen.findByRole("alert")).textContent).toContain("The disk is full.");
    expect(box().value).toBe("mine");
  });

  it("is read only with the reason for a read-only mount and a binary file", async () => {
    const mounted = fakeApi({ open: async () => textFile({ read_only: "/etc/nginx is mounted read-only" }) });
    render(<FileEditor api={mounted} rowId="web" path={CONF} onClose={vi.fn()} plain />);
    expect((await screen.findByTestId("read-only")).textContent).toContain("/etc/nginx is mounted read-only");
    expect(box().readOnly).toBe(true);
    cleanup();
    const binary = fakeApi({ open: async (): Promise<OpenedFile> => ({ kind: "binary", path: "/app/logo", size: 9, read_only: "This is a binary file, not text." }) });
    render(<FileEditor api={binary} rowId="web" path="/app/logo" onClose={vi.fn()} plain />);
    expect((await screen.findByTestId("read-only")).textContent).toContain("binary");
    expect(screen.queryByRole("textbox")).toBeNull();
  });

  it("puts a file's CRLF line ends back", () => {
    expect(withLineEnds("a\nb\n", "x\r\ny")).toBe("a\r\nb\r\n");
    expect(withLineEnds("a\nb", "x\ny")).toBe("a\nb");
  });
});
