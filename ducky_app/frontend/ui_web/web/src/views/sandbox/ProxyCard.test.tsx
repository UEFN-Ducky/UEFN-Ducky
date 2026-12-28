/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ConfirmModalProvider } from "../../contexts/ConfirmModalContext";
import { sandboxSecretFields } from "../../types/sandboxFixtures";
import ProxyCard, { type CertsState, type MirrorsState, type ProxyCardApi, type ProxyState } from "./ProxyCard";

afterEach(cleanup);

const flush = () => act(async () => {});

const proxyState = (over: Partial<ProxyState> = {}): ProxyState => ({
  downloads: { mode: "auto", url: "", user: "", signed_in: false, now: "System proxy proxy.firm:8080, skips *.firm.local" },
  vm: { mode: "same", url: "", user: "", signed_in: false, now: "System proxy proxy.firm:8080" },
  skip: ["*.firm.local"],
  containers: false,
  ...over,
});
const certsState = (on = false): CertsState => ({
  certs: [
    { id: "aa", name: "Firm Root CA", until: "2031-05-01", expired: false, from_file: false, on },
    { id: "bb", name: "Old CA", until: "2020-01-01", expired: true, from_file: true, on: false },
  ],
});
const mirrorsState = (): MirrorsState => ({
  mirrors: [{ registry: "docker.io", address: "mirror.firm/dockerhub", http: false, fallback: true, user: "me", signed_in: true }],
});

function fakeApi(over: Partial<ProxyCardApi> = {}) {
  return {
    proxy: vi.fn<ProxyCardApi["proxy"]>(async () => ({ ok: true as const, ...proxyState() })),
    testProxy: vi.fn<ProxyCardApi["testProxy"]>(async () => ({ ok: true as const, seconds: 0.4, via: "System proxy proxy.firm:8080" })),
    certs: vi.fn<ProxyCardApi["certs"]>(async (action) => ({ ok: true as const, ...certsState(action === "on") })),
    mirrors: vi.fn<ProxyCardApi["mirrors"]>(async () => ({ ok: true as const, ...mirrorsState() })),
    hubLimit: vi.fn<ProxyCardApi["hubLimit"]>(async () => ({ ok: true as const, limit: 100, left: 76, hours: 6 })),
    pickFile: vi.fn<ProxyCardApi["pickFile"]>(async () => "C:/firm.crt"),
    ...over,
  };
}

async function show(api: ProxyCardApi) {
  render(<ConfirmModalProvider><ProxyCard api={api} /></ConfirmModalProvider>);
  await flush();
}
const card = (name: string) => within(screen.getByRole("region", { name }));
const testButton = () => card("Proxy").getAllByRole("button", { name: "Test" })[0];

