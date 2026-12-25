import { useEffect, useRef, useState, type ComponentType, type KeyboardEvent } from "react";
import { Icons } from "../icons/Icons";
import { ScopedCss, useScopedClass } from "../utils/scopedCss";
import { textOf, type KindProps } from "./askHost";
import { AskIcons } from "./askIcons";
import { MAX_WIDTH, useReportSize } from "./useReportSize";

interface MenuRow {
  id: number | string;
  /** WebView2's name of the command ("copyLinkLocation"). */
  name: string;
  label: string;
  shortcut: string;
  enabled: boolean;
  checked?: boolean;
  items: MenuRow[];
  /** A line above this row. */
  apart: boolean;
}

/** By WebView2's command names, in small letters. */
const ICONS = new Map<string, ComponentType>(Object.entries({
  back: AskIcons.ArrowLeft,
  forward: AskIcons.ArrowRight,
  reload: Icons.Refresh,
  stop: Icons.Close,
  undo: Icons.Undo,
  redo: Icons.Redo,
  cut: AskIcons.Cut,
  copy: Icons.Copy,
  paste: AskIcons.Clipboard,
  pasteandmatchstyle: AskIcons.Clipboard,
  selectall: AskIcons.SelectAll,
  delete: Icons.Trash,
  emoji: AskIcons.Smile,
  openlinkinnewtab: AskIcons.NewTab,
  openlinkinnewwindow: AskIcons.NewTab,
  copylinklocation: AskIcons.Link,
  copylinktohighlight: AskIcons.Link,
  savelinkas: Icons.Download,
  openimageinnewtab: Icons.Image,
  saveimageas: Icons.Download,
  copyimage: Icons.Image,
  copyimagelocation: AskIcons.Link,
  savemediaas: Icons.Download,
  copyvideoframe: Icons.Image,
  copymedialocation: AskIcons.Link,
  copyaudiolocation: AskIcons.Link,
  copyvideolocation: AskIcons.Link,
  saveas: Icons.Save,
  savepageas: Icons.Save,
  print: AskIcons.Print,
  search: Icons.Search,
  searchwebforselection: Icons.Search,
  viewpagesource: AskIcons.Inspect,
  inspect: AskIcons.Inspect,
  inspectelement: AskIcons.Inspect,
}));

/** A row that is only a line, or an index in `separators`, draws a line above the next row:
 *  never two in a row, none at either end. */
function rowsOf(items: unknown, separators: unknown): MenuRow[] {
  const lines = new Set(Array.isArray(separators) ? separators : []);
  const out: MenuRow[] = [];
  let apart = false;
  (Array.isArray(items) ? items : []).forEach((raw: unknown, i) => {
    if (lines.has(i)) apart = true;
    if (!raw || typeof raw !== "object") return;
    const item = raw as Record<string, unknown>;
    if (item.separator === true) {
      apart = true;
      return;
    }
    const label = textOf(item.label);
    if (!label || (typeof item.id !== "number" && typeof item.id !== "string")) return;
    out.push({
      id: item.id,
      name: textOf(item.name),
      label,
      shortcut: textOf(item.shortcut),
      enabled: item.enabled !== false,
      checked: typeof item.checked === "boolean" ? item.checked : undefined,
      items: rowsOf(item.items, item.separators),
      apart: apart && out.length > 0,
    });
    apart = false;
  });
  return out;
}

/** How long the mouse rests on a row before its submenu opens or the open one goes. */
const HOVER_MS = 180;

/** The page's right-click menu. A submenu opens beside the list when the launcher says there is
 *  room for it (`room: [w, h]`), else it folds out below its row. */
