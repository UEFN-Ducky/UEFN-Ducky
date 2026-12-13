import { readFileSync, readdirSync } from "node:fs";
import { describe, expect, expectTypeOf, it } from "vitest";
import contract from "../../../api_contract.json";
import { BUILDS_PANEL_METHODS } from "../views/sandbox/BuildsPage";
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
  sandboxSecretFields,
} from "./sandboxFixtures";

const CONTRACT = contract as Record<string, string[]>;
const CONTRACT_TEXT = readFileSync(new URL("../../../api_contract.json", import.meta.url), "utf-8");
const read = (rel: string) => readFileSync(new URL(rel, import.meta.url), "utf-8");

/** `sandbox_*` words that are settings fields or agent tools, not panel methods. */
const NOT_PANEL_METHODS = new Set([
  "sandbox_memory_budget_gb",
  "sandbox_cpu_budget",
  "sandbox_cluster_memory_gb",
  "sandbox_cluster_cpu_budget",
  "sandbox_apps_memory_gb",
  "sandbox_apps_cpu_budget",
  "sandbox_idle_stop_minutes",
  "sandbox_run", // DetailsPane: the agent tool that fills denials
]);

/** Every `sandbox_*` name the Sandbox pages and the views that call the panel mention. */
function namesThePagesCall(): Map<string, string> {
  const files = [
    ...readdirSync(new URL("../views/sandbox/", import.meta.url))
      .filter((f) => /\.tsx?$/.test(f) && !/\.test\.tsx?$/.test(f))
      .map((f) => `../views/sandbox/${f}`),
    "../views/SandboxView.tsx",
    "../components/SandboxAppsDropdown.tsx",
    "../components/SandboxSection.tsx",
  ];
  const found = new Map<string, string>();
  for (const file of files) {
    for (const [name] of read(file).matchAll(/\bsandbox_[a-z_]+\b/g)) {
      if (!NOT_PANEL_METHODS.has(name) && !found.has(name)) found.set(name, file);
    }
  }
  return found;
}

describe("sandbox method list", () => {
  it("pairs every catalog method with api_contract.json, same parameters", () => {
    for (const [name, params] of Object.entries(SANDBOX_PANEL_METHODS)) {
      expect(CONTRACT[name], name).toEqual(params);
    }
  });

  it("every_method_a_page_calls_is_in_the_catalog", () => {
    const missing = [...namesThePagesCall()]
      .filter(([name]) => !(name in SANDBOX_PANEL_METHODS) && !(name in CONTRACT))
      .map(([name, file]) => `${name} (${file})`);
    expect(missing).toEqual([]);
  });

  it("names the Kubernetes pane's methods as the pane calls them", () => {
    expect(SANDBOX_PANEL_METHODS.sandbox_kube_overview).toEqual(["project=''"]);
    expect(SANDBOX_PANEL_METHODS.sandbox_kube_action).toEqual(["action", "args", "generation"]);
  });

  it("agrees with BuildsPage's own method list", () => {
    for (const [name, params] of Object.entries(BUILDS_PANEL_METHODS)) {
      expect((SANDBOX_PANEL_METHODS as Record<string, readonly string[]>)[name], name).toEqual(params);
    }
  });

  it("has no duplicate method in api_contract.json, and keeps it sorted", () => {
    const keys = [...CONTRACT_TEXT.matchAll(/^ "([^"]+)": \[/gm)].map((m) => m[1]);
    expect(keys.length).toBe(Object.keys(CONTRACT).length);
    expect(new Set(keys).size).toBe(keys.length);
    expect(keys).toEqual([...keys].sort());
  });

  it("is named sandbox_* with api_contract.json-style parameters", () => {
    for (const [name, params] of Object.entries(SANDBOX_PANEL_METHODS)) {
      expect(name).toMatch(/^sandbox_[a-z_]+$/);
      for (const p of params) expect(p).toMatch(/^[a-z_]+(=.+)?$/);
    }
  });

  it("has a typed PanelApi method for every name", () => {
    // tsconfig leaves tests out, so check the source: each name is an optional PanelApi member.
    const src = read("./panel.ts");
    for (const name of Object.keys(SANDBOX_PANEL_METHODS)) expect(src, name).toMatch(new RegExp(`\\n  ${name}\\?[(:]`));
  });
});

describe("old, new, stale and refused replies", () => {
  it("a reply with no version is version 1; an unknown version is refused", () => {
    expect(sandboxReplyState({ ok: true, generation: 7, items: [], next_cursor: null }, 7)).toBe("ok");
    expect(sandboxReplyState({ ok: true, generation: 7, version: 1, items: [] }, 7)).toBe("ok");
    expect(sandboxReplyState({ ok: true, generation: 7, version: 2, items: [] }, 7)).toBe("refused");
  });

  it("an older method's reply with no generation is ok", () => {
    expect(sandboxReplyState({ ok: true, walls: "native" }, 7)).toBe("ok");
  });

  it("refuses a reply that carries a secret-named field, wherever it is", () => {
    const leaky = { ok: true as const, generation: 7, connection: { registry: "ghcr.io", password: "x" } };
    expect(sandboxSecretFields(leaky)).toEqual(["connection.password"]);
    expect(sandboxReplyState(leaky, 7)).toBe("refused");
    expect(sandboxSecretFields({ rows: [{ env: { A: "1" } }] })).toEqual(["rows[0].env"]);
    // A compose preview's token is a preview id, not a credential.
    expect(sandboxSecretFields({ ok: true, token: "p1", env_names: ["A"] })).toEqual([]);
  });

  it("every fixture is free of secret-named fields", () => {
    expect(sandboxSecretFields([SANDBOX_FIXTURES, SANDBOX_PAGED_ROWS, LEGACY_SANDBOX_STATUS, LEGACY_SANDBOX_APP])).toEqual([]);
  });

  it("a saved row with no current meter shows unavailable and keeps its stable id", () => {
    const live = fixtureRow({ id: "row-web" });
    const saved = fixtureRow({ id: "row-web", meter: null, stale: true });
    expect(sandboxMeterMissing(saved)).toBe(true);
    expect(saved.id).toBe(live.id);
  });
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
