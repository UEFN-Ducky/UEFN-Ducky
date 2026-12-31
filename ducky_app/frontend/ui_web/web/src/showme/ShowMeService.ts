/**
 * Show me: take the user to one part of the app, highlight it and explain it in a popup
 * above it. Only the popup's close button ends it — no Esc, no click elsewhere, no timer,
 * no route change — so the user stays on that UI until they close it.
 *
 * It can have several steps: Back / Next walk them in the same popup (a step may move on
 * when the user clicks the highlighted thing), and the last one has a Close button.
 *
 * It shows the thing that was asked for or nothing. A target's own page is opened whatever page
 * came with it, it is looked for on that page only and only once the page is there, and what it
 * found goes back with the answer; what it can't find goes back with the closest settings.
 *
 * The AI plays it with `ducky_ui_show`; the chat card's Show me button plays it again.
 */
import { requestFocusGraph } from "../hooks/graphActivity";
import { openPanelRoute, type RouteResult } from "../navigation/openPanelRoute";
import { requestOpenWorkflowsTab } from "../navigation/openWorkflowsTab";
import { accessibleName, isShown, isTargetSpec, resolveTarget, revealTarget, runUiAction, searchTargets, targetKey, waitForTarget, waitForUiAction, type TargetQuery, type TargetSpec } from "../ui-targets/resolve";
import { SETTING_PREFIX, type SettingEntry } from "../ui-targets/settingsCatalog";
import { backToSettingsList, findSetting, findSettingNamed, findSettings, openInnerTab, pageOfTarget, SETTINGS_PAGE, settingsShown, waitForSettingsPage } from "../ui-targets/settingsTargets";

export interface ShowMeStep {
  /** One target, or several shown as one highlight (a group of nodes). */
  target: TargetSpec | TargetSpec[];
  title: string;
  body: string;
  /** Open this workflow first (targets like `workflows.node.<id>` are then selected). */
  workflow_id?: string;
  /** A panel route to open first (`settings.store`, `workflows`, `files`…). */
  navigate?: string;
  item_id?: string;
  /** A UI action to run first (`workflows.add_menu`, `files.reveal`…). */
  action?: { id: string; args?: Record<string, unknown> };
  /** Move to the next step when the user clicks the highlighted thing. */
  click?: boolean;
}

/** One step, or several in `steps` (the top-level fields are then the first step). */
export interface ShowMeRequest extends ShowMeStep {
  steps?: ShowMeStep[];
  /** Original ducky_ui_show arguments when this highlights another program's window. */
  windowSpotlight?: Record<string, unknown>;
}

export type ShowMePhase = "going" | "shown" | "missing";

export interface ShowMeState {
  /** The step on screen now (null when closed). */
  request: ShowMeStep | null;
  phase: ShowMePhase;
  /** Bumps on every step played, so the layer restarts its measuring. */
  key: number;
  /** Which step of how many (0-based; total 1 for a single Show me). */
  index: number;
  total: number;
}

export interface ShowMeResult {
  ok: boolean;
  shown: boolean;
  missing: boolean;
  target: string;
  steps?: number;
  closed?: boolean;
  error?: string;
  /** Why nothing was shown (always set when shown is false). */
  reason?: string;
  /** The name on what is highlighted now, and where it is: check it is what was meant. */
  found?: string;
  where?: string;
  /** Nothing was shown: the closest things there are, by id. */
  suggestions?: Array<{ id: string; label: string; where?: string }>;
}

export interface ShowMeOptions {
  /** Asked for by the AI: a first step that isn't there closes again (the AI hears it and tries
   *  another) instead of covering the app with a popup about nothing. */
  quiet?: boolean;
}

/** The Ducky window can't show anything while it is hidden or minimized. */
const HIDDEN_REASON = "the Ducky window is hidden or minimized";
const windowHidden = () => typeof document !== "undefined" && document.visibilityState === "hidden";

type Listener = (state: ShowMeState) => void;

const listeners = new Set<Listener>();
const CLOSED: ShowMeState = { request: null, phase: "going", key: 0, index: 0, total: 0 };
let state: ShowMeState = { ...CLOSED };
let steps: ShowMeStep[] = [];
let closedWaiters: Array<() => void> = [];

function emit(): void {
  for (const l of listeners) {
    try {
      l(state);
    } catch {
      /* ignore subscriber errors */
    }
  }
}

