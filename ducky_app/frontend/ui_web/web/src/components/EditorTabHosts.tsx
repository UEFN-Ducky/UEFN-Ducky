import {
  createContext,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type ReactNode,
} from "react";
import { createPortal } from "react-dom";
import type { EditorGroup, EditorTab } from "../types/panel";
import { hasOwnBrowserPane, pushOwnBrowserPanes } from "../plugin-ui/bridge";
import { backgroundMountVersion, subscribeBackgroundMounts, wantsBackgroundMount } from "../plugin-ui/openPluginUiTab";
import { isEditorTabDrag } from "../utils/editorTabDrag";
import { dragHasOsFiles, isChatAttachDropTarget } from "../utils/osFileDrag";
import { ScopedCss, useScopedClass } from "../utils/scopedCss";

/** Tabs kept mounted (hidden) once visited: a chat keeps its history and scroll, a
 * plugin panel or a sandbox app keeps running instead of restarting on every tab switch. The
 * other kinds are drawn only while they are their group's active tab. */
const keepsAlive = (tab: EditorTab) => tab.kind === "chat" || tab.kind === "plugin" || tab.kind === "sandbox-app";

type HeldFocus = {
  element: HTMLElement | null;
  selection: [Node, number, Node, number] | null;
};

type Host = {
  /** What the tab shows is drawn in here; a slot of the tab's group holds it. */
  el: HTMLDivElement;
  /** Where each box inside it was scrolled to: taken off the page, a box forgets. */
  scrolled: Map<Element, [top: number, left: number]>;
  /** Moved since it was last shown: its scroll has to be put back. */
  scrollOwed: boolean;
  /** Moved (not only made) since it was last shown. */
  moved: boolean;
  held: HeldFocus | null;
};

/** `moveBefore` (Chromium 133 and later) moves a node without loading its frames again. It
 * throws unless both ends are on the page. WebKit has none: the frame loads again there. */
function moveNode(el: HTMLElement, parent: HTMLElement): void {
  const to = parent as HTMLElement & { moveBefore?: (node: Node, before: Node | null) => void };
  if (typeof to.moveBefore === "function" && el.isConnected && parent.isConnected) {
    try {
      to.moveBefore(el, null);
      return;
    } catch {
      /* not movable in place: take it off and put it there */
    }
  }
  parent.appendChild(el);
}

function heldFocus(el: HTMLElement): HeldFocus | null {
  const active = document.activeElement;
  const element = active instanceof HTMLElement && el.contains(active) ? active : null;
  const sel = document.getSelection();
  const selection: HeldFocus["selection"] =
    sel?.anchorNode && sel.focusNode && el.contains(sel.anchorNode) && el.contains(sel.focusNode)
      ? [sel.anchorNode, sel.anchorOffset, sel.focusNode, sel.focusOffset]
      : null;
  return element || selection ? { element, selection } : null;
}

function giveFocusBack({ element, selection }: HeldFocus): void {
  if (element?.isConnected && document.activeElement !== element) element.focus({ preventScroll: true });
  if (!selection || !selection[0].isConnected || !selection[2].isConnected) return;
  const sel = document.getSelection();
  if (!sel || (sel.anchorNode === selection[0] && sel.anchorOffset === selection[1]
    && sel.focusNode === selection[2] && sel.focusOffset === selection[3])) return;
  try {
    sel.setBaseAndExtent(...selection);
  } catch {
    /* the text got shorter meanwhile */
  }
}

/** The one `div` each open tab is drawn in, and the moves between the groups' slots. */
class TabHosts {
  /** Where a host waits between two slots. Always on the page, so `moveBefore` works. */
  private parking: HTMLElement | null = null;
  private hosts = new Map<string, Host>();

  /** One function for good: a new one per render would empty `parking` just when tabs move. */
  readonly setParking = (el: HTMLElement | null): void => { this.parking = el; };

