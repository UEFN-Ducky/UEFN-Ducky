// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";

const skipTour = vi.hoisted(() => vi.fn(async () => {}));
vi.mock("./WalkthroughService", async (real) => ({ ...(await real<object>()), skipTour }));

import { tourKey } from "./WalkthroughOverlay";

afterEach(() => {
  document.body.innerHTML = "";
  vi.clearAllMocks();
});

function card(): HTMLElement {
  const el = document.createElement("div");
  el.innerHTML = '<button>End tour</button><button>Back</button><button class="walkthrough-btn-primary">Next</button>';
  document.body.append(el);
  return el;
}

const key = (init: KeyboardEventInit) => new KeyboardEvent("keydown", { cancelable: true, ...init });

it("Escape ends the tour", () => {
  const e = key({ key: "Escape" });
  tourKey(e, card());
  expect(skipTour).toHaveBeenCalledTimes(1);
  expect(e.defaultPrevented).toBe(true);
});

it("Tab goes round the card's buttons, End tour included", () => {
  const el = card();
  const [end, back, next] = Array.from(el.querySelectorAll("button"));
  // Focus behind the dim (the composer): Tab lands on the card's first button.
  tourKey(key({ key: "Tab" }), el);
  expect(document.activeElement).toBe(end);
  next.focus();
  tourKey(key({ key: "Tab" }), el);
  expect(document.activeElement).toBe(end);
  tourKey(key({ key: "Tab", shiftKey: true }), el);
  expect(document.activeElement).toBe(next);
  // In the middle the browser moves focus itself.
  back.focus();
  const e = key({ key: "Tab" });
  tourKey(e, el);
  expect(e.defaultPrevented).toBe(false);
  expect(skipTour).not.toHaveBeenCalled();
});