export function subscribeShowMe(listener: Listener): () => void {
  listeners.add(listener);
  listener(state);
  return () => listeners.delete(listener);
}

export function getShowMeState(): ShowMeState {
  return state;
}

export function targetsOf(request: Pick<ShowMeStep, "target">): TargetSpec[] {
  const raw = Array.isArray(request.target) ? request.target : [request.target];
  return raw.filter(isTargetSpec);
}

function parseStep(raw: unknown): ShowMeStep | null {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const a = raw as Record<string, unknown>;
  const target = Array.isArray(a.target) ? a.target.filter(isTargetSpec) : isTargetSpec(a.target) ? a.target : null;
  if (!target || (Array.isArray(target) && !target.length)) return null;
  const title = String(a.title || "").trim();
  const body = String(a.body || "").trim();
  if (!title && !body) return null;
  const action = a.action && typeof a.action === "object" && !Array.isArray(a.action) && (a.action as { id?: unknown }).id
    ? { id: String((a.action as { id: unknown }).id), args: ((a.action as { args?: unknown }).args as Record<string, unknown>) || {} }
    : undefined;
  return {
    target: target as TargetSpec | TargetSpec[],
    title: title || body.slice(0, 60),
    body,
    workflow_id: String(a.workflow_id || "").trim() || undefined,
    navigate: String(a.navigate || "").trim() || undefined,
    item_id: String(a.item_id || "").trim() || undefined,
    action,
    ...(a.click === true ? { click: true } : {}),
  };
}

/** Read a request from tool arguments (the AI's call, or a chat card replaying it). */
export function parseShowMeRequest(raw: unknown): ShowMeRequest | null {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const a = raw as Record<string, unknown>;
  const list = Array.isArray(a.steps) ? a.steps.map(parseStep).filter((s): s is ShowMeStep => !!s) : [];
  const first = parseStep(a) ?? list[0] ?? null;
  if (!first) return null;
  // With steps, the top-level fields (when given) are the first step.
  const all = list.length ? (parseStep(a) ? [first, ...list] : list) : [];
  return all.length > 1 ? { ...first, steps: all } : first;
}

/** The steps a request plays (one for a single Show me). */
export function stepsOf(request: ShowMeRequest): ShowMeStep[] {
  return request.steps?.length ? request.steps : [request];
}

/** Workflow nodes named by the targets (`workflows.node.<id>`), to select them. */
function workflowNodes(targets: TargetSpec[]): string[] {
  return targets
    .map((t) => (typeof t === "string" ? t : t.id || ""))
    .filter((id) => id.startsWith("workflows.node."))
    .map((id) => id.slice("workflows.node.".length));
}

const wait = (ms: number) => new Promise<void>((r) => globalThis.setTimeout(r, ms));
let findTimeoutMs = 5000;
/** A page whose list is hidden behind one open item (a provider, a ducky) goes back to it after this. */
const LIST_AFTER_MS = 1200;

const asQuery = (spec: TargetSpec): TargetQuery => (typeof spec === "string" ? { id: spec } : spec);
const shownNow = (spec: TargetSpec) => {
  const el = resolveTarget(spec);
  return !!el && isShown(el);
};

/** Where a step really goes: its targets as they are looked for, and the page they are on. */
interface Plan {
  targets: TargetSpec[];
  navigate: string;
  item_id: string;
  setting: SettingEntry | null;
}

