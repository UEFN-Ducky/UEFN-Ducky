"""Sandbox: the refusals, the folder rules and a sandbox opened, run in, read and stopped
give the same answers from both backends. Everything runs in the test's own app data with
no window; nothing touches the person's sandboxes, programs or repos."""

from __future__ import annotations

import os
from typing import Any

from .parity_harness import plain
from .sandbox_compat import skip_without_walls

_COMMANDS = (
    "", "git status", "git push", "git push origin HEAD:main", "GIT  PUSH --force", "git -C x status", "npm publish", "cargo publish",
    "gh release create v1", "twine upload dist/*", "flyctl deploy", "vercel --prod", "vercel dev", "py marketplace_upload.py",
    "npm ci && npm test", "echo git pusher", "pip install requests", "git commit -m 'push it'", "cargo build",
    "docker run alpine", "docker compose up", "docker-compose up", "podman ps", "kubectl get pods", "helm install x",
    "kind create cluster", "cd x && docker build .", "DOCKER_HOST=x docker ps", "docker.exe ps", '"docker" "ps"',
    "echo docker", "cat docker-compose.yml", "npm i dockerode", "./docker-like-tool", 'git commit -m "add kubectl docs"',
)  # fmt: skip


def _probe(rust_store: Any, what: str, /, **body: Any) -> Any:
    status, answer = rust_store.request(f"/__rs/sandbox/{what}", body)
    assert status == 200, answer
    return answer


def test_the_refusals_are_pythons(rust_store) -> None:
    from backend.sandbox.policy import refusal

    for command in _COMMANDS:
        assert _probe(rust_store, "refusal", command=command) == refusal(command), command
    assert _probe(rust_store, "refusal", command="git push") == (
        "Push from the project: run git push origin <commit>:<branch> in the project folder. "
        "A worktree's commits are already in the project's repo.")


def test_a_chat_id_is_checked_the_same(rust_store) -> None:
    from backend.sandbox import paths

    for conv_id in ("chat-1", "a.b_c", "", "..", ".", "a/b", "x" * 81, " padded "):
        try:
            expected: Any = {"ok": True, "conv_id": paths.valid_conv(conv_id)}
        except ValueError as exc:
            expected = {"ok": False, "error": str(exc)}
        assert _probe(rust_store, "valid_conv", conv_id=conv_id) == expected, conv_id


def _same_shape(value: Any) -> Any:
    """A result without the folders, ids, times and Rust-only wall fields that differ by nature;
    both backends run on this PC, so their wording is compared too."""
    from .sandbox_compat import portable

    return portable(value, same_host=True)


def test_a_sandbox_opens_runs_reads_and_stops_the_same(rust_store, python) -> None:
    seen = []
    # Rust's walls on Windows hold no bash: a run there names PowerShell (d1835d208).
    shell = "powershell" if os.name == "nt" else "bash"
    for backend in (python, rust_store):
        conv = f"parity-sandbox-{backend.name}"

        def call(name: str, backend: Any = backend, **args: Any) -> Any:
            status, reply = plain(backend.call("sandbox_call", name, {"conv_id": conv, **args}))
            assert status == 200 and reply["ok"] is True, f"{backend.name} {name}{args}: {reply}"
            return reply["result"]

        missing = call("status")
        opened = call("open")
        refused = call("run", command="git push origin HEAD:main")
        ran = call("run", command="echo parity-ok", shell=shell, timeout_s=60)
        if backend is rust_store:
            skip_without_walls(opened, ran)
        assert ran.get("ok") is True and "parity-ok" in str(ran.get("output_tail", "")), f"{backend.name}: {ran}"
        background = call("run", command="echo parity-bg", shell=shell, background=True)
        page = call("output", session_id=background.get("session_id", ""))
        stopped = call("stop", pid=999_999_999)
        cleared = call("clear")
        if backend is rust_store:
            # Rust ends the shells sitting in the sandbox before deleting it (Dec 12 2026), so its
            # folder goes on Windows too; the Python twin's clear leaves the folder its sandbox
            # terminal still sits in.
            assert cleared.get("ok") is True, cleared
        missing, opened, background = _same_shape(missing), _same_shape(opened), _same_shape(background)
        seen.append(_same_shape([
            sorted(missing), missing.get("exists"), opened.get("ok"), sorted(opened), refused, ran.get("ok"),
            background.get("ok"), sorted(background), page.get("ok"), stopped,
        ]))
    theirs, ours = seen
    assert ours == theirs, f"\n rust   {ours}\n python {theirs}"


