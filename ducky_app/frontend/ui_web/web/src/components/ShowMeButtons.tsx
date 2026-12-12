import { useMemo } from "react";
import { Icons } from "../icons/Icons";
import type { ActivityItem } from "../utils/chatMessageGroups";
import { unwrapCodingAgentTool } from "../utils/unwrapCodingAgentTool";
import type { ShowMeRequest } from "../showme/ShowMeService";
import { replayShowMe, showMeLabel, showMeRequestFromTool } from "./tool-cards/bodies/ShowMeBody";

function finished(item: Extract<ActivityItem, { kind: "tool" }>): boolean {
  const status = item.result?.tool?.status ?? item.intent.tool?.status;
  if (status) return status !== "pending" && status !== "running";
  return !!item.result;
}

/** Finished Show me calls among these items, one per call. */
export function showMeButtons(items: ActivityItem[]): Array<{ id: string; request: ShowMeRequest }> {
  const out: Array<{ id: string; request: ShowMeRequest }> = [];
  for (const item of items) {
    if (item.kind !== "tool" || !finished(item)) continue;
    const tool = item.result?.tool ?? item.intent.tool;
    const rawArgs = item.result?.tool?.arguments ?? item.intent.tool?.arguments ?? {};
    const call = unwrapCodingAgentTool(tool?.name ?? "", rawArgs && typeof rawArgs === "object" && !Array.isArray(rawArgs) ? rawArgs as Record<string, unknown> : {});
    const request = showMeRequestFromTool(call.name, call.arguments);
    if (request) out.push({ id: item.id, request });
  }
  return out;
}

/** A row of Show me buttons: inside the step that made them, and again at the end of the reply. */
export function ShowMeButtons({ items, className = "" }: { items: ActivityItem[]; className?: string }) {
  const shows = useMemo(() => showMeButtons(items), [items]);
  if (!shows.length) return null;
  return (
    <div className={`agent-activity-group-showme ${className}`.trim()} role="group" aria-label="Show me">
      {shows.map(({ id, request }) => (
        <button key={id} type="button" className="tool-card-showme-button" title="Take me there and highlight it" onClick={() => void replayShowMe(request)}>
          <Icons.Sparkles />
          <span>Show me: {showMeLabel(request)}</span>
        </button>
      ))}
    </div>
  );
}
