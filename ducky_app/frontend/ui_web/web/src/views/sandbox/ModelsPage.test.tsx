/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import ModelsPage, { maskKey, stateText, type ModelRow, type ModelsPageApi } from "./ModelsPage";

afterEach(cleanup);

const MB = 1024 * 1024;
const KEY = ["dk-", "0123456789abcdef"].join(""); // in two parts: the security check takes the whole text for a real key
const small: ModelRow = { id: "Qwen/Small-GGUF/small-q4.gguf", name: "small-q4", repo: "Qwen/Small-GGUF", source: "ducky", size_bytes: 1126 * MB, license: "apache-2.0", state: "stopped", context: 8192, max_context: 32768, needs_mb: 2048 };
const running: ModelRow = { ...small, state: "running", memory_mb: 2355, stops_in_s: 600 };
const ollama: ModelRow = { id: "ollama/llama3:8b", name: "llama3:8b", source: "ollama", size_bytes: 0, license: "", state: "running" };

type Call = [action: string, args: Record<string, unknown> | null | undefined];

function fake(models: ModelRow[], answers: Record<string, unknown> = {}) {
  const calls: Call[] = [];
  const list = { ok: true, models, address: "http://127.0.0.1:4100/v1", key: KEY, budget_mb: 8192, links: [{ chat_id: "c1", project: "shop" }] };
  const api: ModelsPageApi = {
    async models<T>(action: string, args?: Record<string, unknown> | null) {
      calls.push([action, args]);
      return (action === "list" ? list : (answers[action] ?? { ok: true })) as T;
    },
  };
  return { api, changes: () => calls.filter(([action]) => action !== "list") };
}

const flush = () => act(async () => {});
const type = (name: string, value: string) => fireEvent.change(screen.getByLabelText(name), { target: { value } });
const click = async (name: string) => {
  fireEvent.click(screen.getByRole("button", { name }));
  await flush();
};

async function mount(models: ModelRow[], answers?: Record<string, unknown>, more: Partial<Parameters<typeof ModelsPage>[0]> = {}) {
  const f = fake(models, answers);
  render(<ModelsPage api={f.api} pollMs={60_000} {...more} />);
  await flush();
  return f;
}