def test_a_missing_chat_is_refused_the_same(rust_store, python) -> None:
    seen = []
    for backend in (python, rust_store):
        replies = []
        for method, args in (("sandbox_call", ("run", {"conv_id": "", "command": "echo x"})), ("sandbox_call", ("nope", {"conv_id": "chat-1"})),
                             ("sandbox_status", ("",)), ("sandbox_delete", ("parity-never-opened",))):
            status, reply = plain(backend.call(method, *args))
            assert status == 200, f"{backend.name} {method}: {reply}"
            replies.append(_same_shape(reply))
        seen.append(replies)
    theirs, ours = seen
    assert ours == theirs, f"\n rust   {ours}\n python {theirs}"


_URLS = (
    "https://8.8.8.8/x.zip", "http://1.1.1.1:443/a", "https://1.1.1.1:80/a", "ftp://8.8.8.8/x", "file:///C:/x", "not a url",
    "http://user:pw@8.8.8.8/", "http://user@8.8.8.8/", "http://localhost/x", "http://LOCALHOST./x", "http://box.local/x",
    "http://8.8.8.8:8080/", "http://127.0.0.1/", "http://10.0.0.1/", "http://192.168.1.1/", "http://169.254.169.254/latest",
    "http://0.0.0.0/", "http://224.0.0.1/", "http://[::1]/", "http://[fe80::1]/", "http://[fc00::1]/", "http://[::ffff:127.0.0.1]/",
    "http://[2001:db8::1]/", "https://[2606:4700:4700::1111]/", "  https://8.8.4.4/padded  ",
)  # fmt: skip


def test_urls_are_refused_the_same(rust_store) -> None:
    """IP literals only: neither side looks a name up."""
    from backend.tools.core.web_lookup import reject_url

    for url in _URLS:
        assert _probe(rust_store, "reject_url", url=url) == (reject_url(url) or ""), url


def test_download_names_and_run_times_are_pythons(rust_store) -> None:
    from backend.sandbox import service
    from backend.sandbox.fetch import safe_name

    for raw in ("https://x.org/a/My%20File (1).zip?x=1#f", "https://x.org/", "https://x.org", "my.zip", "..", "a/b/c.tar.gz", "%E2%9C%93.txt",
                "https://x.org/" + "n" * 200 + ".bin", "___.x.__"):
        assert _probe(rust_store, "safe_name", raw=raw) == safe_name(raw), raw
    for secs in (0, 0.4, 59.5, 60, 61, 3725.2):
        assert _probe(rust_store, "took", secs=secs) == service._took(secs), secs


def test_the_allow_card_and_its_answers_are_pythons(rust_store, monkeypatch) -> None:
    """The sandbox tools' Allow card: the question asked and what each answer means."""
    import json

    from backend.sandbox import policy
    from backend.tools.panel import panel_ui, permission_prompt

    monkeypatch.setattr(permission_prompt, "allows_sandbox", lambda conv: False)
    monkeypatch.setattr(permission_prompt, "allow_sandbox", lambda conv: None)
    for what, detail in (("Run a command", "echo hi"), ("Download https://x.org/a.zip", "x" * 2000), ("", "")):
        asked: list[Any] = []
        monkeypatch.setattr(panel_ui, "ducky_ask_user", lambda questions, title="": asked.append(questions) or "{}")
        policy.ask_to_run("chat-1", what, detail)
        assert _probe(rust_store, "card", what=what, detail=detail) == asked[0], what
    answers = (
        {"ok": True, "answers": {"sandbox_run": {"selected": ["sandbox"]}}}, {"ok": True, "answers": {"sandbox_run": {"selected": ["once"]}}},
        {"ok": True, "answers": {"sandbox_run": {"selected": ["deny"]}}}, {"ok": True, "answers": {}}, {"ok": False, "error": "Stopped by the person."},
        {"ok": True, "answers": {"sandbox_run": {"selected": ["once", "sandbox"]}}}, [],
    )  # fmt: skip
    for answer in answers:
        monkeypatch.setattr(panel_ui, "ducky_ask_user", lambda questions, title="", answer=answer: json.dumps(answer))
        assert _probe(rust_store, "card_answer", answer=answer) == policy.ask_to_run("chat-1", "Run a command", "echo"), answer


def test_a_sandbox_command_in_a_workflow_still_asks(rust_store) -> None:
    """Python's sandbox card ignores workflow grants: a held grant for this very command, from
    a run this chat started, still shows the card when the chat allows nothing."""
    from backend.tools.panel import permission_prompt

    for conv, command in (("parity-sandbox-wf", "npm test"), ("parity-sandbox-wf", ""), ("", "npm test")):
        expected = bool(conv) and permission_prompt.allows_sandbox(conv)
        assert _probe(rust_store, "skips_card", conv_id=conv, command=command) is expected is False, (conv, command)


