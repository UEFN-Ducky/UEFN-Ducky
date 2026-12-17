import { describe, expect, it } from "vitest";

import fixture from "../../../../../backend/workspace/schemas/fixtures/changeset_run.json";
import type { ChangesetRunDto } from "../types/panel";
import {
  blockedRows,
  changesetFilePaths,
  changesetRunSummary,
  clusterRowsByProgram,
  clusterRowsByProgramAndKind,
  conflictCountsByConv,
  editorVerb,
  formatSmartRevertBrief,
  groupChangesetEntries,
  groupEditorEntries,
  liveRevertRun,
  programLabel,
  programOfRow,
  programOfSlot,
  redoTargetForPath,
  revertFailureMessage,
  revertHost,
  runAgentLive,
  rowInSandbox,
  runDisplayStatus,
  runLocked,
  runRedoTargetId,
  runTimeline,
  rowSortKind,
  rowSortName,
  sortChangeRows,
  sortRuns,
  statusLabel,
} from "./changesetGrouping";

const run = fixture as unknown as ChangesetRunDto;

function withEntries(entries: Partial<ChangesetRunDto["entries"][number]>[], extra: Partial<ChangesetRunDto> = {}): ChangesetRunDto {
  return {
    ...run,
    ...extra,
    entries: entries.map((e, i) => ({
      seq: i + 1,
      ts: 1000 + i,
      path: "Content/Verse/a.verse",
      op: "write",
      tool: "workspace_write_file",
      before_hash: "",
      after_hash: "",
      in_lane: null,
      ...e,
    })),
  } as ChangesetRunDto;
}

type Entry = Partial<ChangesetRunDto["entries"][number]>;

function editorEntry(over: Record<string, unknown> = {}, editor: Record<string, unknown> = {}): Entry {
  return <Entry>{
    path: "uefn://actor/AAA/transform",
    op: "editor" as const,
    tool: "set_actor_transform",
    after_blob: "hash",
    editor: {
      command: "set_actor_transform",
      kind: "actor",
      facet: "transform",
      targets: [{ kind: "actor", id: "AAA", guid: "AAA", label: "VerifyCube" }],
      revertable: "auto",
      summary: "moved +250 on Z",
      ...editor,
    },
    ...over,
  };
}

describe("groupChangesetEntries", () => {
  it("collapses writes per path and keeps latest conflict / any out-of-lane", () => {
    const r = withEntries([
      { path: "a", lines_added: 2 },
      { path: "b", op: "create", in_lane: false },
      { path: "a", lines_added: 3, lines_removed: 1, conflict: { kind: "stale_base" } },
    ]);
    const rows = groupChangesetEntries(r);
    expect(rows.map((x) => x.path)).toEqual(["a", "b"]);
    const a = rows[0];
    expect(a.seqs).toEqual([1, 3]);
    expect(a.linesAdded).toBe(5);
    expect(a.linesRemoved).toBe(1);
    expect(a.conflict?.kind).toBe("stale_base");
    expect(a.outOfLane).toBe(false);
    expect(rows[1].outOfLane).toBe(true);
  });

  it("reads the schema fixture", () => {
    const rows = groupChangesetEntries(run);
    expect(rows).toHaveLength(2);
    expect(rows[0].path).toBe("Content/Verse/Shop/shop_ui.verse");
    expect(rows[0].conflict?.kind).toBe("concurrent_writer");
    expect(rows[1].hasDiff).toBe(true);
  });

  it("marks a path reverted only when every entry was reverted", () => {
    const r = withEntries([{ path: "a", reverted: true }, { path: "a", reverted: false }]);
    expect(groupChangesetEntries(r)[0].reverted).toBe(false);
  });

  it("never lets an editor slot or a blocked attempt into the file list", () => {
    const r = withEntries([
      { path: "a" },
      editorEntry(),
      { path: "b", outcome: "blocked", reason: "out of lane" },
      { path: "c", outcome: "failed", reason: "disk full" },
    ]);
    // A uefn:// slot has no basename and nothing to open; a refusal changed nothing.
    expect(groupChangesetEntries(r).map((x) => x.path)).toEqual(["a"]);
    expect(changesetFilePaths([r])).toEqual(["a"]);
  });
});