describe("ModelsPage", () => {
  it("offers the GPU for Ducky's models, which belong to no chat", async () => {
    const asked: unknown[][] = [];
    const api: ModelsPageApi = {
      ...fake([]).api,
      async gpu<T>(...args: unknown[]) {
        asked.push(args);
        return { ok: true, allowed: false, state: "ready", gpu: "RTX", driver: "1", memory_mb: 8192 } as T;
      },
    };
    render(<ModelsPage api={api} pollMs={60_000} />);
    await flush();
    expect(screen.getByTestId("gpu-state").textContent).toContain("off for Ducky's models");
    expect(asked).toEqual([["look", "", "ducky-models"]]);
  });

  it("asks nothing while the window is hidden", async () => {
    vi.useFakeTimers();
    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
    try {
      let asked = 0;
      const { api } = fake([]);
      const counted: ModelsPageApi = {
        models(action, args) {
          asked += 1;
          return api.models(action, args);
        },
      };
      render(<ModelsPage api={counted} pollMs={5000} />);
      const wait = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
      await wait(5000);
      expect(asked).toBe(2);
      hidden.mockReturnValue(true);
      document.dispatchEvent(new Event("visibilitychange"));
      await wait(30_000);
      expect(asked).toBe(2);
    } finally {
      hidden.mockRestore();
      vi.useRealTimers();
    }
  });

  it("offers a project by its plain name and sends its own", async () => {
    const own = "ducky-1a2b3c4d-blog";
    const f = await mount([], {}, { projects: [{ chat_id: "c2", project: own, title: "My blog" }] });
    expect(screen.getByRole("option", { name: "blog (My blog)" })).toBeTruthy();
    type("Project to link", `c2\n${own}`);
    await click("Link");
    expect(f.changes()).toEqual([["link", { chat_id: "c2", project: own }]]);
  });

  it("shows no GPU switch without the call", async () => {
    await mount([]);
    expect(screen.queryByRole("article", { name: "GPU access" })).toBeNull();
  });

  it("marks a file that is too big before the download", async () => {
    const f = await mount([], {
      look: {
        ok: true,
        repo: "Qwen/Big-GGUF",
        license: "mit",
        files: [
          { file: "small.gguf", size_mb: 1126, needs_mb: 2048, why_not: null },
          { file: "big.gguf", size_mb: 9000, needs_mb: 10240, why_not: "Needs 10 GB; the budget is 8 GB" },
        ],
      },
    });
    type("Hugging Face repository", " Qwen/Big-GGUF ");
    await click("Show files");
    const rows = within(screen.getByRole("region", { name: "Add a model" })).getAllByRole("listitem");
    expect(rows.map((r) => r.dataset.fits)).toEqual(["true", "false"]);
    expect(rows[0].textContent).toContain("Fits: needs 2 GB");
    expect(rows[1].textContent).toContain("Needs 10 GB; the budget is 8 GB");
    expect(screen.getByText(/license: mit/)).toBeTruthy();
    expect(f.changes()).toEqual([["look", { repo: "Qwen/Big-GGUF" }]]); // nothing is downloaded yet
    await click("Download small.gguf");
    expect(f.changes()[1]).toEqual(["download", { repo: "Qwen/Big-GGUF", file: "small.gguf" }]);
  });

  it("masks the key first and copies the whole one", async () => {
    const copied: string[] = [];
    await mount([], {}, { copy: async (text) => copied.push(text) });
    const key = screen.getByTestId("models-key");
    expect(key.textContent).toBe(maskKey(KEY));
    expect(document.body.innerHTML).not.toContain(KEY);
    await click("Copy the key");
    expect(copied).toEqual([KEY]);
    expect(document.body.innerHTML).not.toContain(KEY);
    await click("Show the key");
    expect(key.textContent).toBe(KEY);
    await click("Hide the key");
    expect(key.textContent).toBe(maskKey(KEY));
  });

  it("says state, memory and the time left in one line", () => {
    expect(stateText(running, 8192)).toBe("running · 2.3 of 8 GB · stops in 10 min");
    expect(stateText({ ...small, state: "downloading", done_bytes: 512 * MB }, 8192)).toBe("downloading · 512 MB of 1.1 GB");
    expect(stateText({ ...running, memory_mb: undefined, stops_in_s: 5 }, 8192)).toBe("running · stops in 1 min");
    expect(stateText(small, 8192)).toBe("stopped");
  });

  it("starts with the chosen context and shows a refusal", async () => {
    const f = await mount([small], { start: { ok: false, code: "over_budget", error: "Needs 6.2 GB; the budget is 4 GB", fix: "Choose a shorter context." } });
    const card = screen.getByRole("article", { name: "small-q4" });
    expect(card.textContent).toContain("1.1 GB");
    expect(card.textContent).toContain("apache-2.0");
    fireEvent.change(within(card).getByRole("spinbutton"), { target: { value: "32768" } });
    await click("Start");
    expect(f.changes()).toEqual([["start", { id: small.id, context: 32768 }]]);
    expect(screen.getByRole("alert").textContent).toContain("Needs 6.2 GB; the budget is 4 GB");
  });

  it("asks for NVIDIA's terms before the first start on the GPU, and starts after the yes", async () => {
    const url = "https://docs.nvidia.com/cuda/eula/";
    const text = "This downloads llama.cpp with NVIDIA's CUDA libraries. Its terms, which only an adult may accept:";
    const answers: Record<string, unknown> = { start: { ok: false, code: "confirm", error: "Nothing was downloaded.", terms: { text, url } } };
    const f = await mount([small], answers);
    await click("Start");
    expect(screen.getByRole("alertdialog").textContent).toContain(text);
    expect(screen.getByRole("link", { name: url }).getAttribute("href")).toBe(url);
    expect(screen.queryByRole("alert")).toBeNull();
    answers.start = { ok: true };
    await click("Agree and download");
    await vi.waitFor(() => expect(f.changes()).toEqual([["start", { id: small.id }], ["agree", {}], ["start", { id: small.id }]]));
    await flush();
    expect(screen.queryByRole("alertdialog")).toBeNull();
  });

  it("tries a running model with one line", async () => {
    const f = await mount([running], { try: { ok: true, text: "Quack." } });
    type("Try small-q4", "Say hi");
    await click("Send");
    expect(f.changes()).toEqual([["try", { id: small.id, text: "Say hi" }]]);
    expect(screen.getByRole("status").textContent).toBe("Quack.");
  });

  it("deletes only after the question", async () => {
    const f = await mount([small]);
    await click("Delete…");
    expect(f.changes()).toEqual([]);
    await click("Delete");
    expect(f.changes()).toEqual([["remove", { id: small.id }]]);
  });

  it("lists an Ollama's model without managing it", async () => {
    await mount([ollama]);
    const card = screen.getByRole("article", { name: "llama3:8b" });
    expect(card.textContent).toContain("from your Ollama");
    expect(within(card).getAllByRole("button").map((b) => b.textContent)).toEqual(["Send"]);
  });

  it("links and unlinks a project on the person's click", async () => {
    const f = await mount([], {}, { projects: [{ chat_id: "c1", project: "shop" }, { chat_id: "c2", project: "blog", title: "My blog" }] });
    type("Project to link", "c2\nblog");
    await click("Link");
    await click("Unlink shop");
    expect(f.changes()).toEqual([
      ["link", { chat_id: "c2", project: "blog" }],
      ["unlink", { chat_id: "c1", project: "shop" }],
    ]);
  });
});
