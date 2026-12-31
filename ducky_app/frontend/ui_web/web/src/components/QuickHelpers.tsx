import { memo, useCallback, useEffect, useLayoutEffect, useRef, useState, type SyntheticEvent } from "react";
import { createPortal } from "react-dom";
import { formatElapsedMs } from "../hooks/chatTurnTimer";
import { useQuickHelpers } from "../hooks/quickHelpers";
import { getApi } from "../hooks/usePanelApi";
import { requestOpenChatTab } from "../navigation/openChatReference";
import { menuPosition, type MenuPos } from "../terminal/ChatTerminalsButton";
import "../theme/styles/quick-helpers.css";
import type { QuickHelperDto, QuickHelperStep } from "../types/panel";
import type { OpenFileHandler } from "../types/richContent";
import { humanToolLabel, toolCardDetail } from "../utils/agentActivity";
import { fmtCompactTokens } from "../utils/contextFormat";
import { formatSeconds } from "../utils/format";
import { useNow } from "../utils/sharedClock";
import { popOrigin, useDropdownDismiss, useMenuPop } from "./DropdownPanel";
import { shortModelLabel } from "./groupMemberHover";
import { RichContentRenderer } from "./rich-content/RichContentRenderer";

const MENU_WIDTH = 360;

const ENDED: Record<Exclude<QuickHelperDto["state"], "working">, string> = {
  done: "Done",
  partial: "Reached its step limit and answered with what it had",
  stopped: "Stopped",
  failed: "Failed",
};

/** What a step does, for the tools a helper has (the Anthropic plugin's `quick_helper.py`). */
const STEP_WORDS: Record<string, string> = {
  workspace_find: "Finding files",
  workspace_search: "Searching for",
  workspace_file_outline: "Skimming",
  workspace_read_file: "Reading",
  workspace_read_files: "Reading",
  workspace_tree: "Looking through",
  workspace_git: "Checking git",
  ducky_read_tool_spill: "Reading a long result",
  skill_search: "Searching the skills for",
  skill_read_subskill: "Reading the skill",
  project_memory_list: "Looking through the project's notes",
  project_memory_get: "Reading the project's note",
  search_verse_digest: "Searching the Verse API for",
  get_verse_api: "Reading the Verse API",
  web_search: "Searching the web for",
  web_fetch: "Reading",
  web_github: "Reading GitHub",
};

const plural = (count: number, word: string) => `${count} ${word}${count === 1 ? "" : "s"}`;
const isWorking = (helper: QuickHelperDto) => helper.state === "working";

/** "Searching for \"request_stop\" in src", "Reading send.rs #L780". */
export function helperStep({ tool, arguments: args = {} }: QuickHelperStep): string {
  return [STEP_WORDS[tool] ?? humanToolLabel(tool), toolCardDetail(tool, args)].filter(Boolean).join(" ");
}

/** What it does now ("Reading manager.rs"), or how it ended. */
export function helperNow(helper: QuickHelperDto): string {
  if (helper.state !== "working") return ENDED[helper.state];
  return helper.now ? helperStep(helper.now) : "Getting started";
}

/** "claude-haiku-5-5" as "Haiku 5.5" when the model list has no name for it. */
export function helperModel(raw = ""): string {
  const label = raw ? shortModelLabel(raw) : "";
  const parts = label === raw ? /^claude-([a-z]+)-(\d+)(?:-(\d+))?/.exec(raw) : null;
  return parts ? `${parts[1][0].toUpperCase()}${parts[1].slice(1)} ${[parts[2], parts[3]].filter(Boolean).join(".")}` : label;
}

function helperFacts(helper: QuickHelperDto): string {
  const tokens = helper.tokens ? `${fmtCompactTokens(helper.tokens)} tokens` : "";
  return [helperModel(helper.model), helper.steps ? plural(helper.steps, "step") : "", tokens].filter(Boolean).join(" · ");
}

