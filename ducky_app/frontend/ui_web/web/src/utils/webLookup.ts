/**
 * What a chat shows of web lookups, read from the tool calls: which searches ran, which pages
 * were read, which sites they came from. Ducky's `web_search` / `web_fetch`, an agent's own
 * search (`{action: {type, query, url, pattern}}` or a list of links) and old saved chats all
 * end up as the same steps.
 */
import { parseToolResult } from "../components/tool-cards/toolView";

type Fields = Record<string, unknown>;

export interface WebHit {
  title: string;
  /** http(s) only, else empty. */
  url: string;
  site: string;
  snippet: string;
  date: string;
}

export interface WebCall {
  id: string;
  /** The tool call's id: a "show this call" request scrolls to its step. */
  toolId?: string;
  name: string;
  args: Fields;
  result: string;
  status: "running" | "success" | "error" | "cancelled";
  /** The page holds only the head of the result. */
  cut?: boolean;
  /** The saved row the whole result can be read from. */
  rowId?: unknown;
}

export interface WebStep {
  key: string;
  toolId?: string;
  kind: "search" | "read" | "find";
  /** What was searched for, or looked for on the page. */
  words: string;
  url: string;
  site: string;
  title: string;
  /** What was read is a PDF, not a page. */
  pdf: boolean;
  date: string;
  /** A few lines of the page or answer, never its whole text. */
  text: string;
  found: string[];
  hits: WebHit[];
  /** The list of hits was cut: there are more than these. */
  more: boolean;
  /** `unknown`: it ended, and the agent did not say what it found. */
  outcome: "running" | "ok" | "empty" | "unknown" | "failed" | "stopped" | "asking";
  message: string;
  /** Pages that ask for a person: the sentence, and the page to open. */
  asks: Array<{ url: string; site: string; say: string }>;
}

const TEXT_MAX = 300;

const text = (v: unknown): string => (typeof v === "string" ? v.trim() : "");
const fields = (v: unknown): Fields => (v && typeof v === "object" && !Array.isArray(v) ? (v as Fields) : {});
const rows = (v: unknown): Fields[] => (Array.isArray(v) ? v.filter((r) => r && typeof r === "object").map(fields) : []);

function short(value: string, max = TEXT_MAX): string {
  const line = value.slice(0, max * 4).replace(/\s+/g, " ").trim();
  return line.length > max ? `${line.slice(0, max - 1).trimEnd()}…` : line;
}

/** Only http(s) links. Anything else is plain text. */
export function safeWebHref(raw: string): string {
  const value = (raw || "").trim();
  if (!value || /\s/.test(value)) return "";
  try {
    const url = new URL(value);
    if (url.protocol !== "https:" && url.protocol !== "http:") return "";
    if (url.username || url.password) return "";
    return url.toString();
  } catch {
    return "";
  }
}

/** `https://www.epri.com/a` → `epri.com`. */
export function siteOf(url: string): string {
  const href = safeWebHref(url);
  return href ? new URL(href).hostname.replace(/^www\./, "") : "";
}

/** A site on the open web: its icon may be asked for, and it can be a source. */
export function isPublicSite(site: string): boolean {
  return /^(?:[a-z0-9_-]+\.)+[a-z][a-z0-9-]+$/i.test(site) && !/\.(?:local|localhost|internal|lan|home|test)$/i.test(site);
}

/** The JSON value that starts at `from`; of a cut text, everything before the cut. */
export function readJson(source: string, from = 0): { value: unknown; cut: boolean } | null {
  const open: string[] = [];
  let quoted = false;
  let last = -1;
  let ends = "";
  const parse = (json: string, cut: boolean) => {
    try {
      return { value: JSON.parse(json) as unknown, cut };
    } catch {
      return null;
    }
  };
  for (let i = from; i < source.length; i++) {
    const c = source[i]!;
    if (quoted) {
      if (c === "\\") i++;
      else if (c === '"') quoted = false;
    } else if (c === '"') quoted = true;
    else if (c === "{" || c === "[") open.push(c === "{" ? "}" : "]");
    else if (c === "}" || c === "]") {
      open.pop();
      if (!open.length) return parse(source.slice(from, i + 1), false);
    } else if (c === "," && open.length) {
      last = i;
      ends = [...open].reverse().join("");
    }
  }
  return last > from ? parse(source.slice(from, last) + ends, true) : null;
}

