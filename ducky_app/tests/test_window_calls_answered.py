"""Every window call the page makes has an answer in the backend or the launcher, and no
answer sends it on to the old Python window, which the app no longer starts.

"Choose file", Exit, "Show me" and a sound's import died quietly that way: their names were
still answered, by a hand-off to a window that wasn't there.

Plain text reading of the sources: no app, no build."""

from __future__ import annotations

import re
from pathlib import Path

_REPO = Path(__file__).resolve().parents[2]
_WEB = _REPO / "ducky_app" / "frontend" / "ui_web" / "web" / "src"
_TYPES = _WEB / "types" / "panel.ts"
_LAUNCHER = _REPO / "native_launcher"
_BACKEND = _LAUNCHER / "crates" / "backend" / "src"
_SERVER_LIB = _LAUNCHER / "crates" / "server" / "src" / "lib.rs"
_SHIM_LIB = _LAUNCHER / "crates" / "shim" / "src" / "lib.rs"
_APP = _LAUNCHER / "app" / "src"
# The file that defines the hand-off itself.
_SHELL = "port_window/shell.rs"

# Window calls the page makes that nothing answers yet. It only shrinks.
ALLOWED: frozenset[str] = frozenset()

_MEMBER = re.compile(r"^  (\w+)\??\(", re.M)
_CALL = re.compile(r"\.(\w+)\s*(?:\?\.)?\s*\(")
_QUOTED = re.compile(r"""["'](\w+)["']""")
_RUST_QUOTED = re.compile(r'"(\w+)"')
_TABLE = re.compile(r"\bMethod\s*\{")
_MACRO_BLOCK = re.compile(r"\b\w+!\s*\{(.*?)\n\s*\}", re.S)
_WORD = re.compile(r"\b([a-z_][a-z0-9_]*)\b")
_ARM = re.compile(r'"(\w+)"(?:\s*\|\s*"\w+")*\s*=>')
_ROUTE = re.compile(r'"/__panel_api/(\w+)"')
_FORWARD = re.compile(r"shell::forward\s*\(|shell_base\s*\(\s*\)")
_FORWARDED_NAME = re.compile(r'shell::forward\s*\(\s*"(\w+)"')


def _read(path: Path) -> str:
    return path.read_text(encoding="utf-8", errors="replace")


def _rust_files(root: Path) -> dict[str, str]:
    return {path.relative_to(root).as_posix(): _read(path) for path in sorted(root.rglob("*.rs"))}


def _is_page_code(path: Path) -> bool:
    name = path.name
    if name.endswith(".d.ts") or ".test." in name or ".spec." in name:
        return False
    if {"__tests__", "__mocks__", "test", "tests"} & set(path.parts):
        return False
    return path != _TYPES


def panel_methods(types_text: str) -> set[str]:
    """The `PanelApi` members: the names the page can call on the window."""
    start = types_text.index("export interface PanelApi {")
    end = types_text.index("\n}\n", start)
    return set(_MEMBER.findall(types_text[start:end]))


def page_calls(sources: dict[str, str], methods: set[str]) -> dict[str, str]:
    """Each `PanelApi` method a page file calls (`api.name(`, `api?.name?.(`) or names in a
    string (`callOverHttp("send_message", ...)`), with the first file that does."""
    found: dict[str, str] = {}
    for name, text in sorted(sources.items()):
        for word in set(_CALL.findall(text)) | set(_QUOTED.findall(text)):
            if word in methods:
                found.setdefault(word, name)
    return found


def _block(text: str, start: str) -> set[str]:
    at = text.find(start)
    if at < 0:
        return set()
    return set(_RUST_QUOTED.findall(text[at : text.index("];", at)]))


def backend_answers(files: dict[str, str]) -> set[str]:
    """The names the backend's method tables give: the keys and macro lists of every file
    that builds a `Method { .. }` table, and every `"name" =>` match arm."""
    names: set[str] = set()
    for text in files.values():
        names |= set(_ARM.findall(text))
        if not _TABLE.search(text):
            continue
        names |= set(_RUST_QUOTED.findall(text))
        for body in _MACRO_BLOCK.findall(text):
            names |= set(_WORD.findall(body))
    return names


def launcher_answers(shim: str, server: str, app_files: dict[str, str]) -> set[str]:
    """The window names the launcher answers itself, its panes' and captures' methods, and
    the HTTP routes of the UI port."""
    names = _block(shim, "pub const WINDOW_NAMES") | set(_ROUTE.findall(server))
    for text in app_files.values():
        names |= _block(text, "const METHODS")
    return names