function HelperTime({ helper }: { helper: QuickHelperDto }) {
  const now = useNow(1000, isWorking(helper));
  if (!isWorking(helper)) return <>{helper.seconds ? formatElapsedMs(helper.seconds * 1000) : ""}</>;
  const seconds = Math.max(0, Math.floor(now / 1000 - (helper.started ?? now / 1000)));
  return <>{formatSeconds(seconds)}</>;
}

function HelperDetails({ helper, onOpenFile }: { helper: QuickHelperDto; onOpenFile?: OpenFileHandler }) {
  const trail = helper.trail ?? [];
  const steps = Math.max(helper.steps ?? 0, trail.length);
  return (
    <div className="quick-helper-details">
      {helper.prompt ? (
        <>
          <div className="quick-helper-label">Asked</div>
          <div className="quick-helper-prompt">{helper.prompt}</div>
        </>
      ) : null}
      {trail.length ? (
        <>
          <div className="quick-helper-label">{steps > trail.length ? `Last ${trail.length} of ${steps} steps` : "Steps"}</div>
          <ol className="quick-helper-steps">
            {trail.map((step, i) => (
              <li key={steps - trail.length + i}>{helperStep(step)}</li>
            ))}
          </ol>
        </>
      ) : null}
      {helper.answer ? (
        <>
          <div className="quick-helper-label">Answer</div>
          <div className="quick-helper-answer">
            <RichContentRenderer text={helper.answer} onOpenFile={onOpenFile} />
          </div>
        </>
      ) : null}
    </div>
  );
}

/** One helper: its task, what it does now, its model, steps and tokens, and Stop. A press opens
 *  the whole question, its last steps and its answer. `inChat`: its line in the chat.
 *  `ended`: its turn is over, whatever the helper said last. */
export const QuickHelperCard = memo(function QuickHelperCard({ helper: told, chatId, inChat = false, ended = false, onOpenFile }: {
  helper: QuickHelperDto;
  chatId: string;
  inChat?: boolean;
  ended?: boolean;
  onOpenFile?: OpenFileHandler;
}) {
  const [open, setOpen] = useState(false);
  const [stopping, setStopping] = useState(false);
  const cardRef = useRef<HTMLDivElement>(null);
  const helper = ended && isWorking(told) ? { ...told, state: "stopped" as const } : told;
  // The last card of a full popup opens below its edge. The chat's list keeps its own place.
  useEffect(() => {
    if (open && !inChat) cardRef.current?.scrollIntoView?.({ block: "nearest" });
  }, [open, inChat]);
  const stop = async () => {
    setStopping(true);
    const answer = await getApi()?.stop_helper?.(chatId, helper.id).catch(() => null);
    if (!answer?.ok) setStopping(false);
  };
  return (
    <div ref={cardRef} className={`quick-helper is-${helper.state}${inChat ? " quick-helper--chat" : ""}`} data-testid="quick-helper">
      <div className="quick-helper-line">
        <button type="button" className="quick-helper-head" aria-expanded={open} title={helper.task} onClick={() => setOpen(!open)}>
          <span className="quick-helper-dot" aria-hidden="true" />
          {inChat ? <span className="quick-helper-kind">Quick helper</span> : null}
          <span className="quick-helper-task">{helper.task || "Looking something up"}</span>
          <span className="quick-helper-time"><HelperTime helper={helper} /></span>
        </button>
        {isWorking(helper) ? (
          <button type="button" className="quick-helper-stop" disabled={stopping} title="Stop this helper. The agent goes on." onClick={() => void stop()}>
            {stopping ? "Stopping" : "Stop"}
          </button>
        ) : null}
      </div>
      <div className="quick-helper-now" title={helperNow(helper)}>{helperNow(helper)}</div>
      <div className="quick-helper-facts">{helperFacts(helper)}</div>
      {open ? <HelperDetails helper={helper} onOpenFile={onOpenFile} /> : null}
    </div>
  );
});

const stopRowClick = (event: SyntheticEvent) => event.stopPropagation();

/** How many quick helpers work for a chat (or a group's chats), and a card for each on a press.
 *  Nothing while there is none. `row`: on a Duckies row, only while one works. */
