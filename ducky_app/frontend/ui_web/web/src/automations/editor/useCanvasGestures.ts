import { useEffect, useRef, useState, type Dispatch, type RefObject, type SetStateAction } from "react";
import type { AutomationDto, AutomationGraphDto, AutomationGraphNodeDto, AutomationNodeDto, PinDto, PinType } from "../../types/panel";
import { clampZoom, portPoint, zoomAt } from "../graphGeometry";
import { isEndNode } from "../NodeVisuals";
import { accepts, cleanType, firstFit, pinPoint, type NodeLayout, type NodePins } from "../pins";
import { intersects, nodeLocked, selectionRect, type GraphRect } from "../workflowGroups";
import { spawnAtPoint, type SpawnAt, type WireStart } from "./palette";
import type { Tool } from "./savedView";

/** Press and hold the canvas (mouse or finger) to open the add-node menu there. */
const HOLD_MS = 550;

type Point = { x: number; y: number };
export type CanvasGestures = ReturnType<typeof useCanvasGestures>;

/** Mouse and finger on the canvas: move around, zoom and pinch, box-select, drag nodes, draw wires, hold for the add menu. */
export function useCanvasGestures({
  boardRef, draft, graph, nodesById, byType, activeTool, snap, overview, pan, setPan, zoom, setZoom, stopGlide,
  selectedNodeIds, setSelectedNodeIds, setSelectedEdge, setInspectorKey, beginEdit, endEdit, patchGraph, notify, lockedNote, nameOf,
  pinsOf, layoutOf, nodeSize, setSpawn, openSpawn,
}: {
  boardRef: RefObject<HTMLDivElement | null>;
  draft: AutomationDto | null;
  graph: AutomationGraphDto;
  nodesById: Map<string, AutomationGraphNodeDto>;
  byType: Map<string, AutomationNodeDto>;
  activeTool: Tool;
  snap: boolean;
  overview: boolean;
  pan: Point;
  setPan: (pan: Point) => void;
  zoom: number;
  setZoom: (zoom: number) => void;
  stopGlide: () => void;
  selectedNodeIds: string[];
  setSelectedNodeIds: Dispatch<SetStateAction<string[]>>;
  setSelectedEdge: (index: number | null) => void;
  setInspectorKey: (key: string) => void;
  beginEdit: () => void;
  endEdit: () => void;
  patchGraph: (fn: (graph: AutomationGraphDto) => AutomationGraphDto) => void;
  notify: (text: string) => void;
  lockedNote: (ids: string[], verb: string) => string;
  nameOf: (id: string) => string;
  pinsOf: (node: AutomationGraphNodeDto) => NodePins;
  layoutOf: (node: AutomationGraphNodeDto) => NodeLayout;
  nodeSize: (node?: AutomationGraphNodeDto) => { width: number; height: number };
  setSpawn: (spawn: null) => void;
  openSpawn: (at: SpawnAt) => void;
}) {
  const [marquee, setMarquee] = useState<GraphRect | null>(null);
  const marqueeRef = useRef<{ pointerId: number; start: { x: number; y: number }; base: string[] } | null>(null);
  const [wireFrom, setWireFrom] = useState<string | null>(null);
  const [draftWire, setDraftWire] = useState<{
    sourceId: string;
    dir: "in" | "out";
    pinType?: PinType;
    fromX: number;
    fromY: number;
    toX: number;
    toY: number;
  } | null>(null);
  const dragRef = useRef<{ start: { x: number; y: number }; origins: { id: string; x: number; y: number }[]; clickIds: string[]; clickKey: string; moved: boolean; blocked: string; warned?: boolean; grid: number } | null>(null);
  const holdRef = useRef<{ timer: number; x: number; y: number; pointerId: number } | null>(null);
  const panRef = useRef<{ x: number; y: number; px: number; py: number; button: number; moved: boolean } | null>(null);
  const touches = useRef(new Map<number, { x: number; y: number }>());
  const pinch = useRef<{ distance: number; center: { x: number; y: number }; pan: { x: number; y: number }; zoom: number } | null>(null);
  const suppressMenuUntil = useRef(0);
  const wireRef = useRef<(WireStart & { fromX: number; fromY: number }) | null>(null);

  const worldFromClient = (clientX: number, clientY: number) => {
    const board = boardRef.current?.getBoundingClientRect();
    if (!board) return { x: 0, y: 0 };
    return {
      x: (clientX - board.left - pan.x) / zoom,
      y: (clientY - board.top - pan.y) / zoom,
    };
  };

  const toggleNodeSelection = (event: React.PointerEvent, id: string) => {
    if (event.button !== 0 || !(event.ctrlKey || event.metaKey) || event.shiftKey) return;
    if (event.target instanceof Element && event.target.closest("input, textarea, select, [contenteditable]:not([contenteditable='false'])")) return;
    event.preventDefault();
    event.stopPropagation();
    boardRef.current?.focus({ preventScroll: true });
    setSelectedEdge(null);
    if (!selectedNodeIds.includes(id)) setInspectorKey(`node:${id}`);
    setSelectedNodeIds((current) => current.includes(id) ? current.filter((item) => item !== id) : [...current, id]);
  };

  /** One grid square in canvas units (Appearance → Workflows: Grid spacing). */
  const gridStep = () => {
    const size = boardRef.current ? parseFloat(window.getComputedStyle(boardRef.current).getPropertyValue("--wf-grid-size")) : NaN;
    return Number.isFinite(size) && size > 0 ? size : 16;
  };
  const onGrid = (value: number) => snap ? Math.round(value / gridStep()) * gridStep() : value;

  /** Press on a node or group: dragging moves it (and whatever is selected with it) without
   *  selecting anything; letting go without moving is a click, which selects it. `lockedLabel`
   *  names a locked group being dragged (else the locked nodes are named). */
  const startSelectionDrag = (event: React.PointerEvent, ids: string[], clickIds = ids, lockedLabel = "", clickKey = "") => {
    event.preventDefault();
    event.stopPropagation();
    boardRef.current?.focus({ preventScroll: true });
    beginEdit();
    const locked = ids.filter((id) => nodeLocked(graph, id));
    dragRef.current = {
      start: worldFromClient(event.clientX, event.clientY),
      origins: graph.nodes.filter((node) => ids.includes(node.id) && !locked.includes(node.id)).map(({ id, x, y }) => ({ id, x, y })),
      clickIds, clickKey, moved: false, grid: snap ? gridStep() : 0,
      blocked: !locked.length ? "" : lockedLabel ? `${lockedLabel} is locked, so it can't be moved. Unlock it in its details.` : lockedNote(locked, "moved"),
    };
    event.currentTarget.setPointerCapture(event.pointerId);
  };

  const updateMarquee = (clientX: number, clientY: number) => {
    const selection = marqueeRef.current;
    if (!selection) return;
    const bounds = selectionRect(selection.start, worldFromClient(clientX, clientY));
    setMarquee(bounds);
    setSelectedNodeIds([...new Set([...selection.base, ...graph.nodes.filter((node) => intersects(bounds, { x: node.x, y: node.y, ...nodeSize(node) })).map((node) => node.id)])]);
  };

  const onBoardWheel = (e: React.WheelEvent) => {
    if (e.target instanceof Element && e.target.closest(".aw-log-dock")) return;
    e.preventDefault();
    stopGlide();
    const next = clampZoom(zoom * (e.deltaY < 0 ? 1.08 : 0.92));
    const box = boardRef.current?.getBoundingClientRect();
    if (box) setPan(zoomAt(pan, zoom, next, { x: e.clientX - box.left, y: e.clientY - box.top }));
    setZoom(next);
  };

  const cancelHold = () => {
    if (!holdRef.current) return;
    window.clearTimeout(holdRef.current.timer);
    holdRef.current = null;
  };
  useEffect(() => () => { if (holdRef.current) window.clearTimeout(holdRef.current.timer); }, []);
  const startHold = (e: React.PointerEvent) => {
    cancelHold();
    if (!draft) return;
    const { clientX, clientY, pointerId } = e;
    const world = worldFromClient(clientX, clientY);
    holdRef.current = { pointerId, x: clientX, y: clientY, timer: window.setTimeout(() => {
      holdRef.current = null;
      panRef.current = null;
      if (marqueeRef.current) { setSelectedNodeIds(marqueeRef.current.base); marqueeRef.current = null; setMarquee(null); }
      suppressMenuUntil.current = Date.now() + 700;  // the context menu a long touch fires next
      openSpawn(spawnAtPoint(clientX, clientY, world));
    }, HOLD_MS) };
  };

  const onBoardPointerDown = (e: React.PointerEvent) => {
    stopGlide();
    if (marqueeRef.current || pinch.current || (e.target instanceof Element && e.target.closest("button, input, textarea, select, .aw-edge"))) return;
    // The selection clears on release, and only if the canvas wasn't dragged: panning keeps it.
    if (e.button === 0) {
      setWireFrom(null);
      setSpawn(null);
    }
    if (e.button === 0 && activeTool === "select" && draft) {
      // Select tool: drag out a box. Ctrl or Shift adds to what is already selected.
      e.preventDefault();
      boardRef.current?.focus({ preventScroll: true });
      marqueeRef.current = { pointerId: e.pointerId, start: worldFromClient(e.clientX, e.clientY), base: e.ctrlKey || e.metaKey || e.shiftKey ? selectedNodeIds : [] };
      setSelectedEdge(null);
      setMarquee({ ...marqueeRef.current.start, width: 0, height: 0 });
      e.currentTarget.setPointerCapture(e.pointerId);
    } else if ([0, 1, 2].includes(e.button)) {
      e.preventDefault();
      panRef.current = { x: pan.x, y: pan.y, px: e.clientX, py: e.clientY, button: e.button, moved: false };
      e.currentTarget.setPointerCapture(e.pointerId);
    }
    if (e.button === 0) startHold(e);
  };

  const onBoardPointerCapture = (e: React.PointerEvent) => {
    if (draft && e.button === 0 && (e.ctrlKey || e.metaKey) && e.shiftKey && !(e.target instanceof Element && e.target.closest("input, textarea, select, [contenteditable]:not([contenteditable='false'])"))) {
      e.preventDefault(); e.stopPropagation();
      boardRef.current?.focus({ preventScroll: true });
      marqueeRef.current = { pointerId: e.pointerId, start: worldFromClient(e.clientX, e.clientY), base: selectedNodeIds };
      dragRef.current = null; panRef.current = null;
      setSelectedEdge(null); setSpawn(null);
      setMarquee({ ...marqueeRef.current.start, width: 0, height: 0 });
      e.currentTarget.setPointerCapture(e.pointerId);
      return;
    }
    if (e.pointerType !== "touch" || (e.target instanceof Element && e.target.closest(".aw-log-dock, .choice-dropdown-menu, input, textarea, select"))) return;
    touches.current.set(e.pointerId, { x: e.clientX, y: e.clientY });
    if (touches.current.size !== 2) return;
    const [a, b] = [...touches.current.values()];
    const box = boardRef.current!.getBoundingClientRect();
    pinch.current = { distance: Math.max(1, Math.hypot(b.x - a.x, b.y - a.y)), center: { x: (a.x + b.x) / 2 - box.left, y: (a.y + b.y) / 2 - box.top }, pan, zoom };
    cancelHold();
    if (marqueeRef.current) { setSelectedNodeIds(marqueeRef.current.base); marqueeRef.current = null; setMarquee(null); }
    dragRef.current = null; panRef.current = null; wireRef.current = null;
    setWireFrom(null); setDraftWire(null);
    e.currentTarget.setPointerCapture(e.pointerId);
    e.stopPropagation();
  };

  const onBoardPointerMove = (e: React.PointerEvent) => {
    e.stopPropagation();
    if (holdRef.current && holdRef.current.pointerId === e.pointerId && Math.hypot(e.clientX - holdRef.current.x, e.clientY - holdRef.current.y) > 8) cancelHold();
    if (marqueeRef.current) {
      if (e.pointerId === marqueeRef.current.pointerId) updateMarquee(e.clientX, e.clientY);
      return;
    }
    if (touches.current.has(e.pointerId)) touches.current.set(e.pointerId, { x: e.clientX, y: e.clientY });
    if (pinch.current && touches.current.size >= 2) {
      const [a, b] = [...touches.current.values()];
      const box = boardRef.current!.getBoundingClientRect();
      const start = pinch.current;
      const next = clampZoom(start.zoom * Math.hypot(b.x - a.x, b.y - a.y) / start.distance);
      const anchored = zoomAt(start.pan, start.zoom, next, start.center);
      setZoom(next);
      setPan({ x: anchored.x + (a.x + b.x) / 2 - box.left - start.center.x, y: anchored.y + (a.y + b.y) / 2 - box.top - start.center.y });
      return;
    }
    if (wireRef.current) {
      const w = worldFromClient(e.clientX, e.clientY);
      setDraftWire((d) => (d ? { ...d, toX: w.x, toY: w.y } : d));
      return;
    }
    if (panRef.current) {
      if (Math.hypot(e.clientX - panRef.current.px, e.clientY - panRef.current.py) > 5) panRef.current.moved = true;
      setPan({
        x: panRef.current.x + (e.clientX - panRef.current.px),
        y: panRef.current.y + (e.clientY - panRef.current.py),
      });
      return;
    }
    const drag = dragRef.current;
    if (!drag || !draft) return;
    const point = worldFromClient(e.clientX, e.clientY);
    let dx = point.x - drag.start.x, dy = point.y - drag.start.y;
    if (Math.hypot(dx, dy) * zoom > 3) drag.moved = true;
    if (!drag.moved) return;
    if (drag.blocked && !drag.warned) { drag.warned = true; notify(drag.blocked); }
    if (!drag.origins.length) return;
    if (drag.grid) {
      // The node you grabbed lands on the grid; the rest keep their places around it.
      const anchor = drag.origins.find((node) => node.id === drag.clickIds[0]) || drag.origins[0];
      dx = Math.round((anchor.x + dx) / drag.grid) * drag.grid - anchor.x;
      dy = Math.round((anchor.y + dy) / drag.grid) * drag.grid - anchor.y;
    }
    const origins = new Map(drag.origins.map((node) => [node.id, node]));
    patchGraph((g) => ({ ...g, nodes: g.nodes.map((node) => {
      const origin = origins.get(node.id);
      return origin ? { ...node, x: origin.x + dx, y: origin.y + dy } : node;
    }) }));
  };

  const connectNodes = (sourceId: string, targetId: string) => {
    if (!sourceId || !targetId || sourceId === targetId || byType.get(nodesById.get(targetId)?.type || "")?.role === "starter") return;
    const source = nodesById.get(sourceId);
    if (source && isEndNode(source)) return;
    const target = nodesById.get(targetId);
    const loose = [source, target].find((node) => node && !pinsOf(node).exec);
    if (loose) { notify(`${nameOf(loose.id)} has no white pins: it runs when its value is needed. Wire its coloured pins instead.`); return; }
    const locked = [sourceId, targetId].find((id) => nodeLocked(graph, id));
    if (locked) { notify(lockedNote([locked], "rewired")); return; }
    patchGraph((g) => {
      const exists = g.edges.some((x) => x.source === sourceId && x.target === targetId);
      return exists ? g : { ...g, edges: [...g.edges, { source: sourceId, target: targetId, kind: "main" }] };
    });
  };

  /** A data wire from an output pin to an input pin; a new wire into a fed input replaces the old one. */
  const connectData = (from: { node: string; pin: string }, to: { node: string; pin: string }) => {
    const source = nodesById.get(from.node), target = nodesById.get(to.node);
    if (!source || !target || source.id === target.id) return;
    const out = pinsOf(source).outputs.find((pin) => pin.id === from.pin);
    const into = pinsOf(target).inputs.find((pin) => pin.id === to.pin);
    if (!out || !into) return;
    if (!accepts(cleanType(into.type), cleanType(out.type))) { notify(`${out.label} (${out.type}) can't go into ${into.label} (${into.type}).`); return; }
    const locked = [source.id, target.id].find((id) => nodeLocked(graph, id));
    if (locked) { notify(lockedNote([locked], "rewired")); return; }
    patchGraph((g) => ({ ...g, edges: [
      ...g.edges.filter((edge) => !(edge.kind === "data" && edge.target === target.id && edge.target_pin === into.id)),
      { source: source.id, target: target.id, kind: "data", source_pin: out.id, target_pin: into.id },
    ] }));
  };

  /** Dropping a data wire: on a pin, on a node (its first pin that fits), or on empty canvas. */
  const finishDataWire = (w: WireStart & { fromX: number; fromY: number }, clientX: number, clientY: number) => {
    const type = w.pinType || "any";
    for (const el of document.elementsFromPoint(clientX, clientY)) {
      if (!(el instanceof Element)) continue;
      const pinEl = el.closest<HTMLElement>("[data-aw-pin]");
      if (pinEl) {
        if (pinEl.dataset.awPin === w.dir || pinEl.dataset.awNode === w.sourceId) return;
        const end = { node: pinEl.dataset.awNode || "", pin: pinEl.dataset.awPinId || "" };
        if (w.dir === "out") connectData({ node: w.sourceId, pin: w.pin! }, end); else connectData(end, { node: w.sourceId, pin: w.pin! });
        return;
      }
      const id = el.closest("[data-aw-node]")?.getAttribute("data-aw-node") || "";
      if (id && id !== w.sourceId) {
        const node = nodesById.get(id);
        const fit = node ? firstFit(w.dir === "out" ? pinsOf(node).inputs : pinsOf(node).outputs, type, w.dir === "out") : undefined;
        if (!node || !fit) { notify(`${nameOf(id)} has no ${w.dir === "out" ? "input" : "output"} that fits ${type}.`); return; }
        if (w.dir === "out") connectData({ node: w.sourceId, pin: w.pin! }, { node: id, pin: fit.id }); else connectData({ node: id, pin: fit.id }, { node: w.sourceId, pin: w.pin! });
        return;
      }
    }
    const drop = worldFromClient(clientX, clientY);
    if (Math.hypot(drop.x - w.fromX, drop.y - w.fromY) * zoom < 16) return;  // a click on the pin
    if (nodeLocked(graph, w.sourceId)) { notify(lockedNote([w.sourceId], "rewired")); return; }
    openSpawn(spawnAtPoint(clientX, clientY, drop, { sourceId: w.sourceId, dir: w.dir, pin: w.pin, pinType: type }));
  };

  const finishWire = (clientX: number, clientY: number) => {
    const w = wireRef.current;
    wireRef.current = null;
    setWireFrom(null);
    setDraftWire(null);
    if (!w) return;
    if (w.pin) { finishDataWire(w, clientX, clientY); return; }
    const stack = document.elementsFromPoint(clientX, clientY);
    let tid = "";
    for (const el of stack) {
      if (!(el instanceof Element)) continue;
      const port = el.closest("[data-aw-port]");
      if (port && port.getAttribute("data-aw-port") === w.dir) return;
      const nodeEl = el.closest("[data-aw-node]");
      const id = nodeEl?.getAttribute("data-aw-node") || "";
      if (id && id !== w.sourceId) {
        tid = id;
        break;
      }
    }
    if (!tid) {
      const drop = worldFromClient(clientX, clientY);
      if (Math.hypot(drop.x - w.fromX, drop.y - w.fromY) * zoom < 16) return;  // a click on the port
      if (nodeLocked(graph, w.sourceId)) { notify(lockedNote([w.sourceId], "rewired")); return; }
      openSpawn(spawnAtPoint(clientX, clientY, drop, { sourceId: w.sourceId, dir: w.dir }));
      return;
    }
    if (w.dir === "out") connectNodes(w.sourceId, tid);
    else connectNodes(tid, w.sourceId);
  };

  const endPointer = (e: React.PointerEvent) => {
    e.stopPropagation();
    cancelHold();
    endEdit();
    if (marqueeRef.current) {
      if (e.pointerId !== marqueeRef.current.pointerId) return;
      if (e.type === "pointercancel") setSelectedNodeIds(marqueeRef.current.base);
      else updateMarquee(e.clientX, e.clientY);
      marqueeRef.current = null; setMarquee(null);
      return;
    }
    if (dragRef.current && !dragRef.current.moved && e.type !== "pointercancel") {
      const click = dragRef.current;
      setSelectedEdge(null);
      setSelectedNodeIds(click.clickIds);
      if (click.clickKey) setInspectorKey(click.clickKey);
    }
    if (e.type === "pointercancel") { touches.current.clear(); pinch.current = null; }
    touches.current.delete(e.pointerId);
    if (pinch.current) {
      pinch.current = null;
      const remaining = [...touches.current.values()][0];
      panRef.current = remaining ? { x: pan.x, y: pan.y, px: remaining.x, py: remaining.y, button: 0, moved: true } : null;
      return;
    }
    if (panRef.current?.button === 2 && panRef.current.moved) suppressMenuUntil.current = Date.now() + 500;
    if (panRef.current?.button === 0 && !panRef.current.moved && e.type !== "pointercancel") { setSelectedNodeIds([]); setSelectedEdge(null); }
    if (wireRef.current && e.type !== "pointercancel") finishWire(e.clientX, e.clientY);
    else { wireRef.current = null; setWireFrom(null); setDraftWire(null); }
    dragRef.current = null;
    panRef.current = null;
  };

  const startWire = (e: React.PointerEvent, node: AutomationGraphNodeDto, dir: "in" | "out") => {
    if (e.button !== 0) return;
    e.stopPropagation();
    e.preventDefault();
    const { x: fromX, y: fromY } = portPoint(node, dir, overview);
    wireRef.current = { sourceId: node.id, dir, fromX, fromY };
    setWireFrom(node.id);
    setDraftWire({ sourceId: node.id, dir, fromX, fromY, toX: fromX, toY: fromY });
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
  };

  const startPinWire = (e: React.PointerEvent, node: AutomationGraphNodeDto, dir: "in" | "out", pin: PinDto) => {
    if (e.button !== 0) return;
    e.stopPropagation();
    e.preventDefault();
    const { x: fromX, y: fromY } = pinPoint(node, layoutOf(node), dir, pin.id);
    const pinType = cleanType(pin.type);
    wireRef.current = { sourceId: node.id, dir, pin: pin.id, pinType, fromX, fromY };
    setWireFrom(node.id);
    setDraftWire({ sourceId: node.id, dir, pinType, fromX, fromY, toX: fromX, toY: fromY });
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
  };

  const onBoardContextMenu = (e: React.MouseEvent) => {
    const t = e.target as HTMLElement;
    if (t.closest(".aw-log-dock")) return;
    if (t.closest("input, textarea, select")) return;
    e.preventDefault();
    if (Date.now() < suppressMenuUntil.current || (panRef.current?.button === 2 && panRef.current.moved)) return;
    if (!draft) return;
    openSpawn(spawnAtPoint(e.clientX, e.clientY, worldFromClient(e.clientX, e.clientY)));
  };

  /** + opens the menu just above itself; new nodes land in the middle of the view. */
  const openAddMenu = (button: HTMLElement) => {
    const board = boardRef.current?.getBoundingClientRect();
    if (!board) return;
    const world = worldFromClient(board.left + board.width / 2, board.top + board.height / 2);
    const rect = button.getBoundingClientRect();
    const x = Math.max(8, Math.min(rect.left + rect.width / 2 - 160, window.innerWidth - 328));
    openSpawn({ x, bottom: Math.max(8, window.innerHeight - rect.top + 10), worldX: world.x, worldY: world.y, origin: `${rect.left + rect.width / 2 - x}px 100%` });
  };

  const startNodeDrag = (e: React.PointerEvent, node: AutomationGraphNodeDto) => {
    if (e.button !== 0) return;
    startSelectionDrag(e, selectedNodeIds.includes(node.id) ? selectedNodeIds : [node.id], [node.id], "", `node:${node.id}`);
  };

  useEffect(() => {
    const cancel = () => {
      endEdit();
      if (marqueeRef.current) setSelectedNodeIds(marqueeRef.current.base);
      marqueeRef.current = null; setMarquee(null);
      touches.current.clear(); pinch.current = null; panRef.current = null;
      dragRef.current = null; wireRef.current = null;
      setWireFrom(null); setDraftWire(null);
    };
    window.addEventListener("blur", cancel);
    return () => window.removeEventListener("blur", cancel);
  }, [endEdit]);

  /** Escape: back to what was selected before the box, or nothing; a drag stops where it is. */
  const escapeSelection = () => {
    if (marqueeRef.current) setSelectedNodeIds(marqueeRef.current.base);
    else setSelectedNodeIds([]);
    marqueeRef.current = null;
    setMarquee(null);
    dragRef.current = null;
  };

  return {
    marquee, wireFrom, draftWire, onGrid, toggleNodeSelection, startSelectionDrag, startNodeDrag, startWire, startPinWire, openAddMenu, escapeSelection,
    onBoardWheel, onBoardPointerDown, onBoardPointerCapture, onBoardPointerMove, endPointer, onBoardContextMenu,
  };
}
