// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

const mock = vi.hoisted(() => ({ installed: false, job: vi.fn() }));
vi.mock("../hooks/usePanelApi", () => ({
  getApi: () => ({ voice_whisper_installed: async () => mock.installed }),
  isRemote: () => false,
}));
vi.mock("../hooks/bridgeJobAsync", () => ({ runBridgeJob: mock.job }));

import { OfflineDictationRow } from "./VoiceSettingsSection";

afterEach(() => { cleanup(); mock.job.mockReset(); });

it("installs once from Settings and then shows it as installed", async () => {
  mock.installed = false;
  mock.job.mockResolvedValue({ ok: true });
  render(<OfflineDictationRow />);
  expect(await screen.findByText(/Not installed/)).toBeTruthy();
  await act(async () => { fireEvent.click(screen.getByRole("button", { name: /Install offline dictation/ })); });
  expect(mock.job).toHaveBeenCalledWith("voice_whisper_install", [], 1_800_000);
  expect(await screen.findByText(/Installed/)).toBeTruthy();
  expect(screen.queryByRole("button")).toBeNull();
});

it("shows the error and a retry when the download fails", async () => {
  mock.installed = false;
  mock.job.mockResolvedValue({ ok: false, error: "Whisper installation failed: offline" });
  render(<OfflineDictationRow />);
  const button = await screen.findByRole("button", { name: /Install offline dictation/ });
  await act(async () => { fireEvent.click(button); });
  expect(await screen.findByText(/installation failed: offline/)).toBeTruthy();
  expect(screen.getByRole("button", { name: /Retry install/ })).toBeTruthy();
});

it("an installed add-on shows no button", async () => {
  mock.installed = true;
  render(<OfflineDictationRow />);
  expect(await screen.findByText(/Installed/)).toBeTruthy();
  expect(screen.queryByRole("button")).toBeNull();
});
