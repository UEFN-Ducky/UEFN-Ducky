/** @vitest-environment jsdom */
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { MoveDialog, nameOk, needsText, type MoveAction, type MoveContents, type MoveJob, type MoveReply } from "./MoveDialog";

afterEach(cleanup);

const MB = 1024 * 1024;

const SHOP: MoveContents = {
  name: "shop",
  parts: [
    { kind: "volume", name: "db", bytes: 300 * MB },
    { kind: "image", name: "localhost/ducky-ab/web:1", bytes: 112 * MB },
    { kind: "compose", name: "compose.yaml", bytes: 900 },
  ],
  public_images: ["docker.io/library/postgres@sha256:aa"],
  needs: [
    { kind: "secret", name: "npm" },
    { kind: "registry", name: "ghcr.io" },
  ],
  left_out: ["The folder work/html that web uses: copy it into the chat's sandbox yourself."],
};

const LIST: MoveReply = {
  ok: true,
  projects: [{ id: "chat-1/shop", name: "shop", chat: "chat-1", chat_title: "My shop" }],
  chats: [
    { id: "chat-1", title: "My shop" },
    { id: "chat-2", title: "New PC" },
  ],
  job: null,
};

const job = (over: Partial<MoveJob>): MoveJob => ({ id: "move-1", action: "export", state: "running", step: "", done: 0, total: 0, error: "", result: null, ...over });

function fakeApi(answers: Partial<Record<MoveAction, MoveReply | (() => MoveReply)>>, picks: { save?: string | null; open?: string | null } = {}) {
  const all = { list: LIST, preview: { ok: true, project: SHOP }, ...answers } as Record<MoveAction, MoveReply | (() => MoveReply)>;
  return {
    move: vi.fn(async (action: MoveAction, _project: string, _target: string): Promise<MoveReply> => {
      const answer = all[action];
      return typeof answer === "function" ? answer() : answer;
    }),
    pickSave: vi.fn(async (_name: string) => picks.save ?? null),
    pickOpen: vi.fn(async () => picks.open ?? null),
  };
}

const button = (name: string) => screen.getByRole("button", { name }) as HTMLButtonElement;

async function openFile(api: ReturnType<typeof fakeApi>) {
  render(<MoveDialog api={api} pollMs={0} />);
  await screen.findByRole("option", { name: "shop · My shop" });
  fireEvent.click(button("Import"));
  fireEvent.click(button("Choose a file…"));
  await waitFor(() => expect(api.move).toHaveBeenCalledWith("inspect", "chat-1", "D:\\shop.duckyproject"));
}

