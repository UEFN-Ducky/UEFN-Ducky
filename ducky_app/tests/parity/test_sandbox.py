"""Sandbox: the refusals, the folder rules and a sandbox opened, run in, read and stopped
give the same answers from both backends. Everything runs in the test's own app data with
no window; nothing touches the person's sandboxes, programs or repos."""

from __future__ import annotations

from typing import Any

from .parity_harness import plain

_COMMANDS = (
    "", "git status", "git push", "git push origin HEAD:main", "GIT  PUSH --force", "git -C x status", "npm publish", "cargo publish",
    "gh release create v1", "twine upload dist/*", "flyctl deploy", "vercel --prod", "vercel dev", "py marketplace_upload.py",
    "npm ci && npm test", "echo git pusher", "pip install requests", "git commit -m 'push it'", "cargo build",
)  # fmt: skip


def _probe(rust_store: Any, what: str, **body: Any) -> Any:
    status, answer = rust_store.request(f"/__rs/sandbox/{what}", body)
    assert status == 200, answer
    return answer


def test_the_refusals_are_pythons(rust_store) -> None:
    from backend.sandbox.policy import refusal

    for command in _COMMANDS:
        assert _probe(rust_store, "refusal", command=command) == refusal(command), command
    assert _probe(rust_store, "refusal", command="git push") == "Push from the project (its git), never from a sandbox copy."


def test_a_chat_id_is_checked_the_same(rust_store) -> None:
    from backend.sandbox import paths

    for conv_id in ("chat-1", "a.b_c", "", "..", ".", "a/b", "x" * 81, " padded "):
        try:
            expected: Any = {"ok": True, "conv_id": paths.valid_conv(conv_id)}
        except ValueError as exc:
            expected = {"ok": False, "error": str(exc)}
        assert _probe(rust_store, "valid_conv", conv_id=conv_id) == expected, conv_id


_IGNORE = ("path", "work", "sandbox", "cwd", "session_id", "started", "at", "created_at", "log", "size_mb", "last_used", "pid")


def _same_shape(value: Any) -> Any:
    """A result without the folders, ids and times that differ by nature."""
    if isinstance(value, dict):
        return {key: _same_shape(item) for key, item in value.items() if key not in _IGNORE}
    if isinstance(value, list):
        return [_same_shape(item) for item in value]
    return value


def test_a_sandbox_opens_runs_reads_and_stops_the_same(rust_store, python) -> None:
    seen = []
    for backend in (python, rust_store):
        conv = f"parity-sandbox-{backend.name}"

        def call(name: str, backend: Any = backend, **args: Any) -> Any:
            status, reply = plain(backend.call("sandbox_call", name, {"conv_id": conv, **args}))
            assert status == 200 and reply["ok"] is True, f"{backend.name} {name}{args}: {reply}"
            return reply["result"]

        missing = call("status")
        opened = call("open")
        refused = call("run", command="git push origin HEAD:main")
        ran = call("run", command="echo parity-ok", timeout_s=60)
        assert ran.get("ok") is True and "parity-ok" in str(ran.get("output", "")), f"{backend.name}: {ran}"
        background = call("run", command="echo parity-bg", background=True)
        page = call("output", session_id=background.get("session_id", ""))
        stopped = call("stop", pid=999_999_999)
        cleared = call("clear")
        seen.append(_same_shape([
            sorted(missing), missing.get("exists"), opened.get("ok"), sorted(opened), refused, ran.get("ok"),
            background.get("ok"), sorted(background), page.get("ok"), stopped, cleared.get("ok"),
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
