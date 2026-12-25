// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import DistroPicker, { type OwnDistro } from "./DistroPicker";

const confirm = vi.hoisted(() => vi.fn());
vi.mock("../../contexts/ConfirmModalContext", () => ({ confirmFromHost: confirm }));

const LINE = "export DOCKER_HOST=unix:///home/me/.uefn-ducky/m.sock";
const ubuntu = (over: Partial<OwnDistro> = {}): OwnDistro => ({ name: "Ubuntu-24.04", running: false, tools: null, linked: false, line: null, ...over });

/** A backend that remembers its links. */
function fakeApi(first: OwnDistro[]) {
  let rows = first;
  return {
    distros: vi.fn(async () => ({ ok: true as const, distros: rows })),
    link: vi.fn(async (name: string) => {
      rows = rows.map((d) => (d.name === name ? { ...d, running: true, tools: ["docker"], linked: true, line: LINE } : d));
      return { ok: true as const, line: LINE };
    }),
    unlink: vi.fn(async (name: string) => {
      rows = rows.map((d) => (d.name === name ? { ...d, linked: false, line: null } : d));
      return { ok: true as const };
    }),
  };
}

const toggle = () => screen.findByRole("switch", { name: "Link Ubuntu-24.04" });

beforeEach(() => confirm.mockResolvedValue(true));
afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

it("is off first, and nothing is linked without a yes", async () => {
  const api = fakeApi([ubuntu()]);
  confirm.mockResolvedValue(false);
  render(<DistroPicker api={api} />);
  expect(await toggle()).toHaveProperty("checked", false);
  expect(screen.getByText("Ubuntu-24.04 · stopped")).toBeTruthy();
  fireEvent.click(await toggle());
  await waitFor(() => expect(confirm).toHaveBeenCalled());
  expect(confirm.mock.calls[0][0].message).toContain("Programs in Ubuntu-24.04 can then start and stop containers in Ducky's VM.");
  expect(api.link).not.toHaveBeenCalled();
  expect(await toggle()).toHaveProperty("checked", false);
});

it("links after the yes, shows the line to copy, and unlinks without asking", async () => {
  const api = fakeApi([ubuntu()]);
  const writeText = vi.fn(async () => {});
  Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
  render(<DistroPicker api={api} />);
  fireEvent.click(await toggle());
  expect(await screen.findByText("Ubuntu-24.04 · linked")).toBeTruthy();
  expect(screen.getByText(LINE)).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Copy" }));
  expect(await screen.findByRole("button", { name: "Copied" })).toBeTruthy();
  expect(writeText).toHaveBeenCalledWith(LINE);
  fireEvent.click(await toggle());
  expect(await screen.findByText("Ubuntu-24.04 · running")).toBeTruthy();
  expect(screen.queryByText(LINE)).toBeNull();
  expect(confirm).toHaveBeenCalledTimes(1);
});

it("says so when there are no distros", async () => {
  render(<DistroPicker api={fakeApi([])} />);
  expect(await screen.findByText("No WSL 2 distros of your own on this PC.")).toBeTruthy();
});

it("shows why a link failed and stays off", async () => {
  const api = fakeApi([ubuntu()]);
  const refused = { ok: false as const, code: "disconnected" as const, error: "Ubuntu-24.04 has no python3, which the link needs.", fix: "Install it there." };
  render(<DistroPicker api={{ ...api, link: async () => refused }} />);
  fireEvent.click(await toggle());
  expect((await screen.findByRole("alert")).textContent).toBe("Ubuntu-24.04 has no python3, which the link needs. Install it there.");
  await waitFor(async () => expect(await toggle()).toHaveProperty("disabled", false));
  expect(await toggle()).toHaveProperty("checked", false);
});
