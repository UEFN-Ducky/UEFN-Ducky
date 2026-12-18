/**
 * LocalAgreement-2 (ufal/whisper_streaming): Whisper re-reads the growing phrase each pass;
 * words two passes in a row agree on are kept, so the live text never takes back a word it
 * already showed. Words compare without case or punctuation.
 */

function key(word: string): string {
  return word.toLocaleLowerCase().replace(/[\p{P}\p{S}]/gu, "");
}

export function words(text: string): string[] {
  return text.trim().split(/\s+/).filter(Boolean);
}

/** The agreed words after a new pass: the longer of what was agreed and prev/next's shared start. */
export function agree(agreed: string[], prev: string[], next: string[]): string[] {
  let n = 0;
  while (n < prev.length && n < next.length && key(prev[n]!) === key(next[n]!)) n += 1;
  return n > agreed.length ? next.slice(0, n) : agreed;
}

/** What to show: the agreed words, then the newest pass's words after them. */
export function liveText(agreed: string[], next: string[]): string {
  return [...agreed, ...next.slice(agreed.length)].join(" ");
}
