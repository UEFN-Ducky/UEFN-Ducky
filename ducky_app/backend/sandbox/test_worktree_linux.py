"""Linux sandbox: worktree on POSIX, bash runs from work/."""

from __future__ import annotations

import os
import shlex
import shutil
import subprocess

import pytest

pytestmark = pytest.mark.skipif(os.name == "nt", reason="Linux sandbox")


@pytest.mark.skipif(not shutil.which("git"), reason="needs git")
def test_git_worktree_is_a_plain_posix_checkout(tmp_path):
    repo, wt = tmp_path / "repo", tmp_path / "wt"
    git = ["git", "-c", "user.email=t@t", "-c", "user.name=t"]
    subprocess.run([*git, "init", "-q", str(repo)], check=True)
    (repo / "a.sh").write_text("echo hi\n")
    (repo / "a.sh").chmod(0o755)
    os.symlink("a.sh", repo / "link")  # symlinks (where Windows has junctions) survive the worktree
    subprocess.run([*git, "-C", str(repo), "add", "."], check=True)
    subprocess.run([*git, "-C", str(repo), "commit", "-qm", "x"], check=True)
    subprocess.run([*git, "-C", str(repo), "worktree", "add", "--detach", str(wt), "HEAD"], check=True,
                   capture_output=True)
    assert (wt / "link").is_symlink() and os.access(wt / "a.sh", os.X_OK)


def test_sandbox_run_uses_bash_from_work(tmp_path):
    from backend.sandbox.service import _from_work

    work = tmp_path / "it's work"
    (work / "sub").mkdir(parents=True)
    cmd = _from_work("bash", work, "pwd")
    out = subprocess.run(["bash", "-c", "cd / && " + cmd], capture_output=True, text=True, check=True)
    assert out.stdout.strip() == str(work) and cmd.startswith("cd -- " + shlex.quote(str(work)))
    assert out.stdout.strip() == str(work) and cmd.startswith("cd -- " + shlex.quote(str(work)))
