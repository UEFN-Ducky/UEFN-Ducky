import { useMemo } from "react";
import type { OpenFileHandler } from "../../types/richContent";
import { basename, isFullPath } from "../../verse-editor/utils/isVerseFile";
import { onActivateKey } from "../rich-content/RichCodeChip";

type Hit = { text: string; path?: string; line?: number; rest?: string };

/** `src/a.ts:12: the line` (Ducky's search, grep and ripgrep). */
const WITH_LINE = /^((?:[A-Za-z]:)?[^:"<>|*?\t]+\.\w{1,10}):(\d+)(:.*)?$/;
/** A file on a line of its own, maybe with its number of hits behind it. */
const ONLY_FILE = /^((?:[A-Za-z]:)?[^:"<>|*?\t]*[^:"<>|*?\s]\.\w{1,10})(\s+\d+)?$/;
const BASE = /Paths are relative to (.+?)[\\/]?\s*$/m;
/** Lines made clickable: a search of thousands stays quick to open. */
const MAX_LINKS = 400;

export function searchHits(text: string): Hit[] {
  const base = BASE.exec(text)?.[1] ?? "";
  let links = 0;
  return text.split("\n").map((line) => {
    const row = line.replace(/\r$/, "");
    const hit = links < MAX_LINKS ? WITH_LINE.exec(row) ?? ONLY_FILE.exec(row) : null;
    if (!hit || /^complete: |^INCOMPLETE: /.test(row)) return { text: row };
    links += 1;
    const numbered = WITH_LINE.test(row);
    return {
      text: row,
      path: base && !isFullPath(hit[1]) ? `${base}/${hit[1]}` : hit[1],
      ...(numbered ? { line: Number(hit[2]) } : {}),
      rest: row.slice(hit[1].length + (numbered ? hit[2].length + 1 : 0)),
    };
  });
}

/** A search's answer, each file in it a link that opens it at the line that was found. */
export function SearchHits({ text, onOpenFile }: { text: string; onOpenFile: OpenFileHandler }) {
  const rows = useMemo(() => searchHits(text), [text]);
  return (
    <pre className="tool-card-search-result-pre">
      {rows.map((row, i) => {
        const { path, line, rest = "" } = row;
        if (!path) return <span key={i}>{`${row.text}\n`}</span>;
        const run = () => onOpenFile(path, basename(path), line ? { line } : undefined);
        return (
          <span key={i}>
            <span role="button" tabIndex={0} className="rich-md-link" title={`Open ${path}`} onClick={run} onKeyDown={onActivateKey(run)}>
              {row.text.slice(0, row.text.length - rest.length)}
            </span>
            {`${rest}\n`}
          </span>
        );
      })}
    </pre>
  );
}
