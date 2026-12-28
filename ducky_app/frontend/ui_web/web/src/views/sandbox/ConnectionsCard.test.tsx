/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ConfirmModalProvider } from "../../contexts/ConfirmModalContext";
import ConnectionsCard, {
  connectionText,
  type ConnectionsAnswer,
  type ConnectionsCardApi,
  type ExtraFolderAnswer,
  type KeysAnswer,
  type SandboxConnection,
  type SandboxKey,
} from "./ConnectionsCard";

afterEach(cleanup);

const flush = () => act(async () => {});
const now = Math.floor(Date.now() / 1000);
const conn = (address: string, over: Partial<SandboxConnection> = {}): SandboxConnection => ({
  address, port: 443, verdict: "allowed", rule: "allowed by *.npmjs.org", count: 212, first: now - 90_000, last: now, ...over,
});
const npm = conn("registry.npmjs.org");
const telemetry = conn("telemetry.example.com", { count: 14, first: now - 60 });
const list = (...items: SandboxConnection[]): ConnectionsAnswer => ({ ok: true, items, next_cursor: "", total: items.length, unseen: ["Containers: seen only with rules."] });
const key = (over: Partial<SandboxKey> = {}): SandboxKey => ({
  id: "k1", name: "OPENAI_API_KEY", hosts: ["api.openai.com"], header: "Authorization", read_only: false, hidden: true, from: "", allowed: true, seen: "mark-1", ...over,
});
const keys = (...rows: SandboxKey[]): KeysAnswer => ({ ok: true, keys: rows, gate: true, masking: "Masking is best effort." });
const folder = (over: Partial<{ path: string; guest: string; links_out: number; problem: string | null }> | null): ExtraFolderAnswer => ({
  ok: true, limit: "A hard link can be read.", folder: over && { path: "D:/assets", guest: "/extra/assets", links_out: 0, problem: null, ...over },
});

const fake = () => ({
  list: vi.fn<ConnectionsCardApi["list"]>(async () => list(npm, telemetry)),
  would: vi.fn<ConnectionsCardApi["would"]>(async (address) => ({ ok: true, address, allowed: false, why: "Not on the project's list." })),
  setRule: vi.fn<ConnectionsCardApi["setRule"]>(async () => ({ ok: true })),
  keys: vi.fn<ConnectionsCardApi["keys"]>(async () => keys()),
  saveKey: vi.fn<ConnectionsCardApi["saveKey"]>(async () => keys(key())),
  allowKey: vi.fn<ConnectionsCardApi["allowKey"]>(async () => keys(key())),
  removeKey: vi.fn<ConnectionsCardApi["removeKey"]>(async () => keys()),
  folder: vi.fn<ConnectionsCardApi["folder"]>(async () => folder(null)),
  pickFolder: vi.fn<ConnectionsCardApi["pickFolder"]>(async () => "D:/assets"),
  allowFolder: vi.fn<ConnectionsCardApi["allowFolder"]>(async () => folder({})),
  takeBackFolder: vi.fn<ConnectionsCardApi["takeBackFolder"]>(async () => folder(null)),
});
const show = async (api: ConnectionsCardApi) => {
  render(<ConfirmModalProvider><ConnectionsCard api={api} /></ConfirmModalProvider>);
  await flush();
};
const lines = () => within(screen.getByRole("list", { name: "Addresses" })).getAllByRole("listitem").map((li) => li.querySelector("span")!.textContent);

