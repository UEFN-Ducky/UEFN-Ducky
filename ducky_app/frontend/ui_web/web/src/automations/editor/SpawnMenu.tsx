import { useEffect, useRef, type Dispatch, type SetStateAction } from "react";
import type { AutomationNodeDto } from "../../types/panel";
import { Icons } from "../../icons/Icons";
import { registerTarget, targetRef, unregisterTarget } from "../../ui-targets/registry";
import { NodeIcon } from "../NodeVisuals";
import type { groupCatalog, PaletteTile, SpawnAt } from "./palette";

/** The add-node menu: search, groups of nodes, and a pick that lands where the menu was opened. */
export function SpawnMenu({ spawn, setSpawn, spawnFilter, setSpawnFilter, spawnGroups, groupsCollapsed, setGroupsCollapsed, catalog, catalogState, loadCatalog, addNodeAt }: {
  spawn: SpawnAt;
  setSpawn: (spawn: null) => void;
  spawnFilter: string;
  setSpawnFilter: (query: string) => void;
  spawnGroups: ReturnType<typeof groupCatalog>;
  groupsCollapsed: boolean;
  setGroupsCollapsed: Dispatch<SetStateAction<boolean>>;
  catalog: AutomationNodeDto[];
  catalogState: "loading" | "ready" | "failed";
  loadCatalog: () => Promise<boolean>;
  addNodeAt: (entry: PaletteTile, worldX: number, worldY: number) => void;
}) {
  const spawnSearchRef = useRef<HTMLInputElement>(null);
  useEffect(() => {
    spawnSearchRef.current?.focus({ preventScroll: true });
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setSpawn(null);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [spawn]);

  // The search box, for tours.
  useEffect(() => {
    const el = spawnSearchRef.current;
    if (!el) return;
    registerTarget("workflows.add.search", el, { route: "workflows", label: "Search nodes", kind: "input" });
    return () => unregisterTarget("workflows.add.search");
  }, [spawn]);

  return (
        <div className="aw-spawn-scrim" onMouseDown={() => setSpawn(null)}>
          <div
            className={`aw-spawn-menu${spawn.bottom !== undefined ? " is-from-below" : ""}`}
            role="dialog"
            aria-label="Add node"
            style={{
              left: spawn.x,
              top: spawn.bottom === undefined ? spawn.y : undefined,
              bottom: spawn.bottom,
              maxHeight: `min(512px, calc(100dvh - ${(spawn.bottom ?? spawn.y ?? 0) + 8}px))`,
              "--aw-spawn-origin": spawn.origin || "0 0",
            } as React.CSSProperties}
            onMouseDown={(e) => e.stopPropagation()}
          >
            <label className="aw-spawn-searchbar">
              <Icons.Search />
              <input
                ref={spawnSearchRef}
                className="aw-spawn-search"
                aria-label="Filter nodes"
                placeholder="Search nodes"
                spellCheck={false}
                value={spawnFilter}
                onChange={(e) => setSpawnFilter(e.target.value)}
              />
            </label>
            <div className="aw-spawn-section"><span>{spawn.wire ? "Add a connected node" : "Add a node"}</span><button type="button" onClick={() => setGroupsCollapsed((v) => !v)}>{groupsCollapsed ? "Expand groups" : "Collapse groups"}</button></div>
            <div className="aw-spawn-scroll">
              {spawnGroups.length ? (
                spawnGroups.map(([name, tiles]) => (
                  <details key={`${name}-${groupsCollapsed}-${!!spawnFilter}`} className="aw-acc" open={!groupsCollapsed || !!spawnFilter}>
                    <summary><NodeIcon meta={tiles[0]} /><span className="aw-acc-name">{name}</span><span className="aw-acc-count" title={`${tiles.length} node${tiles.length === 1 ? "" : "s"}`}>{tiles.length}</span></summary>
                    {tiles.map((t) => (
                      <button
                        key={t.type + (t.workflowId || "")}
                        ref={targetRef(`workflows.palette.${t.type}${t.workflowId ? `.${t.workflowId}` : ""}`, { route: "workflows", label: t.label })}
                        type="button"
                        className="aw-tile"
                        onClick={() => addNodeAt(t, spawn.worldX, spawn.worldY)}
                      >
                        <span className="aw-tile-head"><NodeIcon meta={t} /><strong>{t.label}</strong></span>
                        {t.description ? <small>{t.description}</small> : null}
                      </button>
                    ))}
                  </details>
                ))
              ) : !catalog.length && catalogState === "loading" ? (
                <p className="aw-empty-hint">Loading nodes…</p>
              ) : !catalog.length ? (
                <p className="aw-empty-hint">Could not load the node list. <button type="button" className="aw-link" onClick={() => void loadCatalog()}>Try again</button></p>
              ) : (
                <p className="aw-empty-hint">No matching nodes.</p>
              )}
            </div>
          </div>
        </div>
  );
}