describe("groupEditorEntries", () => {
  it("collapses repeated edits to one target into one row", () => {
    const r = withEntries([
      editorEntry({ seq: 1 }, { summary: "moved +100 on Z" }),
      editorEntry({ seq: 2 }, { summary: "moved +250 on Z" }),
    ]);
    const [row] = groupEditorEntries(r);
    expect(row.seqs).toEqual([1, 2]);
    expect(row.label).toBe("VerifyCube");
    expect(row.verb).toBe("moved");
    // The newest summary wins; every step stays available behind the expander.
    expect(row.detail).toBe("moved +250 on Z");
    expect(row.steps.map((s) => s.summary)).toEqual(["moved +100 on Z", "moved +250 on Z"]);
  });

  it("a run is only auto-revertable while every step in it is", () => {
    const r = withEntries([
      editorEntry({}, { revertable: "auto" }),
      editorEntry({}, { revertable: "manual", reason: "the rows were replaced" }),
    ]);
    const [row] = groupEditorEntries(r);
    expect(row.revertable).toBe("manual");
    expect(row.reason).toBe("the rows were replaced");
  });

  it("reads a creation as spawned and counts what it made", () => {
    const r = withEntries([
      editorEntry(
        { path: "uefn://actor/BBB/exists", tool: "spawn_actor" },
        {
          command: "spawn_actor",
          facet: "exists",
          created: [{ kind: "actor", id: "BBB", label: "New" }],
          summary: "spawned New",
        },
      ),
    ]);
    const [row] = groupEditorEntries(r);
    expect(row.verb).toBe("spawned");
    expect(row.createdCount).toBe(1);
  });

  it("falls back to the command when no facet verb fits", () => {
    expect(editorVerb("fill_data_table_from_json", "", 0)).toBe("fill data table from json");
    expect(editorVerb("duplicate_asset", "", 2)).toBe("created");
  });

  it("does not mash different actors into one row when the GUID is all zeros", () => {
    const zeros = "00000000000000000000000000000000";
    const r = withEntries([
      editorEntry(
        { seq: 1, path: `uefn://actor/${zeros}/label` },
        {
          command: "set_actor_label",
          facet: "label",
          targets: [
            { kind: "actor", id: zeros, guid: zeros, label: "Trigger", path: "/Level.Device_A" },
          ],
        },
      ),
      editorEntry(
        { seq: 2, path: `uefn://actor/${zeros}/label` },
        {
          command: "set_actor_label",
          facet: "label",
          targets: [
            { kind: "actor", id: zeros, guid: zeros, label: "Snake_EntryTrigger", path: "/Level.Device_B" },
          ],
        },
      ),
    ]);
    const rows = groupEditorEntries(r);
    expect(rows).toHaveLength(2);
    expect(rows.map((row) => row.label).sort()).toEqual(["Snake_EntryTrigger", "Trigger"]);
    expect(rows.every((row) => row.seqs.length === 1)).toBe(true);
  });
});

describe("blockedRows", () => {
  it("keeps every refusal separate rather than collapsing them", () => {
    const r = withEntries([
      { path: "hub.verse", outcome: "blocked", reason: "out of lane" },
      { path: "hub.verse", outcome: "blocked", reason: "out of lane" },
    ]);
    const rows = blockedRows(r);
    // Two attempts, two rows: "tried twice and was refused twice" is the point.
    expect(rows).toHaveLength(2);
    expect(rows.every((row) => row.outcome === "blocked" && row.reason === "out of lane")).toBe(true);
  });

  it("a blocked editor change keeps its target, not a file path", () => {
    const r = withEntries([editorEntry({ outcome: "blocked", reason: "Refused: never delete island content" })]);
    const [row] = blockedRows(r);
    expect(row.kind).toBe("editor");
    if (row.kind === "editor") expect(row.label).toBe("VerifyCube");
    expect(row.reason).toContain("never delete");
  });
});