describe("MoveDialog", () => {
  it("shows the parts with their sizes, then exports to the picked file", async () => {
    let looks = 0;
    const api = fakeApi(
      {
        export: { ok: true, job: job({}) },
        status: () => ({ ok: true, job: ++looks === 1 ? job({ step: "Volume db", done: 50, total: 200 }) : job({ state: "done", result: { path: "D:\\shop.duckyproject" } }) }),
      },
      { save: "D:\\shop.duckyproject" },
    );
    render(<MoveDialog api={api} project="chat-1/shop" pollMs={20} />);
    const parts = within(await screen.findByRole("list", { name: "What is in the file" })).getAllByRole("listitem");
    expect(parts.map((li) => li.textContent)).toEqual(["·Saved datadb · 300 MB", "·Imagelocalhost/ducky-ab/web:1 · 112 MB", "·Compose filecompose.yaml · under 1 MB"]);
    expect(screen.getByText(/Together 412 MB/)).toBeTruthy();
    expect(api.move).not.toHaveBeenCalledWith("export", expect.anything(), expect.anything());

    fireEvent.click(button("Export to a file…"));
    expect(await screen.findByText("Volume db · 25%")).toBeTruthy();
    expect(await screen.findByText("Exported to D:\\shop.duckyproject.")).toBeTruthy();
    expect(api.pickSave).toHaveBeenCalledWith("shop.duckyproject");
    expect(api.move).toHaveBeenCalledWith("export", "chat-1/shop", "D:\\shop.duckyproject");
  });

  it("exports nothing when the window is closed without a file", async () => {
    const api = fakeApi({});
    render(<MoveDialog api={api} project="chat-1/shop" />);
    await screen.findByRole("list", { name: "What is in the file" });
    fireEvent.click(button("Export to a file…"));
    await waitFor(() => expect(button("Export to a file…").disabled).toBe(false));
    expect(api.move.mock.calls.map((c) => c[0])).not.toContain("export");
  });

  it("lists the missing secrets before and after an import, which starts nothing", async () => {
    const api = fakeApi(
      {
        inspect: { ok: true, project: SHOP, suggested: "shop-2" },
        import: { ok: true, job: job({ action: "import" }) },
        status: {
          ok: true,
          job: job({ action: "import", state: "done", result: { name: "store", compose: "work/store/compose.yaml", needs: [{ kind: "variable", name: "DB_PASSWORD" }], left_out: [] } }),
        },
      },
      { open: "D:\\shop.duckyproject" },
    );
    await openFile(api);
    expect((await screen.findByTestId("needs")).textContent).toContain("Needs again: npm, ghcr.io login");
    expect(within(screen.getByRole("list", { name: "Not in the file" })).getByText(/work\/html/)).toBeTruthy();

    // The file's name is taken in that chat: a free one is shown before anything is made.
    const field = () => screen.getByLabelText("New name") as HTMLInputElement;
    expect(field().value).toBe("shop-2");
    expect(screen.getByText("In the file it is named shop.")).toBeTruthy();
    fireEvent.change(field(), { target: { value: "shop" } });
    expect(button("Import project").disabled).toBe(true);
    fireEvent.change(screen.getByLabelText("New name"), { target: { value: "My Store" } });
    expect(button("Import project").disabled).toBe(true);
    fireEvent.change(screen.getByLabelText("Chat"), { target: { value: "chat-2" } });
    await waitFor(() => expect(field().value).toBe("shop-2"));
    await waitFor(() => expect(field().disabled).toBe(false));
    fireEvent.change(field(), { target: { value: "store" } });
    fireEvent.click(button("Import project"));

    expect(await screen.findByText(/store is here; nothing was started\./)).toBeTruthy();
    expect(api.move).toHaveBeenCalledWith("import", "chat-2/store", "D:\\shop.duckyproject");
    expect(screen.getByText("Needs again: DB_PASSWORD")).toBeTruthy();
    expect(screen.getByText(/in a file named \.env beside the compose file/)).toBeTruthy();
  });

  it("shows why a file is refused and offers no import", async () => {
    const api = fakeApi({ inspect: { ok: false, error: "The file is cut short: it was not copied completely." } }, { open: "D:\\shop.duckyproject" });
    await openFile(api);
    expect((await screen.findByRole("alert")).textContent).toBe("The file is cut short: it was not copied completely.");
    expect(screen.queryByRole("list", { name: "What is in the file" })).toBeNull();
    expect(button("Import project").disabled).toBe(true);
  });

  it("shows why an export failed", async () => {
    const api = fakeApi({ export: { ok: true, job: job({ state: "failed", error: "Stop the project first: shop-db-1 still uses the volume db." }) } }, { save: "D:\\x.duckyproject" });
    render(<MoveDialog api={api} project="chat-1/shop" />);
    await screen.findByRole("list", { name: "What is in the file" });
    fireEvent.click(button("Export to a file…"));
    expect((await screen.findByRole("alert")).textContent).toContain("Stop the project first");
  });

  it("follows a move that was already going and cancels it", async () => {
    let state: MoveJob["state"] = "running";
    const now = (): MoveReply => ({ ok: true, job: job({ action: "import", state, step: "Image web", done: 1, total: 2 }) });
    const api = fakeApi({
      list: { ...LIST, job: now().job },
      status: now,
      cancel: () => {
        state = "cancelled";
        return now();
      },
    });
    render(<MoveDialog api={api} pollMs={5} />);
    expect(await screen.findByRole("progressbar", { name: "Importing" })).toBeTruthy();
    fireEvent.click(button("Cancel"));
    expect(await screen.findByText("Cancelled; nothing was kept.")).toBeTruthy();
    expect(api.move).toHaveBeenCalledWith("cancel", "move-1", "");
  });

  it("knows a project's name rule and names a login as one", () => {
    expect(["shop", "a", "shop-2"].every(nameOk)).toBe(true);
    expect(["", "-shop", "Shop", "my shop", "a".repeat(32)].some(nameOk)).toBe(false);
    expect(needsText([{ kind: "secret", name: "npm" }])).toBe("Needs again: npm");
  });
});
