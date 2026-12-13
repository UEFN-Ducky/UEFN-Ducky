import { readFileSync } from "node:fs";
import { describe, expect, expectTypeOf, it } from "vitest";
import contract from "../../../api_contract.json";
import type { EditorTabKind, SandboxReply, SandboxRow, SandboxStatus, SandboxApp } from "./panel";
import {
  LEGACY_SANDBOX_APP,
  LEGACY_SANDBOX_STATUS,
  SANDBOX_FIXTURES,
  SANDBOX_PAGED_ROWS,
  SANDBOX_PANEL_METHODS,
  fixtureRow,
  sandboxMeterMissing,
  sandboxReplyState,
} from "./sandboxFixtures";

describe("sandbox method list", () => {
  it("never reuses a name the panel already serves with other parameters", () => {
    const existing = contract as Record<string, string[]>;
    for (const [name, params] of Object.entries(SANDBOX_PANEL_METHODS)) {
      if (name in existing) expect(existing[name]).toEqual(params);
    }
  });

  it("is named sandbox_* with api_contract.json-style parameters", () => {
    for (const [name, params] of Object.entries(SANDBOX_PANEL_METHODS)) {
      expect(name).toMatch(/^sandbox_[a-z_]+$/);
      for (const p of params) expect(p).toMatch(/^[a-z_]+(=.+)?$/);
    }
  });

  it("has a typed PanelApi method for every name", () => {
    // tsconfig leaves tests out, so check the source: each name is an optional PanelApi method.
    const src = readFileSync(new URL("./panel.ts", import.meta.url), "utf-8");
    for (const name of Object.keys(SANDBOX_PANEL_METHODS)) expect(src).toContain(`  ${name}?(`);
    expect(Object.keys(SANDBOX_PANEL_METHODS)).toHaveLength(19);
  });
});

describe("reply states", () => {
  it("success is ok at the held generation", () => {
    expect(sandboxReplyState(SANDBOX_FIXTURES.success.rows, 7)).toBe("ok");
    expect(sandboxReplyState(SANDBOX_FIXTURES.success.overview, 0)).toBe("ok");
  });

  it("a newer generation than held means stale; a stale_generation refusal too", () => {
    expect(sandboxReplyState(SANDBOX_FIXTURES.success.rows, 6)).toBe("stale");
    expect(sandboxReplyState(SANDBOX_FIXTURES.stale.rows, 6)).toBe("stale");
  });

  it("forbidden, disconnected and unsupported stay distinct; other refusals are refused", () => {
    expect(sandboxReplyState(SANDBOX_FIXTURES.forbidden.overview, 0)).toBe("forbidden");
    expect(sandboxReplyState(SANDBOX_FIXTURES.disconnected.rows, 7)).toBe("disconnected");
    const unsupported: SandboxReply<object> = { ok: false, code: "unsupported", error: "No clusters on this OS." };
    expect(sandboxReplyState(unsupported, 7)).toBe("unsupported");
    expect(sandboxReplyState({ ok: false, code: "busy", error: "x" }, 7)).toBe("refused");
  });

  it("a forbidden refusal carries a fix", () => {
    const r = SANDBOX_FIXTURES.forbidden.overview;
    expect(!r.ok && r.fix).toBeTruthy();
  });
});

describe("stopped engine", () => {
  it("still lists saved rows, stale, with no meter", () => {
    const { overview, rows } = SANDBOX_FIXTURES.stopped;
    expect(overview.ok && overview.engine).toBe("stopped");
    expect(overview.ok && overview.supports).not.toContain("preview");
    if (!rows.ok) throw new Error("stopped rows must load");
    expect(rows.items).toHaveLength(1);
    expect(rows.items[0].stale).toBe(true);
    expect(rows.items[0].updated).toBeLessThan(fixtureRow().updated);
    expect(sandboxMeterMissing(rows.items[0])).toBe(true);
  });

  it("loading has no replies yet", () => {
    expect(SANDBOX_FIXTURES.loading).toEqual({ overview: null, rows: null });
  });
});

describe("optional fields", () => {
  it("a row with only required fields is valid and shows its meter unavailable", () => {
    const bare: SandboxRow = { id: "x", kind: "app", name: "x", state: "unknown", budget: "apps", updated: 1 };
    expect(sandboxMeterMissing(bare)).toBe(true);
    expect(sandboxMeterMissing(fixtureRow())).toBe(false);
    expect(sandboxMeterMissing(fixtureRow({ meter: null }))).toBe(true);
  });
});

describe("cursor paging", () => {
  it("follows next_cursor until null with no duplicate ids", () => {
    const ids: string[] = [];
    let page = 0;
    for (;;) {
      const r = SANDBOX_PAGED_ROWS[page++];
      if (!r.ok) throw new Error("page refused");
      ids.push(...r.items.map((row) => row.id));
      if (r.next_cursor === null) break;
    }
    expect(ids).toEqual(["r1", "r2", "r3"]);
    expect(new Set(ids).size).toBe(ids.length);
  });
});

describe("fixtures are redacted", () => {
  it("hold no personal paths, tokens or env values", () => {
    const text = JSON.stringify([SANDBOX_FIXTURES, SANDBOX_PAGED_ROWS, LEGACY_SANDBOX_STATUS, LEGACY_SANDBOX_APP]);
    expect(text).not.toMatch(/[A-Za-z]:[\\/]|\/Users\/|\/home\/|AppData|token|secret|password|api[_-]?key/i);
  });
});

describe("sandbox tab", () => {
  it("is an editor tab kind", () => {
    const kind: EditorTabKind = "sandbox";
    expectTypeOf(kind).toMatchTypeOf<EditorTabKind>();
    // tsconfig leaves tests out: check the union in the source too.
    expect(readFileSync(new URL("./panel.ts", import.meta.url), "utf-8")).toMatch(/EditorTabKind =[^;]*\| "sandbox"/);
  });
});

describe("legacy shapes", () => {
  it("SandboxStatus and SandboxApp keep their fields", () => {
    expectTypeOf(LEGACY_SANDBOX_STATUS).toMatchTypeOf<SandboxStatus>();
    expectTypeOf(LEGACY_SANDBOX_APP).toMatchTypeOf<SandboxApp>();
    expect(Object.keys(LEGACY_SANDBOX_APP).sort()).toEqual(
      ["chat", "conv_id", "launched", "name", "picture", "pid", "ports", "running"],
    );
    expect(LEGACY_SANDBOX_STATUS.programs?.[0].pid).toBe(4242);
  });
});