describe("runTimeline", () => {
  it("reads in the order things happened, files and editor interleaved", () => {
    const r = withEntries([
      { path: "shop.verse" },
      editorEntry({ seq: 2 }),
      { path: "hub.verse", outcome: "blocked", reason: "out of lane" },
    ]);
    expect(runTimeline(r).map((row) => [row.kind, row.outcome])).toEqual([
      ["file", "ok"],
      ["editor", "ok"],
      ["file", "blocked"],
    ]);
  });

  it("the fixture reads as write, create, moved, blocked", () => {
    const rows = runTimeline(run);
    expect(rows.map((row) => row.firstSeq)).toEqual([1, 2, 3, 4]);
    expect(rows[2].kind).toBe("editor");
    expect(rows[3].outcome).toBe("blocked");
  });
});

describe("summaries", () => {
  it("run summary counts files, editor changes and blocked attempts apart", () => {
    const s = changesetRunSummary(run);
    expect(s).toMatchObject({
      files: 2,
      editor: 1,
      blocked: 1,
      manual: 0,
      entries: 3,
      conflicts: 1,
      outOfLane: 0,
      reverted: false,
      running: false,
    });
  });

  it("counts editor changes that have to be undone by hand", () => {
    const r = withEntries([editorEntry({}, { revertable: "manual", inverse: [] })]);
    expect(changesetRunSummary(r).manual).toBe(1);
  });

  it("file paths dedupe across runs and skip reverted", () => {
    const older = withEntries([{ path: "x" }], { run_id: "o", started: 1 });
    const newer = withEntries([{ path: "x" }, { path: "y", reverted: true }], { run_id: "n", started: 2 });
    expect(changesetFilePaths([older, newer])).toEqual(["x"]);
  });

  it("runAgentLive is true while the run or its chat is still writing", () => {
    const live = withEntries([], { status: "running", conv_id: "c1" });
    const done = withEntries([], { status: "done", conv_id: "c1" });
    expect(runAgentLive(live)).toBe(true);
    expect(runAgentLive(done)).toBe(false);
    expect(runAgentLive(done, new Set(["c1"]))).toBe(true);
    expect(runAgentLive(done, new Set(["other"]))).toBe(false);
  });

  it("conflict counts only for running runs", () => {
    const running = withEntries([{ conflict: { kind: "stale_base" } }], { status: "running", conv_id: "hacker" });
    const done = withEntries([{ conflict: { kind: "stale_base" } }], { status: "done", conv_id: "artist" });
    expect(conflictCountsByConv([running, done])).toEqual({ hacker: 1 });
  });

  it("conflict counts are one per file and clear after a later clean write", () => {
    const stale = { kind: "stale_base" } as const;
    const r = withEntries(
      [
        { path: "a.verse", ts: 1, conflict: stale },
        { path: "a.verse", ts: 2, conflict: stale },
        { path: "b.verse", ts: 3, conflict: stale },
        { path: "b.verse", ts: 4, conflict: null },
        { path: "c.verse", ts: 5, conflict: stale },
        { path: "c.verse", ts: 6, conflict: null, outcome: "blocked" },
      ],
      { status: "running", conv_id: "lead" },
    );
    expect(conflictCountsByConv([r])).toEqual({ lead: 2 });
  });

  it("status labels", () => {
    expect(statusLabel("partially_reverted")).toBe("Partly reverted");
    expect(statusLabel("cancelled")).toBe("Stopped");
  });

  it("reverted is from applied entries, not a stale run.status", () => {
    const leftover = withEntries(
      [
        { path: "a.verse", reverted: true },
        { path: "b.verse", reverted: false },
      ],
      { status: "reverted" },
    );
    const summary = changesetRunSummary(leftover);
    expect(summary.reverted).toBe(false);
    expect(summary.partiallyReverted).toBe(true);
    expect(runDisplayStatus(leftover, summary)).toBe("Partly reverted");
  });

  it("a stale reverted status is not shown when the entries are not reverted", () => {
    const r = withEntries([{ path: "a.verse" }], { status: "reverted" });
    const summary = changesetRunSummary(r);
    expect(summary.reverted).toBe(false);
    expect(runDisplayStatus(r, summary)).toBe("Done");
  });

  it("a skipped revert is a failure, not a success", () => {
    expect(
      revertFailureMessage({
        ok: false,
        run_id: "r1",
        reverted: [],
        skipped_modified: [{ seq: 1, path: "Content/Verse/a.verse" }],
        errors: [],
      }),
    ).toBe("Not reverted: a.verse no longer matches what this run wrote.");
  });
});

