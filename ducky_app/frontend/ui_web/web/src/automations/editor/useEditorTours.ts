import { useEffect, useRef, type RefObject } from "react";
import type { AutomationDto, AutomationGraphGroupDto, AutomationNodeDto, WorkflowOwnersDto } from "../../types/panel";
import { requestOpenWorkflowsTab } from "../../navigation/openWorkflowsTab";
import { getTargetElement, registerTarget, unregisterTarget } from "../../ui-targets/registry";
import { cssEscape, registerTargetResolver, registerUiAction } from "../../ui-targets/resolve";
import { runAgentWalkthrough } from "../../walkthrough/agentWalkthrough";
import { startFirstOpenTour } from "../../walkthrough/firstOpen";
import { redoTour } from "../../walkthrough/WalkthroughService";
import { groupMembers } from "../workflowGroups";
import { LOCAL_OWNER } from "../WorkflowList";
import { buildWorkflowTour, setCurrentWorkflow, withOpenStep } from "../workflowTour";
import { WORKFLOWS_INTRO_TOUR_ID } from "../workflowsTours";

/** Tours and Show me in the workflow editor: what they can point at, open and select here. */
export function useEditorTours({ draft, byType, toolbarRef, listRef, openWorkflow, fitView, openAddMenu, createNew, groups, setSpawn, setSpawnFilter, setPickerOpen, setLogOpen, setSelectedNodeIds, setInspectorKey, setSelectedEdge, owners }: {
  draft: AutomationDto | null;
  byType: Map<string, AutomationNodeDto>;
  toolbarRef: RefObject<HTMLDivElement | null>;
  listRef: RefObject<HTMLElement | null>;
  openWorkflow: (id: string) => Promise<boolean>;
  fitView: (ids?: string[], inspectorOpen?: boolean) => void;
  openAddMenu: (button: HTMLElement) => void;
  createNew: (ownerId: string) => void;
  groups: AutomationGraphGroupDto[];
  setSpawn: (spawn: null) => void;
  setSpawnFilter: (query: string) => void;
  setPickerOpen: (open: boolean) => void;
  setLogOpen: (open: boolean) => void;
  setSelectedNodeIds: (ids: string[]) => void;
  setInspectorKey: (key: string) => void;
  setSelectedEdge: (index: null) => void;
  owners: WorkflowOwnersDto;
}) {
  // A walkthrough step on the canvas: glide to that node or group instead of scrolling.
  useEffect(() => {
    const onReveal = (event: Event) => {
      const id = String((event as CustomEvent<{ id?: string }>).detail?.id || "");
      if (!id.startsWith("workflows.")) return;
      event.preventDefault();  // never scrollIntoView inside the editor: it would shift the canvas
      const node = id.startsWith("workflows.node.") ? id.slice("workflows.node.".length)
        : id.startsWith("workflows.pin.") ? id.slice("workflows.pin.".length).split(".")[0] : "";
      const group = id.startsWith("workflows.group.") ? id.slice("workflows.group.".length) : "";
      const ids = node ? [node] : group ? groupMembers(groups, group) : [];
      if (ids.length) fitView(ids);
    };
    window.addEventListener("ducky:ui-target-reveal", onReveal);
    return () => window.removeEventListener("ducky:ui-target-reveal", onReveal);
  });

  // Walkthrough targets the dropdown triggers can't take a ref for.
  useEffect(() => {
    const bar = toolbarRef.current;
    const found: [string, Element | null | undefined, string][] = [
      ["workflows.list", listRef.current, "Workflows list"],
      ["workflows.toolbar.history", bar?.querySelector('[aria-label="History"]'), "History"],
      ["workflows.toolbar.move", bar?.querySelector('[aria-label="Move or copy"]'), "Move or copy"],
      ["workflows.toolbar.duplicate", bar?.querySelector('[aria-label="Duplicate"]'), "Duplicate"],
    ];
    for (const [id, el, label] of found) if (el instanceof HTMLElement) registerTarget(id, el, { route: "workflows", label, kind: "dropdown" });
    return () => { for (const [id] of found) unregisterTarget(id); };
  }, [draft?.id]);

  // The open workflow, for Tour this workflow and the AI's tour_workflow.
  useEffect(() => {
    setCurrentWorkflow(draft ? { id: draft.id, name: draft.name, graph: draft.graph, byType } : null);
  }, [draft, byType]);
  useEffect(() => () => setCurrentWorkflow(null), []);

  // The first time Workflows opens: its tour, once.
  useEffect(() => { void startFirstOpenTour(WORKFLOWS_INTRO_TOUR_ID); }, []);

  const startHelp = async (value: string) => {
    if (value !== "this") { await redoTour(value); return; }
    if (!draft) return;
    const steps = buildWorkflowTour(draft.graph, byType);
    if (steps.length) await runAgentWalkthrough(withOpenStep(steps, draft.id));
  };

  // Show me and tours: get the editor ready (open, select, menus) and find what only it can.
  const tourApi = useRef({ openWorkflow, fitView, openAddMenu, createNew, groups, setSpawn, setSpawnFilter, setPickerOpen, setLogOpen, setSelectedNodeIds, setInspectorKey, setSelectedEdge, draftId: draft?.id || "", owners });
  tourApi.current = { openWorkflow, fitView, openAddMenu, createNew, groups, setSpawn, setSpawnFilter, setPickerOpen, setLogOpen, setSelectedNodeIds, setInspectorKey, setSelectedEdge, draftId: draft?.id || "", owners };
  useEffect(() => {
    const api = () => tourApi.current;
    const sleep = (ms: number) => new Promise<void>((r) => window.setTimeout(r, ms));
    const waitOpen = async (id: string) => { for (let i = 0; i < 60 && api().draftId !== id; i++) await sleep(100); };
    const open = async (id: string) => {
      if (!id) return;
      requestOpenWorkflowsTab();
      if (api().draftId !== id) void api().openWorkflow(id);
      await waitOpen(id);
    };
    const css = cssEscape;
    const pinParts = (id: string) => {
      const [node, dir, ...pin] = id.slice("workflows.pin.".length).split(".");
      return { node, dir, pin: pin.join(".") };
    };
    const wireKey = (id: string) => id.slice("workflows.wire.".length);
    const wireNodes = (key: string) => key.split(":")[0].split(">").map((end) => end.split(".")[0]);
    const offs = [
      registerUiAction("workflows.open", (args) => open(String(args.id || "")), { label: "Open a workflow: {id}", route: "workflows" }),
      registerUiAction("workflows.select", async (args) => {
        await open(String(args.id || ""));
        const group = String(args.group_id || "");
        const ids = group ? groupMembers(api().groups, group) : Array.isArray(args.node_ids) ? args.node_ids.map(String) : [];
        if (!ids.length) return;
        api().setSelectedEdge(null);
        api().setSelectedNodeIds(ids);
        api().setInspectorKey(group ? `group:${group}` : `node:${ids[0]}`);
        api().fitView(ids, true);
      }, { label: "Select nodes: {node_ids} or {group_id} (and {id} to open the workflow)", route: "workflows" }),
      registerUiAction("workflows.add_menu", async (args) => {
        const button = getTargetElement("workflows.add");
        if (button) api().openAddMenu(button);
        if (args.query) { await sleep(50); api().setSpawnFilter(String(args.query)); }
      }, { label: "Open the add-node menu: {query}", route: "workflows" }),
      registerUiAction("workflows.templates", async (args) => {
        api().createNew((api().owners.owners || []).find((owner) => !owner.readOnly)?.id || LOCAL_OWNER.id);
        if (args.shelf) { await sleep(80); window.dispatchEvent(new CustomEvent("ducky:templates-shelf", { detail: { shelf: String(args.shelf) } })); }
      }, { label: "Open New workflow (templates): {shelf}", route: "workflows" }),
      registerUiAction("workflows.close_overlays", () => { api().setSpawn(null); api().setPickerOpen(false); }, { label: "Close the add-node menu and the template picker", route: "workflows" }),
      registerUiAction("workflows.log", (args) => api().setLogOpen(args.open !== false), { label: "Open the run log", route: "workflows" }),
      registerTargetResolver("workflows.pin.", {
        find: (id) => {
          const { node, dir, pin } = pinParts(id);
          return document.querySelector<HTMLElement>(`[data-aw-node="${css(node)}"][data-aw-pin="${css(dir)}"][data-aw-pin-id="${css(pin)}"]`);
        },
        reveal: (id) => api().fitView([pinParts(id).node]),
      }),
      registerTargetResolver("workflows.wire.", {
        find: (id) => {
          const key = wireKey(id);
          const g = document.querySelector(`[data-aw-wire="${css(key)}"]`)
            ?? Array.from(document.querySelectorAll("[data-aw-wire]")).find((el) => (el.getAttribute("data-aw-wire") || "").split(":")[0] === key.split(":")[0]);
          return (g?.querySelector(".aw-wire") as unknown as HTMLElement | null) ?? null;
        },
        reveal: (id) => api().fitView(wireNodes(wireKey(id))),
      }),
      registerTargetResolver("workflows.details.field.", {
        find: (id) => document.querySelector<HTMLElement>(`.aw-inspector [data-aw-field="${css(id.slice("workflows.details.field.".length))}"]`),
      }),
      registerTargetResolver("workflows.log.step.", {
        find: (id) => document.querySelector<HTMLElement>(`.aw-log-dock [data-aw-log-node="${css(id.slice("workflows.log.step.".length))}"]`),
        reveal: async (id) => {
          api().setLogOpen(true);
          await sleep(200);
          document.querySelector(`.aw-log-dock [data-aw-log-node="${css(id.slice("workflows.log.step.".length))}"]`)?.scrollIntoView({ block: "nearest" });
        },
      }),
    ];
    return () => offs.forEach((off) => off());
  }, []);

  return { startHelp };
}