/** The result's fields. `raw` is set when it is plain text instead. */
function readResult(result: string): { payload: Fields; cut: boolean; raw: string } {
  const source = result.trim();
  if (!source) return { payload: {}, cut: false, raw: "" };
  let value = parseToolResult(source);
  let cut = false;
  if (value === null && /^[[{]/.test(source)) {
    const read = readJson(source);
    value = read?.value ?? {};
    cut = true;
  }
  if (Array.isArray(value)) return { payload: { results: value }, cut, raw: "" };
  if (value && typeof value === "object") {
    let payload = fields(value);
    // Ducky's own AI keeps a tool's answer in an envelope: {ok, data}.
    const inner = typeof payload.data === "string" ? fields(readJson(payload.data)?.value) : fields(payload.data);
    if (Object.keys(inner).length) payload = { ...payload, ...inner };
    return { payload, cut, raw: "" };
  }
  const plain = typeof value === "string" ? value : source;
  // Claude Code's own search: a sentence, then `Links: [{"title", "url"}, …]`.
  const at = /\bLinks:\s*(?=\[)/.exec(plain);
  if (at) {
    const links = readJson(plain, at.index + at[0].length);
    if (links) return { payload: { results: links.value }, cut: links.cut, raw: "" };
  }
  return { payload: {}, cut: false, raw: plain };
}

function hitOf(row: Fields): WebHit & { query: string } {
  const url = safeWebHref(text(row.url) || text(row.link));
  const site = siteOf(url) || text(row.site);
  return { title: short(text(row.title), 200) || site || url, url, site, snippet: short(text(row.snippet)), date: text(row.date), query: text(row.query) };
}

function hitsOf(payload: Fields): Array<WebHit & { query: string }> {
  const list = [payload.results, payload.sources, payload.links].map(rows).find((r) => r.length) ?? [];
  return list.map(hitOf).filter((hit) => hit.title);
}

function asksOf(payload: Fields, url: string): WebStep["asks"] {
  const need = payload.needs_person;
  if (!need) return [];
  // One, a list, or one with the others in `more`: each site is a line of the same card.
  const list = (Array.isArray(need) ? need : [need]).flatMap((one) => [one, ...rows(fields(one).more)]);
  return list.map((one, i) => {
    const page = safeWebHref(text(fields(one).url) || (i === 0 ? url : ""));
    const site = siteOf(page);
    const say = text(fields(one).say) || text(one) || text(payload.note) || `${site || "This page"} wants to know that a person is there.`;
    return { url: page, site, say: short(say) };
  });
}

/** The person's message once they clicked on these pages. It names each site from its checked link,
 *  and only one written in plain host letters: no page puts its own words in the person's mouth. */
export function goOnMessage(urls: string[]): string {
  const sites = [...new Set(urls.map(siteOf).filter((site) => /^[a-z0-9._-]{1,100}$/i.test(site)))];
  if (!sites.length) return "";
  const names = sites.length === 1 ? sites[0] : `${sites.slice(0, -1).join(", ")} and ${sites[sites.length - 1]}`;
  return sites.length === 1 ? `${names} is open now. Read it and go on.` : `${names} are open now. Read them and go on.`;
}

/** `span length site:epri.com` → the words, and the site they were looked for on. */
export function splitSite(query: string): { words: string; site: string } {
  const at = /(?:^|\s)site:(\S+)/i.exec(query);
  if (!at) return { words: query.trim(), site: "" };
  return { words: query.replace(at[0], " ").replace(/\s+/g, " ").trim(), site: at[1]!.replace(/^(?:https?:\/\/)?(?:www\.)?/i, "").replace(/\/.*$/, "") };
}

interface WebAsk {
  kind: WebStep["kind"];
  queries: string[];
  pattern: string;
  url: string;
}

/** What a call asks for, from its arguments alone. */
export function webAsk(name: string, args: Fields): WebAsk {
  const action = fields(args.action);
  const type = text(action.type);
  const url = text(args.url) || text(action.url);
  const pattern = text(args.find) || text(args.pattern) || text(action.pattern);
  const kind = type === "find_in_page" || (name === "web_fetch" && pattern) ? "find"
    : type === "open_page" || (name === "web_fetch" && type !== "search") ? "read" : "search";
  const many = [args.queries, action.queries].map((v) => (Array.isArray(v) ? v.map(text).filter(Boolean) : [])).find((v) => v.length);
  const one = text(args.query) || text(action.query);
  return { kind, queries: many ?? (one ? [one] : []), pattern, url };
}

/** Why a page was not read, for a person: the tool answers with the bare number (`http 403`). */
function plainError(error: string): string {
  const code = /^http (\d{3})$/i.exec(error)?.[1];
  if (!code) return error;
  if (code === "404" || code === "410") return "This page is not there any more.";
  return ["401", "403", "429", "451"].includes(code) ? "This site does not let Ducky read the page." : `The site answered with an error (${code}).`;
}

/** One call as its steps: a search tool that asked several questions gives one step for each. */
export function webSteps(call: WebCall): WebStep[] {
  const ask = webAsk(call.name, call.args);
  const { payload, cut, raw } = readResult(call.result);
  const url = safeWebHref(text(payload.url) || ask.url);
  const kind = ask.kind === "search" && !ask.queries.length && url && !Array.isArray(payload.results) ? "read" : ask.kind;
  const step = (more: Partial<WebStep>): WebStep => ({
    key: call.id, toolId: call.toolId, kind, words: "", url, site: siteOf(url), title: "", pdf: false, date: "", text: "",
    found: [], hits: [], more: false, outcome: "ok", message: "", asks: [], ...more,
  });
  const words = kind === "search" ? ask.queries.join(" · ") || text(payload.query) : ask.pattern;
  if (call.status === "running") return [step({ words, outcome: "running" })];
  if (call.status === "cancelled") return [step({ words, outcome: "stopped", message: "Stopped before it was done." })];
  if (payload.need_permission) return [step({ words, outcome: "asking", message: "Waiting for your permission to search the web." })];
  const asks = asksOf(payload, url);
  const refused = call.status === "error" || payload.ok === false;
  if (refused && !asks.length) {
    return [step({ words, outcome: "failed", message: short(plainError(text(payload.error)) || raw || (kind === "search" ? "The search did not work." : "The page could not be read.")) })];
  }
  const note = text(payload.note);
  // An agent's own search may answer with nothing but its question: that says nothing about hits.
  // A page's headings come as `## Name`: on one line the marks are only noise.
  const said = short((text(payload.excerpt) || text(payload.text) || (raw !== words ? raw : "")).slice(0, TEXT_MAX * 4).replace(/(^|\s)#{1,6}(?=\s)/g, "$1"));

  if (kind !== "search") {
    const found = rows(payload.found).map((f) => {
      const words = [text(f.heading), text(f.text)].filter(Boolean).join(": ");
      return words && short(typeof f.page === "number" ? `Page ${f.page} · ${words}` : words);
    }).filter(Boolean).slice(0, 5);
    const empty = kind === "find" && Array.isArray(payload.found) && !found.length;
    return [step({
      words, found, title: short(text(payload.title), 200), pdf: text(payload.how) === "pdf", date: text(payload.date), text: found.length ? "" : said,
      site: siteOf(url) || text(payload.site), asks, outcome: asks.length ? "failed" : empty ? "empty" : "ok", message: asks.length ? "" : short(note),
    })];
  }

  const hits = hitsOf(payload);
  const told = Array.isArray(payload.results);
  const searches = rows(payload.searches).filter((s) => text(s.query));
  if (searches.length > 1 || (searches.length && !hits.length)) {
    return searches.map((s, i): WebStep => {
      const query = text(s.query);
      const mine = hits.filter((hit) => hit.query === query || (!hit.query && i === 0));
      const empty = !mine.length && !cut && !Number(s.count);
      return step({
        key: `${call.id}-${i}`, words: query, hits: mine, more: cut, asks: i === 0 ? asks : [],
        outcome: s.blocked && !mine.length ? "failed" : empty ? "empty" : "ok",
        message: s.blocked && !mine.length ? "The search site did not answer this one." : i === 0 && !mine.length ? short(note) : "",
      });
    });
  }
  if (!hits.length && !said && ask.queries.length > 1) {
    return ask.queries.map((query, i) => step({ key: `${call.id}-${i}`, words: query, outcome: told && !cut ? "empty" : "unknown", asks: i === 0 ? asks : [] }));
  }
  return [step({
    // Ducky's own `text` repeats its results; an agent's own search says something in it.
    words, hits, more: cut, asks, text: hits.length && told ? "" : said,
    outcome: hits.length || said ? "ok" : told && !cut ? "empty" : "unknown", message: hits.length ? "" : short(note),
  })];
}

/** A question with quotes of its own gets no second pair around it. */
const quoted = (words: string) => (words.includes('"') ? words : `"${words}"`);

/** A step in a few words: `Searched for "span length"`, `Read epri.com`, `No result on epri.com`. */
export function webStepText(step: Pick<WebStep, "kind" | "words" | "site" | "outcome">): string {
  const { kind, outcome } = step;
  const running = outcome === "running";
  if (kind === "search") {
    const { words, site } = splitSite(step.words);
    const on = site ? ` on ${site}` : "";
    if (outcome === "empty") return site ? `No result on ${site}${words ? ` for ${quoted(words)}` : ""}` : words ? `No result for ${quoted(words)}` : "No result";
    if (!words) return running ? `Searching${on || " the web"}` : `Searched${on || " the web"}`;
    return `${running ? "Searching" : "Searched"} for ${quoted(words)}${on}`;
  }
  const page = step.site || "a page";
  if (kind === "find") {
    const words = step.words ? quoted(step.words) : "a word";
    return outcome === "empty" ? `${words} is not on ${page}` : `${running ? "Looking" : "Looked"} for ${words} on ${page}`;
  }
  return running ? `Reading ${page}` : outcome === "failed" ? `Could not read ${page}` : `Read ${page}`;
}

/** The live line of a call that still runs, or has just ended; empty when it names nothing. */
export function webCallText(name: string, args: Fields, running: boolean): string {
  const ask = webAsk(name, args);
  const site = siteOf(ask.url);
  const words = ask.kind === "search" ? ask.queries[0] ?? "" : ask.pattern;
  if (ask.kind === "search" ? !words : !site) return "";
  const others = ask.kind === "search" ? ask.queries.length - 1 : 0;
  return webStepText({ kind: ask.kind, words: short(words, 80), site, outcome: running ? "running" : "ok" }) + (others > 0 ? ` and ${others} more` : "");
}

export interface WebRound {
  steps: WebStep[];
  /** The sites it came across, in the order they came. */
  sites: string[];
  label: string;
  /** `14 sites, 6 pages read`, or what it asked when nothing is known of the sites. */
  facts: string;
}

const count = (n: number, one: string, many = `${one}s`, plus = false) => `${n}${plus ? "+" : ""} ${n === 1 && !plus ? one : many}`;

/** Searches and pages that follow each other, as one line. */
export function webRound(calls: WebCall[]): WebRound {
  const steps = calls.flatMap(webSteps);
  const sites = [...new Set(steps.flatMap((s) => [...(s.kind === "search" || s.outcome === "failed" ? [] : [s.site]), ...s.hits.map((h) => h.site)]).filter(Boolean))];
  const running = [...steps].reverse().find((s) => s.outcome === "running");
  if (running) return { steps, sites, label: webStepText({ ...running, words: short(running.words, 80) }), facts: "" };
  const searches = steps.filter((s) => s.kind === "search");
  const pages = new Set(steps.filter((s) => s.kind !== "search" && s.outcome !== "failed" && s.outcome !== "stopped").map((s) => s.url || s.key)).size;
  if (steps.length && steps.every((s) => s.outcome === "asking")) return { steps, sites, label: steps[0]!.message, facts: "" };
  const failed = steps.length > 0 && steps.every((s) => s.outcome === "failed" || s.outcome === "stopped");
  const read = pages ? count(pages, "page read", "pages read") : "";
  if (!searches.length) {
    if (steps.length === 1 || failed) return { steps, sites, label: webStepText(steps[0]!), facts: [steps[0]?.pdf ? "PDF" : "", steps[0]?.title].filter(Boolean).join(" · ") };
    return { steps, sites, label: `Read ${count(pages, "page")}`, facts: count(sites.length, "site") };
  }
  const more = searches.some((s) => s.more);
  const known = searches.some((s) => s.hits.length);
  const asked = splitSite(searches[0]!.words).words;
  const facts = [
    known ? count(sites.length, "site", "sites", more)
      : failed ? "it did not work"
      : searches.every((s) => s.outcome === "empty") ? "no result"
      : asked ? quoted(short(asked, 80)) : "",
    read,
  ].filter(Boolean).join(", ");
  return { steps, sites, label: "Searched the web", facts };
}

export interface WebSource {
  url: string;
  site: string;
  title: string;
}

/** The links an answer uses, each once, in the order it uses them. */
export function answerSources(answer: string, hits: WebHit[] = []): WebSource[] {
  const prose = answer.replace(/```[\s\S]*?(?:```|$)/g, " ").replace(/`[^`\n]*`/g, " ");
  const key = (url: string) => url.replace(/#.*$/, "").replace(/\/$/, "");
  const titles = new Map(hits.map((hit) => [key(hit.url), hit.title]));
  const out = new Map<string, WebSource>();
  for (const m of prose.matchAll(/(?:\[([^\]\n]*)\]\(<?)?(https?:\/\/(?:[^\s()<>[\]"]|\([^\s()<>]*\))+)/gi)) {
    const url = safeWebHref(m[2]!.replace(/[.,;:!?'*_|]+$/, ""));
    const site = siteOf(url);
    if (!isPublicSite(site) || out.has(key(url))) continue;
    out.set(key(url), { url, site, title: titles.get(key(url)) || (m[1] ?? "").replace(/[*_]/g, "").trim() || url });
  }
  return [...out.values()];
}

/** `2026-05-04T…` as `May 4, 2026`; any other wording stays as it came. */
export function webDate(date: string): string {
  const day = /^(\d{4})-(\d{2})-(\d{2})/.exec(date);
  if (!day) return date.slice(0, 40);
  return new Date(Number(day[1]), Number(day[2]) - 1, Number(day[3])).toLocaleDateString([], { year: "numeric", month: "short", day: "numeric" });
}
