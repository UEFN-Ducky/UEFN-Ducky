/**
 * Find what a tour or the AI points at, and get it on screen.
 *
 * A target is one of:
 * - a registry id (`workflows.toolbar.run`), tagged with `useUiTarget` / `targetRef`;
 * - a dynamic id a view resolves (`workflows.pin.<node>.in.<pin>`, `files.item.<path>`);
 * - a role + accessible name (`{role: "button", name: "Save", within: "workflows.details"}`),
 *   so anything with a label can be shown without new code.
 *
 * Views register resolvers for their id prefixes (find + reveal) and named UI actions that
 * get the screen ready first (`workflows.open`, `workflows.select`, …).
 */
import { getTargetElement, listTargets } from "./registry";

export interface TargetQuery {
  id?: string;
  role?: string;
  name?: string;
  text?: string;
  /** Look only inside this target (an id or another query). */
  within?: TargetSpec;
  /** Look only inside this part of the page (a CSS selector): the view Show me just opened. */
  root?: string;
  /** Which match when several fit (0 = first visible). */
  nth?: number;
}

export type TargetSpec = string | TargetQuery;

export interface TargetResolver {
  find?: (id: string) => HTMLElement | null;
  /** Bring it into sight: open its folder, glide the canvas, scroll. */
  reveal?: (id: string) => void | Promise<void>;
}

const resolvers = new Map<string, TargetResolver>();

/** Handle every id starting with `prefix` (longest prefix wins). */
export function registerTargetResolver(prefix: string, resolver: TargetResolver): () => void {
  resolvers.set(prefix, resolver);
  return () => {
    if (resolvers.get(prefix) === resolver) resolvers.delete(prefix);
  };
}

function resolverFor(id: string): TargetResolver | null {
  let best = "";
  for (const prefix of resolvers.keys()) {
    if (id.startsWith(prefix) && prefix.length > best.length) best = prefix;
  }
  return best ? resolvers.get(best) ?? null : null;
}

const INTERACTIVE = "button, a[href], input, textarea, select, summary, [role], [tabindex], [contenteditable='true'], [aria-label], [title]";

/** The ARIA role of an element: explicit, else the one its tag implies. */
export function roleOf(el: Element): string {
  const explicit = (el.getAttribute("role") || "").trim().split(/\s+/)[0];
  if (explicit) return explicit;
  const tag = el.tagName.toLowerCase();
  if (tag === "button" || tag === "summary") return "button";
  if (tag === "a" && el.hasAttribute("href")) return "link";
  if (tag === "textarea") return "textbox";
  if (tag === "select") return "combobox";
  if (tag === "input") {
    const type = ((el as HTMLInputElement).type || "text").toLowerCase();
    if (type === "checkbox") return "checkbox";
    if (type === "radio") return "radio";
    if (type === "range") return "slider";
    if (type === "button" || type === "submit" || type === "reset") return "button";
    return "textbox";
  }
  if (/^h[1-6]$/.test(tag)) return "heading";
  if (tag === "img") return "img";
  if (tag === "li") return "listitem";
  if (tag === "aside") return "complementary";
  if (tag === "nav") return "navigation";
  if ((el as HTMLElement).isContentEditable) return "textbox";
  return "";
}

const squash = (text: string) => text.replace(/\s+/g, " ").trim();

