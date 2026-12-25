// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import HelmCard, { type HelmCardApi, type HelmRelease } from "./HelmCard";

afterEach(cleanup);

const WEB: HelmRelease = { name: "web", namespace: "default", chart: "web", version: "1.4.0", state: "deployed", revision: 3, updated: "2026-12-24 10:00:00 +0000 UTC" };

function fake(releases: HelmRelease[] = [WEB]) {
  return {
    list: vi.fn<HelmCardApi["list"]>(async () => ({ ok: true, releases })),
    history: vi.fn<HelmCardApi["history"]>(async () => ({
      ok: true,
      revisions: [
        { revision: 3, state: "deployed", version: "1.4.0", updated: "2026-12-24 10:00:00" },
        { revision: 2, state: "superseded", version: "1.3.0", updated: "2026-12-23 10:00:00" },
      ],
    })),
    run: vi.fn<HelmCardApi["run"]>(async () => ({ ok: true })),
  };
}

it("a release shows its chart, version and state", async () => {
  render(<HelmCard api={fake()} />);
  const row = await screen.findByTestId("release-default/web");
  expect(row.textContent).toContain("web 1.4.0");
  expect(row.textContent).toContain("deployed");
  expect(row.textContent).toContain("revision 3 · 2026-12-24 10:00");
});

it("uninstall asks before it runs", async () => {
  const api = fake();
  render(<HelmCard api={api} />);
  fireEvent.click(await screen.findByRole("button", { name: "Uninstall web…" }));
  fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Cancel" }));
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(api.run).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Uninstall web…" }));
  fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Uninstall" }));
  await waitFor(() => expect(api.run).toHaveBeenCalledWith("uninstall", { name: "web", namespace: "default" }));
  expect(await screen.findByText("web was uninstalled.")).toBeTruthy();
});

it("a failed install shows helm's own error and keeps the form", async () => {
  const api = fake([]);
  const said = "Error: INSTALLATION FAILED: chart.metadata.version is required";
  api.run.mockResolvedValue({ ok: false, code: "failed", error: said });
  render(<HelmCard api={api} />);
  expect(await screen.findByText("No Helm releases in this cluster.")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Install a chart…" }));
  const install = screen.getByRole("button", { name: "Install" }) as HTMLButtonElement;
  expect(install.disabled).toBe(true);
  fireEvent.change(screen.getByLabelText("Name"), { target: { value: "web" } });
  fireEvent.change(screen.getByLabelText("Chart"), { target: { value: "charts/web" } });
  fireEvent.click(install);
  expect((await screen.findByRole("alert")).textContent).toBe(said);
  expect(api.run).toHaveBeenCalledWith("install", { name: "web", namespace: "default", chart: "charts/web" });
  expect((screen.getByLabelText("Chart") as HTMLInputElement).value).toBe("charts/web");
  await waitFor(() => expect(api.list).toHaveBeenCalledTimes(2));
});

it("a rollback offers the earlier revisions only", async () => {
  const api = fake();
  render(<HelmCard api={api} />);
  fireEvent.click(await screen.findByRole("button", { name: "Roll back web…" }));
  const back = await screen.findByRole("button", { name: "Roll back web to revision 2" });
  expect(screen.queryByRole("button", { name: "Roll back web to revision 3" })).toBeNull();
  await waitFor(() => expect((back as HTMLButtonElement).disabled).toBe(false));
  fireEvent.click(back);
  await waitFor(() => expect(api.run).toHaveBeenCalledWith("rollback", { name: "web", namespace: "default", revision: 2 }));
});

it("an upgrade keeps the release's name and takes a chart and a values file", async () => {
  const api = fake();
  render(<HelmCard api={api} />);
  fireEvent.click(await screen.findByRole("button", { name: "Upgrade web…" }));
  expect(screen.queryByLabelText("Name")).toBeNull();
  fireEvent.change(screen.getByLabelText("Chart"), { target: { value: "oci://registry.example/web" } });
  fireEvent.change(screen.getByLabelText("Values file (optional)"), { target: { value: "prod.yaml" } });
  fireEvent.click(screen.getByRole("button", { name: "Upgrade" }));
  await waitFor(() =>
    expect(api.run).toHaveBeenCalledWith("upgrade", { name: "web", namespace: "default", chart: "oci://registry.example/web", values: "prod.yaml" }),
  );
});