describe("ConnectionsCard", () => {
  it("says address, rule and count in one line", () => {
    expect(connectionText(conn("registry.npmjs.org", { rule: "" }))).toBe("registry.npmjs.org:443 allowed, 212 times");
    expect(connectionText(conn("telemetry.example.com", { verdict: "blocked", rule: "blocked by you", count: 1 }))).toBe("telemetry.example.com:443 blocked by you, once");
    expect(connectionText(conn("api.openai.com", { rule: "key OPENAI_API_KEY" }))).toBe("api.openai.com:443 allowed (key OPENAI_API_KEY), 212 times");
  });

  it("changes the rule when Block is pressed, and shows the new state", async () => {
    const api = fake();
    await show(api);
    api.list.mockResolvedValueOnce(list(npm, conn("telemetry.example.com", { verdict: "blocked", rule: "blocked by you", count: 1 })));
    fireEvent.click(screen.getByRole("button", { name: "Block telemetry.example.com" }));
    await flush();
    expect(api.setRule).toHaveBeenCalledWith("telemetry.example.com", "block");
    expect(lines()).toContain("telemetry.example.com:443 blocked by you, once");
    fireEvent.click(screen.getByRole("button", { name: "Allow telemetry.example.com" }));
    await flush();
    expect(api.setRule).toHaveBeenLastCalledWith("telemetry.example.com", "allow");
  });

  it("keeps the line and says why when the rule can't be saved", async () => {
    const api = fake();
    api.setRule.mockResolvedValueOnce({ ok: false, code: "busy", error: "The rule could not be saved." });
    await show(api);
    fireEvent.click(screen.getByRole("button", { name: "Block registry.npmjs.org" }));
    await flush();
    expect(screen.getByRole("alert").textContent).toBe("The rule could not be saved.");
    expect(api.list).toHaveBeenCalledTimes(1);
  });

  it("filters blocked and new, and says what is not seen", async () => {
    const api = fake();
    api.list.mockResolvedValueOnce(list(npm, telemetry, conn("1.2.3.4", { verdict: "blocked", rule: "blocked by the sandbox walls" })));
    await show(api);
    expect(lines()).toHaveLength(3);
    expect(screen.queryByRole("button", { name: "Allow 1.2.3.4" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Blocked" }));
    expect(lines()).toEqual(["1.2.3.4:443 blocked by the sandbox walls, 212 times"]);
    fireEvent.click(screen.getByRole("button", { name: "New" }));
    expect(lines()).toEqual(["telemetry.example.com:443 allowed by *.npmjs.org, 14 times"]);
    expect(screen.getByText("Containers: seen only with rules.")).toBeTruthy();
  });

  it("answers 'would this be allowed' from the rules, without a rule or a list call", async () => {
    const api = fake();
    await show(api);
    fireEvent.change(screen.getByLabelText(/Would this be allowed/), { target: { value: " example.com " } });
    fireEvent.click(screen.getByRole("button", { name: "Check" }));
    await flush();
    expect(api.would).toHaveBeenCalledWith("example.com");
    expect(screen.getByText("example.com would be blocked. Not on the project's list.")).toBeTruthy();
    expect(api.list).toHaveBeenCalledTimes(1);
    expect(api.setRule).not.toHaveBeenCalled();
  });

  it("saves a key and never shows its value again", async () => {
    const api = fake();
    await show(api);
    fireEvent.click(screen.getByRole("button", { name: "Add a key" }));
    const form = within(screen.getByRole("form", { name: "New key" }));
    fireEvent.change(form.getByLabelText("Variable"), { target: { value: "OPENAI_API_KEY" } });
    fireEvent.change(form.getByLabelText("Key"), { target: { value: "sk-real-123456" } });
    fireEvent.change(form.getByLabelText("Only to"), { target: { value: "api.openai.com, files.openai.com" } });
    fireEvent.click(form.getByRole("button", { name: "Save" }));
    await flush();
    expect(api.saveKey).toHaveBeenCalledWith({ name: "OPENAI_API_KEY", value: "sk-real-123456", hosts: ["api.openai.com", "files.openai.com"], header: "", read_only: false });
    expect(screen.getByText("OPENAI_API_KEY: only to api.openai.com, in the header Authorization")).toBeTruthy();
    expect(document.body.innerHTML).not.toContain("sk-real");
    expect(screen.queryByRole("form", { name: "New key" })).toBeNull();
  });

  it("says that hidden keys come later while nothing can use them", async () => {
    const api = fake();
    api.keys.mockResolvedValueOnce({ ok: true, keys: [key()], gate: false, masking: "Masking is best effort." });
    await show(api);
    expect(screen.getByText("comes later")).toBeTruthy();
    expect(screen.getByText("Hidden keys come later: sandboxes start without them.")).toBeTruthy();
    expect(screen.getByRole<HTMLButtonElement>("button", { name: "Add a key" }).disabled).toBe(true);
    expect(screen.getByRole<HTMLButtonElement>("button", { name: "Remove OPENAI_API_KEY" }).disabled).toBe(false);
  });

  it("asks before a file's key is allowed, and allows only what was shown", async () => {
    const api = fake();
    api.keys.mockResolvedValueOnce(keys(key({ allowed: false, from: "ducky-kit.yaml", seen: "mark-7" })));
    await show(api);
    expect(screen.getByText("waits for you")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Allow OPENAI_API_KEY" }));
    await flush();
    expect(screen.getByText(/ducky-kit\.yaml asks for it\. The key goes only to api\.openai\.com/)).toBeTruthy();
    expect(api.allowKey).not.toHaveBeenCalled();
    fireEvent.click(screen.getAllByRole("button", { name: /^Allow/ }).at(-1)!);
    await flush();
    expect(api.allowKey).toHaveBeenCalledWith("k1", "mark-7", "");
    expect(screen.getByText("allowed")).toBeTruthy();
  });

  it("opens one more folder only when one is picked, and takes it back", async () => {
    const api = fake();
    await show(api);
    expect(screen.queryByText(/^extra folder: /)).toBeNull();
    api.pickFolder.mockResolvedValueOnce(null);
    fireEvent.click(screen.getByRole("button", { name: "Pick a folder…" }));
    await flush();
    expect(api.allowFolder).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Pick a folder…" }));
    await flush();
    expect(api.allowFolder).toHaveBeenCalledWith("D:/assets");
    expect(screen.getByText("extra folder: read only")).toBeTruthy();
    expect(screen.getByText("D:/assets as /extra/assets, read only")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Take back" }));
    await flush();
    expect(screen.queryByText(/^extra folder: /)).toBeNull();
  });

  it("is not shown on a Ducky that can't do it", async () => {
    const api = fake();
    api.list.mockResolvedValueOnce({ ok: false, code: "unsupported", error: "Not here yet." });
    await show(api);
    expect(screen.queryByLabelText("Connections")).toBeNull();
  });
});