def test_fetch_clone_setup_and_mcp_refuse_the_same(rust_store, python) -> None:
    """Every case is refused before anything downloads, clones or starts."""
    seen = []
    for backend in (python, rust_store):
        conv = f"parity-sandbox-refusals-{backend.name}"
        replies = []
        for name, args in (
            ("fetch", {"url": "http://127.0.0.1/x.zip"}), ("fetch", {"url": "ftp://8.8.8.8/x"}), ("fetch", {"url": "http://8.8.8.8:8080/x"}),
            ("clone", {"repo": "git@github.com:a/b.git"}), ("clone", {"repo": "http://8.8.8.8/a.git"}), ("clone", {"repo": "https://10.0.0.1/a.git"}),
            # A language only Rust knows (ruby) answers with its container image instead: runtimes.rs tests that.
            ("clone", {"repo": "https://localhost/a.git"}), ("setup", {"runtime": "cobol"}), ("setup", {"runtime": ""}),
            ("mcp", {}), ("mcp", {"url": "http://127.0.0.1:1/mcp"}), ("mcp", {"url": "http://8.8.8.8/mcp"}),
        ):
            status, reply = plain(backend.call("sandbox_call", name, {"conv_id": conv, **args}))
            assert status == 200 and reply["ok"] is True, f"{backend.name} {name}{args}: {reply}"
            if backend is rust_store:
                skip_without_walls(reply["result"])
            replies.append(_same_shape(reply["result"]))
        status, cleared = plain(backend.call("sandbox_call", "clear", {"conv_id": conv}))
        assert status == 200, cleared
        seen.append(replies)
    theirs, ours = seen
    assert ours == theirs, f"\n rust   {ours}\n python {theirs}"


def test_a_healthy_answer_matches_across_platforms() -> None:
    """Folders, pids, clocks, wall and wording may differ; owner, action and revision may not."""
    import copy

    from .sandbox_compat import HEALTHY, differences

    rust = copy.deepcopy(HEALTHY)
    rust.update(path="/home/x/sandboxes/chat-1", wall="bwrap")
    rust["apps"][0].update(pid=7, started="2026-12-13T10:00:01Z")
    assert differences(HEALTHY, rust) == []


def test_a_changed_owner_action_or_refusal_code_fails() -> None:
    import copy

    from .sandbox_compat import CLEANUP, HEALTHY, REFUSAL, differences

    foreign = copy.deepcopy(HEALTHY)
    foreign["apps"][0]["revision"] = 3
    foreign["owner"] = "chat-2"
    assert differences(HEALTHY, foreign) == ["apps[0].revision: 2 != 3", "owner: 'chat-1' != 'chat-2'"]
    other_code = {**REFUSAL, "code": "not_found", "error": "Different words on Linux."}
    assert differences(REFUSAL, other_code) == ["code: 'mode_read_only' != 'not_found'"]
    assert differences(REFUSAL, {**REFUSAL, "error": "Other words.", "fix": ""}) == []
    assert differences(CLEANUP, {**CLEANUP, "cleanup": ["work"]}) == ["cleanup: 3 items != 1"]


def test_a_field_one_backend_adds_fails_unless_it_is_platform_specific() -> None:
    from .sandbox_compat import HEALTHY, differences, unsupported

    assert differences(HEALTHY, {**HEALTHY, "extra": 1}) == ["extra: rust only"]
    assert differences({**HEALTHY, "extra": 1}, HEALTHY) == ["extra: python only"]
    assert differences(HEALTHY, {**HEALTHY, "enforced_by": "watchdog", "os": "linux"}) == []
    gone = unsupported("gpu")
    assert differences(gone, {**gone, "error": "No GPU passthrough on macOS.", "fix": "Use a Linux PC."}) == []
    assert differences(gone, unsupported("kubernetes")) == ["capability: 'gpu' != 'kubernetes'"]
    assert differences(gone, {**gone, "code": "engine_unavailable"}) == ["code: 'unsupported' != 'engine_unavailable'"]


