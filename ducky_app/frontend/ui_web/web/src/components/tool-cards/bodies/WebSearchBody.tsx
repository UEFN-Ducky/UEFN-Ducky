import { isWebRoundTool } from "../../../utils/agentActivity";
import { safeWebHref, webSteps } from "../../../utils/webLookup";
import type { ToolCardBodyProps } from "../toolCardTypes";
import { WebSteps } from "../WebLookup";

export { safeWebHref };

type WebRow = { title: string; url: string; snippet: string };
type WebImage = { title: string; url: string; thumb: string };
type VideoFrame = { t?: number; time?: string; media_url?: string };

type WebPayload = {
  ok?: boolean;
  error?: string;
  need_permission?: boolean;
  query?: string;
  title?: string;
  url?: string;
  excerpt?: string;
  text?: string;
  results?: WebRow[];
  sources?: WebRow[];
  images?: WebImage[];
  kind?: string;
  channel?: string;
  length?: string;
  frames?: VideoFrame[];
  sheet?: VideoFrame | null;
};

function parsePayload(resultText: string): WebPayload | null {
  const raw = (resultText || "").trim();
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw) as WebPayload;
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : null;
  } catch {
    // The chat transcript caps long tool text. Results sit before the page body,
    // so a cut inside "text" still leaves a readable card.
    const cut = raw.indexOf(',"text":');
    if (cut <= 0) return null;
    try {
      const parsed = JSON.parse(raw.slice(0, cut) + "}") as WebPayload;
      return parsed && typeof parsed === "object" ? parsed : null;
    } catch {
      return null;
    }
  }
}

/** Picture src for the chat card. https only — the card displays it, it is not saved. */
export function safeImageSrc(raw: string): string {
  const href = safeWebHref(raw);
  return href.startsWith("https:") ? href : "";
}

const CHAT_MEDIA = new RegExp(
  "^(?:http://127\\.0\\.0\\.1:\\d+)?/(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*"
  // The address may carry its signature (`~<32 hex>/`), as view_image gives it.
  + "(?:chat-attachments/(?:~[0-9a-f]{32}/)?[A-Za-z0-9._-]+|generated-images(?:/~[0-9a-f]{32})?)/[A-Za-z0-9._-]+$",
);

/** A file of this chat, or one agents made: served by Ducky itself, never a web address.
 *  Remote View rewrites the loopback origin to the phone panel's directory, so the
 *  same file also arrives as a same-origin path (`/…/chat-attachments/<chat>/<file>`). */
export function safeChatMediaSrc(raw: string): string {
  const text = (raw || "").trim();
  return CHAT_MEDIA.test(text) ? text : "";
}

function hostOf(href: string): string {
  try {
    return new URL(href).host;
  } catch {
    return "";
  }
}

function Picture({ image }: { image: WebImage }) {
  const src = safeImageSrc(image.thumb);
  const href = safeWebHref(image.url);
  if (!src) return null;
  const img = (
    <img
      className="tool-card-web-thumb"
      src={src}
      alt={image.title || ""}
      loading="lazy"
      referrerPolicy="no-referrer"
    />
  );
  if (!href) return img;
  return (
    <a className="tool-card-web-thumb-link" href={href} target="_blank" rel="noopener noreferrer">
      {img}
    </a>
  );
}

function ResultLink({ url, title }: { url: string; title: string }) {
  const href = safeWebHref(url);
  if (!href) return <span className="tool-card-web-title">{title}</span>;
  return (
    <a className="tool-card-web-link" href={href} target="_blank" rel="noopener noreferrer">
      {title}
    </a>
  );
}

/** A search or a page read: its pictures, then what it searched and read. */
function LookupBody({ toolName, args, resultText, isError }: ToolCardBodyProps) {
  const images = (parsePayload(resultText)?.images ?? []).filter((image) => safeImageSrc(String(image?.thumb || "")));
  const steps = webSteps({ id: "card", name: toolName, args, result: resultText, status: isError ? "error" : "success" })
    .map((step) => (images.length && step.outcome === "empty" ? { ...step, outcome: "ok" as const } : step));
  return (
    <div className="tool-card-web">
      {images.length ? (
        <div className="tool-card-web-images">
          {images.map((image, index) => <Picture key={`${image.thumb}-${index}`} image={image} />)}
        </div>
      ) : null}
      <WebSteps steps={steps} />
    </div>
  );
}

