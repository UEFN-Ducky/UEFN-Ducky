import { expect, it } from "vitest";
import { wireKeyframes } from "./WireArrow";

/** A wire given as a function of distance along it. */
function wire(length: number, at: (d: number) => { x: number; y: number }) {
  return { getTotalLength: () => length, getPointAtLength: (d: number) => at(d) as DOMPoint };
}

it("carries the arrow along a straight wire, pointing along it", () => {
  const frames = wireKeyframes(wire(300, (d) => ({ x: 40 + d, y: 20 })), 3);
  expect(frames.map((frame) => frame.transform)).toEqual([
    "translate(40.00px, 20.00px) rotate(0.00deg)",
    "translate(140.00px, 20.00px) rotate(0.00deg)",
    "translate(240.00px, 20.00px) rotate(0.00deg)",
    "translate(340.00px, 20.00px) rotate(0.00deg)",
  ]);
});

it("turns the short way round where a wire heads back", () => {
  // A full circle walked anticlockwise from its rightmost point: the heading goes from -90
  // on down to -450 degrees, never jumping back across 180.
  const frames = wireKeyframes(wire(2 * Math.PI * 50, (d) => ({ x: 50 * Math.cos(d / 50), y: -50 * Math.sin(d / 50) })), 8);
  const turns = frames.map((frame) => Number(/rotate\((-?[\d.]+)deg\)/.exec(String(frame.transform))![1]));
  for (let i = 1; i < turns.length; i++) expect(Math.abs(turns[i] - turns[i - 1])).toBeLessThan(90);
  expect(turns[0] - turns[turns.length - 1]).toBeGreaterThan(300);
});
