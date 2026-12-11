"""FileChangeJournal across every project's ledger: list, find, archive and clear.

The Ledger screen lists every project's runs; revert stays in the open project
(``get_run``), since the writer only reaches the open project's files.
"""

from __future__ import annotations

from pathlib import Path
from typing import Any


class AllLedgersMixin:
    """Methods of FileChangeJournal that reach every project's ledger, not only the open one's."""

    def _storages(self, project_root: str) -> list[Path]:
        """The open project's ledger first, then every other project's."""
        from backend.workspace import journal

        own = self._storage(project_root)
        if journal._use_db():
            pids = journal._repo().project_ids()
        else:
            pids = [p.name for p in own.parent.iterdir() if (p / "runs").is_dir()]
        return [own] + [own.parent / pid for pid in sorted(set(pids) - {own.name})]

    def list_all_runs(
        self,
        *,
        project_root: str,
        conv_id: str = "",
        group_id: str = "",
        limit: int = 50,
        archived: bool | None = False,
    ) -> list[dict[str, Any]]:
        """``list_runs`` (slim) over every project's ledger, newest first, each run with
        ``project_id``, ``project_name`` and ``open_project``: only the open project's revert."""
        from backend.workspace import journal

        storages = self._storages(project_root)
        conv_id = (conv_id or "").strip()
        group_ids = self.group_ids(group_id)
        want_archived = None if archived is None else bool(archived)
        ranked: list[tuple[float, int, str]] = []
        for at, storage in enumerate(storages):
            with self._lock(storage):
                catalog = self._load_catalog(storage)
                if catalog is None:
                    catalog = self._rebuild_catalog(storage)
            for rid, meta in catalog.items():
                if conv_id and str(meta.get("conv_id") or "") != conv_id:
                    continue
                if group_ids and str(meta.get("group_id") or "") not in group_ids:
                    continue
                if want_archived is not None and bool(meta.get("archived")) != want_archived:
                    continue
                ranked.append((float(meta.get("started") or 0.0), at, rid))
        ranked.sort(key=lambda t: t[0], reverse=True)
        runs: list[dict[str, Any]] = []
        for _, at, rid in ranked[:max(1, int(limit))]:
            storage = storages[at]
            with self._lock(storage):
                run = self._load_run(storage, rid)
            if isinstance(run, dict):
                pid = journal._pid(storage)
                extra = {"project_id": pid, "project_name": journal.project_name(pid), "open_project": at == 0}
                runs.append(journal._slim_run(run) | extra)
        return runs

    def _find_run(self, run_id: str, project_root: str) -> tuple[Path, dict[str, Any]] | None:
        """The ledger a run is in and the run, the open project first."""
        for storage in self._storages(project_root):
            with self._lock(storage):
                run = self._load_run(storage, run_id)
            if run is not None:
                return storage, run
        return None

    def find_run(self, run_id: str, *, project_root: str) -> dict[str, Any]:
        """A run of any project, for reading. Revert takes ``get_run``, which never leaves the
        open project: the writer only reaches the open project's files."""
        found = self._find_run(run_id, project_root)
        if found is None:
            raise ValueError(f"Changeset run not found: {run_id}")
        storage, run = found
        self._hydrate_editor_params(storage, run.get("entries") or [])
        return run

    def set_archived_everywhere(
        self, *, project_root: str, conv_id: str = "", group_id: str = "", run_id: str = "", archived: bool = True
    ) -> dict[str, int]:
        """``set_archived`` in every project's ledger: the Ledger lists them all."""
        return self._set_archived_in(self._storages(project_root), conv_id, group_id, run_id, archived)

    def _set_archived_in(
        self, storages: list[Path], conv_id: str, group_id: str, run_id: str, archived: bool
    ) -> dict[str, int]:
        from backend.workspace.journal import _OPEN_STATUSES

        conv_id = (conv_id or "").strip()
        group_ids = self.group_ids(group_id)
        run_id = (run_id or "").strip()
        want = bool(archived)
        updated = 0
        for storage in storages:
            with self._lock(storage):
                for run in self._iter_run_docs(storage):
                    if not self._match_run(run, conv_id=conv_id, group_ids=group_ids, run_id=run_id):
                        continue
                    if run.get("status") in _OPEN_STATUSES:
                        continue
                    if bool(run.get("archived")) == want:
                        continue
                    run["archived"] = want
                    run["archived_at"] = self._clock() if want else None
                    self._save_run(storage, run)
                    updated += 1
        return {"updated": updated}

    def delete_runs_everywhere(
        self, *, project_root: str, conv_id: str = "", group_id: str = "", run_id: str = "", archived_only: bool = False
    ) -> dict[str, int]:
        """``delete_runs`` in every project's ledger: the Ledger lists them all."""
        return self._delete_runs_in(self._storages(project_root), conv_id, group_id, run_id, archived_only)

    def _delete_runs_in(
        self, storages: list[Path], conv_id: str, group_id: str, run_id: str, archived_only: bool
    ) -> dict[str, int]:
        from backend.workspace.journal import _OPEN_STATUSES

        conv_id = (conv_id or "").strip()
        group_ids = self.group_ids(group_id)
        run_id = (run_id or "").strip()
        removed_runs = removed_blobs = 0
        for storage in storages:
            with self._lock(storage):
                deleted_ids: set[str] = set()
                keep: list[dict[str, Any]] = []
                for run in self._iter_run_docs(storage):
                    match = self._match_run(run, conv_id=conv_id, group_ids=group_ids, run_id=run_id)
                    if match and run.get("status") not in _OPEN_STATUSES:
                        if archived_only and not run.get("archived"):
                            keep.append(run)
                            continue
                        self._delete_run_doc(storage, run)
                        rid = str(run.get("run_id") or "")
                        if rid:
                            deleted_ids.add(rid)
                        removed_runs += 1
                        continue
                    keep.append(run)
                if deleted_ids:
                    index = self._load_index(storage)
                    for key, stamp in list(index.items()):
                        if isinstance(stamp, dict) and str(stamp.get("run_id") or "") in deleted_ids:
                            del index[key]
                    self._save_index(storage, index)
                    self._drop_catalog_ids(storage, deleted_ids)
                removed_blobs += self._sweep_orphan_blobs(storage, keep)
        return {"removed_runs": removed_runs, "removed_blobs": removed_blobs}
