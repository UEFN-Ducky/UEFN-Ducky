/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import GpuCard, { type GpuCardApi, type GpuInfo, type GpuReply } from "./GpuCard";

afterEach(cleanup);

const CARD: GpuInfo = { allowed: false, state: "ready", gpu: "NVIDIA RTX 4070", driver: "566.36", memory_mb: 12282, set_up_again: false };

/** A backend that keeps the choice, as the real one does. */
function backend(start: GpuInfo = CARD) {
  const saved = { ...start };
  const api = {
    project: "shop",
    look: vi.fn(async (): Promise<GpuReply> => ({ ok: true, ...saved })),
    set: vi.fn(async (on: boolean): Promise<GpuReply> => {
      saved.allowed = on;
      saved.set_up_again = false;
      return { ok: true, allowed: on };
    }),
  };
  return api satisfies GpuCardApi;
}

async function show(api: GpuCardApi) {
  await act(async () => {
    render(<GpuCard api={api} />);
  });
}

async function click(name: string) {
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name }));
  });
}

const toggle = () => screen.getByRole<HTMLInputElement>("switch");

describe("GpuCard", () => {
  it("is off by default", async () => {
    const api = backend();
    await show(api);
    expect(screen.getByTestId("gpu-state").textContent).toBe("NVIDIA RTX 4070 · off for shop");
    expect(toggle().checked).toBe(false);
    expect(screen.queryByRole("button", { name: "Set up again" })).toBeNull();
    expect(api.set).not.toHaveBeenCalled();
  });

  it("turns on only after the confirm says what it opens", async () => {
    const api = backend();
    await show(api);
    fireEvent.click(toggle());
    expect(screen.getByRole("alertdialog", { name: "Let shop use the GPU?" }).textContent).toContain("can then use the GPU driver of this PC");
    expect(api.set).not.toHaveBeenCalled();
    await click("Cancel");
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(api.set).not.toHaveBeenCalled();

    fireEvent.click(toggle());
    await click("Turn on");
    expect(api.set).toHaveBeenCalledWith(true);
    expect(screen.getByTestId("gpu-state").textContent).toBe("NVIDIA RTX 4070 · on for shop");
    expect(toggle().checked).toBe(true);
  });

  it("turns off without a question and names the containers that keep the GPU", async () => {
    const api = backend({ ...CARD, allowed: true });
    const note = "Still using the GPU until you make them again: ducky-shop-web.";
    await show(api);
    api.set.mockResolvedValueOnce({ ok: true, allowed: false, restart: ["ducky-shop-web"], note });
    api.look.mockResolvedValue({ ok: true, ...CARD });
    await act(async () => {
      fireEvent.click(toggle());
    });
    expect(api.set).toHaveBeenCalledWith(false);
    expect(toggle().checked).toBe(false);
    expect(screen.getByRole("status").textContent).toBe(note);
  });

  it("offers the setup again after a driver change", async () => {
    const api = backend({ ...CARD, allowed: true, set_up_again: true });
    await show(api);
    await click("Set up again");
    expect(api.set).toHaveBeenCalledWith(true);
    expect(screen.queryByRole("button", { name: "Set up again" })).toBeNull();
  });

  it("shows the reason and no switch without a GPU", async () => {
    const look = vi.fn(async (): Promise<GpuReply> => ({ ok: false, code: "unsupported", error: "Only NVIDIA cards work in containers.", allowed: false }));
    await show({ project: "shop", look, set: vi.fn() });
    expect(screen.getByTestId("gpu-reason").textContent).toContain("Only NVIDIA cards work in containers.");
    expect(screen.queryByRole("switch")).toBeNull();
    expect(screen.queryByRole("button", { name: "Turn off for shop" })).toBeNull();
  });

  it("a look that failed says nothing about the GPU, and not twice what the page says", async () => {
    const look = vi.fn(async (): Promise<GpuReply> => ({ ok: false, code: "disconnected", error: "Ducky did not answer." }));
    const api = { project: "shop", look, set: vi.fn() };
    await show(api);
    expect(screen.getByTestId("gpu-state").textContent).toBe("not known now");
    expect(screen.getByTestId("gpu-reason").textContent).toContain("Ducky did not answer.");
    cleanup();
    await act(async () => void render(<GpuCard api={api} said="Ducky did not answer. Check the connection." />));
    expect(screen.queryByTestId("gpu-reason")).toBeNull();
  });

  it("lets a permission be taken back when the card is gone", async () => {
    const look = vi.fn(async (): Promise<GpuReply> => ({ ok: false, code: "unsupported", error: "No GPU.", allowed: true }));
    const set = vi.fn(async (): Promise<GpuReply> => ({ ok: true, allowed: false }));
    await show({ project: "shop", look, set });
    await click("Turn off for shop");
    expect(set).toHaveBeenCalledWith(false);
  });

  it("offers no switch while the VM sleeps and no card was ever seen", async () => {
    await show(backend({ allowed: false, state: "asleep", gpu: null, note: "Ducky's Linux VM is asleep." }));
    expect(screen.getByText("Ducky's Linux VM is asleep.")).toBeTruthy();
    expect(screen.queryByRole("switch")).toBeNull();
  });

  it("stays off and says why when turning on is refused", async () => {
    const api = backend();
    api.set.mockResolvedValue({ ok: false, code: "disconnected", error: "The VM stopped.", fix: "Start it." });
    await show(api);
    fireEvent.click(toggle());
    await click("Turn on");
    expect(screen.getByRole("alert").textContent).toBe("The VM stopped. Start it.");
    expect(toggle().checked).toBe(false);
  });
});
