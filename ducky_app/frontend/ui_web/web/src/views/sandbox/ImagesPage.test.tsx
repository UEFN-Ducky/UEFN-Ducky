/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { EMPTY_ROW_STATE, type SandboxPageProps } from "./pageContract";
import { IMAGE_REMOVE_COMMAND, ImagesPage, VM_START_COMMAND, formatAge, imageFrom, type SandboxImageRow } from "./ImagesPage";

afterEach(cleanup);

const NOW_S = Math.floor(Date.now() / 1000);

const ROWS: SandboxImageRow[] = [
  { id: "img-1", name: "ducky/node:22", size_mb: 1126, created: NOW_S - 2 * 86400, conv_id: "c1", chat_title: "Build the site", in_use_by: ["web-1"] },
  { id: "img-2", name: "ducky/python:3.12", size_mb: 640, created: NOW_S - 3 * 3600 },
];

function props(over: Partial<SandboxPageProps> = {}): SandboxPageProps {
  return {
    id: "images",
    rows: ROWS,
    load: "ready",
    rowState: EMPTY_ROW_STATE,
    onSelect: vi.fn(),
    commands: [
      { id: IMAGE_REMOVE_COMMAND, label: "Delete", destructive: true, needsSelection: true },
      { id: VM_START_COMMAND, label: "Start" },
    ],
    runCommand: vi.fn().mockResolvedValue(undefined),
    narrow: false,
    captureFocus: () => () => undefined,
    ...over,
  };
}

function row(id: string): HTMLElement {
  return document.querySelector(`tr[data-row="${id}"]`) as HTMLElement;
}

describe("ImagesPage", () => {
  it("formats ages", () => {
    const now = 1_000_000 * 1000;
    expect(formatAge(1_000_000 - 10, now)).toBe("just now");
    expect(formatAge(1_000_000 - 600, now)).toBe("10 minutes ago");
    expect(formatAge(1_000_000 - 7200, now)).toBe("2 hours ago");
    expect(formatAge(1_000_000 - 3 * 86400, now)).toBe("3 days ago");
    expect(formatAge(1_000_000 - 86400, now)).toBe("1 day ago");
  });

  it("says where an image came from", () => {
    expect(imageFrom({ name: "docker.io/library/postgres:16" })).toBe("shared · Docker Hub");
    expect(imageFrom({ name: "ghcr.io/org/app:1" })).toBe("shared · GitHub");
    expect(imageFrom({ name: "localhost/thing:dev" })).toBe("shared");
    expect(imageFrom({ name: "localhost/ducky-box:3fa91c0b77de" })).toBe("Ducky's own");
    expect(imageFrom({ name: "shop-api:dev", conv_id: "c1", chat_title: "Shop checkout flow" })).toBe("Shop checkout flow");
  });

  it("lists images with size, chat and in use", () => {
    render(<ImagesPage {...props()} />);
    expect(screen.getByRole("heading").textContent).toBe("Images · 2 · 1.7 GB");
    const a = within(row("img-1"));
    expect(a.getByText("ducky/node:22")).toBeTruthy();
    expect(a.getByText("1.1 GB")).toBeTruthy();
    expect(a.getByText("2 days ago")).toBeTruthy();
    expect(a.getByText("Build the site")).toBeTruthy();
    expect(a.getByText("web-1")).toBeTruthy();
    const b = within(row("img-2"));
    expect(b.getByText("640 MB")).toBeTruthy();
    expect(b.getByText("3 hours ago")).toBeTruthy();
    expect(b.getByText("shared")).toBeTruthy();
    expect(b.getByText("not in use")).toBeTruthy();
  });

  it("deletes an image after the confirm", async () => {
    const p = props();
    render(<ImagesPage {...p} />);
    fireEvent.click(screen.getByRole("button", { name: "Delete ducky/python:3.12" }));
    expect(screen.getByRole("alertdialog", { name: "Delete image ducky/python:3.12?" }).textContent).toContain("640 MB");
    expect(p.runCommand).not.toHaveBeenCalled();
    await act(async () => {
      fireEvent.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Delete" }));
    });
    expect(p.runCommand).toHaveBeenCalledWith(IMAGE_REMOVE_COMMAND, ["img-2"]);
    expect(screen.queryByRole("alertdialog")).toBeNull();
  });

  it("cancel leaves the image alone", () => {
    const p = props();
    render(<ImagesPage {...p} />);
    fireEvent.click(screen.getByRole("button", { name: "Delete ducky/python:3.12" }));
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(p.runCommand).not.toHaveBeenCalled();
  });

  it("shows why an image in use stays", async () => {
    const runCommand = vi.fn().mockRejectedValue({ code: "busy", error: "Used by a stopped container", fix: "Remove api-2 first." });
    render(<ImagesPage {...props({ runCommand })} />);
    const inUse = screen.getByRole("button", { name: "Delete ducky/node:22" }) as HTMLButtonElement;
    expect(inUse.disabled).toBe(true);
    expect(inUse.title).toBe("Stays while web-1 uses it");
    fireEvent.click(screen.getByRole("button", { name: "Delete ducky/python:3.12" }));
    await act(async () => {
      fireEvent.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Delete" }));
    });
    expect(within(row("img-2")).getByRole("alert").textContent).toBe(
      "Couldn't delete ducky/python:3.12: Used by a stopped container Remove api-2 first.",
    );
  });

  it("shows a pending delete instead of the button", () => {
    const rowState = { selected: new Set<string>(), pending: new Map([["img-2", IMAGE_REMOVE_COMMAND]]) };
    render(<ImagesPage {...props({ rowState })} />);
    expect(within(row("img-2")).getByText("deleting…")).toBeTruthy();
  });

  it("shows cached images while waiting for a live refresh", () => {
    const stale = ROWS.map((r) => ({ ...r, stale: true, updated: NOW_S - 3600 }));
    const p = props({ rows: stale, load: "offline" });
    const { rerender } = render(<ImagesPage {...p} />);
    expect(row("img-1")).toBeTruthy();
    const note = screen.getByRole("status");
    expect(note.textContent).toContain("Last known images");
    expect(p.runCommand).not.toHaveBeenCalled();
    fireEvent.click(within(note).getByRole("button", { name: "Start" }));
    expect(p.runCommand).toHaveBeenCalledWith(VM_START_COMMAND, []);
    rerender(<ImagesPage {...props({ rows: stale, load: "loading" })} />);
    expect(screen.getByRole("status").textContent).toContain("Showing the last known images while the list refreshes");
    expect(row("img-2")).toBeTruthy();
  });

  it("hides Delete without the remove command", () => {
    render(<ImagesPage {...props({ commands: [] })} />);
    expect(screen.queryByRole("button", { name: /Delete/ })).toBeNull();
  });

  it("an image not measured shows — for size and age, never 0 MB", () => {
    const unmeasured = ROWS.map((r) => ({ ...r, size_mb: null, created: 0 }));
    render(<ImagesPage {...props({ rows: unmeasured })} />);
    const a = within(row("img-1"));
    expect(a.getAllByText("—").length).toBe(2);
    expect(screen.queryByText("0 MB")).toBeNull();
    expect(screen.getByRole("heading").textContent).toBe("Images · 2");
  });
});
