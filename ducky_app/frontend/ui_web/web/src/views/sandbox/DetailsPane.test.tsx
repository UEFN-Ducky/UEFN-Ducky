/** @vitest-environment jsdom */
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useEffect, useState, type ComponentProps } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { fixtureRow } from "../../types/sandboxFixtures";
import Pane, {
  folderLabel,
  networkLine,
  portsLine,
  type SandboxRowDetails,
  type SandboxRules,
} from "./DetailsPane";
import { defineCard, hideWhenUnsupported, type DetailCard } from "./detailCards";

afterEach(cleanup);

/** The pane with only the cards a test names: the real ones call a panel, and none stands here. */
const DetailsPane = (p: ComponentProps<typeof Pane>) => <Pane cards={[]} {...p} />;

const rules = (over: Partial<SandboxRules> = {}): SandboxRules => ({
  walls: "native",
  walls_backend: "AppContainer",
  write: ["<sandbox>/work", "<sandbox>/downloads", "<sandbox>/home", "<sandbox>/appdata", "<sandbox>/temp"],
  read: ["<tools>/node", "<tools>/python", "<tools>/git"],
  network: { internet: true, home_network: false, this_pc: false },
  blocked: [],
  ...over,
});

describe("DetailsPane", () => {
  it("shows the command and env names, never values", () => {
    const details = {
      command: ["npm", "run", "dev"],
      folder: "<sandbox>/work/app",
      env_names: ["API_TOKEN", "PORT"],
      env: { API_TOKEN: "super-secret-value", PORT: "5173" },
      pid: 4242,
      image: "node:22-alpine",
      ports: [{ port: 5173, host_port: 61544 }],
      started: 1_797_000_000,
    } as SandboxRowDetails & { env: Record<string, string> };
    const { container } = render(<DetailsPane row={fixtureRow()} details={details} rules={null} />);
    expect(screen.getByText("npm run dev")).toBeTruthy();
    expect(screen.getByText("API_TOKEN, PORT")).toBeTruthy();
    expect(screen.getByText("5173, open on 61544")).toBeTruthy();
    expect(screen.getByText("pid 4242")).toBeTruthy();
    expect(screen.getByText(/312 MB · 4% CPU/)).toBeTruthy();
    expect(container.textContent).not.toContain("super-secret-value");
  });

  it("shows the walls lines", () => {
    render(<DetailsPane row={fixtureRow({ kind: "sandbox" })} rules={rules()} />);
    expect(screen.getByTestId("walls-badge").textContent).toBe("Walled (AppContainer)");
    expect(screen.getByTestId("walls-write").textContent).toBe("Can change: work, downloads, home, appdata, temp");
    expect(screen.getByTestId("walls-network").textContent).toBe(
      "Internet: yes · Home network: no · This PC's other programs: no",
    );
    const toggle = screen.getByRole("button", { name: "Can read: 3 toolchain folders" });
    expect(screen.queryByText("<tools>/node")).toBeNull();
    fireEvent.click(toggle);
    expect(screen.getByText("<tools>/node")).toBeTruthy();
  });

  it("shows each network limit under the network line", () => {
    const limits = [
      "Local ports open: programs in this sandbox can reach every local port on this PC. Allowed by you.",
      "This Mac cannot block the home network.",
    ];
    render(<DetailsPane row={fixtureRow()} rules={rules({ network: { internet: true, home_network: false, this_pc: true, limits } })} />);
    const lines = screen.getAllByTestId("walls-limit");
    expect(lines.map((l) => l.textContent)).toEqual(limits);
    expect(screen.getByTestId("walls-network").compareDocumentPosition(lines[0]) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it("shows no limit lines when there are none", () => {
    const { rerender } = render(<DetailsPane row={fixtureRow()} rules={rules()} />);
    expect(screen.queryByTestId("walls-limit")).toBeNull();
    rerender(<DetailsPane row={fixtureRow()} rules={rules({ network: { internet: true, home_network: false, this_pc: false, limits: [] } })} />);
    expect(screen.queryByTestId("walls-limit")).toBeNull();
  });

  it("a limit with markup is drawn as text", () => {
    const evil = '<img src=x onerror="alert(1)"><b>bold</b>';
    render(<DetailsPane row={fixtureRow()} rules={rules({ network: { internet: true, home_network: false, this_pc: false, limits: [evil] } })} />);
    const line = screen.getByTestId("walls-limit");
    expect(line.textContent).toBe(evil);
    expect(line.querySelector("img, b")).toBeNull();
  });

  it("lists what was blocked", () => {
    render(
      <DetailsPane
        row={fixtureRow({ kind: "sandbox" })}
        rules={rules({
          blocked: [
            { op: "write", target: "<home>/Documents/notes.txt", program: "node.exe" },
            { op: "connect", target: "192.168.1.5:22" },
          ],
        })}
      />,
    );
    const list = screen.getByRole("list", { name: "Last blocked" });
    expect(list.textContent).toContain("<home>/Documents/notes.txt");
    expect(list.textContent).toContain("by node.exe");
    expect(list.textContent).toContain("192.168.1.5:22");
  });

  it("says nothing was blocked when the report is empty", () => {
    render(<DetailsPane row={fixtureRow()} rules={rules()} />);
    expect(screen.getByText(/Nothing blocked yet/)).toBeTruthy();
  });

  it("reads the rules fresh for each selected row", async () => {
    const fetchRules = vi.fn(async () => rules({ walls: "linux_vm", walls_backend: "" }));
    const { rerender } = render(<DetailsPane row={fixtureRow()} fetchRules={fetchRules} />);
    await waitFor(() => expect(screen.getByTestId("walls-badge").textContent).toBe("Walled in Ducky's Linux VM"));
    expect(fetchRules).toHaveBeenCalledWith("chat-1", expect.any(AbortSignal));
    rerender(<DetailsPane row={fixtureRow({ id: "row-db", name: "db" })} fetchRules={fetchRules} />);
    await waitFor(() => expect(fetchRules).toHaveBeenCalledTimes(2));
  });

  it("has the person's Allow local servers switch where Windows' walls keep ports closed, and only there", async () => {
    let open = false;
    const fetchRules = vi.fn(async () => rules({ walls_backend: "processcontainer", network: { internet: true, home_network: false, this_pc: open } }));
    render(<DetailsPane row={fixtureRow()} fetchRules={fetchRules} />);
    const toggle = (await screen.findByRole("switch", { name: "Allow local servers" })) as HTMLInputElement;
    expect(toggle.checked).toBe(false);
    open = true;
    cleanup();
    render(<DetailsPane row={fixtureRow()} fetchRules={fetchRules} />);
    expect(((await screen.findByRole("switch", { name: "Allow local servers" })) as HTMLInputElement).checked).toBe(true);
    cleanup();
    render(<DetailsPane row={fixtureRow()} rules={rules({ walls_backend: "seatbelt" })} />);
    expect(screen.queryByRole("switch")).toBeNull();
  });

  it("shows a read error instead of walls", async () => {
    const fetchRules = vi.fn(async () => {
      throw new Error("backend down");
    });
    render(<DetailsPane row={fixtureRow()} fetchRules={fetchRules} />);
    await waitFor(() => expect(screen.getByRole("alert").textContent).toContain("backend down"));
  });

  it("shows the sandbox's folder, worktrees, networks and pictures", () => {
    render(
      <DetailsPane
        row={fixtureRow({ kind: "sandbox" })}
        sandbox={{
          folder: "<sandbox>",
          size_mb: 12.4,
          worktrees: ["details-pane"],
          networks: ["shared-db"],
          pictures: [{ path: "a.png", media_url: "/media/a.png" }],
        }}
        rules={null}
      />,
    );
    expect(screen.getByText("12 MB")).toBeTruthy();
    expect(screen.getByText("details-pane")).toBeTruthy();
    expect(screen.getByText("shared-db")).toBeTruthy();
    expect(screen.getByAltText("Sandbox evidence").getAttribute("src")).toBe("/media/a.png");
  });

  it("marks a missing meter unavailable and names no walls in red", () => {
    render(<DetailsPane row={fixtureRow({ meter: null })} rules={rules({ walls: "none", walls_backend: "" })} />);
    expect(screen.getByText("unavailable")).toBeTruthy();
    expect(screen.getByTestId("walls-badge").textContent).toBe("No walls");
  });

  it("a row with no meter at all (a stack's, as the backend lists it) shows no Memory and CPU line", () => {
    render(<DetailsPane row={fixtureRow({ meter: undefined })} rules={null} />);
    expect(screen.queryByText("Memory and CPU")).toBeNull();
    expect(screen.queryByText("unavailable")).toBeNull();
  });

  it("has no Inspect tab for an app row", () => {
    const inspect = {
      summary: vi.fn(),
      processes: vi.fn(),
      listDir: vi.fn(),
      readFile: vi.fn(),
      copyPreview: vi.fn(),
      copyOut: vi.fn(),
    };
    render(<DetailsPane row={fixtureRow({ kind: "app" })} rules={null} inspect={inspect} />);
    expect(screen.queryByRole("tab", { name: "Files" })).toBeNull();
    expect(inspect.summary).not.toHaveBeenCalled();
  });

  it("asks for a selection when no row is picked", () => {
    render(<DetailsPane row={null} />);
    expect(screen.getByText(/Select a row/)).toBeTruthy();
  });
});

describe("detail cards", () => {
  type Ask = { ask(): Promise<unknown> };
  const card = (id: string, kinds: DetailCard["kinds"], ask: () => Promise<unknown> = async () => ({ ok: true })) =>
    defineCard<Ask>({
      id, title: id, kinds, api: () => ({ ask }),
      load: async () => ({
        default: function TestCard({ api }: { api: Ask }) {
          const [text, setText] = useState("");
          useEffect(() => void api.ask().then(() => setText(`${id} is here`)), [api]);
          return <p>{text}</p>;
        },
      }),
    });

  it("a_card_shows_only_for_its_row_kinds", async () => {
    const load = vi.fn();
    const cards = [card("Ports", ["container"]), card("Revisions", ["container", "stack"]), { ...card("Apps", ["app"]), load }];
    const { rerender } = render(<DetailsPane row={fixtureRow({ id: "c", kind: "container" })} rules={null} cards={cards} />);
    expect(await screen.findByText("Ports is here")).toBeTruthy();
    expect(await screen.findByText("Revisions is here")).toBeTruthy();
    // A card for another kind isn't even loaded.
    expect(load).not.toHaveBeenCalled();
    rerender(<DetailsPane row={fixtureRow({ id: "s", kind: "stack" })} rules={null} cards={cards} />);
    expect(await screen.findByText("Revisions is here")).toBeTruthy();
    expect(screen.queryByText("Ports is here")).toBeNull();
  });

  it("a_broken_card_leaves_the_others", async () => {
    const quiet = vi.spyOn(console, "error").mockImplementation(() => undefined);
    const broken: DetailCard = {
      id: "Broken", title: "Broken", kinds: ["container"],
      load: async () => ({ default: () => { throw new Error("no such field"); } }),
    };
    const unread: DetailCard = { id: "Unread", title: "Unread", kinds: ["container"], load: () => Promise.reject(new Error("no such file")) };
    render(<DetailsPane row={fixtureRow({ kind: "container" })} rules={null} cards={[broken, unread, card("Ports", ["container"])]} />);
    expect(await screen.findByText("Ports is here")).toBeTruthy();
    await waitFor(() => expect(screen.getAllByRole("alert").map((a) => a.querySelector("span")?.textContent)).toEqual([
      "Broken stopped: no such field", "Unread stopped: no such file",
    ]));
    quiet.mockRestore();
  });

  it("a card whose first answer is unsupported is not shown; a later one doesn't hide it", async () => {
    const later = vi.fn<() => Promise<unknown>>().mockResolvedValueOnce({ ok: true }).mockResolvedValue({ ok: false, code: "unsupported" });
    render(<DetailsPane row={fixtureRow({ kind: "container" })} rules={null}
      cards={[card("Gone", ["container"], async () => ({ ok: false, code: "unsupported", error: "not yet" })), card("Ports", ["container"])]} />);
    expect(await screen.findByText("Ports is here")).toBeTruthy();
    await waitFor(() => expect(screen.queryByText("Gone is here")).toBeNull());
    const hide = vi.fn();
    const api = hideWhenUnsupported({ ask: later }, hide);
    await api.ask();
    await api.ask();
    expect(hide).not.toHaveBeenCalled();
  });

  it("a poll's new row object keeps the card's calls; another row makes new ones", async () => {
    const ask = vi.fn(async () => ({ ok: true }));
    const cards = [card("Ports", ["container"], ask)];
    const { rerender } = render(<DetailsPane row={fixtureRow({ id: "a", kind: "container" })} rules={null} cards={cards} />);
    await screen.findByText("Ports is here");
    rerender(<DetailsPane row={fixtureRow({ id: "a", kind: "container", updated: 99 })} rules={null} cards={cards} />);
    expect(ask).toHaveBeenCalledTimes(1);
    rerender(<DetailsPane row={fixtureRow({ id: "b", kind: "container" })} rules={null} cards={cards} />);
    await waitFor(() => expect(ask).toHaveBeenCalledTimes(2));
  });
});

describe("DetailsPane helpers", () => {
  it("formats folders, network and ports", () => {
    expect(folderLabel("C:\\x\\sandbox\\work\\")).toBe("work");
    expect(networkLine({ internet: false, home_network: true, this_pc: false })).toBe(
      "Internet: no · Home network: yes · This PC's other programs: no",
    );
    expect(portsLine([{ port: 5173, host_port: 61544 }, { port: 9229 }])).toBe("5173, open on 61544 · 9229");
  });
});
