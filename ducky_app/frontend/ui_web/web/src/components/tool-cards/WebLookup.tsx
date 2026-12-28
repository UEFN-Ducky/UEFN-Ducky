import { memo, useEffect, useMemo, useState, type MouseEvent } from "react";
import { getApi } from "../../hooks/usePanelApi";
import { isWebRoundTool } from "../../utils/agentActivity";
import type { ActivityItem } from "../../utils/chatMessageGroups";
import { assetUrl } from "../../remote/assetBase";
import { mediaToken } from "../../remote/remoteSocket";
import { unwrapCodingAgentTool } from "../../utils/unwrapCodingAgentTool";
import { answerSources, goOnMessage, isPublicSite, safeWebHref, webDate, webSteps, webStepText, type WebCall, type WebHit, type WebStep } from "../../utils/webLookup";
import { SWARM_CARD_EVENT } from "../tool-presenters/SwarmCard";

/** Icons side by side on the closed line. */
const ICONS_SHOWN = 5;
/** Hits listed under one search, and links under an answer, before "+ N more". */
const HITS_SHOWN = 8;
const SOURCES_SHOWN = 8;

/** The web lookups of a group, or null when it holds any other tool or none. */
export function webCallsOf(items: ActivityItem[]): WebCall[] | null {
  const calls: WebCall[] = [];
  for (const item of items) {
    if (item.kind !== "tool") continue;
    const tool = item.result?.tool ?? item.intent.tool;
    const rawArgs = item.result?.tool?.arguments ?? item.intent.tool?.arguments;
    const call = unwrapCodingAgentTool(tool?.name ?? "", rawArgs && typeof rawArgs === "object" ? (rawArgs as Record<string, unknown>) : {});
    if (!isWebRoundTool(call.name)) return null;
    const status = tool?.status ?? (item.result ? (item.result.role === "success" ? "success" : "error") : "pending");
    const result = item.result?.tool?.result ?? item.intent.tool?.result;
    calls.push({
      id: item.id,
      toolId: item.intent.tool?.id ?? item.result?.tool?.id,
      name: call.name,
      args: call.arguments,
      result: typeof result === "string" ? result : result ? JSON.stringify(result) : "",
      status: status === "pending" || status === "running" ? "running" : status === "cancelled" ? "cancelled" : status === "error" ? "error" : "success",
      cut: Boolean(item.result?.tool?.resultTruncated),
      rowId: item.result?.id,
    });
  }
  return calls.length ? calls : null;
}

/** Ducky fetches the icon itself (`files/site_icon.rs`): only it can tell a real one from the grey
 *  arrow DuckDuckGo sends with its 404. Signed like every tool picture, and inside the phone's scope. */
function iconUrl(site: string): string {
  const file = `site-icon/${site.toLowerCase()}.ico`;
  const token = mediaToken("tool-captures", file);
  return assetUrl(token ? `/tool-captures/~${token}/${file}` : `/tool-captures/${file}`);
}

/** A site's own small icon, or its first letter. A site that is not on the open web (localhost, an
 *  address) is never asked for. */
export const SiteIcon = memo(function SiteIcon({ site }: { site: string }) {
  const [failed, setFailed] = useState(false);
  if (failed || !isPublicSite(site)) {
    return <span className="web-site-icon web-site-icon--letter" aria-hidden="true">{(site[0] ?? "?").toUpperCase()}</span>;
  }
  return (
    <img
      className="web-site-icon"
      src={iconUrl(site)}
      alt=""
      loading="lazy"
      decoding="async"
      referrerPolicy="no-referrer"
      onError={() => setFailed(true)}
    />
  );
});

export function SiteIcons({ sites }: { sites: string[] }) {
  if (!sites.length) return null;
  return (
    <span className="web-site-icons" aria-hidden="true">
      {sites.slice(0, ICONS_SHOWN).map((site) => <SiteIcon key={site} site={site} />)}
    </span>
  );
}

function PageLink({ url, title }: { url: string; title: string }) {
  const href = safeWebHref(url);
  return href ? <a className="web-link" href={href} target="_blank" rel="noopener noreferrer">{title}</a> : <span className="web-link">{title}</span>;
}

const ON_THE_PC = "Open it on the PC where Ducky runs.";

