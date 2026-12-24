import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { popOrigin, useDropdownDismiss, useMenuPop } from "../components/DropdownPanel";
import { useAppHeaderActions } from "../contexts/AppHeaderActionsContext";
import { Icons } from "../icons/Icons";
import { useMergedRef, useUiTarget } from "../ui-targets/registry";
import { terminalsForChat } from "./chatTerminals";
import { TerminalMenuRows } from "./TerminalHeaderDropdown";

const MENU_WIDTH = 280;
const MENU_GAP = 6;
/** Room the menu wants above the button before it opens below instead. */
const ROOM_ABOVE = 220;

export type MenuPos = { left: number; top?: number; bottom?: number };

/** Above the button, or below it when there is no room; never past the window's edge. */
export function menuPosition(trigger: HTMLElement, width = MENU_WIDTH): MenuPos {
  const rect = trigger.getBoundingClientRect();
  const left = Math.max(8, Math.min(rect.left, window.innerWidth - width - 8));
  return rect.top >= ROOM_ABOVE
    ? { left, bottom: window.innerHeight - rect.top + MENU_GAP }
    : { left, top: rect.bottom + MENU_GAP };
}

const stopRowClick = (event: React.SyntheticEvent) => event.stopPropagation();

/** The composer's terminals button: the terminals this chat and the chats it runs opened.
 *  Hidden while integrated terminals are off (the header bridge then lists none).
 *  `row`: the same button on a Duckies row (a chat, or a group with every chat in it), shown
 *  only while it has terminals; a press opens its menu, never the row. */
export function ChatTerminalsButton({ managedIds, row = false }: { managedIds: Set<string>; row?: boolean }) {
  const terminal = useAppHeaderActions().terminal;
  const terminals = useMemo(() => terminalsForChat(terminal?.terminals ?? [], managedIds), [terminal, managedIds]);
  const [open, setOpen] = useState(false);
  const [pos, setPos] = useState<MenuPos | null>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const uiTargetRef = useUiTarget(row ? "" : "chat.composer.terminals", { kind: "button", label: "Terminals", route: "chat" });
  const buttonRef = useMergedRef(triggerRef, uiTargetRef);
  const pop = useMenuPop(open);
  const close = useCallback(() => setOpen(false), []);
  useDropdownDismiss(open, close, menuRef, triggerRef);

  useLayoutEffect(() => {
    if (!open) return;
    const update = () => triggerRef.current && setPos(menuPosition(triggerRef.current));
    update();
    window.addEventListener("resize", update);
    window.addEventListener("scroll", update, true);
    return () => {
      window.removeEventListener("resize", update);
      window.removeEventListener("scroll", update, true);
    };
  }, [open]);

  if (!terminal) return null;
  const count = terminals.length;
  if (row && count === 0 && !open) return null;
  const running = terminals.some((t) => t.running);
  const busy = terminals.filter((t) => t.running).length;
  const title = row
    ? `Terminals (${count}${busy ? `, ${busy} running` : ""})`
    : count > 0 ? `This chat's terminals (${count})` : "This chat's terminals";

  const menu =
    pop.mounted && pos ? (
      <div
        ref={menuRef}
        className={`terminal-header-menu terminal-header-menu--portaled chat-terminals-menu no-drag menu-pop${pop.closing ? " is-closing" : ""}`}
        style={{ ...pos, transformOrigin: popOrigin(triggerRef.current, pos) }}
      >
        <div className="terminal-header-shell-row">
          <Icons.Terminal />
          <span className="chat-terminals-title">Chat terminals</span>
          <span className="chat-terminals-count">{count}</span>
          {count > 0 ? (
            <button
              type="button"
              className="chat-terminals-close-all"
              title="Delete every terminal listed here (kills their processes)"
              onClick={() => terminals.forEach((t) => terminal.onCloseTerminal(t.id))}
            >
              Close all
            </button>
          ) : null}
        </div>
        <TerminalMenuRows
          terminals={terminals}
          empty="No terminals for this chat"
          onGoto={(id) => {
            terminal.onGotoTerminal(id);
            setOpen(false);
          }}
          onDelete={terminal.onCloseTerminal}
        />
      </div>
    ) : null;

  return (
    <>
      <button
        ref={buttonRef}
        type="button"
        className={`${row ? "sidebar-terminals-btn" : "snip-btn"} chat-terminals-btn${open ? " is-open" : ""}`}
        aria-expanded={open}
        aria-label={title}
        title={title}
        draggable={false}
        onPointerDown={row ? stopRowClick : undefined}
        onMouseDown={row ? stopRowClick : undefined}
        onDoubleClick={row ? stopRowClick : undefined}
        onClick={(event) => {
          if (row) event.stopPropagation();
          setOpen(!open);
        }}
      >
        <Icons.Terminal />
        {count > 0 ? (
          <span className={`chat-terminals-badge${running ? " is-running" : ""}`} data-testid="chat-terminals-badge">
            {count}
          </span>
        ) : null}
      </button>
      {menu ? createPortal(menu, document.body) : null}
    </>
  );
}
