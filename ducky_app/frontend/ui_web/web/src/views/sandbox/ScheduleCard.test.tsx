// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import ScheduleCard, { type CleanupLast, type CleanupNow, type CleanupRule, type ScheduleCardApi, type StartProject } from "./ScheduleCard";

const OFF: CleanupRule = { mode: "off", days: 60, build_hours: 48, gb: 10 };
const NOW: CleanupNow = {
  awake: true,
  count: 1,
  items: [{ id: "i1", name: "shop-web", kind: "image", size_mb: 3482, unused_days: 20 }],
  total_mb: 3482,
  unmeasured: 0,
};
const project = (over: Partial<StartProject> = {}): StartProject => ({ project: "ducky-1-shop", name: "shop", chat_id: "chat-1", chat_title: "My shop", on: false, ...over });

function fakeApi(rule: CleanupRule = OFF, last: CleanupLast | null = null) {
  return {
    rule: vi.fn<ScheduleCardApi["rule"]>(async () => ({ ok: true, generation: 1, rule, start: OFF, last })),
    setRule: vi.fn<ScheduleCardApi["setRule"]>(async (next) => ({ ok: true, generation: 1, rule: next, start: OFF, last })),
    wouldGo: vi.fn<ScheduleCardApi["wouldGo"]>(async () => ({ ok: true, generation: 1, ...NOW })),
    projects: vi.fn<ScheduleCardApi["projects"]>(async () => ({ ok: true, generation: 1, projects: [project()] })),
    setProject: vi.fn<ScheduleCardApi["setProject"]>(async (_name, on) => ({ ok: true, generation: 1, projects: [project({ on })] })),
  };
}

const show = (api: ScheduleCardApi) => render(<ScheduleCard api={api} waitMs={0} />);
const radio = (name: string) => screen.getByRole("radio", { name }) as HTMLInputElement;
const save = () => screen.getByRole("button", { name: "Save" }) as HTMLButtonElement;

afterEach(cleanup);

it("is off first", async () => {
  const api = fakeApi();
  show(api);
  await screen.findByRole("radiogroup", { name: "Cleanup rule" });
  expect(radio("Off").checked).toBe(true);
  expect(save().disabled).toBe(true);
  expect(((await screen.findByRole("switch", { name: "Start shop with Ducky" })) as HTMLInputElement).checked).toBe(false);
  expect(api.wouldGo).not.toHaveBeenCalled();
  expect(screen.queryByTestId("last-cleanup")).toBeNull();
});

it("the preview says that volumes stay, and nothing is saved before Save", async () => {
  const api = fakeApi();
  show(api);
  await screen.findByRole("radiogroup", { name: "Cleanup rule" });
  fireEvent.click(radio("By age"));
  fireEvent.change(screen.getByLabelText("Unused for"), { target: { value: "14" } });
  await waitFor(() => expect(screen.getByTestId("would-go").textContent).toBe("Older than 14 days · 3.4 GB would go now. Volumes stay."));
  expect(screen.getByText("shop-web")).toBeTruthy();
  expect(api.setRule).not.toHaveBeenCalled();
  fireEvent.click(save());
  await waitFor(() => expect(api.setRule).toHaveBeenCalledWith({ mode: "age", days: 14, build_hours: 48, gb: 10 }));
  await waitFor(() => expect(save().disabled).toBe(true));
});

it("a sleeping VM is said, and a bad number can't be saved", async () => {
  const api = fakeApi();
  api.wouldGo.mockResolvedValue({ ok: true, generation: 1, awake: false, count: 0, items: [], total_mb: 0, unmeasured: 0 });
  show(api);
  await screen.findByRole("radiogroup", { name: "Cleanup rule" });
  fireEvent.click(radio("By size"));
  await waitFor(() => expect(screen.getByTestId("would-go").textContent).toContain("VM is asleep"));
  fireEvent.change(screen.getByLabelText("Keep images and cache under"), { target: { value: "0" } });
  expect(save().disabled).toBe(true);
  expect(screen.getByText("Use whole numbers from 1.")).toBeTruthy();
});

it("shows what went last time", async () => {
  show(fakeApi({ ...OFF, mode: "age", days: 14 }, { at: 1_797_000_000, count: 3, removed: ["a", "b", "c"], failed: [], freed_mb: 2150, error: "" }));
  expect((await screen.findByTestId("last-cleanup")).textContent).toContain("3 removed, 2.1 GB freed");
});

it("a project is switched on, and a refusal keeps the switch", async () => {
  const api = fakeApi();
  show(api);
  const box = () => screen.getByRole("switch", { name: "Start shop with Ducky" }) as HTMLInputElement;
  await screen.findByRole("switch");
  fireEvent.click(box());
  await waitFor(() => expect(box().checked).toBe(true));
  expect(api.setProject).toHaveBeenCalledWith("ducky-1-shop", true);
  api.setProject.mockResolvedValue({ ok: false, code: "not_found", error: "No project 'ducky-1-shop'." });
  fireEvent.click(box());
  expect((await screen.findByRole("alert")).textContent).toBe("No project 'ducky-1-shop'.");
  expect(box().checked).toBe(true);
});