export function QuickHelpersButton({ chats, row = false, nameOf }: {
  chats: string | ReadonlySet<string>;
  row?: boolean;
  nameOf?: (chatId: string) => string;
}) {
  const found = useQuickHelpers(chats);
  const [open, setOpen] = useState(false);
  const [pos, setPos] = useState<MenuPos | null>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const pop = useMenuPop(open);
  const close = useCallback(() => setOpen(false), []);
  useDropdownDismiss(open, close, menuRef, triggerRef);

  useLayoutEffect(() => {
    if (!open) return;
    const update = () => triggerRef.current && setPos(menuPosition(triggerRef.current, MENU_WIDTH));
    update();
    window.addEventListener("resize", update);
    window.addEventListener("scroll", update, true);
    return () => {
      window.removeEventListener("resize", update);
      window.removeEventListener("scroll", update, true);
    };
  }, [open]);

  const all = found.flatMap((chat) => chat.helpers);
  const working = all.filter(isWorking).length;
  if (!open && !(row ? working : all.length)) return null;
  const words = working ? plural(working, "helper") : `${plural(all.length, "helper")} done`;
  const title = working ? `${plural(working, "quick helper")} working. See what each one does.` : "This turn's quick helpers";
  const tokens = all.reduce((sum, helper) => sum + (helper.tokens ?? 0), 0);

  const menu =
    pop.mounted && pos ? (
      <div
        ref={menuRef}
        role="dialog"
        aria-label="Quick helpers"
        className={`quick-helpers-menu no-drag menu-pop${pop.closing ? " is-closing" : ""}`}
        style={{ ...pos, transformOrigin: popOrigin(triggerRef.current, pos) }}
        onClick={stopRowClick}
      >
        <div className="quick-helpers-menu-head">
          <span className="quick-helpers-menu-title">Quick helpers</span>
          <span className="quick-helpers-menu-sum">
            {[working ? `${working} working` : "", all.length > working ? `${all.length - working} done` : "", tokens ? `${fmtCompactTokens(tokens)} tokens` : ""].filter(Boolean).join(" · ")}
          </span>
          {working > 1 ? (
            <button
              type="button"
              className="quick-helper-stop"
              title="Stop every helper listed here. Their agents go on."
              onClick={() => found.forEach((chat) => chat.helpers.filter(isWorking).forEach((helper) => void getApi()?.stop_helper?.(chat.chatId, helper.id)))}
            >
              Stop all
            </button>
          ) : null}
        </div>
        <div className="quick-helpers-menu-list">
          {all.length ? null : <div className="quick-helper-now">No helper works now.</div>}
          {found.map(({ chatId, helpers }) => {
            const name = typeof chats !== "string" && chats.size > 1 ? nameOf?.(chatId) ?? "" : "";
            return (
              <div key={chatId} className="quick-helpers-menu-chat">
                {name ? (
                  <button type="button" className="quick-helpers-menu-name" title={`Open ${name}`} onClick={() => { requestOpenChatTab(chatId, name); setOpen(false); }}>
                    {name}
                  </button>
                ) : null}
                {[...helpers].sort((a, b) => Number(isWorking(b)) - Number(isWorking(a))).map((helper) => (
                  <QuickHelperCard key={helper.id} helper={helper} chatId={chatId} />
                ))}
              </div>
            );
          })}
        </div>
      </div>
    ) : null;

  return (
    <>
      <button
        ref={triggerRef}
        type="button"
        className={`quick-helpers-btn${row ? " quick-helpers-btn--row" : ""}${working ? " is-working" : ""}${open ? " is-open" : ""}`}
        aria-expanded={open}
        aria-label={title}
        title={title}
        draggable={false}
        onPointerDown={row ? stopRowClick : undefined}
        onMouseDown={row ? stopRowClick : undefined}
        onDoubleClick={row ? stopRowClick : undefined}
        onClick={(event) => {
          event.stopPropagation();
          setOpen(!open);
        }}
      >
        <span className="quick-helper-dot" aria-hidden="true" />
        <span data-testid="quick-helpers-count">{row ? working : words}</span>
      </button>
      {menu ? createPortal(menu, document.body) : null}
    </>
  );
}
