import { Fragment, memo, type ReactNode } from "react";

/** Format a thought duration in whole seconds: `6s`, `14s`, `1m 12s`. */
export function formatThoughtSeconds(totalSeconds: number): string {
  const s = Math.max(0, Math.floor(totalSeconds));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  const rem = s % 60;
  return rem === 0 ? `${m}m` : `${m}m ${rem}s`;
}

export function formatThoughtLabel({
  isStreaming,
  interrupted,
  durationMs,
  elapsedMs,
}: {
  isStreaming?: boolean;
  interrupted?: boolean;
  durationMs?: number;
  elapsedMs?: number;
}): string {
  if (isStreaming) {
    const secs = elapsedMs !== undefined && elapsedMs >= 1000 ? Math.floor(elapsedMs / 1000) : 0;
    return secs >= 1 ? `Thinking… ${formatThoughtSeconds(secs)}` : "Thinking…";
  }
  if (interrupted) {
    if (durationMs !== undefined && durationMs >= 1000) {
      return `Thought for ${formatThoughtSeconds(Math.round(durationMs / 1000))} (interrupted)`;
    }
    return "Thought process (interrupted)";
  }
  if (durationMs !== undefined && durationMs >= 1000) {
    return `Thought for ${formatThoughtSeconds(Math.round(durationMs / 1000))}`;
  }
  if (durationMs !== undefined && durationMs > 0) {
    return "Thought briefly";
  }
  return "Thought process";
}

const INLINE_TOKEN_RX = /(`[^`\n]+`|\*\*[^*\n]+\*\*|\*[^*\s][^*\n]*?\*)/g;

function renderInline(line: string, keyPrefix: string): ReactNode[] {
  const nodes: ReactNode[] = [];
  let lastIndex = 0;
  let match: RegExpExecArray | null;
  INLINE_TOKEN_RX.lastIndex = 0;
  let tokenIdx = 0;
  while ((match = INLINE_TOKEN_RX.exec(line)) !== null) {
    if (match.index > lastIndex) {
      nodes.push(line.slice(lastIndex, match.index));
    }
    const raw = match[0];
    const key = `${keyPrefix}-${tokenIdx++}`;
    if (raw.startsWith("`") && raw.endsWith("`")) {
      nodes.push(
        <code key={key} className="thought-inline-code">
          {raw.slice(1, -1)}
        </code>,
      );
    } else if (raw.startsWith("**") && raw.endsWith("**")) {
      nodes.push(<strong key={key}>{raw.slice(2, -2)}</strong>);
    } else if (raw.startsWith("*") && raw.endsWith("*")) {
      nodes.push(<em key={key}>{raw.slice(1, -1)}</em>);
    } else {
      nodes.push(raw);
    }
    lastIndex = match.index + raw.length;
  }
  if (lastIndex < line.length) {
    nodes.push(line.slice(lastIndex));
  }
  return nodes;
}

const BULLET_LINE_RX = /^\s*[-*•]\s+(.*)$/;

/** Lightweight, safe inline renderer for model reasoning text (paragraphs, bullets,
 *  `` `inline code` `` pills, **bold**, *italic*) — never injects raw HTML. */
export const ThoughtText = memo(function ThoughtText({ text }: { text: string }) {
  const trimmed = text.trim();
  if (!trimmed) return null;
  const paragraphs = trimmed.split(/\r?\n[ \t]*\r?\n/);

  return (
    <div className="thought-text">
      {paragraphs.map((para, pIdx) => {
        const lines = para.split(/\r?\n/).filter((l) => l.trim().length > 0);
        if (lines.length === 0) return null;
        const allBullets = lines.every((l) => BULLET_LINE_RX.test(l));
        if (allBullets) {
          return (
            <ul key={pIdx} className="thought-text-list">
              {lines.map((line, lIdx) => {
                const body = line.replace(BULLET_LINE_RX, "$1");
                return <li key={lIdx}>{renderInline(body, `${pIdx}-${lIdx}`)}</li>;
              })}
            </ul>
          );
        }
        return (
          <p key={pIdx} className="thought-text-p">
            {lines.map((line, lIdx) => (
              <Fragment key={lIdx}>
                {lIdx > 0 ? <br /> : null}
                {renderInline(line, `${pIdx}-${lIdx}`)}
              </Fragment>
            ))}
          </p>
        );
      })}
    </div>
  );
});
