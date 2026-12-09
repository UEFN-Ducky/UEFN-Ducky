import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { ChoiceDropdown } from "../components/ChoiceDropdown";
import { popOrigin, useDropdownDismiss, useMenuPop } from "../components/DropdownPanel";
import type { HeaderTerminalAction, HeaderTerminalItem } from "../contexts/AppHeaderActionsContext";
import { tailText, useTerminalOutput } from "../components/TerminalTail";
import { Icons } from "../icons/Icons";
import type { TerminalShell } from "./types";
import { refreshTerminalBusy } from "./useTerminalBusyStatuses";

const BUSY_REFRESH_MS = 2000;

const HOVER_MS = 250;
const CARD_WIDTH = 360;

/** Hovering a terminal row: its full name, who opened it and the last lines it printed. */
function TerminalHoverCard({ term, anchor }: { term: HeaderTerminalItem; anchor: DOMRect }) {
  const output = tailText(useTerminalOutput(term.sessionId, 2000));
  const status = runnerLabel(term.runner, term.running);
  const preRef = useRef<HTMLPreElement>(null);
  useEffect(() => {
    if (preRef.current) preRef.current.scrollTop = preRef.current.scrollHeight;
  }, [output]);
  // Beside the menu, else over it when there is no room on the right.
  const right = anchor.right + 8 + CARD_WIDTH <= window.innerWidth - 8;
  const left = right ? anchor.right + 8 : Math.max(8, anchor.left - CARD_WIDTH - 8);
  const top = Math.max(8, Math.min(anchor.top, window.innerHeight - 220));
  return createPortal(
    <div className="terminal-hover-card" role="tooltip" style={{ left, top, width: CARD_WIDTH }}>
      <div className="terminal-hover-card-name">{term.name}</div>
      <div className="terminal-hover-card-meta">
        {term.owner ? <span>Opened by {term.owner}</span> : <span>Your terminal</span>}
        <span>{term.shell}</span>
        {status ? <span className="is-running">{status}</span> : null}
      </div>
      <pre ref={preRef} className="terminal-hover-card-output">{output || "No output yet"}</pre>
    </div>,
    document.body,
  );
}

const MENU_WIDTH = 280;
const MENU_GAP = 6;

const SHELL_OPTIONS: { id: TerminalShell; label: string }[] = [
  { id: "bash", label: "bash" },
  { id: "powershell", label: "PowerShell" },
];

function runnerLabel(runner: "mcp" | "user" | null, running: boolean): string | null {
  if (!running) return null;
  if (runner === "mcp") return "MCP";
  if (runner === "user") return "you";
  return "running";
}

function computeMenuPosition(trigger: HTMLElement): { top: number; left: number } {
  const rect = trigger.getBoundingClientRect();
  let left = rect.right - MENU_WIDTH;
  if (left < 8) left = 8;
  if (left + MENU_WIDTH > window.innerWidth - 8) {
    left = Math.max(8, window.innerWidth - MENU_WIDTH - 8);
  }
  return { top: rect.bottom + MENU_GAP, left };
}

type TerminalHeaderDropdownProps = HeaderTerminalAction;

