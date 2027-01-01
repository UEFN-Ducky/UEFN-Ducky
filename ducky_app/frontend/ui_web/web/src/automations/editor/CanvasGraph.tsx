import { useEffect, useMemo, useRef, type Dispatch, type RefObject, type SetStateAction } from "react";
import type { AutomationDto, AutomationGraphDto, AutomationGraphGroupDto, AutomationGraphNodeDto, AutomationNodeDto } from "../../types/panel";
import { Icons } from "../../icons/Icons";
import { targetRef } from "../../ui-targets/registry";
import { subscribeAppIdle } from "../../utils/appIdle";
import { isCodeNode } from "../codeNode";
import { portPoint, wirePath } from "../graphGeometry";
import { basedOnNode, GroupIcon, isEndNode, NodeIcon, nodeLabel, nodeRole, nodeSummary } from "../NodeVisuals";
import { cleanType, pinPoint, shortValue, type NodeLayout, type NodePins } from "../pins";
import { TerminalOutput } from "../TerminalOutput";
import { WireArrow } from "../WireArrow";
import { groupLocked, nodeLocked, type GraphRect } from "../workflowGroups";
import { cardExtra, cardPictures, EXEC_PIN, makesPictures, PictureActions, picturesIn, previewText, Thumbs } from "./cardParts";
import type { CanvasGestures } from "./useCanvasGestures";
import type { WorkflowRunner } from "./useWorkflowRunner";

export type GroupBox = { group: AutomationGraphGroupDto; depth: number; members: string[]; bounds: GraphRect | null };