/** A step's page follows its target: agents name a setting right and its page wrong, or no page. */
function planStep(step: ShowMeStep): Plan {
  const targets = targetsOf(step);
  let navigate = step.navigate || "";
  let item_id = step.item_id || "";
  let setting: SettingEntry | null = null;
  const goTo = (page: { route: string; item_id?: string } | null) => {
    if (!page || step.workflow_id) return;
    const samePage = page.route === navigate || (navigate === "settings.mcp_plugins" && page.route === "settings.mcp");
    if (samePage && (item_id || !page.item_id)) return;
    navigate = page.route;
    item_id = page.item_id || "";
  };
  /** A setting has one place: the section that came with it doesn't count either. */
  const goToSetting = (found: SettingEntry) => {
    if (setting || step.workflow_id) return;
    setting = found;
    navigate = found.route;
    item_id = found.item_id || "";
  };
  const planned = targets.map((spec): TargetSpec => {
    const q = asQuery(spec);
    if (q.id) {
      const exact = q.id.startsWith(SETTING_PREFIX) ? findSetting(q.id) : null;
      if (exact) {
        goToSetting(exact);
      } else if (navigate ? navigate.startsWith("settings") && navigate !== "settings.tab" && !q.id.startsWith("settings.tab.") : !shownNow(spec)) {
        const page = pageOfTarget(q.id);
        if (!navigate || page?.route.startsWith("settings")) goTo(page);
      }
      return spec;
    }
    // A page's name is not a place to look in: its button holds nothing but that name.
    const within = q.within && asQuery(q.within).id?.startsWith("settings.tab.") ? undefined : q.within;
    if (within) return spec;
    // A setting by its name: its own row, on its own page. Only when Settings was asked for:
    // "Volume" in some panel that isn't open is not the Volume in Settings.
    if (navigate.startsWith("settings")) {
      const named = findSettingNamed(q.text || q.name || "", navigate === "settings.tab" ? "" : navigate);
      if (named && (navigate !== "settings.tab" || (named.route === "settings.tab" && named.item_id?.toLowerCase() === item_id.toLowerCase()))) {
        goToSetting(named);
        return named.id;
      }
    }
    return navigate.startsWith("settings") ? { ...q, within: undefined, root: SETTINGS_PAGE } : { ...q, within };
  });
  return { targets: planned, navigate, item_id, setting };
}

/** The closest things there are to what wasn't found. */
function suggest(step: ShowMeStep): NonNullable<ShowMeResult["suggestions"]> {
  const q = asQuery(targetsOf(step)[0] ?? "");
  const words = (q.text || q.name || (q.id || "").replace(/^settings\.(tab|item)?\.?/, "").replace(/[._-]+/g, " ")).trim();
  const out: NonNullable<ShowMeResult["suggestions"]> = [];
  for (const s of [...findSettings(words, 4), ...findSettings(step.title, 3)]) {
    if (!out.some((o) => o.id === s.id)) out.push({ id: s.id, label: s.label, where: s.where });
  }
  for (const t of searchTargets("", words, true).slice(0, 3)) out.push({ id: t.id, label: t.label });
  return out.slice(0, 6);
}

/** The open dialog that covers `el`, if any: ringing something under it shows the dialog instead. */
function dialogOver(el: HTMLElement): string {
  const box = el.getBoundingClientRect();
  const at = document.elementsFromPoint?.(box.left + box.width / 2, box.top + box.height / 2) ?? [];
  const top = at.find((hit) => !hit.closest(".showme-overlay"));
  const dialog = top && top !== el && !el.contains(top) ? top.closest("[role='dialog'], [role='alertdialog'], [aria-modal='true']") : null;
  return dialog && !dialog.contains(el) ? accessibleName(dialog).slice(0, 60) || "a dialog" : "";
}

/** Go there, highlight, explain. Resolves once the first step is on screen (or can't be found). */
export async function playShowMe(request: ShowMeRequest, options: ShowMeOptions = {}): Promise<ShowMeResult> {
  const list = stepsOf(request);
  if (!targetsOf(list[0]).length) return { ok: false, shown: false, missing: true, target: "", error: "no target", reason: "no target" };
  // A new Show me replaces the one on screen (its waiter hears it closed).
  if (state.request) settleClosed();
  steps = list;
  const out = await playStep(0, options.quiet === true);
  return { ...out, steps: list.length };
}

