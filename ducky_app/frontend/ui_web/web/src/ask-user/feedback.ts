/** The words around a feedback card: what the form gets, and what the ducky is asked. */
import type { FeedbackDraft, FeedbackKind } from "./types";

/** The question id of a feedback card (`tools/panel/feedback_card.rs`). */
export const FEEDBACK_QUESTION = "ducky_feedback";

export const FEEDBACK_KINDS: { id: FeedbackKind; label: string }[] = [
  { id: "idea", label: "Idea" },
  { id: "bug", label: "Bug" },
  { id: "note", label: "Other" },
];

/** The message as the UEFN Ducky team reads it: one form for everything, so the kind leads. */
export function feedbackText({ kind, title, message }: FeedbackDraft): string {
  const label = FEEDBACK_KINDS.find((k) => k.id === kind)?.label ?? "Idea";
  return [`[${label}] ${title.trim()}`.trim(), message.trim()].filter(Boolean).join("\n\n");
}

/** Asks the ducky to write the card up: from the person's words, else from this chat. */
export function feedbackPrompt(draft: FeedbackDraft, wish = ""): string {
  const what = draft.kind === "bug" ? "bug report" : draft.kind === "note" ? "message" : "suggestion";
  const said = [draft.title.trim(), draft.message.trim()].filter(Boolean).join("\n");
  const lines = [`Write my ${what} for the UEFN Ducky team and open it with ducky_feedback_card (kind "${draft.kind}"), so I can check it and send it.`];
  if (said) lines.push(`What I have so far:\n${said}`);
  if (wish.trim()) lines.push(`${said ? "Change" : "It is about"}: ${wish.trim()}`);
  if (!said && !wish.trim()) lines.push("Take it from what we did in this chat.");
  return lines.join("\n\n");
}
