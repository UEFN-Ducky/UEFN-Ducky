// @vitest-environment jsdom
import { useEffect, useState } from "react";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import {
  AppHeaderActionsProvider,
  useRegisterAppHeaderActions,
  type HeaderTerminalAction,
  type HeaderTerminalItem,
} from "../contexts/AppHeaderActionsContext";
import { COMPOSER_BUTTONS } from "../components/ChatComposer";
import { ChatTerminalsButton } from "./ChatTerminalsButton";
import { chatIdsInFolder, managedChatIdsFor, terminalsForChat } from "./chatTerminals";

vi.mock("../hooks/usePanelApi", async (importOriginal) => ({
  ...(await importOriginal<object>()),
  getApi: () => ({ terminal_read_output: async (id: string) => ({ output: `building ${id}\nTests 4 passed\n` }) }),
}));

afterEach(cleanup);

function press(element: Element) {
  fireEvent.pointerDown(element);
  fireEvent.mouseDown(element);
  fireEvent.pointerUp(element);
  fireEvent.mouseUp(element);
  fireEvent.click(element);
}

const term = (id: string, convId: string, over: Partial<HeaderTerminalItem> = {}): HeaderTerminalItem => ({
  id: `terminal:${id}`, sessionId: id, name: id, convId, shell: "bash", active: false, running: false, runner: null, ...over,
});

it("manages the chat, its spawned chats (nested) and its linked members, nothing else", () => {
  const chats = [
    { id: "lead" }, { id: "child", parentConvId: "lead" }, { id: "grandchild", parentConvId: "child" },
    { id: "member" }, { id: "member-kid", parentConvId: "member" }, { id: "stranger" }, { id: "stranger-kid", parentConvId: "stranger" },
  ];
  expect([...managedChatIdsFor("lead", chats, ["member", ""])].sort()).toEqual(["child", "grandchild", "lead", "member", "member-kid"]);
  expect([...managedChatIdsFor("child", chats)].sort()).toEqual(["child", "grandchild"]);
});

it("lists only managed chats' terminals, never the person's own", () => {
  const all = [term("a", "lead"), term("b", "child"), term("c", ""), term("d", "stranger"), term("e", "")];
  expect(terminalsForChat(all, new Set(["lead", "child"])).map((t) => t.sessionId)).toEqual(["a", "b"]);
  expect(terminalsForChat(all, new Set(["", "lead"])).map((t) => t.sessionId)).toEqual(["a"]);
});

it("is a composer button the right-click menu can hide", () => {
  expect(COMPOSER_BUTTONS.map((b) => b.id)).toContain("terminals");
});

function Seed({ action }: { action: HeaderTerminalAction | null }) {
  const { setHeaderActions } = useRegisterAppHeaderActions();
  useEffect(() => setHeaderActions({ terminal: action }), [action, setHeaderActions]);
  return null;
}

function Host({ initial, onGoto }: { initial: HeaderTerminalItem[]; onGoto: (id: string) => void }) {
  const [terminals, setTerminals] = useState(initial);
  const [action] = useState(() => ({ defaultShell: "bash" as const, onShellChange: vi.fn(), onNewTerminal: vi.fn(), onGotoTerminal: onGoto }));
  const full: HeaderTerminalAction = {
    ...action,
    terminals,
    onCloseTerminal: (id) => setTerminals((list) => list.filter((t) => t.id !== id)),
  };
  return (
    <AppHeaderActionsProvider>
      <Seed action={full} />
      <ChatTerminalsButton managedIds={new Set(["lead", "child"])} />
    </AppHeaderActionsProvider>
  );
}

it("counts this chat's terminals, opens one from the menu and deletes others with the menu open", () => {
  const onGoto = vi.fn();
  render(<Host onGoto={onGoto} initial={[
    term("one", "lead"), term("two", "child", { owner: "Child Chat", running: true, runner: "mcp" }), term("three", "lead"), term("mine", ""),
  ]} />);
  const button = screen.getByRole("button", { name: "This chat's terminals (3)" });
  expect(screen.getByTestId("chat-terminals-badge").textContent).toBe("3");
  expect(screen.getByTestId("chat-terminals-badge").className).toContain("is-running");
  press(button);
  expect(screen.queryByText("mine")).toBeNull();
  expect(screen.getByTitle("Opened by Child Chat")).toBeTruthy();
  expect(screen.getByText("MCP")).toBeTruthy();
  // Only the terminal running a command spins.
  expect(screen.getByRole("status", { name: "two is running" })).toBeTruthy();
  expect(screen.queryByRole("status", { name: "one is running" })).toBeNull();

  press(screen.getByRole("button", { name: "Delete three" }));
  expect(screen.queryByText("three")).toBeNull();
  expect(screen.getByRole("button", { name: "Delete one" })).toBeTruthy();

  press(screen.getByText("one"));
  expect(onGoto).toHaveBeenCalledExactlyOnceWith("terminal:one");
});