/** The terminal rows of a terminals menu: a row opens its terminal, the bin kills it. */
export function TerminalMenuRows({
  terminals,
  empty,
  onGoto,
  onDelete,
}: {
  terminals: HeaderTerminalItem[];
  empty: string;
  onGoto: (tabId: string) => void;
  onDelete: (tabId: string) => void;
}) {
  const [hover, setHover] = useState<{ id: string; rect: DOMRect } | null>(null);
  const timer = useRef(0);
  useEffect(() => () => window.clearTimeout(timer.current), []);
  // While the menu shows, re-ask who runs: a background run can end without a push.
  const sessionKey = terminals.map((t) => t.sessionId).join("\0");
  useEffect(() => {
    const ids = sessionKey ? sessionKey.split("\0") : [];
    if (ids.length === 0) return;
    refreshTerminalBusy(ids);
    const every = window.setInterval(() => refreshTerminalBusy(ids), BUSY_REFRESH_MS);
    return () => window.clearInterval(every);
  }, [sessionKey]);
  const hovered = hover ? terminals.find((t) => t.id === hover.id) : undefined;
  return (
    <div className="terminal-header-list">
      {hovered && hover ? <TerminalHoverCard term={hovered} anchor={hover.rect} /> : null}
      {terminals.length === 0 ? (
        <p className="terminal-header-empty">{empty}</p>
      ) : (
        terminals.map((term) => {
          const status = runnerLabel(term.runner, term.running);
          return (
            <div
              key={term.id}
              className={`terminal-header-item${term.active ? " is-active" : ""}${term.parked ? " is-parked" : ""}`}
              onMouseEnter={(e) => {
                const rect = e.currentTarget.getBoundingClientRect();
                window.clearTimeout(timer.current);
                timer.current = window.setTimeout(() => setHover({ id: term.id, rect }), HOVER_MS);
              }}
              onMouseLeave={() => {
                window.clearTimeout(timer.current);
                setHover(null);
              }}
            >
              <button type="button" className="terminal-header-item-main" onClick={() => onGoto(term.id)}>
                {term.running ? (
                  <span className="terminal-header-item-spinner" role="status" aria-label={`${term.name} is running`} />
                ) : null}
                <span className="terminal-header-item-name">{term.name}</span>
                {term.owner ? (
                  <span className="terminal-header-item-owner" title={`Opened by ${term.owner}`}>
                    {term.owner}
                  </span>
                ) : null}
                <span className="terminal-header-item-meta">
                  <span className="terminal-header-item-shell">{term.shell}</span>
                  {term.parked ? <span className="terminal-header-item-status">hidden</span> : null}
                  {status ? (
                    <span
                      className={`terminal-header-item-status${term.runner === "mcp" ? " is-mcp" : ""}${term.running ? " is-running" : ""}`}
                    >
                      {status}
                    </span>
                  ) : null}
                </span>
              </button>
              <button
                type="button"
                className="terminal-header-item-close icon-btn no-drag"
                title="Delete terminal (kills process)"
                aria-label={`Delete ${term.name}`}
                onClick={(e) => {
                  // The menu stays open: its row goes, and the next one can be deleted too.
                  e.stopPropagation();
                  onDelete(term.id);
                }}
              >
                <Icons.Trash />
              </button>
            </div>
          );
        })
      )}
    </div>
  );
}

export function TerminalHeaderDropdown({
  terminals,
  defaultShell,
  onShellChange,
  onGotoTerminal,
  onCloseTerminal,
  onNewTerminal,
}: TerminalHeaderDropdownProps) {
  const [open, setOpen] = useState(false);
  const [menuPos, setMenuPos] = useState<{ top: number; left: number } | null>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const count = terminals.length;
  const title = count > 0 ? `${count} terminal${count === 1 ? "" : "s"}` : "Terminals";

  const pop = useMenuPop(open);
  const close = useCallback(() => setOpen(false), []);
  useDropdownDismiss(open, close, menuRef, triggerRef);

  // Closing keeps the last spot so the menu zooms back into the icon.
  useLayoutEffect(() => {
    if (!open || !triggerRef.current) return;
    const update = () => {
      const trigger = triggerRef.current;
      if (!trigger) return;
      setMenuPos(computeMenuPosition(trigger));
    };
    update();
    window.addEventListener("resize", update);
    window.addEventListener("scroll", update, true);
    return () => {
      window.removeEventListener("resize", update);
      window.removeEventListener("scroll", update, true);
    };
  }, [open]);

  const handleNew = () => {
    onNewTerminal();
    setOpen(false);
  };

  const menu =
    pop.mounted && menuPos ? (
      <div
        ref={menuRef}
        className={`terminal-header-menu terminal-header-menu--portaled no-drag menu-pop${pop.closing ? " is-closing" : ""}`}
        style={{ top: menuPos.top, left: menuPos.left, transformOrigin: popOrigin(triggerRef.current, menuPos) }}
      >
        <div className="terminal-header-shell-row">
          <Icons.Terminal />
          <label className="terminal-header-shell-label">
            <span>Default shell</span>
            <ChoiceDropdown
              className="terminal-shell-select"
              size="compact"
              mode="radio"
              aria-label="Default shell"
              value={defaultShell}
              options={SHELL_OPTIONS.map((opt) => ({ value: opt.id, label: opt.label }))}
              onChange={(next) => onShellChange(next as TerminalShell)}
            />
          </label>
        </div>

        <TerminalMenuRows
          terminals={terminals}
          empty="No terminals"
          onGoto={(id) => {
            onGotoTerminal(id);
            setOpen(false);
          }}
          onDelete={onCloseTerminal}
        />

        <button type="button" className="terminal-header-new-btn" onClick={handleNew}>
          <Icons.Plus />
          <span>New terminal</span>
        </button>
      </div>
    ) : null;

  return (
    <div className="terminal-header-root">
      <button
        ref={triggerRef}
        type="button"
        className={`connection-status-btn terminal-header-trigger${open ? " is-active" : ""}${count > 0 ? " has-terminals" : ""}`}
        title={title}
        aria-label={title}
        onClick={() => setOpen(!open)}
      >
        <Icons.Terminal />
        {count > 0 ? <span className="terminal-header-badge">{count}</span> : null}
      </button>
      {menu ? createPortal(menu, document.body) : null}
    </div>
  );
}