/** What lies on the canvas: group boxes, wires, node cards with their pins, and the selection box. */
export function CanvasGraph({
  boardRef, draft, graph, groups, groupBoxes, titleScale, nodesById, byType, faces, pinsOf, layoutOf, overview, readOnly, runs, flashIds, openWorkflow,
  selectedNodeIds, setSelectedNodeIds, selectedEdge, setSelectedEdge, setInspectorKey, gestures,
}: {
  boardRef: RefObject<HTMLDivElement | null>;
  draft: AutomationDto | null;
  graph: AutomationGraphDto;
  groups: AutomationGraphGroupDto[];
  groupBoxes: GroupBox[];
  titleScale: number;
  nodesById: Map<string, AutomationGraphNodeDto>;
  byType: Map<string, AutomationNodeDto>;
  faces: Record<string, string>;
  pinsOf: (node: AutomationGraphNodeDto) => NodePins;
  layoutOf: (node: AutomationGraphNodeDto) => NodeLayout;
  overview: boolean;
  readOnly: boolean;
  runs: WorkflowRunner;
  flashIds: string[];
  openWorkflow: (id: string) => Promise<boolean>;
  selectedNodeIds: string[];
  setSelectedNodeIds: Dispatch<SetStateAction<string[]>>;
  selectedEdge: number | null;
  setSelectedEdge: (index: number | null) => void;
  setInspectorKey: (key: string) => void;
  gestures: CanvasGestures;
}) {
  const { marquee, wireFrom, draftWire, toggleNodeSelection, startSelectionDrag, startNodeDrag, startWire, startPinWire, onBoardPointerMove, endPointer } = gestures;
  const { live, log, made, selectedRun, visibleRun, workflowRuns, busy, runningNode, runNode } = runs;
  const lastOutputs = log?.node_outputs || {};
  // The pulses travelling the wires are SMIL, which stylesheets cannot pause: they hold
  // still while the window sits in the background instead of repainting every frame.
  const wiresRef = useRef<SVGSVGElement | null>(null);
  useEffect(() => subscribeAppIdle((idle) => {
    if (idle) wiresRef.current?.pauseAnimations?.();
    else wiresRef.current?.unpauseAnimations?.();
  }), []);
  const incomingIds = useMemo(() => new Set(graph.edges.filter((edge) => edge.kind !== "data").map((edge) => edge.target)), [graph.edges]);
  const outgoingIds = useMemo(() => new Set(graph.edges.filter((edge) => edge.kind !== "data").map((edge) => edge.source)), [graph.edges]);
  const fedPins = useMemo(() => new Set(graph.edges.filter((edge) => edge.kind === "data").flatMap((edge) => [`${edge.target}<${edge.target_pin}`, `${edge.source}>${edge.source_pin}`])), [graph.edges]);

  return (
    <>
            {groupBoxes.map(({ group, bounds, depth, members }) => bounds ? (
              <div key={group.id} ref={targetRef(`workflows.group.${group.id}`, { route: "workflows", label: `Group ${group.name}` })} data-aw-group={group.id} className={`aw-group aw-group-color--${group.color || "plain"}${groupLocked(groups, group.id) ? " is-locked" : ""}${depth ? " is-nested" : ""}${members.length && members.every((id) => selectedNodeIds.includes(id)) ? " is-selected" : ""}`}
                style={{ left: bounds.x, top: bounds.y, width: bounds.width, height: bounds.height }}
                role="button" tabIndex={0} aria-label={`Select group ${group.name}`}
                onPointerDown={(event) => {
                  if (event.button !== 0) return;
                  const whole = members.every((id) => selectedNodeIds.includes(id));
                  if (event.ctrlKey || event.metaKey) {
                    event.preventDefault(); event.stopPropagation(); boardRef.current?.focus({ preventScroll: true });
                    setSelectedEdge(null);
                    if (!whole) setInspectorKey(`group:${group.id}`);
                    setSelectedNodeIds((current) => members.every((id) => current.includes(id)) ? current.filter((id) => !members.includes(id)) : [...new Set([...current, ...members])]);
                  } else {
                    startSelectionDrag(event, members, members, groupLocked(groups, group.id) ? group.name : "", `group:${group.id}`);
                  }
                }}
                onKeyDown={(event) => { if (event.target === event.currentTarget && (event.key === "Enter" || event.key === " ")) { event.preventDefault(); setSelectedNodeIds(members); setSelectedEdge(null); setInspectorKey(`group:${group.id}`); } }}
              >
                <div className="aw-group-title" style={{ transform: `scale(${titleScale})` }}><span>{group.icon ? <GroupIcon icon={group.icon} /> : null}<span className="aw-group-name">{group.name}</span>{groupLocked(groups, group.id) ? <span className="aw-lock-badge" role="img" aria-label="Locked"><Icons.Lock /></span> : null}</span></div>
              </div>
            ) : null)}
            <svg ref={wiresRef} className="aw-wires" width={8000} height={8000}>
              {graph.edges.map((e, i) => {
                const a = nodesById.get(e.source);
                const b = nodesById.get(e.target);
                if (!a || !b) return null;
                if (e.kind === "data") {
                  const out = pinsOf(a).outputs.find((pin) => pin.id === e.source_pin);
                  if (!out || !pinsOf(b).inputs.some((pin) => pin.id === e.target_pin)) return null;  // a pin its settings removed
                  const from = pinPoint(a, layoutOf(a), "out", e.source_pin || "");
                  const to = pinPoint(b, layoutOf(b), "in", e.target_pin || "");
                  const d = wirePath(from.x, from.y, to.x, to.y);
                  const hot = selectedEdge === i || selectedNodeIds.includes(e.source) || selectedNodeIds.includes(e.target);
                  const flowing = !!live && (live.active === e.target || live.active === e.source);
                  const carried = !flowing && live?.states[e.source] === "ok" && live?.states[e.target] === "ok";
                  return (
                    <g key={`${e.source}-${e.source_pin}-${e.target}-${e.target_pin}`} data-aw-wire={`${e.source}.${e.source_pin}>${e.target}.${e.target_pin}`} className={`aw-edge aw-edge--data aw-pin-type--${cleanType(out.type)}${hot ? " is-hot" : ""}${flowing ? " is-live" : carried ? " is-passed" : ""}`}
                      onClick={(ev) => { ev.stopPropagation(); boardRef.current?.focus({ preventScroll: true }); setSelectedNodeIds([]); setSelectedEdge(i); setInspectorKey(`edge:${i}`); }}>
                      <path className="aw-edge-glow" d={d} />
                      <path className="aw-edge-hit" d={d} />
                      <path className="aw-wire aw-wire--data" d={d} />
                    </g>
                  );
                }
                const from = portPoint(a, "out", overview);
                const to = portPoint(b, "in", overview);
                const d = wirePath(from.x, from.y, to.x, to.y);
                const hot = selectedEdge === i || selectedNodeIds.includes(e.source) || selectedNodeIds.includes(e.target);
                const wire = `${e.source}>${e.target}`;
                const running = !!live && !!live.active && `${live.from}>${live.active}` === wire;
                return (
                  <g key={`${e.source}-${e.target}-${e.kind}-${i}`} data-aw-wire={`${e.source}>${e.target}:${e.kind || "main"}`} className={`aw-edge aw-edge--${e.kind} aw-edge--from-${nodeRole(a, byType.get(a.type))}${a.color ? ` aw-tint--${a.color}` : ""}${hot ? " is-hot" : ""}${running ? " is-live" : live?.passed.includes(wire) ? " is-passed" : ""}`}
                    onClick={(ev) => { ev.stopPropagation(); boardRef.current?.focus({ preventScroll: true }); setSelectedNodeIds([]); setSelectedEdge(i); setInspectorKey(`edge:${i}`); }}>
                    <path className="aw-edge-glow" d={d} />
                    <path className="aw-edge-hit" d={d} />
                    <path className={`aw-wire aw-wire--${e.kind}`} d={d} />
                    {/* A pulse that travels the wire from node to node, as in DuckyOS. */}
                    <WireArrow key={running ? "live" : "idle"} d={d} seconds={running ? 0.8 : e.kind === "each" ? 2 : 3.5} />
                  </g>
                );
              })}
              {draftWire ? (
                <g className={draftWire.pinType ? `aw-edge aw-edge--data aw-pin-type--${draftWire.pinType}` : undefined}>
                  <path
                    d={draftWire.dir === "out" ? wirePath(draftWire.fromX, draftWire.fromY, draftWire.toX, draftWire.toY) : wirePath(draftWire.toX, draftWire.toY, draftWire.fromX, draftWire.fromY)}
                    className={`aw-wire aw-wire--draft${draftWire.pinType ? " aw-wire--data" : ""}`}
                  />
                </g>
              ) : null}
            </svg>
            {graph.nodes.map((node) => {
              const meta = byType.get(node.type);
              const label = nodeLabel(node, meta);
              const summary = nodeSummary(node, meta);
              const calls = node.type === "workflow.call" ? String(node.config.workflow_id || "") : "";
              const locked = nodeLocked(graph, node.id);
              const pins = pinsOf(node);
              const layout = layoutOf(node);
              const shown = lastOutputs[node.id] || (selectedRun ? undefined : made[node.id]) || {};
              const setHere = (node.config.inputs && typeof node.config.inputs === "object" ? node.config.inputs : {}) as Record<string, unknown>;
              const rowCount = overview ? 0 : layout.rows;
              return (
                <div
                  key={node.id}
                  ref={targetRef(`workflows.node.${node.id}`, { route: "workflows", label })}
                  data-aw-node={node.id}
                  onPointerDownCapture={(event) => toggleNodeSelection(event, node.id)}
                  onClickCapture={(event) => { if (event.ctrlKey || event.metaKey) { event.preventDefault(); event.stopPropagation(); } }}
                  className={`aw-node aw-node--${nodeRole(node, meta)}${pins.exec ? "" : " is-data"}${layout.hasPins ? " has-pins" : ""}${node.color ? ` aw-tint--${node.color}` : ""}${locked ? " is-locked" : ""}${selectedNodeIds.includes(node.id) ? " is-selected" : ""}${flashIds.includes(node.id) ? " is-flash" : ""}${live?.states[node.id] ? ` is-run-${live.states[node.id]}` : ""}${wireFrom === node.id ? " is-wiring" : ""}`}
                  style={{ left: node.x, top: node.y, ...(overview || !layout.hasPins ? {} : { height: layout.height }) }}
                >
                  {pins.exec && meta?.role !== "starter" ? <button
                    type="button"
                    aria-label={`Connect to ${label}`}
                    data-aw-port="in"
                    className={`aw-port aw-port--in${incomingIds.has(node.id) ? " is-linked" : ""}`}
                    data-aw-node={node.id}
                    onPointerDown={(e) => startWire(e, node, "in")}
                    onPointerMove={onBoardPointerMove}
                    onPointerUp={endPointer}
                    onPointerCancel={endPointer}
                  >{EXEC_PIN}</button> : null}
                  <div className="aw-node-card" onPointerDown={(e) => startNodeDrag(e, node)} title={calls ? `${label} — double-click to open the workflow it runs` : label}
                    onDoubleClick={() => { if (calls) void openWorkflow(calls); }}>
                    <div className="aw-node-title"><strong>{label}</strong>
                      {isCodeNode(node) ? <span className="aw-code-badge" role="img" aria-label="Custom code" title="Custom code: open its details, then Code">&lt;/&gt;</span> : null}
                      {locked ? <span className="aw-lock-badge" role="img" aria-label="Locked" title="Locked: unlock it in its details to move or change it"><Icons.Lock /></span> : null}</div>
                    <div className="aw-node-mark" aria-hidden="true"><NodeIcon meta={meta} node={node} faces={faces} basedMeta={byType.get(basedOnNode(node)?.type || "")} /></div>
                    {layout.hasPins && !overview ? (
                      <div className="aw-node-body aw-node-body--pins">
                        {pins.exec ? <div className="aw-node-exec-row">{summary ? <span className="aw-node-sub">{summary}</span> : null}</div> : null}
                        {Array.from({ length: rowCount }, (_, index) => {
                          const input = pins.inputs[index], output = pins.outputs[index];
                          const inValue = input && !fedPins.has(`${node.id}<${input.id}`) ? shortValue(setHere[input.id] ?? input.default) : "";
                          const outValue = output ? shortValue(shown[output.id] ?? (node.type.startsWith("input.") ? node.config.value : undefined)) : "";
                          return <div key={index} className="aw-pin-row">
                            <span className="aw-pin-label aw-pin-label--in">{input ? <>{input.label}{inValue ? <small>{inValue}</small> : null}</> : null}</span>
                            <span className="aw-pin-label aw-pin-label--out">{output ? <>{outValue ? <small>{outValue}</small> : null}{output.label}</> : null}</span>
                          </div>;
                        })}
                        {node.type === "util.preview"
                          ? picturesIn(shown.value).length ? <>
                            <Thumbs pictures={picturesIn(shown.value)} empty="" />
                            {readOnly || !draft?.id ? null : <PictureActions nodeId={node.id} running={runningNode} busy={busy} canKeep={!selectedRun || visibleRun === workflowRuns[workflowRuns.length - 1]} onRun={runNode} />}
                          </> : <div className="aw-node-preview">{previewText(shown.value)}</div>
                          : makesPictures(node, pins) ? <>
                            <Thumbs pictures={cardPictures(node, pins, shown)} empty={runningNode === node.id ? "Making it…" : "Press play to make one"} />
                            {readOnly || !draft?.id || !cardPictures(node, pins, shown).length ? null
                              : <PictureActions nodeId={node.id} running={runningNode} busy={busy} canKeep={!selectedRun || visibleRun === workflowRuns[workflowRuns.length - 1]} onRun={runNode} />}
                          </>
                          : cardExtra(node, pins) ? <Thumbs pictures={cardPictures(node, pins, shown)} empty="Pick a picture in the details" /> : null}
                      </div>
                    ) : (
                      <div className="aw-node-body">{!overview && summary ? <span className="aw-node-sub">{summary}</span> : null}</div>
                    )}
                    {!overview && live?.outputs[node.id] ? <TerminalOutput snapshot={live.outputs[node.id]} compact />
                      : !overview && live?.logs[node.id] ? <TerminalOutput snapshot={{ output: live.logs[node.id]!, sessionId: "" }} title="Log" compact /> : null}
                  </div>
                  {pins.inputs.map((pin) => <button key={`in-${pin.id}`} type="button" aria-label={`${label}: ${pin.label} (input)`} title={`${pin.label} · ${pin.type}`}
                    data-aw-pin="in" data-aw-pin-id={pin.id} data-aw-node={node.id}
                    className={`aw-pin aw-pin--in aw-pin-type--${cleanType(pin.type)}${fedPins.has(`${node.id}<${pin.id}`) ? " is-linked" : ""}`} style={{ top: layout.inputY[pin.id] }}
                    onPointerDown={(e) => startPinWire(e, node, "in", pin)} onPointerMove={onBoardPointerMove} onPointerUp={endPointer} onPointerCancel={endPointer} />)}
                  {pins.outputs.map((pin) => <button key={`out-${pin.id}`} type="button" aria-label={`${label}: ${pin.label} (output)`} title={`${pin.label} · ${pin.type}`}
                    data-aw-pin="out" data-aw-pin-id={pin.id} data-aw-node={node.id}
                    className={`aw-pin aw-pin--out aw-pin-type--${cleanType(pin.type)}${fedPins.has(`${node.id}>${pin.id}`) ? " is-linked" : ""}`} style={{ top: layout.outputY[pin.id] }}
                    onPointerDown={(e) => startPinWire(e, node, "out", pin)} onPointerMove={onBoardPointerMove} onPointerUp={endPointer} onPointerCancel={endPointer} />)}
                  {pins.exec && !isEndNode(node) && <button
                    type="button"
                    aria-label={`Connect from ${label}`}
                    data-aw-port="out"
                    className={`aw-port aw-port--out${outgoingIds.has(node.id) ? " is-linked" : ""}`}
                    data-aw-node={node.id}
                    onPointerDown={(e) => startWire(e, node, "out")}
                    onPointerMove={onBoardPointerMove}
                    onPointerUp={endPointer}
                    onPointerCancel={endPointer}
                  >{EXEC_PIN}</button>}
                </div>
              );
            })}
            {marquee ? <div className="aw-selection-box" aria-hidden="true" style={{ left: marquee.x, top: marquee.y, width: marquee.width, height: marquee.height }} /> : null}
    </>
  );
}