def unanswered(calls: dict[str, str], answered: set[str], allowed: frozenset[str]) -> list[str]:
    return sorted(f"{name} (called in {where})" for name, where in calls.items() if name not in answered and name not in allowed)


def shell_forwards(files: dict[str, str]) -> list[str]:
    """Every line that hands a call to the old window's port (`shell::forward`,
    `shell_base()`), outside the file that defines them; comments don't count."""
    found = []
    for name, text in sorted(files.items()):
        if name == _SHELL:
            continue
        for number, line in enumerate(text.splitlines(), 1):
            code = line.split("//", 1)[0]
            if _FORWARD.search(code):
                said = _FORWARDED_NAME.search(code)
                found.append(f"{name}:{number}" + (f" ({said.group(1)})" if said else ""))
    return found


def _forwarded_table(files: dict[str, str]) -> list[str]:
    """The names a `shell! { .. }` table sends on as they came."""
    text = files.get("port_window/mod.rs", "")
    at = text.find("shell! {", text.find("let forwarded"))
    if at < 0:
        return []
    return sorted(set(re.findall(r"^\s*(\w+)\s*=>", text[at : text.index("};", at)], re.M)))


def test_every_window_call_the_page_makes_is_answered() -> None:
    methods = panel_methods(_read(_TYPES))
    assert len(methods) > 300, f"read only {len(methods)} PanelApi methods: the interface moved"
    sources = {path.relative_to(_WEB).as_posix(): _read(path) for path in sorted(_WEB.rglob("*.ts*")) if _is_page_code(path)}
    calls = page_calls(sources, methods)
    assert len(calls) > 200, f"found only {len(calls)} page calls: the call style moved"
    answered = backend_answers(_rust_files(_BACKEND)) | launcher_answers(_read(_SHIM_LIB), _read(_SERVER_LIB), _rust_files(_APP))
    missing = unanswered(calls, answered, ALLOWED)
    assert not missing, f"the page calls these and neither the backend nor the launcher answers them: {missing}"
    stale = sorted(name for name in ALLOWED if name in answered or name not in calls)
    assert not stale, f"answered now or no longer called, take off ALLOWED: {stale}"


def test_no_answer_sends_a_call_on_to_the_old_window() -> None:
    files = _rust_files(_BACKEND)
    assert _SHELL in files, "the old window's hand-off moved: point _SHELL at it"
    forwards = shell_forwards(files)
    assert not forwards, (
        "these answers send the call to the old Python window, which the app no longer starts, "
        f"so the person's click does nothing (tables: {_forwarded_table(files)}): {forwards}"
    )


def test_a_call_with_no_answer_is_caught() -> None:
    types = "export interface PanelApi {\n  pick_file?(accept: string): Promise<string>;\n  get_x(): Promise<void>;\n  shown(): void;\n}\n"
    methods = panel_methods(types)
    assert methods == {"pick_file", "get_x", "shown"}
    calls = page_calls({"a.tsx": "void getApi()?.pick_file?.('*.png');", "b.ts": 'callOverHttp("get_x", [])'}, methods)
    assert calls == {"pick_file": "a.tsx", "get_x": "b.ts"}
    rust = {"area/mod.rs": 'let t = table! {\n    files::get_x => Anyone,\n};\nMethod { run: f };\n'}
    assert unanswered(calls, backend_answers(rust), frozenset()) == ["pick_file (called in a.tsx)"]
    assert unanswered(calls, backend_answers(rust), frozenset({"pick_file"})) == []
    launcher = launcher_answers('pub const WINDOW_NAMES: &[&str] = &[\n    "pick_file",\n];', "", {})
    assert unanswered(calls, backend_answers(rust) | launcher, frozenset()) == []


def test_a_forward_to_the_old_window_is_caught() -> None:
    files = {
        _SHELL: "pub fn shell_base() -> String { x }\npub async fn forward() { shell_base() }\n",
        "area/mod.rs": '// shell::forward("noted") in a comment\nOk(shell::forward("pick_file", args).await?)\n',
        "lib.rs": "let base = port_window::shell::shell_base();\n",
        "fine.rs": "let base = local_base();\n",
    }
    assert shell_forwards(files) == ["area/mod.rs:2 (pick_file)", "lib.rs:1"]
