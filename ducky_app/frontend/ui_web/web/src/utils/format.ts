/** The window's one wording for sizes and times. */

const KB = 1024;
const MB = KB * 1024;
const GB = MB * 1024;

const oneDecimal = (v: number) => v.toFixed(1).replace(/\.0$/, "");
const short = (v: number) => (v < 10 ? oneDecimal(v) : String(Math.round(v)));

/** Bytes: "512 B", "1.5 KB", "48 MB", "12.1 GB". */
export function formatBytes(bytes: number): string {
  const n = Math.max(0, bytes || 0);
  if (n < KB) return `${Math.round(n)} B`;
  if (n < MB) return `${short(n / KB)} KB`;
  if (n < GB) return `${short(n / MB)} MB`;
  return formatMb(n / MB);
}

/** Megabytes, as the backend reports memory and disk: "0 MB", "640 MB", "1.5 GB", "2 TB". */
export function formatMb(mb: number): string {
  if (mb < 1024) return `${Math.round(mb)} MB`;
  if (mb < 1024 * 1024) return `${oneDecimal(mb / 1024)} GB`;
  return `${oneDecimal(mb / 1024 / 1024)} TB`;
}

/** A time in its largest unit: "40 s", "3 min", "2 h", "1 day", "5 days". */
export function formatSpan(seconds: number): string {
  const s = Math.max(0, Math.floor(seconds));
  if (s < 60) return `${s} s`;
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  if (s < 86400) return `${Math.floor(s / 3600)} h`;
  const days = Math.floor(s / 86400);
  return `${days} day${days === 1 ? "" : "s"}`;
}

/** "just now", "3 min ago", "2 h ago", "5 days ago". */
export function formatAgo(seconds: number): string {
  return seconds < 60 ? "just now" : `${formatSpan(seconds)} ago`;
}

/** A running or finished clock: "6s", "1m 05s", "2h 5m". */
export function formatSeconds(seconds: number): string {
  const s = Math.max(0, Math.floor(seconds));
  const m = Math.floor(s / 60);
  if (!m) return `${s}s`;
  return m < 60 ? `${m}m ${String(s % 60).padStart(2, "0")}s` : `${Math.floor(m / 60)}h ${m % 60}m`;
}