  get(key: string): Host {
    const known = this.hosts.get(key);
    if (known) return known;
    const host: Host = {
      el: document.createElement("div"), scrolled: new Map(), scrollOwed: false, moved: false, held: null,
    };
    // Read as it happens: asking for it at the move lays out a page that is half changed.
    host.el.addEventListener("scroll", (e) => {
      if (e.target instanceof Element) host.scrolled.set(e.target, [e.target.scrollTop, e.target.scrollLeft]);
    }, { capture: true, passive: true });
    this.hosts.set(key, host);
    return host;
  }

  /** Into a group's slot. */
  place(key: string, slot: HTMLElement): void {
    const host = this.get(key);
    if (host.el.parentNode === slot) return;
    if (host.el.isConnected) host.moved = host.scrollOwed = true;
    moveNode(host.el, slot);
  }

  /** Out of a slot that may leave the page. */
  park(key: string, slot: HTMLElement): void {
    const host = this.hosts.get(key);
    if (!host || host.el.parentNode !== slot || !this.parking) return;
    host.held = heldFocus(host.el);
    host.moved = host.scrollOwed = true;
    moveNode(host.el, this.parking);
  }

  /** The slot's look, and once it is on screen what the move cost it. */
  show(key: string, tabId: string, className: string, active: boolean): void {
    const host = this.get(key);
    host.el.className = className;
    host.el.hidden = !active;
    const { held, moved } = host;
    host.held = null;
    if (!active) return;
    host.moved = false;
    if (host.scrollOwed) {
      host.scrollOwed = false;
      for (const [box, [top, left]] of host.scrolled) {
        if (!host.el.contains(box)) {
          host.scrolled.delete(box);
          continue;
        }
        if (box.scrollTop !== top) box.scrollTop = top;
        if (box.scrollLeft !== left) box.scrollLeft = left;
      }
    }
    if (held) giveFocusBack(held);
    // A native page goes along in the same frame, not at the pane's next beat.
    if (moved && hasOwnBrowserPane(tabId)) {
      const frame = host.el.querySelector<HTMLIFrameElement>("iframe.plugin-ui-iframe");
      if (frame) pushOwnBrowserPanes(tabId, frame);
    }
  }

  /** Forget the hosts of tabs that are closed (or, of the other kinds, not active any more). */
  prune(keys: ReadonlySet<string>): void {
    for (const [key, host] of this.hosts) {
      if (keys.has(key)) continue;
      host.el.remove();
      this.hosts.delete(key);
    }
  }
}

type TabHostsContext = {
  hosts: TabHosts;
  /** Tab id → the host it is drawn in, for every tab that is drawn. */
  keys: ReadonlyMap<string, string>;
  /** The hosts are drawn outside the groups, so React hands a group no event of its tabs. */
  apart: boolean;
  onFocusGroup?: (groupId: string) => void;
  onPromoteTab?: (tabId: string) => void;
};

const EditorTabHostsContext = createContext<TabHostsContext | null>(null);

export const useEditorTabHosts = () => useContext(EditorTabHostsContext);

type Drawn = { tab: EditorTab; visible: boolean; key: string };
type LastDrawn = { keys: ReadonlyMap<string, string>; active: ReadonlyMap<string, EditorTab> };

/** Which tabs are drawn, and in which host. A chat or panel has its own as long as it is open.
 * Of the other kinds the active tab keeps its host wherever it goes; the next one of the same
 * kind in that group takes it over (a file after a file is the same editor, not a new one). */
function drawnTabs(
  groups: EditorGroup[], tabs: EditorTab[], visited: ReadonlySet<string>, last: LastDrawn, freshKey: () => string,
): Drawn[] {
  const byId = new Map(tabs.map((tab) => [tab.id, tab]));
  const drawn = new Map<string, Drawn>();
  const others: { tab: EditorTab; groupId: string }[] = [];
  for (const group of groups) {
    for (const id of new Set([...group.tabIds, group.activeTabId ?? ""])) {
      const tab = byId.get(id);
      if (!tab || drawn.has(id)) continue;
      const visible = id === group.activeTabId;
      if (keepsAlive(tab) ? !visible && !visited.has(id) : !visible) continue;
      drawn.set(id, { tab, visible, key: keepsAlive(tab) ? id : last.keys.get(id) ?? "" });
      if (!keepsAlive(tab)) others.push({ tab, groupId: group.id });
    }
  }
  for (const { tab, groupId } of others) {
    const entry = drawn.get(tab.id)!;
    if (entry.key) continue;
    const before = last.active.get(groupId);
    const free = before && before.kind === tab.kind && !drawn.has(before.id) ? last.keys.get(before.id) : undefined;
    entry.key = free ?? freshKey();
  }
  return [...drawn.values()];
}