export function WebSearchBody(props: ToolCardBodyProps) {
  return isWebRoundTool(props.toolName) ? <LookupBody {...props} /> : <MediaBody {...props} />;
}

/** A video's frames, or what was found on GitHub. */
function MediaBody({
  args,
  resultText,
  isError,
}: ToolCardBodyProps) {
  const payload = parsePayload(resultText);
  const query = typeof args.query === "string" ? args.query.trim() : String(payload?.query || "").trim();
  const fetchUrl = typeof args.url === "string" ? args.url.trim() : "";
  const isFetch = Boolean(payload?.url && !Array.isArray(payload.results));
  const raw = (resultText || "").trim();
  const excerpt = String(payload?.excerpt || payload?.text || "").trim()
    || (!payload && raw !== query ? raw : "");

  if (payload?.need_permission) {
    return <div className="tool-card-web-note">Waiting for permission to search the web.</div>;
  }
  if (isError || payload?.ok === false) {
    const raw = (resultText || "").trim();
    const message = String(payload?.error || (payload ? "" : raw) || "Web lookup failed.").trim().slice(0, 400);
    return <div className="tool-card-web-note tool-card-web-note--error">{message}</div>;
  }

  const title = String(payload?.title || "").trim() || hostOf(safeWebHref(payload?.url || fetchUrl)) || "Page";
  const url = String(payload?.url || fetchUrl);
  const rows = Array.isArray(payload?.results) && payload.results.length ? payload.results
    : Array.isArray(payload?.sources) ? payload.sources : [];
  const images = (Array.isArray(payload?.images) ? payload.images : []).filter((image) =>
    safeImageSrc(String(image?.thumb || "")),
  );
  const frames = (Array.isArray(payload?.frames) ? payload.frames : []).filter((frame) =>
    safeChatMediaSrc(String(frame?.media_url || "")),
  );
  const sheetSrc = safeChatMediaSrc(String(payload?.sheet?.media_url || ""));
  const videoMeta = [payload?.channel, payload?.length].map((v) => String(v || "").trim()).filter(Boolean).join(" · ");
  return (
    <div className="tool-card-web">
      {isFetch ? <ResultLink url={url} title={title} /> : null}
      {videoMeta ? <div className="tool-card-web-host">{videoMeta}</div> : null}
      {sheetSrc ? <img className="tool-card-web-sheet" src={sheetSrc} alt="Contact sheet of the video" loading="lazy" /> : null}
      {frames.length > 0 ? (
        <div className="tool-card-web-images">
          {frames.map((frame, index) => (
            <figure key={`${frame.media_url}-${index}`} className="tool-card-web-frame">
              <img className="tool-card-web-thumb" src={safeChatMediaSrc(String(frame.media_url))} alt={`Frame at ${frame.time || ""}`} loading="lazy" />
              {frame.time ? <figcaption className="tool-card-web-host">{frame.time}</figcaption> : null}
            </figure>
          ))}
        </div>
      ) : null}
      {query && !isFetch ? (
        <div className="tool-card-web-query">
          Search query: <strong>{query}</strong>
        </div>
      ) : null}
      {images.length > 0 ? (
        <div className="tool-card-web-images">
          {images.map((image, index) => (
            <Picture key={`${image.thumb}-${index}`} image={image} />
          ))}
        </div>
      ) : null}
      {excerpt ? <p className="tool-card-web-snippet">{excerpt}</p> : null}
      {rows.length === 0 ? (
        !excerpt && images.length === 0 && frames.length === 0 ? (
          <div className="tool-card-web-note">
            {!isFetch && Array.isArray(payload?.results) ? "No results." : "It gave nothing back to show."}
          </div>
        ) : null
      ) : (
        <ul className="tool-card-web-list">
          {rows.map((row, index) => {
            const title = String(row?.title || "").trim();
            const url = String(row?.url || "").trim();
            const snippet = String(row?.snippet || "").trim();
            if (!title && !url) return null;
            return (
              <li key={`${url || title}-${index}`} className="tool-card-web-item">
                <ResultLink url={url} title={title || hostOf(safeWebHref(url)) || url} />
                {safeWebHref(url) ? <div className="tool-card-web-host">{hostOf(safeWebHref(url))}</div> : null}
                {snippet ? <p className="tool-card-web-snippet">{snippet}</p> : null}
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}