describe("redo targets", () => {
  it("a reverted original points at the live revert run", () => {
    const original = withEntries(
      [{ path: "a.verse", reverted: true, reverted_by_run: "revert:1" }],
      { run_id: "r1", status: "reverted" },
    );
    const compensating = withEntries([{ path: "a.verse" }], {
      run_id: "revert:1",
      source: "revert",
      reverts_run_id: "r1",
      status: "done",
    });
    expect(runRedoTargetId(original, [original, compensating])).toBe("revert:1");
    expect(redoTargetForPath("a.verse", "revert:1", [original, compensating])).toEqual({
      runId: "revert:1",
      seq: 1,
    });
    expect(liveRevertRun([original, compensating], "revert:1")?.run_id).toBe("revert:1");
  });

  it("a spent revert run is not a redo target", () => {
    const spent = withEntries([{ path: "a.verse", reverted: true }], {
      run_id: "revert:1",
      source: "revert",
      status: "reverted",
    });
    expect(liveRevertRun([spent], "revert:1")).toBeUndefined();
    expect(runRedoTargetId(spent, [spent])).toBe("");
    expect(revertHost([spent], "revert:1")).toBeNull();
  });

  it("spent or missing compensator redos the original run", () => {
    const original = withEntries(
      [{ path: "a.verse", reverted: true, reverted_by_run: "revert:ghost" }],
      { run_id: "r1", status: "reverted" },
    );
    expect(runRedoTargetId(original, [original])).toBe("r1");
    expect(redoTargetForPath("a.verse", "revert:ghost", [original])).toBeNull();
    expect(revertHost([original], "revert:ghost")?.run_id).toBe("revert:ghost");
  });
});