export function AskMenu({ ask, closing, answer }: KindProps) {
  const menu = useRef<HTMLDivElement>(null);
  const scopeClass = useScopedClass("ask-menu");
  /** The open submenus as places in the list: "2", then "2.0" inside it. */
  const [open, setOpen] = useState("");
  /** Where the keyboard goes once a submenu has been drawn. */
  const goTo = useRef("");
  const hover = useRef(0);
  const rows = rowsOf(ask.items, ask.separators);
  const room = Array.isArray(ask.room) ? ask.room.map(Number) : [];
  const side = room[0] >= MAX_WIDTH;
  const beside = side && open ? rows[Number(open.split(".")[0])] : undefined;

  useReportSize(menu);
  useEffect(() => {
    menu.current?.focus();
    const cancel = () => answer({ button: "cancel" });
    window.addEventListener("blur", cancel);
    return () => {
      window.removeEventListener("blur", cancel);
      window.clearTimeout(hover.current);
    };
  }, [answer]);
  const focusPlace = (place: string) => {
    const el = menu.current?.querySelector<HTMLButtonElement>(`[data-place="${place}"]`);
    goTo.current = el ? "" : place;
    el?.focus();
  };
  useEffect(() => {
    if (goTo.current) focusPlace(goTo.current);
  }, [open]);

  const isOpen = (place: string) => open === place || open.startsWith(`${place}.`);
  const parentOf = (place: string) => place.split(".").slice(0, -1).join(".");

  const press = (row: MenuRow, place: string) => {
    window.clearTimeout(hover.current);
    if (!row.enabled) return;
    if (row.items.length) setOpen(isOpen(place) ? parentOf(place) : place);
    else answer({ button: "ok", pick: row.id });
  };

  const rest = (row: MenuRow, place: string, el: HTMLElement) => {
    el.focus({ preventScroll: true });
    window.clearTimeout(hover.current);
    if (!side || place.includes(".")) return;
    hover.current = window.setTimeout(() => setOpen(row.items.length && row.enabled ? place : ""), HOVER_MS);
  };

  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    const here = (document.activeElement as HTMLElement | null)?.closest<HTMLElement>("[data-place]") ?? null;
    const column = here?.closest(".ask-menu-col") ?? menu.current?.querySelector(".ask-menu-col");
    const all = Array.from(column?.querySelectorAll<HTMLButtonElement>("button:not(:disabled)") ?? []);
    const at = here ? all.indexOf(here as HTMLButtonElement) : -1;
    const place = here?.dataset.place ?? "";
    const step = (to: number) => all[(to + all.length) % all.length]?.focus();
    if (e.key === "Escape") answer({ button: "cancel" });
    else if (e.key === "ArrowDown") step(at + 1);
    else if (e.key === "ArrowUp") step(at < 0 ? -1 : at - 1);
    else if (e.key === "Home") step(0);
    else if (e.key === "End") step(-1);
    else if (e.key === "ArrowRight") {
      if (!here?.hasAttribute("aria-haspopup")) return;
      setOpen(place);
      focusPlace(`${place}.${firstOf(rowAt(rows, place)?.items ?? [])}`);
    } else if (e.key === "ArrowLeft") {
      const parent = parentOf(place);
      if (here && isOpen(place)) setOpen(parent);
      else if (parent) {
        setOpen(parentOf(parent));
        focusPlace(parent);
      }
    } else if (e.key.length === 1 && e.key !== " " && !e.ctrlKey && !e.altKey && !e.metaKey) {
      const letter = e.key.toLowerCase();
      const after = [...all.slice(at + 1), ...all.slice(0, at + 1)];
      after.find((el) => el.dataset.label?.toLowerCase().startsWith(letter))?.focus();
    } else if (e.key !== "Tab") {
      return; // Enter and Space press the row themselves.
    }
    e.preventDefault();
  };

  const draw = (list: MenuRow[], prefix: string) => {
    const checks = list.some((row) => row.checked !== undefined);
    return list.map((row, i) => {
      const place = prefix ? `${prefix}.${i}` : String(i);
      const Icon = ICONS.get(row.name.toLowerCase());
      const parent = row.items.length > 0;
      // Beside the list only the first level opens; what is deeper folds out in there.
      const folded = parent && isOpen(place) && !(side && !prefix);
      return (
        <div key={place} role="none">
          {row.apart ? <div className="context-menu-separator" role="separator" /> : null}
          <button
            type="button"
            role={row.checked === undefined ? "menuitem" : "menuitemcheckbox"}
            aria-checked={row.checked}
            aria-haspopup={parent ? "menu" : undefined}
            aria-expanded={parent ? isOpen(place) : undefined}
            className="context-menu-item"
            tabIndex={-1}
            data-place={place}
            data-label={row.label}
            disabled={!row.enabled}
            onMouseEnter={(e) => rest(row, place, e.currentTarget)}
            onClick={() => press(row, place)}
          >
            {checks ? <span className="context-menu-check" aria-hidden="true">{row.checked ? "✓" : ""}</span> : null}
            <span className="context-menu-icon" aria-hidden="true">{Icon ? <Icon /> : null}</span>
            <span className="context-menu-label">{row.label}</span>
            {row.shortcut ? <span className="ask-menu-key">{row.shortcut}</span> : null}
            {parent ? <span className={`ask-menu-arrow${folded ? " is-down" : ""}`} aria-hidden="true"><Icons.ChevronRight /></span> : null}
          </button>
          {folded ? <div className="ask-menu-fold" role="menu" aria-label={row.label}>{draw(row.items, place)}</div> : null}
        </div>
      );
    });
  };

  return (
    <>
      <ScopedCss selector={`.${scopeClass}`} rules={{ "--context-menu-max-height": `${room[1] > 0 ? Math.floor(room[1]) : 720}px` }} />
      <div
        ref={menu}
        className={`context-menu ask-menu menu-pop${closing ? " is-closing" : ""}${beside ? " is-split" : ""} ${scopeClass}`}
        role="menu"
        tabIndex={-1}
        onKeyDown={onKeyDown}
      >
        <div className="ask-menu-col" role="none">{draw(rows, "")}</div>
        {beside ? (
          <div className="ask-menu-col" role="menu" aria-label={beside.label} onMouseEnter={() => window.clearTimeout(hover.current)}>
            {draw(beside.items, open.split(".")[0])}
          </div>
        ) : null}
      </div>
    </>
  );
}

function rowAt(rows: MenuRow[], place: string): MenuRow | undefined {
  let row: MenuRow | undefined;
  for (const i of place.split(".")) {
    row = (row ? row.items : rows)[Number(i)];
    if (!row) return undefined;
  }
  return row;
}

/** The first row the keyboard can stand on. */
function firstOf(rows: MenuRow[]): number {
  return Math.max(0, rows.findIndex((row) => row.enabled));
}