def test_compared_fields_are_never_excluded_and_codes_match_rust() -> None:
    import re
    from pathlib import Path

    from . import sandbox_compat as compat

    assert not compat.PLATFORM_FIELDS & compat.COMPARED_FIELDS
    assert set(compat.SERVICE_REVISION_FIELDS) <= compat.COMPARED_FIELDS
    assert compat.unsupported("x")["code"] in compat.PORTABLE_ERRORS and compat.REFUSAL["code"] in compat.PORTABLE_ERRORS
    catalog = (Path(__file__).resolve().parents[3] / "native_launcher/crates/backend/src/mcp/catalog.rs").read_text(encoding="utf-8")
    codes = re.search(r"FAILURE_CODES: &\[&str\] = &\[(.*?)\];", catalog, re.S)
    assert codes and tuple(re.findall(r'"([a-z_]+)"', codes.group(1))) == compat.TOOL_ERRORS
    block = catalog.split("pub const SANDBOX_TOOLS", 1)[1].split("\n];", 1)[0]
    tools = re.findall(r'name: "(sandbox_\w+)".*?timeout_s: (\d+), max_output_chars: ([\d_]+)', block, re.S)
    assert {n: (int(t), int(c.replace("_", ""))) for n, t, c in tools} == compat.TOOL_DEFAULTS


def test_an_old_answer_and_a_new_walled_one_compare_equal() -> None:
    """Rust's wall and denial fields are intentional, each with its reason; nothing else is new."""
    from .sandbox_compat import COMPARED_FIELDS, INTENTIONAL, differences, portable

    old = {"ok": True, "exit_code": 0, "output_tail": "hi"}
    new = {**old, "walls": "native", "walls_backend": "processcontainer", "walls_why": "", "denied": [], "denied_note": "x"}
    assert differences(old, new) == []
    assert differences(old, {**new, "sandbox_env": {"TOKEN": "x"}}) == ["sandbox_env: rust only"]
    assert all(reason.strip() for reason in INTENTIONAL.values()) and not INTENTIONAL.keys() & COMPARED_FIELDS
    refused = {"ok": False, "code": "not_found", "error": "No such sandbox.", "walls": False}
    assert portable(refused, same_host=True) == {"ok": False, "code": "not_found", "error": "No such sandbox."}
    assert differences(refused, {**refused, "error": "Other words."}) == []


def test_cancelled_and_timed_out_jobs_are_told_apart() -> None:
    from .sandbox_compat import TOOL_ERRORS, differences

    cancelled = {"job_id": "j1", "phase": "done", "failure_code": "cancelled", "error": "Stopped by the person.", "at": 1}
    assert {"cancelled", "timeout"} <= set(TOOL_ERRORS)
    assert differences(cancelled, {**cancelled, "at": 2, "error": "Stopped."}) == []
    assert differences(cancelled, {**cancelled, "failure_code": "timeout"}) == ["failure_code: 'cancelled' != 'timeout'"]
    assert differences(cancelled, {**cancelled, "job_id": "j2"}) == ["job_id: 'j1' != 'j2'"]


def test_every_probe_is_registered_once_and_named_in_compat() -> None:
    import re
    from collections import Counter
    from pathlib import Path

    from .sandbox_compat import HOST_PROBES

    source = (Path(__file__).resolve().parents[3] / "native_launcher/crates/backend/src/sandbox/mod.rs").read_text(encoding="utf-8")
    probes = source.split("pub fn probe(", 1)[1].split("pub fn routes(", 1)[0]
    arms = Counter(re.findall(r'^\s+"([a-z_]+)" =>', probes, re.M))
    assert not [name for name, n in arms.items() if n > 1], arms
    assert set(HOST_PROBES) <= set(arms), set(HOST_PROBES) - set(arms)


def test_a_foreign_sandbox_never_shows_in_another_chats_reads(rust_store, python) -> None:
    """Chat B reading status or output never sees chat A's id, folder or output, on either backend."""
    import json

    for backend in (python, rust_store):
        owner, other = f"parity-owner-a-{backend.name}", f"parity-owner-b-{backend.name}"

        def call(conv: str, name: str, backend: Any = backend, **args: Any) -> Any:
            status, reply = plain(backend.call("sandbox_call", name, {"conv_id": conv, **args}))
            assert status == 200, f"{backend.name} {name}: {reply}"
            return reply

        call(owner, "open")
        session = (call(owner, "run", command="echo secret-of-a", background=True).get("result") or {}).get("session_id", "")
        try:
            for name, args in (("status", {}), ("output", {"session_id": session}), ("stop", {"pid": 999_999_999})):
                seen = json.dumps(call(other, name, **args))
                assert owner not in seen and "secret-of-a" not in seen, f"{backend.name} {name}: {seen}"
            seen = json.dumps(plain(backend.call("sandbox_status", other))[1])
            assert owner not in seen, f"{backend.name} sandbox_status: {seen}"
        finally:
            call(owner, "clear")
            call(other, "clear")