describe("program slots", () => {
  it("names the program from the slot scheme", () => {
    expect(programOfSlot("uefn://actor/AAA/transform")).toBe("uefn");
    expect(programOfSlot("blender://object/Cube/mesh")).toBe("blender");
    expect(programOfSlot("Content/Verse/a.verse")).toBe("file");
    expect(programLabel("uefn")).toBe("UEFN");
    expect(programLabel("file")).toBe("Files");
  });

  it("keeps a Blender cube off the UEFN slot", () => {
    const r = withEntries([
      editorEntry(),
      {
        path: "blender://object/Cube/exists",
        op: "editor",
        tool: "blender_execute_blender_code",
        editor: {
          command: "blender_execute_blender_code",
          kind: "object",
          facet: "exists",
          program: "blender",
          targets: [{ kind: "other", id: "Cube", label: "Cube" }],
          revertable: "auto",
          summary: "added Cube",
        },
      },
    ]);
    const rows = groupEditorEntries(r);
    expect(rows.map((x) => x.program).sort()).toEqual(["blender", "uefn"]);
    expect(programOfRow(rows.find((x) => x.program === "blender")!)).toBe("blender");
  });

  it("clusters interleaved programs so each header appears once", () => {
    const r = withEntries([
      { path: "Content/Verse/a.verse", ts: 1, seq: 1 },
      editorEntry({ ts: 2, seq: 2, path: "uefn://actor/A/transform" }),
      { path: "Content/Verse/b.verse", ts: 3, seq: 3 },
      editorEntry({ ts: 4, seq: 4, path: "uefn://actor/B/transform" }),
    ]);
    const clustered = clusterRowsByProgram(runTimeline(r));
    expect(clustered.map(programOfRow)).toEqual(["file", "file", "uefn", "uefn"]);
  });

  it("clusters kinds inside each program", () => {
    const r = withEntries([
      editorEntry({ ts: 1, seq: 1, path: "uefn://actor/A/transform" }),
      editorEntry(
        { ts: 2, seq: 2, path: "uefn://entity/E/exists" },
        { kind: "entity", command: "create_entity", facet: "exists", summary: "created E" },
      ),
      editorEntry({ ts: 3, seq: 3, path: "uefn://actor/B/transform" }),
    ]);
    const clustered = clusterRowsByProgramAndKind(runTimeline(r));
    expect(clustered.map((row) => rowSortKind(row))).toEqual(["actor", "actor", "entity"]);
  });

  it("writes a Smart Revert brief that names the program and the later writer", () => {
    const text = formatSmartRevertBrief({
      program: "uefn",
      path: "uefn://verse/Game/editable",
      label: "NPCSpawner1",
      command: "wire_verse_device_ref",
      reason: "the editor did not report how to undo this",
      laterWriter: { name: "Animation Engineer", runId: "r9", seq: 3 },
    });
    expect(text).toContain("Undo only this item");
    expect(text).toContain("Program: UEFN");
    expect(text).toContain("wire_verse_device_ref");
    expect(text).toContain("Animation Engineer");
  });

  it("sorts a run's rows by time, name, or kind, either direction", () => {
    const rows = runTimeline(
      withEntries([
        editorEntry({ ts: 30, seq: 1 }, { targets: [{ kind: "actor", id: "A", guid: "A", label: "Zebra" }] }),
        { path: "Content/Verse/Shop/apple.verse", ts: 10, seq: 2 },
        editorEntry(
          { ts: 20, seq: 3, path: "uefn://device/B/label" },
          { kind: "device", targets: [{ kind: "device", id: "B", guid: "B", label: "Camera" }] },
        ),
      ]),
    );
    expect(sortChangeRows(rows, "time", "asc").map(rowSortName)).toEqual(["apple.verse", "camera", "zebra"]);
    expect(sortChangeRows(rows, "time", "desc").map(rowSortName)).toEqual(["zebra", "camera", "apple.verse"]);
    expect(sortChangeRows(rows, "name", "asc").map(rowSortName)).toEqual(["apple.verse", "camera", "zebra"]);
    expect(sortChangeRows(rows, "kind", "asc").map(rowSortKind)).toEqual(["actor", "device", "file"]);
  });

  it("sorts run accordions by time, name, kind, or model", () => {
    const zed = withEntries([{ path: "Content/Verse/z.verse" }], {
      run_id: "z",
      ducky_name: "Zed",
      started: 30,
      model: "claude-sonnet-5",
    });
    const amy = withEntries(
      [editorEntry({ ts: 10, seq: 1 }, { targets: [{ kind: "actor", id: "A", guid: "A", label: "Cube" }] })],
      { run_id: "a", ducky_name: "Amy", started: 10, model: "gpt-5" },
    );
    expect(sortRuns([amy, zed], "time", "asc").map((r) => r.ducky_name)).toEqual(["Zed", "Amy"]);
    expect(sortRuns([amy, zed], "time", "desc").map((r) => r.ducky_name)).toEqual(["Amy", "Zed"]);
    expect(sortRuns([zed, amy], "name", "asc").map((r) => r.ducky_name)).toEqual(["Amy", "Zed"]);
    expect(sortRuns([zed, amy], "kind", "asc").map((r) => r.ducky_name)).toEqual(["Amy", "Zed"]);
    expect(sortRuns([zed, amy], "model", "asc").map((r) => r.ducky_name)).toEqual(["Zed", "Amy"]);
  });
});

describe("sandbox copies and other projects", () => {
  it("a sandbox copy's writes are a row of their own that nothing can revert", () => {
    const r = withEntries([{ path: "a.txt" }, { path: "a.txt", sandbox: true }]);
    expect(groupChangesetEntries(r).map((row) => [row.path, row.sandbox])).toEqual([["a.txt", true], ["a.txt", false]]);
    const rows = runTimeline(r).filter((row) => row.kind === "file");
    expect(new Set(rows.map((row) => row.key)).size).toBe(2);
    expect(rows.map(rowInSandbox)).toEqual([false, true]);
    expect(changesetRunSummary(r).undoable).toBe(1);
    const copyOnly = withEntries([{ path: "a.txt", sandbox: true, reverted: false }]);
    expect([changesetRunSummary(copyOnly).undoable, changesetRunSummary(copyOnly).reverted]).toEqual([0, false]);
  });

  it("another project's run and an archived one are locked", () => {
    expect(runLocked(withEntries([], { open_project: true }))).toBe(false);
    expect(runLocked(withEntries([], { open_project: false }))).toBe(true);
    expect(runLocked(withEntries([], { archived: true }))).toBe(true);
    expect(runLocked(withEntries([]))).toBe(false);
  });
});