interface EditorTabHostsProps {
  /** The groups on screen. */
  groups: EditorGroup[];
  tabs: EditorTab[];
  renderTab: (tab: EditorTab, visible: boolean) => ReactNode;
  apart?: boolean;
  onFocusGroup?: (groupId: string) => void;
  onPromoteTab?: (tabId: string) => void;
  /** The groups, with an `EditorTabSlot` for each tab that is drawn. */
  children: ReactNode;
}

/**
 * Draws what the tabs show in one fixed place of React's tree, each into a `div` of its own.
 * A split draws a group at another place of the tree, and React then threw all its tabs away
 * and built them anew: a panel started from zero, a chat lost its scroll. Now only the `div`
 * moves, from the slot of one group to the slot of another.
 */
export function EditorTabHosts({
  groups, tabs, renderTab, apart = false, onFocusGroup, onPromoteTab, children,
}: EditorTabHostsProps) {
  const [hosts] = useState(() => new TabHosts());
  const parkingClass = useScopedClass("editor-tab-parking");

  // Keep only visited, still-open chats and plugin panels alive. Restored tabs load
  // on first use, and closing a tab (or moving it to another window) releases its
  // pane, observers, rendered history, or plugin iframe.
  // A plugin tab an agent opened in the background is loaded hidden too, so its panel runs.
  const [visited, setVisited] = useState<ReadonlySet<string>>(() => new Set());
  const mountVersion = useSyncExternalStore(subscribeBackgroundMounts, backgroundMountVersion);
  useEffect(() => {
    const inGroups = new Set(groups.flatMap((group) => group.tabIds));
    const active = new Set(groups.map((group) => group.activeTabId));
    setVisited((previous) => {
      const next = new Set(tabs
        .filter((tab) => keepsAlive(tab) && inGroups.has(tab.id)
          && (active.has(tab.id) || previous.has(tab.id) || wantsBackgroundMount(tab.id)))
        .map((tab) => tab.id));
      return next.size === previous.size && [...next].every((id) => previous.has(id)) ? previous : next;
    });
  }, [tabs, groups, mountVersion]);

  const lastRef = useRef<LastDrawn>({ keys: new Map(), active: new Map() });
  const freshRef = useRef(0);
  const drawn = drawnTabs(groups, tabs, visited, lastRef.current, () => `seat:${++freshRef.current}`);

  const keysText = JSON.stringify(drawn.map(({ tab, key }) => [tab.id, key]).sort());
  const keys = useMemo(() => new Map(JSON.parse(keysText) as [string, string][]), [keysText]);
  const context = useMemo<TabHostsContext>(
    () => ({ hosts, keys, apart, onFocusGroup, onPromoteTab }),
    [hosts, keys, apart, onFocusGroup, onPromoteTab],
  );

  useLayoutEffect(() => {
    const byId = new Map(tabs.map((tab) => [tab.id, tab]));
    const active = new Map<string, EditorTab>();
    for (const group of groups) {
      const tab = byId.get(group.activeTabId ?? "");
      if (tab) active.set(group.id, tab);
    }
    lastRef.current = { keys, active };
    hosts.prune(new Set(keys.values()));
  });

  return (
    <EditorTabHostsContext.Provider value={context}>
      {children}
      {/* On the page and not hidden: a hidden place would take the keyboard focus away. */}
      <ScopedCss
        selector={`.${parkingClass}`}
        rules={{
          position: "absolute", inset: "0", display: "flex", "flex-direction": "column", overflow: "hidden",
          opacity: "0", "z-index": "-1", "pointer-events": "none",
        }}
      />
      <div className={parkingClass} ref={hosts.setParking} />
      {drawn.map(({ tab, visible, key }) => createPortal(renderTab(tab, visible), hosts.get(key).el, key))}
    </EditorTabHostsContext.Provider>
  );
}

