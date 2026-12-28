/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import ResetDialog, { startOverAction, type ResetDialogApi, type ResetPreview } from "./ResetDialog";

afterEach(cleanup);

const PREVIEW: ResetPreview = {
  ok: true,
  restart: { text: "Restart stops the Linux VM and starts it again." },
  clean: {
    text: "Clean removes 1 image, 1 stopped container and the build cache. Volumes and templates stay.",
    images: [{ name: "node:22", bytes: 3 * 1024 ** 3 }],
    stopped: [{ name: "ducky-old" }],
    kept: [{ name: "postgres:17", why: "a running container uses it" }],
  },
  start_over: {
    text: "Start over deletes 3 volumes: cache, db-data, uploads.",
    volumes: ["cache", "db-data", "uploads"].map((name) => ({ id: `ducky-vol-a.shop.${name}`, name, project: "shop", chat_id: "a", bytes: null })),
    sandboxes: 2,
    templates: [],
    stays: ["Backups", "Docker Desktop and your other WSL distros"],
  },
};

function fakeApi(over: Partial<ResetPreview["start_over"]> = {}) {
  return {
    preview: vi.fn<ResetDialogApi["preview"]>(async () => ({ ...PREVIEW, start_over: { ...PREVIEW.start_over, ...over } })),
    run: vi.fn<ResetDialogApi["run"]>(async () => ({ ok: true, text: "Everything of the sandbox is gone." })),
    exportVolume: vi.fn<ResetDialogApi["exportVolume"]>(async () => ({ ok: true })),
  };
}

const foot = (name: string) => screen.getAllByRole("button", { name }).slice(-1)[0] as HTMLButtonElement;
const pick = (name: string) => fireEvent.click(screen.getAllByRole("button", { name })[0]);

describe("ResetDialog", () => {
  it("needs the typed word before it starts over", async () => {
    const api = fakeApi();
    const onDone = vi.fn();
    render(<ResetDialog api={api} onDone={onDone} />);
    await screen.findByText(PREVIEW.restart.text);
    pick("Start over");
    // The volumes stand there by name before anything can be pressed.
    expect(screen.getByText("Start over deletes 3 volumes: cache, db-data, uploads.")).toBeTruthy();
    expect(within(screen.getByRole("list", { name: "Volumes that go" })).getAllByRole("listitem")).toHaveLength(3);
    expect(foot("Start over").disabled).toBe(true);
    const word = screen.getByRole("textbox");
    fireEvent.change(word, { target: { value: "start" } });
    expect(foot("Start over").disabled).toBe(true);
    fireEvent.click(foot("Start over"));
    expect(api.run).not.toHaveBeenCalled();
    fireEvent.change(word, { target: { value: "Start over " } });
    expect(foot("Start over").disabled).toBe(false);
    await act(async () => void fireEvent.click(foot("Start over")));
    expect(api.run).toHaveBeenCalledWith("start_over:settings,keys");
    expect(await screen.findByText("Everything of the sandbox is gone.")).toBeTruthy();
    expect(onDone).toHaveBeenCalledTimes(1);
    // The word counts once: another run needs a fresh list and the word again.
    await waitFor(() => expect(api.preview).toHaveBeenCalledTimes(2));
    expect((await screen.findByRole<HTMLInputElement>("textbox")).value).toBe("");
  });

  it("sends what stays", async () => {
    const api = fakeApi();
    render(<ResetDialog api={api} />);
    await screen.findByText(PREVIEW.restart.text);
    pick("Start over");
    fireEvent.click(screen.getByRole("checkbox", { name: "Keep settings and network rules" }));
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "start over" } });
    await act(async () => void fireEvent.click(foot("Start over")));
    expect(api.run).toHaveBeenCalledWith("start_over:keys");
    expect(startOverAction({ settings: false, keys: false })).toBe("start_over:");
  });

  it("offers an export of each volume", async () => {
    const api = fakeApi();
    api.exportVolume.mockResolvedValueOnce({ ok: false, error: "The volume is in use.", fix: "Stop shop first." });
    render(<ResetDialog api={api} />);
    await screen.findByText(PREVIEW.restart.text);
    pick("Start over");
    await act(async () => void fireEvent.click(screen.getByRole("button", { name: "Export db-data" })));
    expect(screen.getByRole("alert").textContent).toBe("The volume is in use. Stop shop first.");
    await act(async () => void fireEvent.click(screen.getByRole("button", { name: "Export db-data" })));
    expect(api.exportVolume).toHaveBeenLastCalledWith("ducky-vol-a.shop.db-data");
    expect(screen.getByRole("button", { name: "Export db-data" }).textContent).toBe("Exported");
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("lists what a clean takes and what it leaves", async () => {
    const api = fakeApi();
    render(<ResetDialog api={api} />);
    await screen.findByText(PREVIEW.restart.text);
    pick("Clean");
    expect(screen.getByRole("list", { name: "Images that go" }).textContent).toBe("node:22 · 3 GB");
    expect(screen.getByRole("list", { name: "Images that stay" }).textContent).toBe("postgres:17: a running container uses it");
    expect(screen.queryByRole("textbox")).toBeNull();
    await act(async () => void fireEvent.click(foot("Clean")));
    expect(api.run).toHaveBeenCalledWith("clean");
  });

  it("can't start over while something stands in the way", async () => {
    render(<ResetDialog api={fakeApi({ blocked: "Ducky can't confirm the sandbox VM is its own, so it stays." })} />);
    await screen.findByText(PREVIEW.restart.text);
    pick("Start over");
    expect(screen.getByRole("alert").textContent).toContain("can't confirm");
    expect(screen.queryByRole("textbox")).toBeNull();
    expect(foot("Start over").disabled).toBe(true);
  });

  it("shows a refusal with its way on", async () => {
    const api = fakeApi();
    api.run.mockResolvedValueOnce({ ok: false, error: "The VM didn't start.", fix: "Restart the PC." });
    render(<ResetDialog api={api} />);
    await screen.findByText(PREVIEW.restart.text);
    await act(async () => void fireEvent.click(foot("Restart")));
    expect(api.run).toHaveBeenCalledWith("restart");
    expect(screen.getByRole("alert").textContent).toBe("The VM didn't start. Restart the PC.");
  });
});
