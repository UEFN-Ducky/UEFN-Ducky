import { readFileSync, readdirSync } from "node:fs";
import { describe, expect, expectTypeOf, it } from "vitest";
import contract from "../../../api_contract.json";
import { BUILDS_PANEL_METHODS } from "../views/sandbox/BuildsPage";
import type { EditorTabKind, PanelApi, SandboxReply, SandboxRow, SandboxStatus, SandboxApp } from "./panel";
import {
  LEGACY_SANDBOX_APP,
  LEGACY_SANDBOX_STATUS,
  SANDBOX_FIXTURES,
  SANDBOX_NEW_ANSWERS,
  SANDBOX_NEW_METHODS,
  SANDBOX_OS_ANSWER,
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

/** snake_case words the scan finds that are settings fields, values or agent tools, not panel
 * methods. A new word a page adds lands in the catalog, or here with the reason. */
const NOT_PANEL_METHODS = new Set([
  "sandbox_memory_budget_gb", // LimitsPopover: sandbox_set_budget's setting names
  "sandbox_cpu_budget",
  "sandbox_cluster_memory_gb",
  "sandbox_cluster_cpu_budget",
  "sandbox_apps_memory_gb",
  "sandbox_apps_cpu_budget",
  "sandbox_idle_stop_minutes",
  "sandbox_data_dir", // the Settings page's fields that no method shares its name with
  "sandbox_vm_disk_gb",
  "sandbox_cleanup_days",
  "sandbox_cleanup_gb",
  "sandbox_project_budgets",
  "sandbox_home_ports",
  "sandbox_own_kubectl",
  "sandbox_run", // DetailsPane: the agent tool that fills denials
  "caps_level", // CheckDialog: a field of the overview
  "linux_vm", // TerminalTab: a SandboxWall value
  "read_only", // FileEditor: a field of an opened file
  "start_over", // ResetDialog: an action value of sandbox_reset
  "open_dialog", // SettingsPage: the page's own callback, served by its shell
  "keep_mine", // SyncCard: an action value of sandbox_sync
  "sandbox_stack_up", // TemplatesPage: the agent tool a template's note names
]);

const SNAKE = String.raw`[a-z][a-z0-9]*(?:_[a-z0-9]+)+`;
/** `sandbox_*` anywhere; any snake_case name called (`name(`, `name?.(`, `name?(`); and a doc
 * comment that opens with one (`/** wsl_open_settings: …`). A name never ends in `_`: a comment's
 * `sandbox_change_*` names a family, and its members are found where they are called. */
const METHOD_NAME = [
  /\b(sandbox_[a-z0-9_]*[a-z0-9])\b/g,
  new RegExp(String.raw`\b(${SNAKE})\??\.?\(`, "g"),
  new RegExp(String.raw`/\*\*\s*\`?(${SNAKE})`, "g"),
];

/** Every panel method name the Sandbox pages, App data and the views that call the panel use. */
function namesThePagesCall(): Map<string, string> {
  const files = [
    ...readdirSync(new URL("../views/sandbox/", import.meta.url))
      .filter((f) => /\.tsx?$/.test(f) && !/\.test\.tsx?$/.test(f))
      .map((f) => `../views/sandbox/${f}`),
    "../views/settings/AppDataTab.tsx",
    "../views/SandboxView.tsx",
    "../components/SandboxAppsDropdown.tsx",
    "../components/SandboxSection.tsx",
  ];
  const found = new Map<string, string>();
  for (const file of files) {
    const text = read(file);
    for (const re of METHOD_NAME) {
      for (const [, name] of text.matchAll(re)) {
        if (!NOT_PANEL_METHODS.has(name) && !found.has(name)) found.set(name, file);
      }
    }
  }
  return found;
}

/** A page's injected API may drop the prefix (`storage_usage` is `sandbox_storage_usage`). */
const known = (name: string) => name in SANDBOX_PANEL_METHODS || name in CONTRACT || `sandbox_${name}` in SANDBOX_PANEL_METHODS;

describe("sandbox method list", () => {
  it("pairs every catalog method with api_contract.json, same parameters", () => {
    for (const [name, params] of Object.entries(SANDBOX_PANEL_METHODS)) {
      expect(CONTRACT[name], name).toEqual(params);
    }
  });

  it("every_method_a_page_calls_is_in_the_catalog", () => {
    const found = namesThePagesCall();
    // The scan still sees the names it was written for.
    for (const name of ["sandbox_kube_overview", "wsl_open_settings", "walls_update_wsl", "walls_enable_wsl", "appdata_sweep", "restore_copy"]) {
      expect(found.has(name), name).toBe(true);
    }
    const missing = [...found].filter(([name]) => !known(name)).map(([name, file]) => `${name} (${file})`);
    expect(missing).toEqual([]);
  });

  it("carries the late pages' methods with their own params", () => {
    expect(SANDBOX_PANEL_METHODS.sandbox_metrics).toEqual(["row_ids", "since=0", "range=''"]);
    expect(SANDBOX_PANEL_METHODS.sandbox_pods).toEqual(["row_id"]);
    expect(SANDBOX_PANEL_METHODS.sandbox_set_limits).toEqual(["row_id", "limits", "force=False"]);
    expect(SANDBOX_PANEL_METHODS.sandbox_copy_out).toEqual(["row_id", "path", "dry_run=False"]);
    expect(SANDBOX_PANEL_METHODS.wsl_open_settings).toEqual([]);
  });

  it("every_sandbox_panel_method_is_in_the_contract", () => {
    // Each `"sandbox_…" => Service, Read|Write, [params];` row of panel.rs's method table.
    const panelRs = read("../../../../../../native_launcher/crates/backend/src/sandbox/panel.rs");
    const table = [...panelRs.matchAll(/^\s*"(sandbox_[a-z0-9_]+)" => \w+, (?:Read|Write), \[(.*)\];/gm)];
    expect(table.length).toBeGreaterThan(60); // the scan still finds the table
    for (const [, name, params] of table) {
      expect(CONTRACT[name], `${name} is in panel.rs but not api_contract.json`).toEqual(
        [...params.matchAll(/"([^"]*)"/g)].map((m) => m[1]),
      );
    }
  });

  it("every_new_method_is_listed_with_a_sample_answer", () => {
    const panelRs = read("../../../../../../native_launcher/crates/backend/src/sandbox/panel.rs");
    const names = [...panelRs.matchAll(/^\s*"(sandbox_[a-z0-9_]+)" => \w+, (?:Read|Write), \[/gm)].map((m) => m[1]);
    const fresh = names.slice(names.indexOf("sandbox_debug_shell"), names.indexOf("sandbox_reset") + 1);
    expect(Object.keys(SANDBOX_NEW_METHODS)).toEqual(fresh);
    expect(Object.keys(SANDBOX_NEW_ANSWERS)).toEqual(fresh);
    expect(CONTRACT.sandbox_watch).toEqual(["project", "on", "chat_id=''"]);
    expect(CONTRACT.sandbox_build_watch).toEqual(["job_id", "cursor=''"]);
  });

  it("compose preview and apply take the chat as a second argument", () => {
    expect(CONTRACT.sandbox_compose_preview).toEqual(["inputs", "chat_id=''"]);
    expect(CONTRACT.sandbox_compose_apply).toEqual(["token", "chat_id=''"]);
  });

  it("the OS choice methods are in the contract with the chat as the last argument", () => {
    expect(CONTRACT.sandbox_os_get).toEqual(["chat_id=''"]);
    expect(CONTRACT.sandbox_os_set).toEqual(["os", "chat_id=''"]);
    expect(SANDBOX_PANEL_METHODS.sandbox_os_set).toEqual(CONTRACT.sandbox_os_set);
    expect(SANDBOX_OS_ANSWER.ok && SANDBOX_OS_ANSWER.os).toBe("");
    expect(SANDBOX_OS_ANSWER.ok && SANDBOX_OS_ANSWER.choices.map((c) => c.id)).not.toContain("pc");
  });

  it("lists the mounted tab's methods with panel.rs's params", () => {
    expect(CONTRACT.sandbox_volume_remove).toEqual(["volume_id", "identity", "generation"]);
    // New parameters bind after the chat: the tab calls by position.
    expect(CONTRACT.sandbox_volume_attach).toEqual(["volume", "target", "mode='ro'", "chat_id=''", "path=''"]);
    expect(CONTRACT.sandbox_volume_detach).toEqual(["volume", "target", "chat_id=''"]);
    for (const name of [
      "sandbox_vm_start", "sandbox_vm_stop", "sandbox_volumes", "sandbox_volume_cutover", "sandbox_volume_remove",
      "sandbox_delete_volumes", "sandbox_compose_apply", "sandbox_compose_services", "sandbox_service_publish",
      "sandbox_network_join", "sandbox_network_leave", "sandbox_processes", "sandbox_clear",
    ]) {
      expect(name in CONTRACT, name).toBe(true);
    }
  });

  it("carries the last-healthy comparison methods (passed to ActivityPane as props)", () => {
    expect(SANDBOX_PANEL_METHODS.sandbox_change_compare).toEqual(["project", "service"]);
    expect(SANDBOX_PANEL_METHODS.sandbox_change_propose).toEqual(["project", "service", "field"]);
    expect(SANDBOX_PANEL_METHODS.sandbox_change_apply).toEqual(["project", "service", "preview_id"]);
    expect(SANDBOX_PANEL_METHODS.sandbox_change_undo).toEqual(["project", "service"]);
    // stale_preview is a known refusal code (tsconfig leaves tests out: check the union's source).
    expect(read("./panel/sandbox.ts")).toMatch(/export type SandboxErrorCode =[^;]*\| "stale_preview"/);
    expect(sandboxReplyState({ ok: false, code: "stale_preview", error: "Propose again." }, 7)).toBe("refused");
    type Apply = NonNullable<PanelApi["sandbox_change_apply"]>;
    expectTypeOf<Parameters<Apply>>().toEqualTypeOf<[project: string, service: string, preview_id: number]>();
  });

  it("names the Kubernetes pane's methods as the pane calls them", () => {
    expect(SANDBOX_PANEL_METHODS.sandbox_kube_overview).toEqual(["project=''", "chat_id=''"]);
    expect(SANDBOX_PANEL_METHODS.sandbox_kube_action).toEqual(["action", "args", "generation", "chat_id=''"]);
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

  it("is named sandbox_* / walls_* / wsl_* with api_contract.json-style parameters", () => {
    for (const [name, params] of Object.entries(SANDBOX_PANEL_METHODS)) {
      expect(name).toMatch(/^(sandbox|walls|wsl)_[a-z_]+$/);
      for (const p of params) expect(p).toMatch(/^[a-z_]+(=.+)?$/);
    }
  });

  it("has a typed PanelApi method for every name", () => {
    // tsconfig leaves tests out, so check the source: each name is an optional PanelApi member.
    const src = read("./panel/api/sandbox.ts");
    for (const name of Object.keys(SANDBOX_PANEL_METHODS)) expect(src, name).toMatch(new RegExp(`\\n  ${name}\\?[(:]`));
  });
});

describe("the keys the view reads", () => {
  it("sandbox_rows sends conv_id and sandbox_overview sends vm, and the view reads those", () => {
    const rowsRs = read("../../../../../../native_launcher/crates/backend/src/sandbox/rows.rs");
    const overviewRs = read("../../../../../../native_launcher/crates/backend/src/sandbox/overview.rs");
    const view = read("../views/SandboxView.tsx");
    // owner_chat alone grouped every row under the open chat (S9.23 rerun 5).
    expect(rowsRs).toMatch(/"conv_id": r\.owner_chat/);
    expect(view).toMatch(/\.conv_id\b/);
    // Without vm the bar said "not set up" while the VM ran.
    expect(overviewRs).toMatch(/\("vm"\.to_string\(\), vm_info\(/);
    // The bar gets the VM through containersCounted, which hands ov.vm on (running blank until counted).
    expect(view).toMatch(/vm: containersCounted\(overview\)/);
    expect(read("../views/sandbox/viewModel.ts")).toMatch(/return ov\.vm && counts\?\.service === null \? \{ \.\.\.ov\.vm, running: undefined \} : ov\.vm;/);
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

  it("every sample answer is ok to the page and holds no value it should not show", () => {
    for (const [name, reply] of Object.entries(SANDBOX_NEW_ANSWERS)) {
      expect(reply.ok, name).toBe(true);
      // Two exceptions: a pasted `docker run` line's own variables fill the form on this PC, and an
      // image's come with every key-like value already hidden (image_detail.rs `shown`).
      const shown: Record<string, string[]> = { sandbox_run_line: ["reading.env"], sandbox_image_detail: ["image.env"] };
      expect(sandboxSecretFields(reply), name).toEqual(shown[name] ?? []);
    }
    expect(JSON.stringify(SANDBOX_NEW_ANSWERS)).not.toMatch(/\b[A-Za-z]:[\\/]|\/Users\/|\/home\/|AppData/);
  });

  it("a_flag_named_secret_is_no_secret_and_a_value_under_it_is", () => {
    expect(sandboxSecretFields({ variables: [{ name: "A", secret: true }] })).toEqual([]);
    expect(sandboxSecretFields({ variables: [{ name: "A", secret: "x" }] })).toEqual(["variables[0].secret"]);
  });

  it("the_engine_door_stands_off_in_the_words_the_backend_sends", () => {
    const moreB = read("../../../../../../native_launcher/crates/backend/src/sandbox/tab/more_b.rs");
    const reply = SANDBOX_NEW_ANSWERS.sandbox_engine_door;
    expect(reply.ok && reply.on).toBe(false);
    expect(moreB).toContain(`off: "${reply.ok ? reply.note : ""}"`);
  });

  it("a saved row with no current meter shows unavailable and keeps its stable id", () => {
    const live = fixtureRow({ id: "row-web" });
    const saved = fixtureRow({ id: "row-web", meter: null, stale: true });
    expect(sandboxMeterMissing(saved)).toBe(true);
    expect(saved.id).toBe(live.id);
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
    expect(readFileSync(new URL("./panel/tabs.ts", import.meta.url), "utf-8")).toMatch(/EditorTabKind =[^;]*\| "sandbox"/);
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
