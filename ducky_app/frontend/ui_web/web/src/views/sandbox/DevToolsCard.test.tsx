/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import DevToolsCard, { type DevToolsCardApi, type EditorDoor, type EngineDoor } from "./DevToolsCard";

beforeEach(() => localStorage.clear());
afterEach(cleanup);

const flush = () => act(async () => {});

const engine = (over: Partial<EngineDoor> = {}): EngineDoor => ({
  on: false,
  keep: false,
  address: "npipe:////./pipe/ducky-engine",
  env: ["DOCKER_HOST=npipe:////./pipe/ducky-engine", "DOCKER_BUILDKIT=0"],
  example: "docker --host npipe:////./pipe/ducky-engine ps",
  ...over,
});

const editor = (over: Partial<EditorDoor> = {}): EditorDoor => ({
  editors: [{ id: "vscode", name: "VS Code" }],
  path: "D:\\sandboxes\\c1\\work",
  ssh: null,
  ...over,
});

function fake(e: EditorDoor = editor(), d: EngineDoor = engine()) {
  const engineDoor = vi.fn(async (action: string) => ({
    ok: true as const,
    generation: 0,
    ...d,
    on: action === "status" ? d.on : action !== "off",
    keep: action === "keep",
  }));
  const sshDoor = vi.fn(async (action: string, _chatId?: string) => ({
    ok: true as const,
    generation: 0,
    ...e,
    ssh: e.ssh && { ...e.ssh, added: action === "add" || (e.ssh.added && action !== "remove") },
  }));
  return { engineDoor, sshDoor } as DevToolsCardApi & { engineDoor: typeof engineDoor; sshDoor: typeof sshDoor };
}

describe("DevToolsCard", () => {
  it("no editor found shows only the file manager", async () => {
    const api = fake(editor({ editors: [] }));
    render(<DevToolsCard api={api} chatId="c1" />);
    await flush();
    expect(screen.queryByText(/^Open in/)).toBeNull();
    expect(screen.queryByTestId("editor-note")).toBeNull();
    fireEvent.click(screen.getByText("Show in the file manager"));
    await flush();
    expect(api.sshDoor).toHaveBeenLastCalledWith("folder", "c1");
  });

  it("opens the editor, and the note shows once", async () => {
    const api = fake();
    render(<DevToolsCard api={api} chatId="c1" />);
    await flush();
    expect(screen.getByTestId("editor-note").textContent).toContain("outside the sandbox");
    fireEvent.click(screen.getByText("Open in VS Code"));
    await flush();
    expect(api.sshDoor).toHaveBeenLastCalledWith("open:vscode", "c1");
    expect(screen.queryByTestId("editor-note")).toBeNull();
    cleanup();
    render(<DevToolsCard api={api} chatId="c2" />);
    await flush();
    expect(screen.getByText("Open in VS Code")).toBeTruthy();
    expect(screen.queryByTestId("editor-note")).toBeNull();
  });

  it("copies the path", async () => {
    const copy = vi.fn(async () => true);
    render(<DevToolsCard api={fake()} chatId="c1" copy={copy} />);
    await flush();
    fireEvent.click(screen.getByText("Copy the path"));
    await flush();
    expect(copy).toHaveBeenCalledWith("D:\\sandboxes\\c1\\work");
    expect(screen.getByText("Copied")).toBeTruthy();
  });

  it("leaves a container's files to Ducky's own editor", async () => {
    const api = fake();
    render(<DevToolsCard api={api} chatId="c1" container />);
    await flush();
    expect(screen.getByText(/Ducky's own editor/)).toBeTruthy();
    expect(screen.queryByText("Open in VS Code")).toBeNull();
    expect(api.sshDoor).not.toHaveBeenCalled();
  });

  it("opens the engine only after a yes, and closes it at once", async () => {
    const api = fake();
    render(<DevToolsCard api={api} />);
    await flush();
    const door = screen.getByRole("switch") as HTMLInputElement;
    expect(door.checked).toBe(false);
    fireEvent.click(door);
    expect(api.engineDoor).toHaveBeenCalledTimes(1); // the look alone
    fireEvent.click(screen.getByText("Cancel"));
    expect(screen.queryByRole("alertdialog")).toBeNull();
    fireEvent.click(door);
    fireEvent.click(screen.getByText("Turn on"));
    await flush();
    expect(api.engineDoor).toHaveBeenLastCalledWith("on");
    expect(screen.getByTestId("engine-env").textContent).toContain("DOCKER_HOST=npipe:////./pipe/ducky-engine");
    fireEvent.click(screen.getByLabelText("Also after a restart"));
    await flush();
    expect(api.engineDoor).toHaveBeenLastCalledWith("keep");
    expect(screen.getByTestId("engine-state").textContent).toContain("kept on");
    fireEvent.click(screen.getByRole("switch"));
    await flush();
    expect(api.engineDoor).toHaveBeenLastCalledWith("off");
    expect(screen.queryByTestId("engine-env")).toBeNull();
  });

  it("shows the SSH lines before it adds them, and removes them", async () => {
    const ssh = { host: "shop.ducky", added: false, block: "Host shop.ducky\n  User ducky", file: "C:\\Users\\me\\.ssh\\config" };
    const api = fake(editor({ ssh }));
    render(<DevToolsCard api={api} chatId="c1" />);
    await flush();
    fireEvent.click(screen.getByText("Set up SSH…"));
    expect(screen.getByTestId("ssh-block").textContent).toBe(ssh.block);
    expect(api.sshDoor).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByText("Add"));
    await flush();
    expect(api.sshDoor).toHaveBeenLastCalledWith("add", "c1");
    expect(screen.getByText("shop.ducky")).toBeTruthy();
    fireEvent.click(screen.getByText("Remove from SSH settings"));
    await flush();
    expect(api.sshDoor).toHaveBeenLastCalledWith("remove", "c1");
    expect(screen.getByText("Set up SSH…")).toBeTruthy();
  });

  it("offers Retry when the card itself can't be read", async () => {
    const api = fake();
    api.engineDoor.mockResolvedValueOnce({ ok: false, code: "disconnected", error: "Ducky did not answer." } as never);
    render(<DevToolsCard api={api} />);
    await flush();
    expect(screen.getByRole("alert").textContent).toContain("Ducky did not answer.");
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await flush();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.getByRole("switch")).toBeTruthy();
  });

  it("says why something did not work", async () => {
    const api = fake();
    render(<DevToolsCard api={api} chatId="c1" />);
    await flush();
    api.sshDoor.mockResolvedValueOnce({ ok: false, code: "unknown", error: "VS Code did not start.", fix: "Open it by hand." } as never);
    fireEvent.click(screen.getByText("Open in VS Code"));
    await flush();
    expect(screen.getByRole("alert").textContent).toBe("VS Code did not start. Open it by hand.");
    expect(screen.getByTestId("editor-note")).toBeTruthy();
  });
});
