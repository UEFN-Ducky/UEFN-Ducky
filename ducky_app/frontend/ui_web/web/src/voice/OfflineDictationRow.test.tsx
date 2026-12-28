// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import type { OfflineDictation, OfflineEngine } from "../types/panel";

const mock = vi.hoisted(() => ({ status: null as OfflineDictation | null, job: vi.fn() }));
vi.mock("../hooks/usePanelApi", () => ({
  getApi: () => ({ voice_whisper_installed: async () => mock.status }),
  isRemote: () => false,
}));
vi.mock("../hooks/bridgeJobAsync", () => ({ runBridgeJob: mock.job }));

import { OfflineDictationRow } from "./VoiceSettingsSection";

function pc(installed: OfflineEngine[], available: OfflineEngine[] = ["whisper", "parakeet"]) {
  mock.status = { ready: installed.length > 0, engine: installed[0] ?? "", offer: "", installed, available };
}
const buttons = () => screen.queryAllByRole("button").map((button) => button.textContent);

afterEach(() => { cleanup(); mock.job.mockReset(); });

it("names both engines with their sizes and installs the one that was clicked", async () => {
  pc([]);
  mock.job.mockResolvedValue({ ok: true });
  render(<OfflineDictationRow />);
  expect(await screen.findByText(/Not installed — 583 MB/)).toBeTruthy();
  expect(screen.getByText(/Not installed — 486 MB/)).toBeTruthy();
  expect(screen.getByText("Whisper: 100 languages")).toBeTruthy();
  expect(screen.getByText("Parakeet Ultra: 25 European languages, faster")).toBeTruthy();
  await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Install Parakeet Ultra" })); });
  expect(mock.job).toHaveBeenCalledExactlyOnceWith("voice_whisper_install", ["parakeet"], 1_800_000);
  expect(await screen.findByText("Installed")).toBeTruthy();
  expect(buttons()).toEqual(["Install Whisper"]);
});

it("whoever has Whisper sees it installed and the new engine offered", async () => {
  pc(["whisper"]);
  render(<OfflineDictationRow />);
  expect(await screen.findByText("Installed")).toBeTruthy();
  expect(buttons()).toEqual(["Install Parakeet Ultra"]);
});

it("a processor without the new engine's instructions shows only Whisper", async () => {
  pc(["whisper"], ["whisper"]);
  render(<OfflineDictationRow />);
  expect(await screen.findByText("Installed")).toBeTruthy();
  expect(screen.queryByText(/Parakeet/)).toBeNull();
  expect(buttons()).toEqual([]);
});

it("shows the error and a retry when the download fails", async () => {
  pc(["parakeet"]);
  mock.job.mockResolvedValue({ ok: false, error: "Whisper installation failed: offline" });
  render(<OfflineDictationRow />);
  const button = await screen.findByRole("button", { name: "Install Whisper" });
  await act(async () => { fireEvent.click(button); });
  expect(await screen.findByText(/installation failed: offline/)).toBeTruthy();
  expect(screen.getByRole("button", { name: "Retry install" })).toBeTruthy();
});