/** A drag over a tab, sent once more from the slot, where the group hears it: its squares and
 * its drop work as if the tab were drawn inside it. The first event ends here, so the page's
 * own listeners get one, too, and a file's editor none: it wrote the dragged tab's text into
 * the file. A chat takes a file for itself. */
function handDragToGroup(slot: HTMLElement, e: DragEvent): void {
  if (e.target === slot || !e.dataTransfer) return;
  if (dragHasOsFiles(e.dataTransfer) ? isChatAttachDropTarget(e.target) : !isEditorTabDrag({ dataTransfer: e.dataTransfer })) return;
  if (e.type === "dragleave" && e.relatedTarget instanceof Node && slot.contains(e.relatedTarget)) return;
  e.stopPropagation();
  const again = new DragEvent(e.type, {
    bubbles: true, cancelable: e.cancelable, composed: e.composed, view: e.view,
    screenX: e.screenX, screenY: e.screenY, clientX: e.clientX, clientY: e.clientY,
    ctrlKey: e.ctrlKey, shiftKey: e.shiftKey, altKey: e.altKey, metaKey: e.metaKey,
    button: e.button, buttons: e.buttons, relatedTarget: e.relatedTarget, dataTransfer: e.dataTransfer,
  });
  slot.dispatchEvent(again);
  if (again.defaultPrevented) e.preventDefault();
}

/** A tab's place in its group: the tab's `div` moves in here. */
export function EditorTabSlot({ hostKey, tab, groupId, active }: {
  hostKey: string; tab: EditorTab; groupId: string; active: boolean;
}) {
  const context = useEditorTabHosts()!;
  const { hosts, apart } = context;
  const slotRef = useRef<HTMLDivElement>(null);
  const className = tab.kind === "chat" ? "editor-chat-tab" : "editor-plugin-tab";

  // React runs this cleanup before it takes the old slot off the page, and the new slot's
  // effect after it is on it. The slots come before the tabs, so a tab's own layout effects
  // already find it in place.
  useLayoutEffect(() => {
    const slot = slotRef.current!;
    hosts.place(hostKey, slot);
    return () => hosts.park(hostKey, slot);
  }, [hosts, hostKey]);
  useLayoutEffect(() => {
    hosts.show(hostKey, tab.id, className, active);
  }, [hosts, hostKey, tab.id, className, active]);

  // Clicking or typing in a tab focuses its group, and pins it when it is a preview.
  const groupRef = useRef({ context, tab, groupId });
  useLayoutEffect(() => {
    groupRef.current = { context, tab, groupId };
  });
  useEffect(() => {
    const slot = slotRef.current;
    if (!slot || !apart) return;
    const focus = () => groupRef.current.context.onFocusGroup?.(groupRef.current.groupId);
    const pin = () => {
      const { context: now, tab: shown } = groupRef.current;
      if (shown.preview) now.onPromoteTab?.(shown.id);
    };
    const drag = (e: DragEvent) => handDragToGroup(slot, e);
    slot.addEventListener("mousedown", focus);
    slot.addEventListener("mousedown", pin, true);
    slot.addEventListener("keydown", pin, true);
    // On the way down, before what is in the tab.
    slot.addEventListener("dragover", drag, true);
    slot.addEventListener("dragleave", drag);
    slot.addEventListener("drop", drag, true);
    return () => {
      slot.removeEventListener("mousedown", focus);
      slot.removeEventListener("mousedown", pin, true);
      slot.removeEventListener("keydown", pin, true);
      slot.removeEventListener("dragover", drag, true);
      slot.removeEventListener("dragleave", drag);
      slot.removeEventListener("drop", drag, true);
    };
  }, [apart]);

  return <div ref={slotRef} className={className} hidden={!active} />;
}
