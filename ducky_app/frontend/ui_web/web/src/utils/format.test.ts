import { expect, it } from "vitest";
import { formatAgo, formatBytes, formatMb, formatSeconds, formatSpan } from "./format";

const MB = 1024 ** 2;

it.each([
  [0, "0 B"], [-5, "0 B"], [Number.NaN, "0 B"], [512, "512 B"], [1536, "1.5 KB"], [2048, "2 KB"], [14 * 1024, "14 KB"],
  [3 * MB, "3 MB"], [2.4 * MB, "2.4 MB"], [226 * MB, "226 MB"], [5 * 1024 * MB, "5 GB"], [12.1 * 1024 * MB, "12.1 GB"],
])("%d bytes read %s", (bytes, text) => expect(formatBytes(bytes)).toBe(text));

it.each([
  [0, "0 MB"], [16.6, "17 MB"], [1000, "1000 MB"], [1024, "1 GB"], [16_000, "15.6 GB"], [2 * MB, "2 TB"],
])("%d megabytes read %s", (mb, text) => expect(formatMb(mb)).toBe(text));

it.each([
  [5, "5 s", "just now"], [59.9, "59 s", "just now"], [60, "1 min", "1 min ago"], [3 * 3600, "3 h", "3 h ago"],
  [86_400, "1 day", "1 day ago"], [5 * 86_400, "5 days", "5 days ago"],
])("%d seconds are %s, %s", (seconds, span, ago) => expect([formatSpan(seconds), formatAgo(seconds)]).toEqual([span, ago]));

it.each([[0, "0s"], [59.9, "59s"], [65, "1m 05s"], [3661, "1h 1m"]])("a clock of %d s reads %s", (s, text) =>
  expect(formatSeconds(s)).toBe(text));