/** The person's own click: the page comes to the front in the duckies' Browser window, whose
 *  profile the agent reads with. Empty when it opened, else why not. No other browser would do:
 *  a check passed there does not count for the agent. */
async function openPage(url: string): Promise<string> {
  const shown = await getApi()?.browser_pane_command?.("", "show_check", { url })?.catch(() => null);
  if (shown?.ok) return "";
  return !shown || shown.closed === "no_window" ? ON_THE_PC : "Ducky could not open this page.";
}

/** What was opened and told in each card, kept while the page lives: a card that scrolls away and
 *  comes back, or is closed and opened, never sends its message a second time. */
const ASKED = new Map<string, { opened: string[]; sent: string[] }>();

/** Pages that ask for a person, one line each; then one message of the person for all they opened. */
function Asks({ id, asks }: { id: string; asks: WebStep["asks"] }) {
  const [done, setDone] = useState(() => ASKED.get(id) ?? { opened: [], sent: [] });
  const [trouble, setTrouble] = useState<Record<string, string>>({});
  const keep = (next: typeof done) => {
    ASKED.set(id, next);
    setDone(next);
  };
  const open = async (url: string) => {
    const why = await openPage(url);
    setTrouble((had) => ({ ...had, [url]: why }));
    const now = ASKED.get(id) ?? { opened: [], sent: [] };
    if (!why && !now.opened.includes(url)) keep({ ...now, opened: [...now.opened, url] });
  };
  const goOn = (e: MouseEvent<HTMLElement>) => {
    const now = ASKED.get(id) ?? done;
    const said = goOnMessage(now.opened.filter((url) => !now.sent.includes(url)));
    if (!said) return;
    keep({ ...now, sent: now.opened });
    // The chat pane around the card sends it, as if typed in its composer.
    e.currentTarget.dispatchEvent(new CustomEvent(SWARM_CARD_EVENT, { detail: { action: "go-on", text: said }, bubbles: true }));
  };
  const waiting = done.opened.some((url) => !done.sent.includes(url));
  const next = waiting ? <button type="button" className="web-ask-open" onClick={goOn}>I clicked it, go on</button>
    : done.sent.length ? <span className="web-dim" role="status">Sent</span> : null;
  return (
    <div className="web-asks">
      {asks.map((ask, i) => (
        <div key={`${ask.url}-${i}`} className="web-ask">
          <span>{ask.say}</span>
          {!goOnMessage([ask.url]) ? null : !done.opened.includes(ask.url) ? (
            <button type="button" className="web-ask-open" onClick={() => void open(ask.url)}>Open the page</button>
          ) : asks.length === 1 ? next : <span className="web-dim">Opened</span>}
          {trouble[ask.url] ? <span className="web-ask-trouble" role="alert">{trouble[ask.url]}</span> : null}
        </div>
      ))}
      {asks.length > 1 && next ? <div className="web-ask">{next}</div> : null}
    </div>
  );
}

const askId = (step: WebStep) => [step.toolId, step.key, ...step.asks.map((a) => a.url)].join(" ");

/** Under a closed round: what waits for the person is never hidden behind a click. */
export function WebAsks({ steps }: { steps: WebStep[] }) {
  const waiting = steps.filter((step) => step.asks.length);
  if (!waiting.length) return null;
  return <div className="web-round-body web-steps">{waiting.map((step) => <Asks key={step.key} id={askId(step)} asks={step.asks} />)}</div>;
}

function Hits({ hits, more }: { hits: WebHit[]; more: boolean }) {
  const [all, setAll] = useState(false);
  const shown = all ? hits : hits.slice(0, HITS_SHOWN);
  return (
    <ul className="web-hits">
      {shown.map((hit, i) => (
        <li key={`${hit.url}-${i}`} className="web-hit">
          <SiteIcon site={hit.site} />
          <div className="web-hit-text">
            <div className="web-hit-head">
              <PageLink url={hit.url} title={hit.title} />
              <span className="web-dim">{[hit.site, webDate(hit.date)].filter(Boolean).join(" · ")}</span>
            </div>
            {hit.snippet ? <p className="web-lines">{hit.snippet}</p> : null}
          </div>
        </li>
      ))}
      {hits.length > shown.length ? (
        <li><button type="button" className="web-more" onClick={() => setAll(true)}>+ {hits.length - shown.length} more</button></li>
      ) : more ? <li className="web-dim">There were more results than are shown here.</li> : null}
    </ul>
  );
}

