// @vitest-environment jsdom
import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../../hooks/usePanelApi", () => ({
  getApi: () => ({
    get_log_counts: () => Promise.resolve({ errors: 0, log: 0 }),
    submit_feedback: vi.fn(() => Promise.resolve({ ok: true })),
  }),
}));
vi.mock("./CrashReportsSection", () => ({ CrashReportsSection: () => null }));

const { SupportTab } = await import("./SupportTab");
const { feedbackSendsText, systemName } = await import("../../components/SetupRatingModal");

afterEach(cleanup);

describe("Settings → Support feedback", () => {
  it("says what is sent with every message", () => {
    render(<SupportTab />);
    expect(screen.getByText(feedbackSendsText())).toBeTruthy();
    expect(screen.getByText(/Never your chats, files or folders\./)).toBeTruthy();
  });

  it("names the system the app runs on", () => {
    expect(feedbackSendsText("Windows")).toBe(
      "Sent with your app version, Windows version, memory use and how the last start went. Never your chats, files or folders.",
    );
    expect(systemName("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Edg/131.0")).toBe("Windows");
    expect(systemName("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15")).toBe("macOS");
    expect(systemName("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15")).toBe("Linux");
    expect(feedbackSendsText("macOS")).toContain("macOS version");
  });
});
