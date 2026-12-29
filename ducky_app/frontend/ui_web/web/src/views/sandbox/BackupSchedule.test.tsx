// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useState } from "react";
import { afterEach, expect, it, vi } from "vitest";
import BackupSchedule, { nextText, type BackupRule, type BackupScheduleApi, type VolumeSchedule } from "./BackupSchedule";

const NOW = 1_798_500_000;
const HOUR = 3600;

const state = (over: Partial<VolumeSchedule> = {}): VolumeSchedule => ({
  volume_id: "v-shop",
  volume: "shop_db",
  project: "shop",
  chat_id: "chat-1",
  rule: { every: "day", keep: 7, stop: false },
  running: false,
  next: NOW + 9 * HOUR,
  due_since: null,
  awake: true,
  last: null,
  failed: null,
  ...over,
});

function fakeApi(over: Partial<VolumeSchedule> = {}) {
  return {
    all: vi.fn<BackupScheduleApi["all"]>(async () => ({ ok: true, schedules: [] })),
    get: vi.fn<BackupScheduleApi["get"]>(async () => ({ ok: true, schedule: state(over) })),
    set: vi.fn<BackupScheduleApi["set"]>(async (_id: string, rule: BackupRule) => ({ ok: true, schedule: state({ rule, next: rule.every === "off" ? null : NOW + 9 * HOUR }) })),
    tryNow: vi.fn<BackupScheduleApi["tryNow"]>(async () => ({ ok: true, schedule: state({ ...over, running: true }) })),
  };
}

const onEnded = vi.fn();

function Host({ api, first, uses }: { api: BackupScheduleApi; first?: VolumeSchedule; uses: string[] }) {
  const [now, setNow] = useState(first);
  return <BackupSchedule api={api} volumeId="v-shop" name="shop_db" state={now} uses={uses} now={NOW} pollMs={0} onChange={setNow} onEnded={onEnded} />;
}
const show = (api: BackupScheduleApi, first?: VolumeSchedule, uses: string[] = []) => render(<Host api={api} first={first} uses={uses} />);
const text = () => screen.getByRole("group", { name: "Scheduled backups of shop_db", hidden: true }).textContent ?? "";

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

it("is off at first, and choosing Every day says when the next one comes", async () => {
  const api = fakeApi();
  show(api);
  expect(text()).toContain("Backups by themselves: Off");
  expect(screen.getByLabelText("Off")).toHaveProperty("checked", true);
  expect(screen.queryByLabelText("Keep the last")).toBeNull();
  expect(api.set).not.toHaveBeenCalled();
  fireEvent.click(screen.getByLabelText("Every day"));
  expect(await screen.findByText("Next: tonight or when the Linux machine runs next.")).toBeTruthy();
  expect(api.set).toHaveBeenCalledWith("v-shop", { every: "day", keep: 7, stop: false });
});

it("saves how many stay and whether its users may be stopped, naming them", async () => {
  const api = fakeApi();
  show(api, state(), ["db"]);
  expect(text()).toContain("While db runs, no backup is made.");
  fireEvent.change(screen.getByLabelText("Keep the last"), { target: { value: "3" } });
  await waitFor(() => expect(api.set).toHaveBeenLastCalledWith("v-shop", { every: "day", keep: 3, stop: false }));
  const stop = screen.getByLabelText("Stop db for the copy, then start it again");
  await waitFor(() => expect(stop).toHaveProperty("disabled", false));
  fireEvent.click(stop);
  await waitFor(() => expect(api.set).toHaveBeenLastCalledWith("v-shop", { every: "day", keep: 3, stop: true }));
  await waitFor(() => expect(text()).not.toContain("no backup is made"));
});

it("says since when it is due while the machine sleeps", () => {
  show(fakeApi(), state({ awake: false, next: NOW - HOUR, due_since: NOW - HOUR }));
  expect(screen.getByRole("status", { hidden: true }).textContent).toBe(`Due since ${new Date((NOW - HOUR) * 1000).toLocaleString()}: it is made when the Linux machine runs next.`);
});

it("says why it failed and that nothing was removed; Try now runs it and the page is read again", async () => {
  const api = fakeApi({ last: { at: NOW, id: "b9", size_mb: 3, stopped: ["shop/db"], note: "" } });
  show(api, state({ failed: { at: NOW - 60, why: "Not enough space: it needs 2 GB, and 300 MB are free." }, next: NOW + HOUR, due_since: NOW - HOUR }));
  expect(text()).toContain("the last try failed");
  expect(text()).toContain("Not enough space: it needs 2 GB, and 300 MB are free. No older backup was removed.");
  expect(text()).toContain("Next try:");
  fireEvent.click(screen.getByText("Try now"));
  await waitFor(() => expect(onEnded).toHaveBeenCalledTimes(1));
  expect(api.tryNow).toHaveBeenCalledWith("v-shop");
  expect(text()).toContain("shop/db was stopped for it.");
  expect(screen.queryByText("Try now")).toBeNull();
});

it("shows a refusal and keeps the choice as it was", async () => {
  const api = fakeApi();
  api.set.mockResolvedValueOnce({ ok: false, code: "unavailable", error: "The backup schedule can't be read.", fix: "Try again." });
  show(api, state());
  fireEvent.click(screen.getByLabelText("Every week"));
  await waitFor(() => expect(screen.getByRole("alert", { hidden: true }).textContent).toBe("The backup schedule can't be read. Try again."));
  expect(screen.getByLabelText("Every day")).toHaveProperty("checked", true);
});

it("names what did not start again", () => {
  show(fakeApi(), state({ last: { at: NOW, id: "b1", size_mb: 1, stopped: ["shop/db"], note: "shop-db-1 did not start again: exited at once." } }));
  expect(screen.getByText("shop-db-1 did not start again: exited at once.")).toBeTruthy();
});

it("nextText: running, due while awake, and a week away", () => {
  expect(nextText(state({ running: true }), NOW)).toBe("Backing up now…");
  expect(nextText(state({ next: NOW - 5, due_since: NOW - 5 }), NOW)).toBe("Due now: it is made within a few minutes.");
  expect(nextText(state({ next: NOW + 6 * 86400 }), NOW)).toBe(`Next: ${new Date((NOW + 6 * 86400) * 1000).toLocaleDateString()} or when the Linux machine runs next.`);
  expect(nextText(state({ next: null }), NOW)).toBe("");
});