function Step({ step }: { step: WebStep }) {
  const head = webStepText(step);
  // Its own line already says the site: the title follows as the link to the page.
  const page = step.kind !== "search" && step.url ? step.title || step.url.replace(/^https?:\/\/(www\.)?/, "") : "";
  return (
    <div className={`web-step${step.kind !== "search" && step.site ? " web-step--page" : ""}`} data-tool-activity-id={step.toolId}>
      <div className="web-step-head">
        {step.kind !== "search" && step.site ? <SiteIcon site={step.site} /> : null}
        <span className="web-step-say">{head}</span>
        {page ? <PageLink url={step.url} title={page} /> : null}
        {step.pdf || step.date ? <span className="web-dim">{[step.pdf ? "PDF" : "", webDate(step.date)].filter(Boolean).join(" · ")}</span> : null}
      </div>
      {step.found.map((passage, i) => <p key={i} className="web-lines">{passage}</p>)}
      {step.text ? <p className="web-lines">{step.text}</p> : null}
      {step.message ? <p className={`web-lines${step.outcome === "failed" ? " web-lines--failed" : ""}`}>{step.message}</p> : null}
      {step.hits.length ? <Hits hits={step.hits} more={step.more} /> : null}
      {step.asks.length ? <Asks id={askId(step)} asks={step.asks} /> : null}
    </div>
  );
}

/** The searches and pages of a round, in the order they came. */
export function WebSteps({ steps }: { steps: WebStep[] }) {
  return <div className="web-steps">{steps.map((step) => <Step key={step.key} step={step} />)}</div>;
}

/** An opened round. A result the page holds only the head of is read whole from the saved chat. */
export function WebRoundBody({ calls, convId }: { calls: WebCall[]; convId: string }) {
  const [whole, setWhole] = useState<Record<string, string>>({});
  const cut = calls.filter((c) => c.cut && typeof c.rowId === "number" && whole[c.id] === undefined).map((c) => `${c.id}\n${String(c.rowId)}`).join("\t");
  useEffect(() => {
    if (!cut || !convId) return;
    let gone = false;
    for (const one of cut.split("\t")) {
      const [id, row] = one.split("\n") as [string, string];
      getApi()?.load_tool_result?.(convId, Number(row))
        .then((res) => {
          if (!gone && res?.ok && typeof res.result === "string") setWhole((had) => ({ ...had, [id]: res.result! }));
        })
        .catch(() => {});
    }
    return () => { gone = true; };
  }, [cut, convId]);
  const steps = useMemo(() => calls.flatMap((c) => webSteps(whole[c.id] === undefined ? c : { ...c, result: whole[c.id]!, cut: false })), [calls, whole]);
  return <WebSteps steps={steps} />;
}

/** The links an answer uses, as small chips under it. Only after a search or a page read. */
export function WebSources({ answer, items }: { answer: string; items: ActivityItem[] }) {
  const [all, setAll] = useState(false);
  const sources = useMemo(() => {
    const calls = items.flatMap((item) => webCallsOf([item]) ?? []);
    return calls.length ? answerSources(answer, calls.flatMap(webSteps).flatMap((s) => (s.url && s.title ? [...s.hits, { title: s.title, url: s.url, site: s.site, snippet: "", date: "" }] : s.hits))) : [];
  }, [answer, items]);
  if (!sources.length) return null;
  const shown = all ? sources : sources.slice(0, SOURCES_SHOWN);
  return (
    <div className="web-sources" role="group" aria-label="Sources">
      {shown.map((source) => (
        <a key={source.url} className="web-source" href={source.url} title={source.title} target="_blank" rel="noopener noreferrer">
          <SiteIcon site={source.site} />
          <span>{source.site}</span>
        </a>
      ))}
      {sources.length > shown.length ? (
        <button type="button" className="web-more" onClick={() => setAll(true)}>+ {sources.length - shown.length} more</button>
      ) : null}
    </div>
  );
}