describe("ProxyCard", () => {
  it("shows what counts now, and the Test's time", async () => {
    await show(fakeApi());
    expect(screen.getByTestId("now-downloads").textContent).toBe("System proxy proxy.firm:8080, skips *.firm.local");
    fireEvent.click(testButton());
    await flush();
    expect(card("Proxy").getByRole("status").textContent).toBe("Test: ok, 0.4 s");
  });

  it("Test shows the error's own text", async () => {
    const error = "The proxy proxy.firm:8080 takes only the Windows sign-in (NTLM or Kerberos), which Ducky can't do yet.";
    await show(fakeApi({ testProxy: async () => ({ ok: false, code: "invalid", error }) }));
    fireEvent.click(testButton());
    await flush();
    expect(card("Proxy").getByRole("alert").textContent).toBe(error);
    expect(card("Proxy").queryByRole("status")).toBeNull();
  });

  it("sends a typed password once and never shows it again", async () => {
    const saved = proxyState({ downloads: { mode: "typed", url: "http://proxy.firm:8080", user: "me", signed_in: true, now: "Typed proxy proxy.firm:8080" } });
    const api = fakeApi({ proxy: vi.fn<ProxyCardApi["proxy"]>(async (action) => ({ ok: true as const, ...(action === "save" ? saved : proxyState()) })) });
    await show(api);
    fireEvent.change(screen.getByLabelText("Downloads: proxy"), { target: { value: "typed" } });
    fireEvent.change(screen.getByLabelText("Downloads: proxy address"), { target: { value: "proxy.firm:8080" } });
    fireEvent.change(screen.getByLabelText("Downloads: user name"), { target: { value: "me" } });
    fireEvent.change(screen.getByLabelText("Downloads: password"), { target: { value: "s3cret" } });
    const saveButton = () => card("Proxy").getAllByRole("button", { name: "Save" })[0];
    fireEvent.click(saveButton());
    await flush();
    expect(api.proxy).toHaveBeenLastCalledWith("save", { place: "downloads", mode: "typed", url: "proxy.firm:8080", user: "me", password: "s3cret" });
    const field = screen.getByLabelText("Downloads: password") as HTMLInputElement;
    expect([field.type, field.value, field.placeholder]).toEqual(["password", "", "Saved. Type to change it"]);
    // Saved again without typing: the saved one stays.
    fireEvent.click(saveButton());
    await flush();
    expect(api.proxy).toHaveBeenLastCalledWith("save", { place: "downloads", mode: "typed", url: "http://proxy.firm:8080", user: "me" });
  });

  it("the VM's place starts as the same, and containers are told only when switched on", async () => {
    const api = fakeApi();
    await show(api);
    expect((screen.getByLabelText("Linux VM: proxy") as HTMLSelectElement).value).toBe("same");
    const told = screen.getByLabelText("Tell builds and containers about the proxy") as HTMLInputElement;
    expect(told.checked).toBe(false);
    expect(document.body.textContent).toContain("Most programs follow it");
    expect(document.body.textContent).not.toMatch(/all traffic/i);
    fireEvent.click(told);
    await flush();
    expect(api.proxy).toHaveBeenLastCalledWith("save", { containers: true });
    fireEvent.change(screen.getByLabelText("Addresses to skip"), { target: { value: "*.firm.local, 10.0.0.0/8" } });
    fireEvent.click(screen.getByText("Save the list"));
    await flush();
    expect(api.proxy).toHaveBeenLastCalledWith("save", { skip: ["*.firm.local", "10.0.0.0/8"] });
  });

  it("a certificate is off at first", async () => {
    const api = fakeApi();
    await show(api);
    const use = screen.getByLabelText("Use Firm Root CA") as HTMLInputElement;
    expect(use.checked).toBe(false);
    expect(card("Certificates").getByText("until 2031-05-01")).toBeTruthy();
    expect(card("Certificates").getByText("ended 2020-01-01")).toBeTruthy();
    expect(screen.queryByLabelText("Remove Firm Root CA")).toBeNull(); // the PC's own
    fireEvent.click(use);
    await flush();
    expect(api.certs).toHaveBeenLastCalledWith("on", "aa");
    expect((screen.getByLabelText("Use Firm Root CA") as HTMLInputElement).checked).toBe(true);
    fireEvent.click(screen.getByText("Add from a file…"));
    await flush();
    expect(api.certs).toHaveBeenLastCalledWith("add", "C:/firm.crt");
  });

  it("a mirror with plain http asks", async () => {
    const ask = "mirror.firm uses plain http. Use it anyway?";
    const mirrors = vi.fn<ProxyCardApi["mirrors"]>(async (action, values) =>
      action === "save" && !values?.yes ? { ok: false, code: "invalid", error: ask, ask } : { ok: true as const, ...mirrorsState() });
    await show(fakeApi({ mirrors }));
    fireEvent.change(screen.getByLabelText("Mirror address"), { target: { value: "http://mirror.firm/hub" } });
    fireEvent.click(screen.getByText("Add mirror"));
    await flush();
    expect(screen.getByText(ask)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /^Cancel/ }));
    await flush();
    expect(mirrors).toHaveBeenCalledTimes(2); // the list, and the refused save
    fireEvent.click(screen.getByText("Add mirror"));
    await flush();
    fireEvent.click(screen.getByRole("button", { name: /^Use it anyway/ }));
    await flush();
    expect(mirrors).toHaveBeenLastCalledWith("save", { registry: "docker.io", address: "http://mirror.firm/hub", user: "", fallback: true, yes: true });
  });

  it("switches a mirror's way back to the original, and reads Docker Hub's limit", async () => {
    const api = fakeApi();
    await show(api);
    fireEvent.click(screen.getByLabelText("docker.io: use the original when it fails"));
    await flush();
    expect(api.mirrors).toHaveBeenLastCalledWith("save", { registry: "docker.io", address: "mirror.firm/dockerhub", user: "me", fallback: false });
    fireEvent.click(screen.getByText("Docker Hub's limit"));
    await flush();
    expect(card("Registry mirrors").getByRole("status").textContent).toContain("76 of 100 pulls left");
  });

  it("no reply has a field named like a secret", () => {
    // The page refuses such a reply whole (sandboxReplyState).
    expect(sandboxSecretFields([proxyState(), certsState(), mirrorsState()])).toEqual([]);
  });
});
