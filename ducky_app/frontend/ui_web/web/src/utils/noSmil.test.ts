import { expect, it } from "vitest";

// DevTools warns on every SVG SMIL animation: motion is CSS (@keyframes, offset-path).
const sources = import.meta.glob(["../**/*.tsx", "!../**/*.test.tsx"], { query: "?raw", import: "default", eager: true }) as Record<string, string>;

it("no component animates SVG with SMIL", () => {
  const smil = Object.entries(sources)
    .filter(([, text]) => /<(animate|animateMotion|animateTransform|set)\b/.test(text))
    .map(([path]) => path);
  expect(smil).toEqual([]);
});