/** CSS.escape, with a fallback where it's missing (tests). */
export function cssEscape(value: string): string {
  const css = (globalThis as { CSS?: { escape?: (v: string) => string } }).CSS;
  return css?.escape ? css.escape(value) : value.replace(/["\\\]\[]/g, "\\$&");
}

/** What a screen reader would call it: aria-label, labelledby, label, title, alt, text. */
export function accessibleName(el: Element): string {
  const aria = el.getAttribute("aria-label");
  if (aria && aria.trim()) return squash(aria);
  const labelledby = el.getAttribute("aria-labelledby");
  if (labelledby) {
    const text = labelledby.split(/\s+/).map((id) => document.getElementById(id)?.textContent || "").join(" ");
    if (text.trim()) return squash(text);
  }
  const id = el.getAttribute("id");
  if (id) {
    const label = document.querySelector(`label[for="${cssEscape(id)}"]`);
    if (label?.textContent?.trim()) return squash(label.textContent);
  }
  const text = squash(el.textContent || "");
  if (text) return text;
  const title = el.getAttribute("title") || el.getAttribute("alt") || el.getAttribute("placeholder") || "";
  return squash(title);
}

export function isShown(el: Element): boolean {
  if (el.closest("[inert]")) return false;
  const rect = el.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return false;
  // A layer faded out or hidden above it hides it too; its own style doesn't say so.
  const check = (el as { checkVisibility?: (o: Record<string, boolean>) => boolean }).checkVisibility;
  if (typeof check === "function" && !check.call(el, { opacityProperty: true, visibilityProperty: true })) return false;
  const style = window.getComputedStyle(el);
  return style.display !== "none" && style.visibility !== "hidden" && style.opacity !== "0";
}

/** The folded groups around `el` that hide it (its own group's title is never hidden). */
function closedFolds(el: Element): HTMLDetailsElement[] {
  const out: HTMLDetailsElement[] = [];
  for (let fold = el.closest("details"); fold; fold = fold.parentElement?.closest("details") ?? null) {
    if (!fold.open && !fold.querySelector(":scope > summary")?.contains(el)) out.push(fold);
  }
  return out;
}

/** Unfold every group that hides `el`: whether there was one. */
export function openFolds(el: Element): boolean {
  const closed = closedFolds(el);
  for (const fold of closed) fold.open = true;
  return closed.length > 0;
}

/** On screen, or one unfolded group away from it. */
const reachable = (el: Element) => isShown(el) || (closedFolds(el).length > 0 && !el.closest("[inert]"));

/** A switch is drawn by its track; the checkbox itself is one hidden pixel. Show its whole row. */
export function seenPart(el: HTMLElement): HTMLElement {
  if (!(el instanceof HTMLInputElement) || (el.type !== "checkbox" && el.type !== "radio")) return el;
  const box = el.getBoundingClientRect();
  if (box.width > 2 && box.height > 2 && isShown(el)) return el;
  const row = el.closest<HTMLElement>(".general-tab-toggle-row") ?? el.closest<HTMLElement>("label");
  return row ?? (el.id ? document.querySelector<HTMLElement>(`label[for="${cssEscape(el.id)}"]`) : null) ?? el;
}

/** What people said, not what the app is made of: a text search never points into it. */
const SAID = ".virtual-chat-message-list-root, .chat-composer, .showme-overlay, .walkthrough-overlay";

const asPattern = (text: string) => text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

/** How well `text` is `want`, both in lower case: 0 the same, 1 starts with it, 2 has it as whole words, -1 not. */
function fits(text: string, want: string): number {
  if (text === want) return 0;
  if (!text.includes(want)) return -1;
  const words = new RegExp(`(^|[^\\p{L}\\p{N}])${asPattern(want)}(?=$|[^\\p{L}\\p{N}])`, "u").exec(text);
  if (words) return words.index === 0 && text.startsWith(want) ? 1 : 2;
  return text.startsWith(want) ? 3 : -1;
}

/** The best of `rows` by fit, then on screen (or foldable) before hidden, then the shortest text. */
function best(rows: Array<{ el: HTMLElement; text: string; weight?: number }>, want: string, nth: number): HTMLElement | null {
  const ranked = rows.map((row) => ({ ...row, fit: fits(row.text, want) })).filter((row) => row.fit >= 0);
  for (const list of [ranked.filter((row) => reachable(row.el)), ranked]) {
    if (!list.length) continue;
    const top = Math.min(...list.map((row) => row.fit));
    const same = list.filter((row) => row.fit === top).sort((a, b) => (a.weight ?? 0) - (b.weight ?? 0) || a.text.length - b.text.length);
    return pick(same.map((row) => row.el), nth);
  }
  return null;
}

function pick(found: HTMLElement[], nth = 0): HTMLElement | null {
  const visible = found.filter(isShown);
  const pool = visible.length ? visible : found;
  return pool[Math.max(0, nth)] ?? null;
}

/** Best match by role and accessible name: exact, then starts with, then has it as whole words. */
export function findByRole(role: string, name: string, scope: ParentNode = document.body, nth = 0): HTMLElement | null {
  const want = squash(name).toLowerCase();
  const wantRole = role.trim().toLowerCase();
  const candidates = Array.from(scope.querySelectorAll<HTMLElement>(INTERACTIVE)).filter((el) => {
    if (el.closest(".showme-overlay, .walkthrough-overlay")) return false;
    if (scope === document.body && el.closest(".virtual-chat-message-list-root")) return false;
    return !wantRole || roleOf(el) === wantRole || (wantRole === "switch" && roleOf(el) === "checkbox");
  });
  if (!want) return pick(candidates, nth);
  return best(candidates.map((el) => ({ el, text: accessibleName(el).toLowerCase() })), want, nth);
}

/** A name on a control or a heading is meant before the same words in a sentence. */
const NAMES = "label, button, summary, h1, h2, h3, h4, h5, h6, [role='tab'], [role='button'], a[href]";

/** The smallest shown element whose own text matches; never what was said in a chat. */
export function findByText(text: string, scope: ParentNode = document.body, nth = 0): HTMLElement | null {
  const want = squash(text).toLowerCase();
  if (!want) return null;
  const skip = scope === document.body ? SAID : ".showme-overlay, .walkthrough-overlay";
  const text_ = (el: Element) => squash(el.textContent || "").toLowerCase();
  const hits = Array.from(scope.querySelectorAll<HTMLElement>("body *")).filter((el) => {
    if (el.closest(skip) || el.matches("script, style")) return false;
    if (!text_(el).includes(want)) return false;
    return !Array.from(el.children).some((child) => text_(child).includes(want));
  });
  return best(hits.map((el) => ({ el, text: text_(el), weight: el.closest(NAMES) ? 0 : 1 })), want, nth);
}

/** The part of the page a query looks in; null when it is not there (never the whole page then). */
function scopeOf(q: TargetQuery): ParentNode | null {
  if (q.within) return resolveTarget(q.within);
  if (!q.root) return document.body;
  const parts = Array.from(document.querySelectorAll<HTMLElement>(q.root));
  return parts.find(isShown) ?? parts[parts.length - 1] ?? null;
}

function asQuery(spec: TargetSpec): TargetQuery {
  return typeof spec === "string" ? { id: spec } : spec || {};
}

export function resolveTarget(spec: TargetSpec): HTMLElement | null {
  const q = asQuery(spec);
  const id = (q.id || "").trim();
  if (id) {
    const el = getTargetElement(id);
    if (el && el.isConnected && isShown(el)) return el;
    // Registered but out of sight (a layer slid away): the view may show it elsewhere.
    const other = resolverFor(id)?.find?.(id) ?? null;
    if (other) return other;
    return el && el.isConnected ? el : null;
  }
  const scope = scopeOf(q);
  if (!scope) return null;
  if (q.role || q.name) {
    const control = findByRole(q.role || "", q.name || "", scope, q.nth || 0);
    return control && seenPart(control);
  }
  if (q.text) return findByText(q.text, scope, q.nth || 0);
  return null;
}

/** A short stable name for a target: its id, or `role "name"`. */
export function targetKey(spec: TargetSpec): string {
  const q = asQuery(spec);
  if (q.id) return q.id;
  const inside = q.within ? ` in ${targetKey(q.within)}` : "";
  if (q.role || q.name) return `${q.role || "any"} "${q.name || ""}"${inside}`;
  return q.text ? `text "${q.text}"${inside}` : "";
}

/** True when the spec names something (an id, a role/name, or text). */
export function isTargetSpec(raw: unknown): raw is TargetSpec {
  if (typeof raw === "string") return !!raw.trim();
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return false;
  const q = raw as TargetQuery;
  return !!(q.id || q.role || q.name || q.text);
}

/** Bring a target into sight: the view's own reveal, else the canvas hook, else scroll. */
export async function revealTarget(spec: TargetSpec): Promise<void> {
  const q = asQuery(spec);
  const id = (q.id || "").trim();
  if (id) {
    const resolver = resolverFor(id);
    if (resolver?.reveal) {
      try {
        await resolver.reveal(id);
      } catch {
        /* still show it where it is */
      }
      return;
    }
    // A view can bring its own targets into sight (the Workflows canvas glides to a node).
    const reveal = new CustomEvent("ducky:ui-target-reveal", { detail: { id }, cancelable: true });
    if (!window.dispatchEvent(reveal)) return;
  }
  const el = resolveTarget(spec);
  if (el) openFolds(el);
  try {
    // In the middle, so a bar over the page's edge can't cover it; a tall part from its top.
    const tall = (el?.getBoundingClientRect().height ?? 0) > window.innerHeight * 0.7;
    el?.scrollIntoView({ block: tall ? "start" : "center", inline: "nearest", behavior: "smooth" });
  } catch {
    /* ignore */
  }
}

/** Wait until the target is on the page and shown (a view may still be opening). */
export async function waitForTarget(spec: TargetSpec, timeoutMs = 5000): Promise<HTMLElement | null> {
  const end = Date.now() + timeoutMs;
  for (;;) {
    const el = resolveTarget(spec);
    if (el && isShown(el)) return el;
    if (el) openFolds(el);  // in a folded group: it is there with the next look
    if (Date.now() >= end) return el;
    await new Promise((r) => globalThis.setTimeout(r, 100));
  }
}

// --------------------------------------------------------------------------- UI actions

export interface UiActionInfo {
  id: string;
  label: string;
  route: string;
}

type UiActionFn = (args: Record<string, unknown>) => void | Promise<void>;

const actions = new Map<string, { run: UiActionFn; label: string; route: string }>();

/** A named step that gets the screen ready (`workflows.open {id}`), for tours and Show me. */
export function registerUiAction(id: string, run: UiActionFn, meta: { label?: string; route?: string } = {}): () => void {
  const entry = { run, label: meta.label || id, route: meta.route || id.split(".")[0] };
  actions.set(id, entry);
  return () => {
    if (actions.get(id) === entry) actions.delete(id);
  };
}

/** Wait for a view to register an action (it mounts when its tab opens). */
export async function waitForUiAction(id: string, timeoutMs = 4000): Promise<boolean> {
  const end = Date.now() + timeoutMs;
  while (!actions.has(id) && Date.now() < end) await new Promise((r) => globalThis.setTimeout(r, 100));
  return actions.has(id);
}

export async function runUiAction(id: string, args: Record<string, unknown> = {}): Promise<{ ok: boolean; error?: string }> {
  const entry = actions.get(id);
  if (!entry) return { ok: false, error: `unknown action: ${id}` };
  try {
    await entry.run(args);
    return { ok: true };
  } catch (err) {
    return { ok: false, error: err instanceof Error ? err.message : String(err) };
  }
}

export function listUiActions(route = ""): UiActionInfo[] {
  const hint = route.trim();
  return [...actions.entries()]
    .filter(([id, a]) => !hint || a.route.startsWith(hint) || id.startsWith(hint))
    .map(([id, a]) => ({ id, label: a.label, route: a.route }))
    .sort((a, b) => a.id.localeCompare(b.id));
}

/** Registered targets matching a label/id search, shown ones first. */
export function searchTargets(route = "", query = "", visibleOnly = false) {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  const rows = listTargets(route).filter((row) => {
    if (visibleOnly && !row.visible) return false;
    const hay = `${row.id} ${row.label}`.toLowerCase();
    return words.every((w) => hay.includes(w));
  });
  return rows.sort((a, b) => Number(b.visible) - Number(a.visible) || a.id.localeCompare(b.id));
}
