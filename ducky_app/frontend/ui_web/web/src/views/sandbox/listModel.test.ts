import { expect, it } from "vitest";
import type { SandboxRow } from "../../types/panel";
import { fixtureRow } from "../../types/sandboxFixtures";
import { isRun, lastUsed, plainImage, rowState, rowTitle, rowWhat, span, splitRuns, stackGroups } from "./listModel";
import { joinTrail, sumTrails } from "./RowTrail";

const NOW = 1_800_000_000;
const row = (state: string, detail: Record<string, unknown> = {}, over: Record<string, unknown> = {}) =>
  ({ ...fixtureRow({ name: "web" }), state, container: "ducky-c1-web", detail: JSON.stringify(detail), ...over }) as unknown as SandboxRow;
const run = (state: string, detail: Record<string, unknown> = {}, over: Record<string, unknown> = {}) => row(state, detail, { name: "run-5", container: "ducky-c1-run-5", image: "docker.io/library/node:24", ...over });
const says = (r: SandboxRow, stopping = false) => {
  const s = rowState(r, stopping, NOW);
  return [s.text, s.tone];
};

it("a state is said in words, with since when", () => {
  expect(says(row("running", { started: NOW - 7200 }))).toEqual(["running for 2 h", "ok"]);
  expect(says(row("running"))).toEqual(["running", "ok"]);
  expect(says(row("running", {}, { health: "unhealthy" }))[1]).toBe("bad");
  expect(says(row("running"), true)).toEqual(["stopping…", "wait"]);
  expect(says(row("exited", { exit_code: 0, ended: NOW - 300 }))).toEqual(["stopped, 5 min ago", "off"]);
  expect(says(run("exited", { exit_code: 0, ended: NOW - 300 }))).toEqual(["finished, 5 min ago", "off"]);
  expect(says(row("exited", { exit_code: 101 }))).toEqual(["failed with exit 101", "bad"]);
  // Stopped or killed on purpose is no failure.
  expect(says(row("exited", { exit_code: 137 }))).toEqual(["stopped", "off"]);
  expect(rowState(row("exited", { exit_code: 137, stopped_why: "web was over its memory budget." }), false, NOW)).toEqual({ text: "stopped by Ducky", tone: "bad", why: "web was over its memory budget." });
  // The machine sleeps: it says what was last known, never "saved" or "not live".
  expect(says(row("saved", {}, { engine_state: "running" }))).toEqual(["off with the Linux VM", "off"]);
  expect(says(row("saved", { exit_code: 0 }, { engine_state: "exited" }))).toEqual(["stopped", "off"]);
  expect(says(row("created"))).toEqual(["not started yet", "off"]);
  expect(says(row("paused"))).toEqual(["paused", "wait"]);
});

it("a one-off run is named by what it ran, else by its image", () => {
  expect([isRun(run("exited")), isRun(row("exited"))]).toEqual([true, false]);
  expect([rowTitle(run("exited", { runs: "npm test" })), rowWhat(run("exited", { runs: "npm test" }))]).toEqual(["npm test", "one-off · node:24"]);
  expect([rowTitle(run("exited")), rowWhat(run("exited"))]).toEqual(["Command in node:24", "one-off"]);
  expect(rowTitle(run("exited", {}, { image: undefined }))).toBe("run-5");
  expect(rowTitle(row("running", { runs: "never said for others" }))).toBe("web");
});

it("an image is said without its address or digest", () => {
  expect(plainImage("docker.io/library/node@sha256:43ec2f95b8038531965a53e6f0ac513e")).toBe("node");
  expect(plainImage("localhost/ducky-d812c995/omarchy:full")).toBe("omarchy:full");
  expect(plainImage("ghcr.io/example/api:1.4")).toBe("ghcr.io/example/api:1.4");
  expect(plainImage(`sha256:${"4f".repeat(32)}`)).toBe("");
});

it("a stack says its services, the first three by name", () => {
  const services = ["web", "api", "db", "cache", "mail"].map((name) => fixtureRow({ name }));
  const stack = fixtureRow({ kind: "stack" });
  expect(rowWhat(stack, services)).toBe("web, api, db +2");
  expect(rowWhat(stack, services.slice(0, 2))).toBe("web, api");
});

it("ended runs are one line from two on; a running one stands by itself", () => {
  const [a, b, live] = [run("exited"), run("exited"), run("running")];
  expect(splitRuns([a, b, live])).toEqual({ rest: [live], ended: [a, b] });
  expect(splitRuns([a, live]).ended).toEqual([]);
});

it("sandboxes stand in the order they are looked for", () => {
  const g = (name: string, running: boolean, empty: boolean, last: number, weight = 0) => ({ name, running, empty, last, weight });
  const out = stackGroups([g("e", false, true, 0), g("old", false, false, 1), g("new", false, false, 9), g("live", true, false, 0), g("busy", true, false, 0, 50)], (x) => x);
  expect([out.active, out.idle, out.empty].map((l) => l.map((x) => x.name))).toEqual([["busy", "live"], ["new", "old"], ["e"]]);
  expect(lastUsed([row("exited", { ended: 20, started: 10 }), row("exited", { created: 30 })])).toBe(30);
  expect(lastUsed([])).toBe(0);
  expect([span(NOW - 5, NOW), span(NOW - 3600 * 25, NOW)]).toEqual(["under a minute", "1 day"]);
});

it("a trail keeps ten minutes, each moment once; several trails add up by the moment", () => {
  const p = (at: number, v = 1) => ({ at, cpu_percent: v, memory_mb: v * 10 });
  expect(joinTrail([p(0), p(500), p(900)], [p(900, 2), p(1000)])).toEqual([p(500), p(900, 2), p(1000)]);
  expect(sumTrails([[p(1), p(2)], undefined, [p(2, 3)]])).toEqual([p(1), p(2, 4)]);
});