it("Close all deletes only the listed terminals and shows the empty state", () => {
  render(<Host onGoto={vi.fn()} initial={[term("one", "lead"), term("two", "child"), term("mine", "")]} />);
  press(screen.getByRole("button", { name: "This chat's terminals (2)" }));
  press(screen.getByRole("button", { name: "Close all" }));
  expect(screen.getByText("No terminals for this chat")).toBeTruthy();
  expect(screen.queryByTestId("chat-terminals-badge")).toBeNull();
  expect(screen.queryByRole("button", { name: "Close all" })).toBeNull();
});

it("hovering a row shows its full name, who opened it and its last output", async () => {
  const long = "deploy readiness: rebase and test the thirty plugins";
  render(<Host onGoto={vi.fn()} initial={[term("one", "lead", { name: long, owner: "Lead chat", running: true, runner: "mcp" })]} />);
  press(screen.getByRole("button", { name: "This chat's terminals (1)" }));
  const row = screen.getByRole("button", { name: `Delete ${long}` }).parentElement!;
  fireEvent.mouseEnter(row);
  const card = await screen.findByRole("tooltip");
  expect(card.textContent).toContain(long);
  expect(card.textContent).toContain("Opened by Lead chat");
  expect(await screen.findByText(/Tests 4 passed/)).toBeTruthy();
  fireEvent.mouseLeave(row);
  expect(screen.queryByRole("tooltip")).toBeNull();
});

it("a group row lists its hub, every chat in it and its sub-groups, and their spawned chats", () => {
  const folder = {
    groupHubId: "hub", chats: [{ id: "a" }], children: [{ groupHubId: "", chats: [{ id: "b" }], children: [] }],
  };
  const kids = new Map([["a", [{ id: "a-kid" }]], ["a-kid", [{ id: "a-grandkid" }]], ["stranger", [{ id: "x" }]]]);
  expect([...chatIdsInFolder(folder, kids)].sort()).toEqual(["a", "a-grandkid", "a-kid", "b", "hub"]);
});

function RowHost({ initial, ids }: { initial: HeaderTerminalItem[]; ids: string[] }) {
  const [terminals, setTerminals] = useState(initial);
  const action: HeaderTerminalAction = {
    defaultShell: "bash", onShellChange: vi.fn(), onNewTerminal: vi.fn(), onGotoTerminal: vi.fn(), terminals,
    onCloseTerminal: (id) => setTerminals((list) => list.filter((t) => t.id !== id)),
  };
  return (
    <AppHeaderActionsProvider>
      <Seed action={action} />
      <ChatTerminalsButton managedIds={new Set(ids)} row />
    </AppHeaderActionsProvider>
  );
}

it("on a Duckies row: shows only with terminals, counts the running ones, opens the same menu, never the row", () => {
  const { unmount } = render(<RowHost ids={["lone"]} initial={[term("mine", ""), term("other", "stranger")]} />);
  expect(screen.queryByRole("button")).toBeNull();
  unmount();

  const rowClick = vi.fn();
  render(
    <div onClick={rowClick} onMouseDown={rowClick} onPointerDown={rowClick}>
      <RowHost ids={["hub", "a"]} initial={[term("one", "hub", { running: true }), term("two", "a"), term("mine", "")]} />
    </div>,
  );
  const button = screen.getByRole("button", { name: "Terminals (2, 1 running)" });
  expect(button.className).toContain("sidebar-terminals-btn");
  expect(screen.getByTestId("chat-terminals-badge").className).toContain("is-running");
  press(button);
  expect(rowClick).not.toHaveBeenCalled();
  expect(screen.getByText("Chat terminals")).toBeTruthy();
  expect(screen.getByRole("status", { name: "one is running" })).toBeTruthy();
  expect(screen.queryByText("mine")).toBeNull();
  press(screen.getByRole("button", { name: "Close all" }));
  expect(screen.getByText("No terminals for this chat")).toBeTruthy();
});

it("hides while integrated terminals are off", () => {
  render(
    <AppHeaderActionsProvider>
      <Seed action={null} />
      <ChatTerminalsButton managedIds={new Set(["lead"])} />
    </AppHeaderActionsProvider>,
  );
  expect(screen.queryByRole("button")).toBeNull();
});
