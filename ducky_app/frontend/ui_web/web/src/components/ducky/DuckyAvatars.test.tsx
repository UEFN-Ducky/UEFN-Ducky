// @vitest-environment jsdom
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../../hooks/usePanelApi", () => ({ getApi: () => null }));

const { DuckyAvatar } = await import("./DuckyAvatars");
const { DuckyCatalogProvider } = await import("./DuckyCatalogContext");

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("DuckyAvatar", () => {
  it("asks again for a picture that failed, then shows the plain avatar", async () => {
    vi.useFakeTimers();
    const { container } = render(
      <DuckyCatalogProvider>
        <DuckyAvatar styleId="cowboy" />
      </DuckyCatalogProvider>,
    );
    const img = () => container.querySelector("img");
    expect(img()?.getAttribute("src")).toBe("./duckies/cowboy.png");

    for (let n = 1; n <= 3; n++) {
      fireEvent.error(img()!);
      await act(() => vi.advanceTimersByTimeAsync(500 * n));
      expect(img()?.getAttribute("src")).toBe(`./duckies/cowboy.png?retry=${n}`);
    }

    fireEvent.error(img()!);
    await act(() => vi.advanceTimersByTimeAsync(2000));
    expect(img()).toBeNull();
    expect(container.querySelector('span[role="img"]')).not.toBeNull();
  });
});
