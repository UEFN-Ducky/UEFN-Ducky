// @vitest-environment jsdom
import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

const fake = vi.hoisted(() => ({ status: vi.fn() }));
vi.mock("./usePanelApi", () => ({ getApi: () => ({ seat_queue_status: fake.status }), isRemote: () => false }));

const { applySeatQueue, resetSeatQueueForTests, useWaitingSeats } = await import("./seatQueue");
const { installAgentEventBus, stopAgentEventPoll } = await import("./useAgentEventBus");

function Seats() {
  const seats = useWaitingSeats();
  return <p>{[...seats].join(",") || "none"}</p>;
}

afterEach(() => {
  cleanup();
  resetSeatQueueForTests();
  vi.clearAllMocks();
});

describe("seat queue", () => {
  it("reads the waiting seats at load, then follows the seat_queue push", async () => {
    fake.status.mockResolvedValue({ type: "seat_queue", waiting_seats: ["s2", "s3"] });
    render(<Seats />);
    await screen.findByText("s2,s3");
    expect(fake.status).toHaveBeenCalledOnce();
    act(() => {
      window.__uefnPanelPush?.({ type: "seat_queue", waiting_seats: ["s3"] } as never);
    });
    await screen.findByText("s3");
    // Another push type leaves the line as it is.
    act(() => {
      window.__uefnPanelPush?.({ type: "uefn_plugins_changed", waiting_seats: [] } as never);
    });
    expect(screen.getByText("s3")).toBeTruthy();
  });

  it("hears the line change over the page's event poll", async () => {
    fake.status.mockResolvedValue({ waiting_seats: ["s1"] });
    render(<Seats />);
    await screen.findByText("s1");
    const batch = { cursor: 1, head: 0, events: [{ type: "seat_queue", waiting_seats: ["s9"] }] };
    vi.stubGlobal("fetch", vi.fn(() => new Promise(() => undefined)).mockResolvedValueOnce({ ok: true, json: async () => batch }));
    installAgentEventBus();
    await screen.findByText("s9"); // off the bus's panel list, it reached no one
    stopAgentEventPoll();
    vi.unstubAllGlobals();
  });

  it("drops anything in the list that is not a seat id", async () => {
    fake.status.mockResolvedValue(null);
    render(<Seats />);
    act(() => applySeatQueue({ waiting_seats: ["a", 7, "", null] }));
    await waitFor(() => expect(screen.getByText("a")).toBeTruthy());
    act(() => applySeatQueue({}));
    expect(screen.getByText("none")).toBeTruthy();
  });
});
