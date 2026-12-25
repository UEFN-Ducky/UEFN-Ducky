/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import PortsCard, { type PortAction, type PortRow, type PortsReply } from "./PortsCard";
import { qrRows } from "./portQr";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const flush = () => act(async () => {});
const port = (over: Partial<PortRow> = {}): PortRow => ({ port: 8080, pc_port: 49213, how: "tab", listening: true, name: null, asked: false, lan: null, ...over });
const reply = (...ports: PortRow[]): PortsReply => ({ ok: true, service: "web", running: true, ports });
const calls = (answer: (action: PortAction) => PortsReply) => vi.fn(async (action: PortAction, _port?: number) => answer(action));
const at = (n: number) => within(screen.getByTestId(`port-${n}`));

async function show(call: ReturnType<typeof calls>) {
  render(<PortsCard api={{ rowId: "row-web", call }} />);
  await flush();
}

describe("PortsCard", () => {
  it("opening shows the new port", async () => {
    const call = calls((action) => reply(action === "open" ? port() : port({ pc_port: null, how: null })));
    await show(call);
    expect(at(8080).getByText("Not open on this PC")).toBeTruthy();
    fireEvent.click(at(8080).getByRole("button", { name: "Open on this PC" }));
    await flush();
    expect(call).toHaveBeenLastCalledWith("open", 8080);
    expect(at(8080).getByText("127.0.0.1:49213")).toBeTruthy();
    expect(at(8080).getByRole("link", { name: "Open" }).getAttribute("href")).toBe("http://127.0.0.1:49213");
    expect(at(8080).getByRole("button", { name: "Close" })).toBeTruthy();
  });

  it("a create-time port has no Close", async () => {
    await show(calls(() => reply(port({ how: "create" }))));
    expect(at(8080).getByText("Set when it was made")).toBeTruthy();
    expect(at(8080).getByRole("button", { name: "Copy" })).toBeTruthy();
    expect(at(8080).queryByRole("button", { name: "Close" })).toBeNull();
  });

  it("a port nothing listens on is not offered", async () => {
    await show(calls(() => reply(port({ pc_port: null, how: null, listening: false }))));
    expect(at(8080).queryByRole("button")).toBeNull();
  });

  it("says when the old port of this PC was taken", async () => {
    await show(calls(() => reply(port({ note: "Port 49213 of this PC is taken, so 8080 opens on 49300 for now." }))));
    expect(at(8080).getByText("Port 49213 of this PC is taken, so 8080 opens on 49300 for now.")).toBeTruthy();
  });

  it("shows the service's name beside the number", async () => {
    await show(calls(() => reply(port({ name: "http://web.shop.localhost" }))));
    expect(at(8080).getByText("http://web.shop.localhost")).toBeTruthy();
  });

  it("opens to the home network only on a click, with the address, its end and a code", async () => {
    const closes = new Date(2026, 11, 24, 15, 40).getTime();
    const call = calls((action) => reply(port({ asked: true, lan: action === "lan_open" ? { url: "http://192.168.1.20:8080", closes_at_ms: closes } : null })));
    await show(call);
    expect(call.mock.calls.map(([action]) => action)).toEqual(["list"]);
    expect(at(8080).getByText("An agent asks to open this port to your home network.")).toBeTruthy();
    fireEvent.click(at(8080).getByRole("button", { name: "Open to home network for 1 hour" }));
    await flush();
    const time = new Date(closes).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
    expect(screen.getByTestId("port-8080").textContent).toContain(`web on http://192.168.1.20:8080, closes at ${time}`);
    expect(at(8080).getByText("Home network")).toBeTruthy();
    expect(at(8080).getByRole("img", { name: "QR code for http://192.168.1.20:8080" })).toBeTruthy();
    fireEvent.click(at(8080).getByRole("button", { name: "Close to home network" }));
    await flush();
    expect(call).toHaveBeenLastCalledWith("lan_close", 8080);
    expect(at(8080).queryByRole("img")).toBeNull();
  });

  it("a refusal stays readable and keeps the list", async () => {
    await show(calls((action) => (action === "list" ? reply(port()) : { ok: false, error: "Windows calls this network public.", fix: "Set it to private." })));
    fireEvent.click(at(8080).getByRole("button", { name: "Open to home network for 1 hour" }));
    await flush();
    expect(screen.getByRole("alert").textContent).toBe("Windows calls this network public. Set it to private.");
    expect(at(8080).getByText("127.0.0.1:49213")).toBeTruthy();
  });

  it("looks again while a port is open to the home network", async () => {
    vi.useFakeTimers();
    let open = true;
    const call = calls(() => reply(port({ lan: open ? { url: "http://192.168.1.20:8080", closes_at_ms: 1 } : null })));
    await show(call);
    open = false;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15_000);
    });
    expect(at(8080).queryByText("Home network")).toBeNull();
    const seen = call.mock.calls.length;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });
    expect(call.mock.calls.length).toBe(seen);
  });
});

describe("the phone's code", () => {
  it("has the three corner marks and refuses a text that doesn't fit", () => {
    const rows = qrRows("http://255.255.255.255:65535")!;
    expect(rows.length).toBe(25);
    for (const [x, y] of [[0, 0], [18, 0], [0, 18]]) {
      expect(rows.slice(y, y + 7).map((row) => row.slice(x, x + 7).map(Number).join(""))).toEqual(["1111111", "1000001", "1011101", "1011101", "1011101", "1000001", "1111111"]);
    }
    expect(qrRows("x".repeat(33))).toBeNull();
  });
});
