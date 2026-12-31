import type { ToolCardBodyProps } from "../toolCardTypes";

type Outcome = {
  sent?: boolean;
  rewrite?: boolean;
  wish?: string;
  error?: string;
  feedback?: { title?: string; message?: string };
  result?: unknown;
};

function outcomeOf(resultText: string): Outcome {
  try {
    const parsed = JSON.parse(resultText || "{}") as Outcome;
    // The tool server wraps a string return as {"result": "<json>"}.
    return typeof parsed?.result === "string" ? (JSON.parse(parsed.result) as Outcome) : parsed ?? {};
  } catch {
    return { error: resultText };
  }
}

function statusOf(out: Outcome): string {
  if (out.error) return out.error;
  if (out.sent) return "Sent";
  if (out.rewrite) return out.wish ? `Not sent. To change: ${out.wish}` : "Not sent. To be written again";
  return "Closed, not sent";
}

/** `ducky_feedback_card` in the chat: what it said in the end, and whether it went out. */
export function FeedbackBody({ args, resultText, showResult }: ToolCardBodyProps) {
  const out = showResult ? outcomeOf(resultText) : {};
  const { title, message } = { ...(args as { title?: string; message?: string }), ...out.feedback };
  return (
    <div className="tool-card-ask-user-body">
      {title ? <strong>{title}</strong> : null}
      {message ? <p className="tool-card-feedback-text">{message}</p> : null}
      <span className="tool-card-ask-user-a">{showResult ? statusOf(out) : "Waiting for you to send it"}</span>
    </div>
  );
}