async function playStep(index: number, quiet = false): Promise<ShowMeResult> {
  const step = steps[index];
  const asked = step ? targetsOf(step) : [];
  const key = asked.map(targetKey).join(", ");
  if (!step || !asked.length) return { ok: false, shown: false, missing: true, target: key, error: "no target", reason: "no target" };
  const { targets, navigate, item_id, setting } = planStep(step);
  const where = navigate || (step.workflow_id ? `workflow ${step.workflow_id}` : "the current view");
  const replaced = { ok: true, shown: false, missing: false, target: key, reason: "replaced by a newer Show me before it showed" };
  let routeError = "";
  // The layer looks for the same targets in the same place as this does.
  state = { request: { ...step, target: targets }, phase: "going", key: state.key + 1, index, total: steps.length };
  const myKey = state.key;
  emit();
  let opened: RouteResult | undefined;
  try {
    if (navigate) {
      opened = openPanelRoute(navigate, item_id);
      if (opened && opened.ok === false) routeError = `route ${navigate} didn't open${opened.error ? `: ${opened.error}` : ""}`;
      else if (opened?.tab && !(await waitForSettingsPage(opened, findTimeoutMs)) && settingsShown()) {
        routeError = `Settings didn't open ${setting?.where || opened.tab}: it may be asking about unsaved changes, or that page isn't there`;
      }
      if (setting && openInnerTab(setting)) await wait(100);
    }
    if (step.workflow_id) {
      const nodes = workflowNodes(targets);
      requestOpenWorkflowsTab();
      requestFocusGraph(step.workflow_id, nodes.length ? { nodes, select: true } : {});
    }
    if (navigate || step.workflow_id) await wait(250);
    if (step.action?.id) {
      // The view that has it may still be opening.
      await waitForUiAction(step.action.id, Math.min(findTimeoutMs, 4000));
      const done = await runUiAction(step.action.id, step.action.args || {});
      if (!done.ok) routeError ||= `the action ${step.action.id} didn't run: ${done.error}`;
      await wait(150);
    }
    // Found = on screen (or just scrolled away); something mounted in a hidden layer is not.
    const look = async (ms: number) => (await Promise.all(targets.map((t) => waitForTarget(t, ms)))).map((el) => (el && isShown(el) ? el : null));
    let found = await look(opened?.tab ? Math.min(LIST_AFTER_MS, findTimeoutMs) : findTimeoutMs);
    if (!found.some(Boolean) && opened?.tab && state.key === myKey) {
      if (!item_id || setting) backToSettingsList(opened);
      found = await look(findTimeoutMs);
    }
    if (state.key !== myKey) return replaced;
    if (found.some(Boolean)) {
      await revealTarget(targets[found.findIndex(Boolean)]);
      await wait(step.workflow_id ? 450 : 200);  // let a canvas glide land before the ring settles
    }
    if (state.key !== myKey) return replaced;
    const first = found.find(Boolean);
    const covered = first ? dialogOver(first) : "";
    const missing = !first || !!covered;
    if (missing && quiet) closeShowMe();
    else {
      state = { ...state, phase: missing ? "missing" : "shown" };
      emit();
    }
    if (!missing) {
      const name = accessibleName(first!);
      return {
        ok: true, shown: true, missing, target: key, found: name.length > 80 ? `${name.slice(0, 79)}…` : name,
        ...(setting ? { where: setting.where } : navigate ? { where: navigate } : {}),
        ...(routeError ? { reason: routeError } : {}),
      };
    }
    const reason = windowHidden() ? HIDDEN_REASON : covered ? `“${covered}” is open on top of ${key}: close it first` : routeError || `${key} not found on ${where}`;
    const suggestions = covered ? [] : suggest(step);
    return { ok: true, shown: false, missing, target: key, reason, ...(suggestions.length ? { suggestions } : {}) };
  } catch (err) {
    if (state.key === myKey) {
      if (quiet) closeShowMe();
      else {
        state = { ...state, phase: "missing" };
        emit();
      }
    }
    const error = err instanceof Error ? err.message : String(err);
    return { ok: false, shown: false, missing: true, target: key, error, reason: routeError || error };
  }
}

/** Next step (nothing on the last one: Close ends it). */
export function nextShowMe(): void {
  if (state.request && state.index < steps.length - 1) void playStep(state.index + 1);
}

export function backShowMe(): void {
  if (state.request && state.index > 0) void playStep(state.index - 1);
}

function settleClosed(): void {
  const waiters = closedWaiters;
  closedWaiters = [];
  for (const w of waiters) w();
}

/** The close button — the only way out. */
export function closeShowMe(): void {
  if (!state.request) return;
  steps = [];
  state = { ...CLOSED, key: state.key + 1 };
  emit();
  settleClosed();
}

/** Resolves when the Show me on screen now is closed (or replaced). */
export function whenShowMeClosed(): Promise<void> {
  if (!state.request) return Promise.resolve();
  return new Promise((resolve) => closedWaiters.push(resolve));
}

/** Test helper. */
export function _resetShowMeForTests(findMs = 5000): void {
  findTimeoutMs = findMs;
  listeners.clear();
  closedWaiters = [];
  steps = [];
  state = { ...CLOSED };
}
