// @vitest-environment jsdom
import { readFileSync } from "node:fs";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ConfirmModalProvider } from "../../contexts/ConfirmModalContext";
import type { MemoryUseAnswer, MemoryUseRow } from "../../types/panel";
import MemoryUse, { fmtSize, groupRows } from "./MemoryUse";

const ducky: MemoryUseRow = { kind: "ducky", title: "Ducky itself", mb: 1600, window_mb: 400, background_mb: 700, plugins_mb: 500 };
const chat = (n: number, more: Partial<MemoryUseRow> = {}): MemoryUseRow => ({
  kind: "chat", id: `chat-${n}`, title: `Chat ${n}`, team_id: "", team: "", mb: 100 + n, agent_mb: 100 + n, shells_mb: 0, programs_mb: 0, containers_mb: 0, processes: 1,
  programs: [{ name: "Claude", count: 1, mb: 100 + n }], ...more,
});
const answer = (rows: MemoryUseRow[], ended: MemoryUseAnswer["ended"] = []): MemoryUseAnswer => ({
  text: "1.6 GB: Ducky itself 1.6", total_mb: rows.reduce((n, r) => n + r.mb, 0), rows, ended,
});

const api = { look: vi.fn<() => Promise<MemoryUseAnswer | null>>(), stop: vi.fn(async (_id: string): Promise<{ ok: boolean; error?: string }> => ({ ok: true })) };
const show = () => render(<ConfirmModalProvider><MemoryUse api={api} /></ConfirmModalProvider>);
const card = () => screen.findByTestId("memory-use");

beforeEach(() => {
  api.look.mockReset();
  api.stop.mockClear();
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("Memory in Settings > General", () => {
  it("with no chat shows Ducky's own parts and nothing to stop", async () => {
    api.look.mockResolvedValue(answer([ducky]));
    show();
    const view = within(await card());
    expect(view.getByText("1.6 GB: Ducky itself 1.6")).toBeTruthy();
    expect(view.getByText("window 400 MB · background 700 MB · plugins 500 MB")).toBeTruthy();
    expect(view.queryByRole("button")).toBeNull();
  });

  it("with one chat asks once before it stops it, and looks again", async () => {
    const one = chat(1, { title: "Garage", mb: 5200, agent_mb: 400, programs_mb: 4800, programs: [{ name: "Blender", count: 4, mb: 4800 }] });
    api.look.mockResolvedValue(answer([one, ducky], [{ id: "chat-1", title: "Garage", name: "Blender", peak_mb: 4800, ended_s_ago: 120, text: "Garage: Blender, up to 4.7 GB, ended 2 minutes ago" }]));
    show();
    const view = within(await card());
    expect(view.getByText("agent 400 MB · programs 4.7 GB")).toBeTruthy();
    expect(view.getByText("4 × Blender")).toBeTruthy();
    expect(view.getByText("Garage: Blender, up to 4.7 GB, ended 2 minutes ago")).toBeTruthy();

    fireEvent.click(view.getByRole("button", { name: "Stop Garage" }));
    fireEvent.click(await screen.findByRole("button", { name: /^Cancel/ }));
    await waitFor(() => expect(screen.queryByText("Stop this chat?")).toBeNull());
    expect(api.stop).not.toHaveBeenCalled();

    const looks = api.look.mock.calls.length;
    fireEvent.click(view.getByRole("button", { name: "Stop Garage" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop (S)" }));
    await waitFor(() => expect(api.stop).toHaveBeenCalledWith("chat-1"));
    expect(api.stop).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(api.look.mock.calls.length).toBeGreaterThan(looks));
  });

  it("says why a chat could not be stopped", async () => {
    api.look.mockResolvedValue(answer([chat(1), ducky]));
    api.stop.mockResolvedValueOnce({ ok: false, error: "It is still closing." });
    show();
    fireEvent.click(await screen.findByRole("button", { name: "Stop Chat 1" }));
    fireEvent.click(await screen.findByRole("button", { name: "Stop (S)" }));
    expect((await screen.findByRole("alert")).textContent).toBe("It is still closing.");
  });

  it("with forty chats shows the biggest first and the rest on a click", async () => {
    const forty = Array.from({ length: 40 }, (_, i) => chat(i));
    api.look.mockResolvedValue(answer([ducky, ...forty]));
    show();
    const view = within(await card());
    expect(view.getAllByRole("button", { name: /^Stop Chat/ })).toHaveLength(7);
    expect(view.getByText("Chat 39")).toBeTruthy();
    expect(view.queryByText("Chat 0")).toBeNull();
    fireEvent.click(view.getByRole("button", { name: "Show all 41" }));
    expect(view.getAllByRole("button", { name: /^Stop Chat/ })).toHaveLength(40);
  });

  it("puts a team's chats under the team, and the groups still add up", () => {
    const team = { team_id: "t", team: "Hypercar team" };
    const rows = [ducky, chat(1, team), chat(2, team), chat(3)];
    const groups = groupRows(rows);
    expect(groups.map((g) => [g.title, g.rows.length])).toEqual([["Ducky itself", 1], ["Hypercar team", 2], ["Chat 3", 1]]);
    expect(groups.reduce((n, g) => n + g.mb, 0)).toBe(answer(rows).total_mb);
    expect([fmtSize(312), fmtSize(4800)]).toEqual(["312 MB", "4.7 GB"]);
  });

  it("looks every five seconds while open, never twice at once, and not after it closed", async () => {
    vi.useFakeTimers();
    let done: (a: MemoryUseAnswer) => void = () => undefined;
    api.look.mockImplementation(() => new Promise((resolve) => { done = resolve; }));
    const view = show();
    await vi.advanceTimersByTimeAsync(20_000);
    expect(api.look).toHaveBeenCalledTimes(1);
    done(answer([ducky]));
    await vi.advanceTimersByTimeAsync(5_000);
    expect(api.look).toHaveBeenCalledTimes(2);
    done(answer([ducky]));
    view.unmount();
    await vi.advanceTimersByTimeAsync(20_000);
    expect(api.look).toHaveBeenCalledTimes(2);
  });

  it("says so when the PC could not be looked at", async () => {
    api.look.mockResolvedValue(null);
    show();
    expect(await screen.findByText("Could not look at this PC's memory. Trying again.")).toBeTruthy();
  });

  it("takes every color from the theme and wraps when narrow", () => {
    const css = readFileSync("src/views/settings/MemoryUse.module.css", "utf8");
    expect(css).not.toMatch(/#[0-9a-f]{3,8}\b|rgba?\(|hsla?\(/i);
    expect(css).toMatch(/\.line \{[^}]*flex-wrap: wrap/);
    expect(css).toMatch(/\.facts \{[^}]*flex-wrap: wrap/);
  });
});
