/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import ScanPane, { compareVersions, databaseText, factsText, groupByPackage, type ScanFinding, type ScanPaneApi, type ScanReport } from "./ScanPane";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const finding = (id: string, over: Partial<ScanFinding> = {}): ScanFinding => ({
  id,
  severity: "high",
  package: "openssl",
  version: "3.0.1",
  fix: ["3.0.15"],
  ...over,
});
const report = (findings: ScanFinding[], over: Partial<ScanReport> = {}): ScanReport => ({ database: new Date().toISOString(), findings, ...over });
const api = (scan: ScanPaneApi["scan"], image = "app:dev"): ScanPaneApi => ({ image, scan });
const press = (name: string | RegExp) => act(async () => void fireEvent.click(screen.getByRole("button", { name })));
const groups = () => screen.queryAllByTestId("scan-group").map((g) => g.textContent ?? "");

async function scanned(r: ScanReport) {
  render(<ScanPane api={api(async () => r)} />);
  await press("Scan");
}

describe("ScanPane", () => {
  it("groups by package with the one version that fixes them", async () => {
    await scanned(
      report([
        finding("CVE-1", { fix: ["3.0.9"] }),
        finding("CVE-2", { severity: "critical" }),
        finding("CVE-3"),
        finding("CVE-4", { fix: ["3.0.10"] }),
        finding("CVE-5", { fix: [] }),
        finding("CVE-6", { package: "zlib", version: "1.2", severity: "low", fix: [] }),
      ]),
    );
    const [openssl, zlib] = groups();
    expect(openssl).toContain("openssl 3.0.1 → 3.0.15");
    expect(openssl).toContain("fixes 4");
    expect(openssl).toContain("1 with no fix yet");
    expect(openssl).toContain("critical");
    expect(zlib).toContain("no fix yet");
    expect(zlib).not.toContain("→");
  });

  it("filters by the severity chips, which carry the counts", async () => {
    await scanned(
      report([finding("CVE-1", { severity: "critical" }), finding("CVE-2", { package: "zlib", severity: "low" }), finding("CVE-3", { package: "curl", severity: "low" })]),
    );
    expect(groups()).toHaveLength(3);
    expect(screen.queryByRole("button", { name: /^medium/ })).toBeNull();
    await press("low 2");
    expect(groups()).toHaveLength(2);
    await press("critical 1");
    expect(groups()).toHaveLength(3);
    await press("low 2");
    expect(groups().join()).toContain("openssl");
    expect(groups()).toHaveLength(1);
  });

  it("a clean image says so with the database's date", async () => {
    await scanned(report([]));
    expect(screen.getByText("No known vulnerabilities · database from today")).toBeTruthy();
    expect(screen.queryByRole("group", { name: "Severity" })).toBeNull();
    expect(screen.getByRole("button", { name: "Scan again" })).toBeTruthy();
  });

  it("asks again while the scan runs", async () => {
    vi.useFakeTimers();
    const scan = vi.fn<ScanPaneApi["scan"]>().mockResolvedValueOnce({ running: true, step: "scanning the image" }).mockResolvedValue(report([]));
    render(<ScanPane api={api(scan)} />);
    await press("Scan");
    expect((screen.getByRole("button", { name: "Scanning…" }) as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByRole("status").textContent).toContain("scanning the image");
    await act(async () => void (await vi.advanceTimersByTimeAsync(1000)));
    expect(scan).toHaveBeenCalledTimes(2);
    expect(screen.getByText(/No known vulnerabilities/)).toBeTruthy();
  });

  it("a closed pane stops asking", async () => {
    vi.useFakeTimers();
    const scan = vi.fn<ScanPaneApi["scan"]>().mockResolvedValue({ running: true });
    const view = render(<ScanPane api={api(scan)} />);
    await press("Scan");
    view.unmount();
    await vi.advanceTimersByTimeAsync(5000);
    expect(scan).toHaveBeenCalledTimes(1);
  });

  it("a refusal shows its reason and its fix, and can be tried again", async () => {
    render(<ScanPane api={api(() => Promise.reject({ ok: false, error: "Could not scan app:dev.", fix: "Check the connection." }))} />);
    await press("Scan");
    expect(screen.getByRole("alert").textContent).toBe("Could not scan app:dev. Check the connection.");
    expect((screen.getByRole("button", { name: "Scan" }) as HTMLButtonElement).disabled).toBe(false);
  });

  it("an old database is said, never passed off as a clean result", async () => {
    await scanned(report([], { update_error: "no route to host", database_note: "Database from 3 days ago: this PC is offline" }));
    expect(screen.getByText(/Database from 3 days ago: this PC is offline\. Newer vulnerabilities may be missing/)).toBeTruthy();
  });

  it("what is used in real attacks comes first and says so", async () => {
    await scanned(report([finding("CVE-1", { severity: "critical" }), finding("CVE-2", { package: "curl", severity: "low", exploited: true })]));
    const [first, second] = groups();
    expect(first).toContain("curl");
    expect(first).toContain("used in attacks");
    expect(second).not.toContain("used in attacks");
  });

  it("shows the facts beside the rows", async () => {
    await scanned(report([finding("CVE-1")], { summary: { fixable: 1, runs_as_root: true, base_age_days: 120 } }));
    expect(screen.getByText("1 can be fixed · runs as root · base made 120 days ago")).toBeTruthy();
    expect(factsText({ fixable: 0, runs_as_root: false, base_age_days: null })).toBe("does not run as root");
  });

  it("another image never shows the last one's findings", async () => {
    const view = render(<ScanPane api={api(async () => report([finding("CVE-1")]))} />);
    await press("Scan");
    expect(groups()).toHaveLength(1);
    view.rerender(<ScanPane api={api(async () => report([]), "other:1")} />);
    expect(groups()).toHaveLength(0);
    expect(screen.getByText(/Not scanned yet/)).toBeTruthy();
  });

  it("the ids open per package, linked when there is a page", async () => {
    await scanned(report([finding("CVE-1", { url: "https://nvd.example/CVE-1" }), finding("CVE-2")]));
    expect(screen.queryByText("CVE-1")).toBeNull();
    await press("Show 2");
    expect(screen.getByRole("link", { name: "CVE-1" }).getAttribute("href")).toBe("https://nvd.example/CVE-1");
    expect(screen.queryByRole("link", { name: "CVE-2" })).toBeNull();
  });

  it("500 rows stay quick: the first 100 packages are drawn, the rest on a click", async () => {
    const many = Array.from({ length: 500 }, (_, i) => finding(`CVE-${i}`, { package: `lib${i}` }));
    const start = performance.now();
    await scanned(report(many));
    expect(performance.now() - start).toBeLessThan(2000);
    expect(groups()).toHaveLength(100);
    await press("Show all 500 packages");
    expect(groups()).toHaveLength(500);
  });
});

describe("helpers", () => {
  it("orders versions by their numbers", () => {
    for (const [low, high] of [["3.0.9", "3.0.15"], ["1.2", "1.2.1"], ["1.0~rc1", "1.0"], ["1.1.1n-0+deb11u4", "1.1.1n-0+deb11u5"]]) {
      expect(compareVersions(low, high)).toBeLessThan(0);
      expect(compareVersions(high, low)).toBeGreaterThan(0);
    }
    expect(compareVersions("1.2", "1.2")).toBe(0);
  });

  it("takes the fix of the installed release line", () => {
    expect(groupByPackage([finding("CVE-1", { version: "1.2.3", fix: ["2.0.4", "1.2.9", "1.1.8"] })])[0].to).toBe("1.2.9");
  });

  it("names the database's day", () => {
    const now = new Date(2026, 11, 24, 9);
    expect(databaseText(new Date(2026, 11, 24, 1).toISOString(), now)).toBe("database from today");
    expect(databaseText(new Date(2026, 11, 23, 23).toISOString(), now)).toBe("database from yesterday");
    expect(databaseText(new Date(2026, 11, 1).toISOString(), now)).toMatch(/^database from .*2026|^database from .*26/);
    expect(databaseText(undefined, now)).toBe("database date unknown");
  });
});
