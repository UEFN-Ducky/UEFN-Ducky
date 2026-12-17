"""Single PTY terminal session."""

from __future__ import annotations

import codecs
import os
import re
import signal
import shlex
import sys
import threading
import time
import uuid
from collections import deque
from contextlib import contextmanager
from dataclasses import dataclass, field
from typing import Any, Callable

from frontend.ui_web.terminal.shells import TerminalShell, resolve_shell, shell_label


def pty_argv(shell: str, spawn_argv: list[str] | None, agent: bool = False) -> list[str]:
    """Argv for the PTY. A command spawn must not require Git Bash."""
    if spawn_argv:
        return [str(a) for a in spawn_argv]
    _exe, argv = resolve_shell(shell, agent=agent)
    return argv


# Output kept to redraw a terminal shown again: the last ~512 KB, in chunks merged up to 8 KB so a
# stream of tiny writes (pytest prints a progress code per test) can't push the history out.
_OUTPUT_RING_CHARS = 512 * 1024
_OUTPUT_CHUNK_CHARS = 8 * 1024
# Taskbar progress codes (OSC 9;4) never show anything; they stay out of the kept history.
_PROGRESS_SEQ_RE = re.compile(r"\x1b\]9;4;[0-9;]*(?:\x07|\x1b\\)")
# Both markers carry the run's own tag. Oct 31 2026: a timed-out command's late done marker
# finished the next command, with the old command's output and exit code. Windows exit codes
# can be negative.
_DONE_RE = re.compile(r"__DUCKY_DONE_([0-9a-f]+)__(-?\d+)__")
# Printed when a PowerShell background run ends (it runs in the shell, with no process to see).
_BG_DONE_RE = re.compile(r"__DUCKY_BGDONE_([0-9a-f]+)__")
# Printed just before an agent command runs. The typed line only spells it as a format
# string, so the shell's echo of the command (PSReadLine redraws it several times) never
# matches; what lies between this and the done marker is the command's own output.
_BEGIN_RE = re.compile(r"__DUCKY_BEGIN_([0-9a-f]+)__")
_ESCAPE_SEQ_RE = re.compile(
    r"\x1b\[[0-?]*[ -/]*[@-~]"  # CSI: colors, cursor moves, mode switches
    r"|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"  # OSC: titles, hyperlinks, progress
    r"|\x1b[@-Z\\-_]"
)
_AGENT_OUTPUT_CHARS = 8000
# An agent's command never waits on a pager or an editor. This terminal is a real console, so
# `git log` opened less and `git commit` opened vim: the agent waited out its timeout and its
# next commands were typed into them (Oct 22 2026). Codex and Claude Code run commands without
# a console, so this never happens there. Only the agent's command gets these; what the person
# types in the same terminal keeps their own settings.
_AGENT_ENV = (("GIT_PAGER", "cat"), ("GH_PAGER", "cat"), ("GIT_EDITOR", "true"), ("GH_PROMPT_DISABLED", "1"))
# The person's values are kept until a restore runs: a line stopped with Ctrl+C never reaches
# its restore, and the next agent command must not save the agent's values as theirs.
_PS_SET_AGENT_ENV = (
    "if ($null -eq $__duckyWas) { $__duckyWas = @{}; foreach ($__k in " + ",".join(f"'{k}'" for k, _ in _AGENT_ENV) + ") "
    "{ $__duckyWas[$__k] = [Environment]::GetEnvironmentVariable($__k) } }; "
    + " ".join(f"$env:{k} = '{v}';" for k, v in _AGENT_ENV) + " "
)
_PS_RESTORE_ENV = (
    "foreach ($__k in @($__duckyWas.Keys)) { [Environment]::SetEnvironmentVariable($__k, $__duckyWas[$__k]) }; "
    "$__duckyWas = $null; "
)
_BASH_AGENT_ENV = " ".join(f"{k}={v}" for k, v in _AGENT_ENV)
# Git for Windows runs node, python2.7 and a few others through winpty in any terminal named
# xterm (its profile.d/aliases.sh, written for mintty). This terminal is a real console
# (ConPTY), and there winpty outlives its program, waiting on input: Oct 31 2026 every
# `node ...` an agent ran waited out its whole timeout. Only aliases to winpty go.
_BASH_DROP_WINPTY = (
    "for __d in node ipython php php5 psql python2.7 winget; do "
    '[[ ${BASH_ALIASES[$__d]} == winpty\\ * ]] && unalias "$__d"; done; unset __d'
)
# PowerShell reads the curly single quotes as quotes too, so they are doubled like ' is.
_PS_QUOTE_RE = re.compile("(['‘’‚‛])")


def _ps_literal(text: str) -> str:
    return "'" + _PS_QUOTE_RE.sub(r"\1\1", text) + "'"


def _fish_literal(text: str) -> str:
    """fish single quotes: only \\ and \\' are escapes inside them."""
    return "'" + text.replace("\\", "\\\\").replace("'", "\\'") + "'"


def _fish_wrap(cmd: str, tag: str, background: bool) -> str:
    """An agent command typed into fish, with the same begin and done markers as bash's. Inline
    like bash's rather than a fish_postexec hook: the marker carries this run's tag and the
    person's own commands print none."""
    if background:
        # fish can't put eval in the background; a child fish runs it there. Its stdin is
        # /dev/null: fish 4 reads the tty for its terminal-query replies, and a background job
        # that reads the tty is stopped (SIGTTIN), so it never printed.
        return f"env {_BASH_AGENT_ENV} fish -c {_fish_literal(cmd)} </dev/null &\n"
    agent_env = " ".join(f"set -lx {k} {v};" for k, v in _AGENT_ENV)
    # $status after `end` is the eval's; the block keeps the variables to this command only.
    return (
        f"printf '__DUCKY_%s__\\n' BEGIN_{tag}; begin; {agent_env} eval {_fish_literal(cmd)}; end; "
        f"printf '__DUCKY_DONE_%s__%s__\\n' {tag} $status\n"
    )
# Escape sequences that ask the terminal to REPLY (device attributes ESC[c,
# status reports ESC[5n/6n, window/cell size reports ESC[14t…21t). Replaying
# them makes xterm.js answer again, and the answer reaches the shell as typed
# input — bash then "runs" junk like `1;2c`. Strip them from replay text only;
# the live stream still passes them through for real terminal negotiation.
_QUERY_SEQ_RE = re.compile(
    r"\x1b\[[?>=]?[0-9;]*[cn]"
    r"|\x1b\[(?:1[4689]|2[01])(?:;[0-9;]*)?t"
)
_APPROVAL_TIMEOUT_S = 120.0
_STOP_GRACE_S = 2.0


def plain_terminal_text(raw: str) -> str:
    """Terminal bytes as an agent should read them: no escape codes, redraws resolved."""
    text = _ESCAPE_SEQ_RE.sub("", raw or "").replace("\r\n", "\n")
    lines = []
    for line in text.split("\n"):
        # A bare carriage return redraws the line; what was written last is what shows.
        if "\r" in line:
            line = next((part for part in reversed(line.split("\r")) if part), "")
        lines.append("".join(ch for ch in line if ch == "\t" or ch >= " ").rstrip())
    return "\n".join(lines)


def agent_command_output(raw: str, tag: str = "") -> str:
    """The command's own output between its begin and done markers (the run ``tag``'s, else
    the latest run's), else the plain tail."""
    text = plain_terminal_text(raw)
    begin = None
    for begin in (m for m in _BEGIN_RE.finditer(text) if not tag or m.group(1) == tag):
        pass
    if begin:
        # A timed-out command has no done marker yet; another run's never ends this one.
        text = text[begin.end():]
        done = next((m for m in _DONE_RE.finditer(text) if m.group(1) == begin.group(1)), None)
    else:
        done = None
        for done in _DONE_RE.finditer(text):
            pass
    if done:
        text = text[:done.start()]
    return text.strip("\n")[-_AGENT_OUTPUT_CHARS:]


def _proc_stat(pid: int | str) -> tuple[str, str, int] | None:
    """Linux /proc/<pid>/stat → (name, state, parent pid); None once it is gone."""
    try:
        with open(f"/proc/{pid}/stat", "rb") as fh:
            raw = fh.read().decode("utf-8", "replace")
    except OSError:
        return None
    # The name is in parentheses and may hold spaces or parentheses itself.
    head, _, tail = raw.rpartition(")")
    fields = tail.split()
    if len(fields) < 2:
        return None
    return head.partition("(")[2].lower(), fields[0], int(fields[1])


def _psutil_snapshot() -> tuple[dict[int, list[int]], dict[int, str]]:
    """macOS has no /proc: the same snapshot from psutil (sysctl underneath)."""
    import psutil

    children: dict[int, list[int]] = {}
    names: dict[int, str] = {}
    for proc in psutil.process_iter(["pid", "ppid", "name", "status"]):
        info = proc.info
        if info.get("status") == psutil.STATUS_ZOMBIE or info.get("ppid") is None:
            continue
        children.setdefault(int(info["ppid"]), []).append(int(info["pid"]))
        names[int(info["pid"])] = str(info.get("name") or "").lower()
    return children, names


def _posix_snapshot() -> tuple[dict[int, list[int]], dict[int, str]]:
    """Every process in /proc → ({parent pid: [child pids]}, {pid: name}); zombies left out."""
    if sys.platform == "darwin":
        return _psutil_snapshot()
    children: dict[int, list[int]] = {}
    names: dict[int, str] = {}
    try:
        entries = os.listdir("/proc")
    except OSError:
        return children, names
    for entry in entries:
        if not entry.isdigit():
            continue
        stat = _proc_stat(entry)
        if stat is None or stat[1] == "Z":
            continue
        pid = int(entry)
        children.setdefault(stat[2], []).append(pid)
        names[pid] = stat[0]
    return children, names


def _process_snapshot() -> tuple[dict[int, list[int]], dict[int, str]]:
    """One Toolhelp snapshot → ({parent pid: [child pids]}, {pid: exe name})."""
    if os.name != "nt":
        return _posix_snapshot()
    import ctypes
    from ctypes import wintypes

    class PROCESSENTRY32W(ctypes.Structure):
        _fields_ = [
            ("dwSize", wintypes.DWORD),
            ("cntUsage", wintypes.DWORD),
            ("th32ProcessID", wintypes.DWORD),
            ("th32DefaultHeapID", ctypes.c_size_t),
            ("th32ModuleID", wintypes.DWORD),
            ("cntThreads", wintypes.DWORD),
            ("th32ParentProcessID", wintypes.DWORD),
            ("pcPriClassBase", ctypes.c_long),
            ("dwFlags", wintypes.DWORD),
            ("szExeFile", ctypes.c_wchar * 260),
        ]

    TH32CS_SNAPPROCESS = 0x2
    kernel32 = ctypes.windll.kernel32
    snapshot = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    children: dict[int, list[int]] = {}
    names: dict[int, str] = {}
    if snapshot == ctypes.c_void_p(-1).value:
        return children, names
    try:
        entry = PROCESSENTRY32W()
        entry.dwSize = ctypes.sizeof(PROCESSENTRY32W)
        ok = kernel32.Process32FirstW(snapshot, ctypes.byref(entry))
        while ok:
            pid = int(entry.th32ProcessID)
            children.setdefault(int(entry.th32ParentProcessID), []).append(pid)
            names[pid] = entry.szExeFile.lower()
            ok = kernel32.Process32NextW(snapshot, ctypes.byref(entry))
    finally:
        kernel32.CloseHandle(snapshot)
    return children, names


ProcessSnapshot = Callable[[], tuple[dict[int, list[int]], dict[int, str]]]


def shell_has_foreground_child(shell_pid: int, snapshot: ProcessSnapshot | None = None) -> bool:
    """True when the shell's process tree extends beyond the interactive shell.

    Git's ``bin\\bash.exe`` is a shim whose one child is the real bash, so a
    single SAME-NAMED child is collapsed before deciding: idle bash is
    shim→bash (not busy); any other descendant means a command is running.

    ``snapshot`` lets several shells share one walk of every process on the PC.
    """
    children, names = (snapshot or _process_snapshot)()
    pid = int(shell_pid)
    for _ in range(8):  # bounded walk, shim chains are shallow
        kids = children.get(pid, [])
        if not kids:
            return False
        if len(kids) == 1 and names.get(kids[0]) == names.get(pid):
            pid = kids[0]
            continue
        return True
    return True


def _tracking_job(shell_pid: int, *, guarded: bool = False) -> Any:
    """A job holding the shell and what it already started, so every later process joins it;
    None off Windows or when Windows refuses. guarded (an agent's terminal): the job is also
    capped in memory and runs below normal priority; its cap is its share of the budget every
    agent run shares (resource_guard)."""
    if os.name != "nt" or not shell_pid:
        return None
    try:
        from backend.sandbox.jobs import _Job, share_budget
        from frontend.ui_web.terminal import resource_guard

        cap = resource_guard.new_job_cap_mb() if guarded else 0
        job = _Job(cap, track_only=True, below_normal=guarded)
        if not job.assign_pid(shell_pid):
            job.close()
            return None
        if guarded:
            share_budget(job)
        # Git's bash.exe shim may have started the real bash before it joined.
        children, _names = _process_snapshot()
        seen, todo = {shell_pid}, [shell_pid]
        while todo:
            for kid in children.get(todo.pop(), []):
                if kid not in seen:
                    seen.add(kid)
                    job.assign_pid(kid)
                    todo.append(kid)
        return job
    except Exception:
        return None


# A terminal's console host (ConPTY): conhost.exe, or the OpenConsole.exe pywinpty bundles. It is
# a child of Ducky, not of the shell, so a tree kill of the shell never reaches it.
_CONSOLE_HOSTS = ("conhost.exe", "openconsole.exe")


def console_hosts(snapshot: ProcessSnapshot | None = None) -> set[int]:
    """The console hosts that are children of this process right now."""
    if os.name != "nt" and snapshot is None:
        return set()
    try:
        children, names = (snapshot or _process_snapshot)()
    except Exception:
        return set()
    return {pid for pid in children.get(os.getpid(), []) if names.get(pid, "") in _CONSOLE_HOSTS}


# Every spawned session's console hosts, in a manager or not, and how many spawns are mid-start.
# Nov 6 2026: a leaked manager's stray-host reaper ended a bare session's conhost under -n 4.
_live_lock = threading.Lock()
_live_hosts: dict[int, set[int]] = {}  # id(session) -> its hosts, until kill()
_spawning = 0


def live_console_hosts() -> set[int] | None:
    """Hosts a live session owns; None while one is starting (its host is up but not known yet)."""
    with _live_lock:
        if _spawning:
            return None
        return set().union(*_live_hosts.values())


def terminate_pid(pid: int) -> None:
    """End one process (no tree)."""
    if os.name != "nt":
        return
    import ctypes

    k32 = ctypes.windll.kernel32
    handle = k32.OpenProcess(0x0001, False, int(pid))  # PROCESS_TERMINATE
    if handle:
        try:
            k32.TerminateProcess(handle, 1)
        finally:
            k32.CloseHandle(handle)


# Linux: how long a stopped tree gets to end on SIGINT/SIGHUP before SIGKILL.
_POSIX_KILL_GRACE_S = 3.0


def _posix_alive(pid: int) -> bool:
    if sys.platform == "darwin":
        import psutil

        try:
            return psutil.Process(pid).status() != psutil.STATUS_ZOMBIE
        except psutil.Error:
            return False
    stat = _proc_stat(pid)
    return stat is not None and stat[1] != "Z"


def posix_kill_tree(pid: int, grace_s: float = _POSIX_KILL_GRACE_S) -> None:
    """Linux: SIGINT and SIGHUP to ``pid``, its descendants and their process groups (a
    job-control shell gives each job its own), then SIGKILL to what is left after ``grace_s``.
    Ducky's own process group is never signalled."""
    children, _names = _posix_snapshot()
    pids, todo = {int(pid)}, [int(pid)]
    while todo:
        for kid in children.get(todo.pop(), []):
            if kid not in pids:
                pids.add(kid)
                todo.append(kid)
    groups: set[int] = set()
    for p in pids:
        try:
            groups.add(os.getpgid(p))
        except OSError:
            pass
    groups.discard(os.getpgrp())

    def send(sig: int) -> None:
        for group in groups:
            try:
                os.killpg(group, sig)
            except OSError:
                pass
        for p in pids:
            try:
                os.kill(p, sig)
            except OSError:
                pass

    send(signal.SIGINT)
    send(signal.SIGHUP)  # an interactive shell ignores SIGINT; a hangup ends it
    deadline = time.monotonic() + max(0.0, grace_s)
    while time.monotonic() < deadline and any(_posix_alive(p) for p in pids):
        time.sleep(0.05)
    if any(_posix_alive(p) for p in pids):
        send(signal.SIGKILL)


def kill_process_tree(pid: int) -> None:
    """Force-kill ``pid`` and every descendant (running command + its children)."""
    if os.name != "nt":
        posix_kill_tree(pid)
        return
    import subprocess

    try:
        subprocess.run(
            ["taskkill", "/F", "/T", "/PID", str(int(pid))],
            capture_output=True,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            timeout=10.0,
        )
    except Exception:
        pass


_CTRL_C_LOCK = threading.Lock()


def _ignores_ctrl_c() -> bool:
    """This process ignores Ctrl+C: bit 0 of its RTL_USER_PROCESS_PARAMETERS.ConsoleFlags."""
    import ctypes

    class _BasicInfo(ctypes.Structure):
        _fields_ = [
            ("ExitStatus", ctypes.c_void_p),
            ("PebBaseAddress", ctypes.c_void_p),
            ("AffinityMask", ctypes.c_void_p),
            ("BasePriority", ctypes.c_void_p),
            ("UniqueProcessId", ctypes.c_void_p),
            ("InheritedFromUniqueProcessId", ctypes.c_void_p),
        ]

    query = ctypes.WINFUNCTYPE(ctypes.c_long, ctypes.c_void_p, ctypes.c_ulong, ctypes.c_void_p, ctypes.c_ulong, ctypes.c_void_p)(
        ("NtQueryInformationProcess", ctypes.windll.ntdll)
    )
    info = _BasicInfo()
    if ctypes.sizeof(ctypes.c_void_p) != 8 or query(ctypes.c_void_p(-1), 0, ctypes.byref(info), ctypes.sizeof(info), None):
        raise OSError("cannot read this process's parameters")
    params = ctypes.c_void_p.from_address(info.PebBaseAddress + 0x20).value
    return bool(ctypes.c_uint32.from_address(params + 0x18).value & 1)


@contextmanager
def ctrl_c_on_for_children():
    """Start a child with Ctrl+C on, whatever this process has.

    Oct 22 2026: Ctrl+C never stopped anything in a PowerShell terminal (nor a Windows program
    under Git Bash). Ducky's launchers start it with CREATE_NEW_PROCESS_GROUP, which makes a
    process ignore Ctrl+C, and every shell it started inherited that. It is switched on only
    while the child starts, then put back, so Ducky itself behaves as before.
    """
    if os.name != "nt":
        yield
        return
    import ctypes

    with _CTRL_C_LOCK:
        try:
            ignoring = _ignores_ctrl_c()
            if ignoring:
                ctypes.windll.kernel32.SetConsoleCtrlHandler(None, False)
        except Exception:
            ignoring = False
        try:
            yield
        finally:
            if ignoring:
                ctypes.windll.kernel32.SetConsoleCtrlHandler(None, True)


def _posix_exit_code(pty: Any, wait_s: float = 2.0) -> int:
    """A ptyprocess child's exit code once it is reaped; 128 + N for signal N (as a shell
    reports it). The pty reaches EOF a moment before the process is gone."""
    deadline = time.monotonic() + wait_s
    try:
        while pty.isalive() and time.monotonic() < deadline:
            time.sleep(0.02)
        if pty.exitstatus is not None:
            return int(pty.exitstatus)
        if pty.signalstatus is not None:
            return 128 + int(pty.signalstatus)
    except Exception:
        pass
    return 1


def normalize_exit_code(code: int) -> int:
    """Map Windows NTSTATUS-style exits to familiar Unix-style codes for display."""
    if code == 0:
        return 0
    unsigned = code & 0xFFFFFFFF
    if unsigned == 0xC000013A:  # STATUS_CONTROL_C_EXIT
        return 130
    if unsigned >= 0xC0000000:
        return 1
    return code


@dataclass
class PendingCommand:
    request_id: str
    session_id: str
    command: str
    source: str
    conv_id: str
    background: bool
    created_at: float = field(default_factory=time.time)
    decided: threading.Event = field(default_factory=threading.Event)
    approved: bool = False
    rejection_reason: str = ""
    # The agent that asked runs it itself and waits for the exit code.
    runner_waits: bool = False
    timeout_s: float = 300.0
    # An Allow card was shown for it (not when the chat allows everything).
    asked: bool = False
    # What the card offers: "Always allow <rule_label> in this chat" ('' = not offered).
    rule_label: str = ""
    shell: str = ""
    cwd: str = ""
    # A team member's card also shows in its lead's chat (the chat that started its run),
    # named after the member that asked.
    lead_conv_id: str = ""
    asked_by: str = ""


class TerminalSession:
    """Wraps one pywinpty process with output ring and agent command tracking."""

    def __init__(
        self,
        *,
        shell: TerminalShell,
        cwd: str,
        title: str = "",
        hidden: bool = False,
        spawn_argv: list[str] | None = None,
        env_extra: dict[str, str] | None = None,
        on_output: Callable[[str], None] | None = None,
        on_exit: Callable[[int], None] | None = None,
        agent: bool = False,
    ) -> None:
        self.id = uuid.uuid4().hex[:12]
        # An agent opened it: what it runs is memory-capped and below normal priority.
        self.agent = bool(agent)
        self.shell = shell_label(shell)
        self.cwd = cwd
        self.title = (title or f"{self.shell}").strip()[:80]
        self.hidden = bool(hidden)
        # The chat (ducky) that opened it; "" = the person's own.
        self.owner = ""
        self.spawn_argv = [str(a) for a in spawn_argv] if spawn_argv else None
        self.env_extra = {str(k): str(v) for k, v in (env_extra or {}).items() if k}
        self.port = 0
        self.ws_url = ""
        self._on_output = on_output
        self._on_exit = on_exit
        self._pty: Any = None
        self._read_thread: threading.Thread | None = None
        self._stop = threading.Event()
        self._write_lock = threading.Lock()
        self._output_ring: deque[str] = deque()
        self._output_chars = 0
        self._output_cond = threading.Condition()
        self._cols = 120
        self._rows = 30
        self._busy = False
        self._busy_lock = threading.Lock()
        # Called with the new value when busy flips (TerminalManager pushes terminal_busy).
        self._on_busy: Callable[[bool], None] | None = None
        self._exit_code: int | None = None
        self._error = ""
        self._pending_done: threading.Event | None = None
        self._pending_exit_code: int | None = None
        # The end of the last chunk: the done marker can be split across two reads.
        self._done_scan = ""
        # Last output or input: an agent's terminal idle this long is closed (TerminalManager),
        # unless a background command it started still runs (background_alive).
        self.last_activity = time.time()
        self.ran_background = False
        # Tags of PowerShell background runs whose end mark has not shown up yet. PowerShell
        # runs a "background" command in the shell itself, so a cmdlet (Start-Sleep, a long
        # Invoke-WebRequest) starts no process to see: Nov 2026, the idle reaper closed such a
        # terminal at 60 s, just before the 61 s command printed.
        self._ps_bg_tags: set[str] = set()
        # Processes under the shell before its first background command: any other one alive
        # later is that command's (a dev server). Oct 24 2026: ran_background alone kept six
        # finished duckies' shells open for good.
        self._bg_before: set[int] = set()
        # Processes a timed-out agent command started: {pid: exe name}.
        self._timed_out: dict[int, str] = {}
        # The timed-out command's tag until its own done mark shows up, and the processes that
        # were here before it. Nov 6 2026: on a loaded PC it timed out before Git Bash had even
        # started its program, nothing was recorded, and the busy shell counted as free.
        self._timed_out_tag = ""
        self._timed_out_before: set[int] = set()
        # The person pressed Ctrl+C and the agent's command never reported done.
        self._stopped = False
        # The tag in the current agent command's markers.
        self.run_tag = ""
        # Git's winpty aliases were removed for agent commands (the shell's first prompt
        # removes them too, unless the person's own profile replaced PROMPT_COMMAND).
        self._winpty_dropped = False
        # Every process the shell starts, found even when Git Bash leaves it no living parent.
        self._job: Any = None
        # The console host(s) its ConPTY started: ended with it (Nov 2026: ~20 conhosts piled
        # up under Ducky; microsoft/terminal#4050).
        self.console_hosts: set[int] = set()
        # A background test or build started here beside UEFN: the terminal stays at idle
        # priority until it ends (background_alive).
        self._bg_idle = False
        # Linux: the pty gives bytes, and a UTF-8 character can be split across two reads.
        self._decoder = codecs.getincrementaldecoder("utf-8")("replace")

    def spawn(self) -> None:
        if os.name == "nt":
            from winpty import PtyProcess
        else:
            from ptyprocess import PtyProcess

        from frontend.ui_web.terminal.path_env import env_with_fresh_path

        if not os.path.isdir(self.cwd):
            from frontend.settings import PanelSettings

            fallback = PanelSettings.load().uefn_project_root.strip() or os.getcwd()
            self.cwd = fallback if os.path.isdir(fallback) else os.getcwd()

        argv = pty_argv(self.shell, self.spawn_argv, agent=self.agent)
        # pywinpty expects argv list — list2cmdline breaks Git Bash on Windows.
        # Refresh Path from the registry so installs added after Ducky launched
        # (e.g. Claude Code in %USERPROFILE%\.local\bin) are visible.
        env = env_with_fresh_path()
        if self.env_extra:
            env.update(self.env_extra)
        spawn_extra: dict[str, Any] = {}
        if os.name != "nt":
            # A desktop app's environment often has no TERM; the panel is an xterm.js.
            env.setdefault("TERM", "xterm-256color")
            if self.agent:  # Linux's stand-in for the Windows job: a memory cap, lower priority
                from frontend.ui_web.terminal import resource_guard

                spawn_extra["preexec_fn"] = resource_guard.posix_child_limits(resource_guard.new_job_cap_mb())
        elif self.shell == "bash" and not self.spawn_argv:
            # Runs once, before the first prompt, after the profile scripts made the aliases.
            env.setdefault("PROMPT_COMMAND", f"{_BASH_DROP_WINPTY}; unset PROMPT_COMMAND")
        global _spawning
        with _live_lock:
            _spawning += 1
        try:
            hosts_before = console_hosts()
            with ctrl_c_on_for_children():
                self._pty = PtyProcess.spawn(
                    argv,
                    cwd=self.cwd,
                    env=env,
                    dimensions=(self._rows, self._cols),
                    **spawn_extra,
                )
            self.console_hosts = console_hosts() - hosts_before
            with _live_lock:
                _live_hosts[id(self)] = set(self.console_hosts)
        finally:
            with _live_lock:
                _spawning -= 1
        self._job = _tracking_job(int(getattr(self._pty, "pid", 0) or 0), guarded=self.agent)
        self._stop.clear()
        self._read_thread = threading.Thread(target=self._read_loop, daemon=True, name=f"pty-{self.id}")
        self._read_thread.start()
        # No prompt "kick": both shells print their first prompt unprompted, and
        # the output ring replays it to clients that attach late. Kicks raced the
        # shell's own startup and stacked 2-3 prompts per new terminal.

    def memory_peak_and_cap_mb(self) -> tuple[int, int]:
        """(the most memory this terminal's processes held at once, its cap); (0, 0) unknown."""
        job = self._job
        if job is None:
            return 0, 0
        try:
            return int(job.peak_mb()), int(getattr(job, "memory_mb", 0) or 0)
        except Exception:
            return 0, 0

    def set_idle(self, idle: bool) -> bool:
        """Run what this terminal runs at idle priority (a test or build beside UEFN), or back
        at its own priority."""
        if not idle and self._bg_idle:
            return True  # a background test or build still runs here
        job = self._job
        try:
            return bool(job is not None and job.set_idle(idle))
        except Exception:
            return False

    def _read_loop(self) -> None:
        pty = self._pty
        if pty is None:
            return
        while not self._stop.is_set():
            try:
                if not pty.isalive():
                    break
                chunk = pty.read(4096)
            except Exception:
                break
            if not chunk:
                time.sleep(0.02)
                continue
            text = self._decoder.decode(chunk) if isinstance(chunk, bytes) else str(chunk)
            if not text:
                continue
            self.last_activity = time.time()
            with self._output_cond:
                self._keep_output(_PROGRESS_SEQ_RE.sub("", text))
                self._output_cond.notify_all()
            if self._on_output:
                try:
                    self._on_output(text)
                except Exception:
                    pass
            scan = self._done_scan + text
            if self._ps_bg_tags:
                self._ps_bg_tags -= {m.group(1) for m in _BG_DONE_RE.finditer(scan)}
            if self._timed_out_tag and any(m.group(1) == self._timed_out_tag for m in _DONE_RE.finditer(scan)):
                self._timed_out_tag = ""
            match = next((m for m in _DONE_RE.finditer(scan) if m.group(1) == self.run_tag), None)
            self._done_scan = "" if match else scan[-64:]
            if match and self._pending_done is not None:
                self._pending_exit_code = int(match.group(2))
                self._pending_done.set()
        if os.name != "nt":
            code = _posix_exit_code(pty)
        else:
            try:
                code = int(getattr(pty, "exitstatus", 1) or 1) if pty is not None else 1
            except Exception:
                code = 1
        self._exit_code = normalize_exit_code(code)
        self.set_busy(False)
        if self._pending_done is not None and not self._pending_done.is_set():
            self._pending_exit_code = code
            self._pending_done.set()
        if self._on_exit:
            try:
                self._on_exit(code)
            except Exception:
                pass

    def is_alive(self) -> bool:
        pty = self._pty
        if pty is None:
            return False
        try:
            return bool(pty.isalive())
        except Exception:
            return False

    def has_running_command(self, snapshot: ProcessSnapshot | None = None) -> bool:
        """True when an agent command is pending or the user has a command running."""
        if self.is_busy():
            return True
        pty = self._pty
        pid = getattr(pty, "pid", None) if pty is not None else None
        if not pid or not self.is_alive():
            return False
        try:
            if shell_has_foreground_child(int(pid), snapshot):
                return True
        except Exception:
            pass
        # A program Git Bash started (sleep, curl, winpty) has a dead parent, so only the job
        # shows it running.
        return bool(self._job_only(snapshot))

    def write(self, data: str) -> None:
        pty = self._pty
        if pty is None or not self.is_alive():
            raise RuntimeError("terminal session not running")
        with self._write_lock:
            pty.write(data if os.name == "nt" else data.encode("utf-8"))
        self.last_activity = time.time()
        if "\x03" in data:
            # Ctrl+C drops the rest of the line, a background run's end mark included.
            self._ps_bg_tags.clear()
            self._timed_out_tag = ""
            self._interrupted()

    def _interrupted(self) -> None:
        """Ctrl+C while an agent command runs. The shell drops the rest of the typed line,
        done marker included, so the agent waited out its whole timeout after the person had
        stopped it. A command that still finishes in time reports its own exit code."""
        done = self._pending_done
        if done is None or done.is_set():
            return

        def stopped() -> None:
            if self._pending_done is done and not done.is_set():
                self._stopped = True
                done.set()

        timer = threading.Timer(_STOP_GRACE_S, stopped)
        timer.daemon = True
        timer.start()

    def resize(self, cols: int, rows: int) -> None:
        self._cols = max(20, min(int(cols), 500))
        self._rows = max(5, min(int(rows), 200))
        pty = self._pty
        if pty is None:
            return
        try:
            pty.setwinsize(self._rows, self._cols)
        except Exception:
            pass

    def kill(self) -> None:
        self._stop.set()
        pty = self._pty
        self._pty = None
        if pty is not None:
            pid = getattr(pty, "pid", None)
            try:
                if pty.isalive() and pid:
                    # Tree-kill first: closing only the ConPTY can orphan a
                    # running command's children (dev servers, watchers, …).
                    kill_process_tree(int(pid))
            except Exception:
                pass
            try:
                # Even when the shell already exited: only close() releases the console host.
                pty.close(force=True)
            except Exception:
                pass
        hosts, self.console_hosts = self.console_hosts, set()
        with _live_lock:
            _live_hosts.pop(id(self), None)
        if hosts:
            alive = console_hosts()
            for host in hosts & alive:
                terminate_pid(host)
        job, self._job = self._job, None
        if job is not None:
            job.close()
        if self._pending_done is not None and not self._pending_done.is_set():
            self._pending_exit_code = -1
            self._pending_done.set()

    def is_busy(self) -> bool:
        with self._busy_lock:
            return self._busy

    def try_set_busy(self) -> bool:
        """Claim the session for one waited command: check and set under one lock, so two
        approved commands can't both pass a separate is_busy() and type over each other."""
        with self._busy_lock:
            if self._busy:
                return False
            self._busy = True
        if self._on_busy:
            try:
                self._on_busy(True)
            except Exception:
                pass
        return True

    def set_busy(self, busy: bool) -> None:
        with self._busy_lock:
            changed = self._busy != busy
            self._busy = busy
        if changed and self._on_busy:
            try:
                self._on_busy(busy)
            except Exception:
                pass

    def _keep_output(self, text: str) -> None:
        """Add to the kept history (caller holds _output_cond); the oldest chunks go past the cap."""
        if not text:
            return
        ring = self._output_ring
        if ring and len(ring[-1]) + len(text) <= _OUTPUT_CHUNK_CHARS:
            # A progress code split across two reads is whole again once merged.
            before = len(ring[-1])
            ring[-1] = _PROGRESS_SEQ_RE.sub("", ring[-1] + text)
            self._output_chars += len(ring[-1]) - before
        else:
            ring.append(text)
            self._output_chars += len(text)
        while self._output_chars > _OUTPUT_RING_CHARS and len(ring) > 1:
            self._output_chars -= len(ring.popleft())

    def note(self, text: str) -> None:
        """A line from Ducky in the terminal (shown in its tab and in the kept history)."""
        line = f"\r\n[Ducky] {text}\r\n"
        with self._output_cond:
            self._keep_output(line)
            self._output_cond.notify_all()
        if self._on_output:
            try:
                self._on_output(line)
            except Exception:
                pass

    def read_output_tail(self, max_chars: int = 8000) -> str:
        with self._output_cond:
            text = "".join(self._output_ring)
        text = _PROGRESS_SEQ_RE.sub("", _QUERY_SEQ_RE.sub("", text))
        if len(text) > max_chars:
            return text[-max_chars:]
        return text

    def _wrap_agent_command(self, command: str, background: bool) -> str:
        cmd = command.rstrip("\r\n")
        if not background:
            self.run_tag = uuid.uuid4().hex[:8]
        tag = self.run_tag
        if self.shell == "powershell":
            # As one quoted string, a trailing "# comment" can't eat the done marker; it runs
            # in this scope, so a `cd` or a variable it sets stays.
            if background:
                # The end mark is spelled as a format string, so the shell's echo never matches.
                bg_tag = uuid.uuid4().hex[:8]
                self._ps_bg_tags.add(bg_tag)
                return (
                    f"{_PS_SET_AGENT_ENV}Invoke-Expression {_ps_literal(cmd)}; {_PS_RESTORE_ENV}"
                    f'Write-Output ("__DUCKY_{{0}}__" -f "BGDONE_{bg_tag}"); \r'
                )
            # $? after Invoke-Expression misses a failed cmdlet inside it: the command's own $?
            # is taken on the next line of the same text (which also ends a trailing comment).
            # A parse error never gets there and stays a failure. No try/catch: inside one, a
            # failed statement skips the ones after it, which typing the command never does.
            run = f'$__duckyOk = $false; Invoke-Expression ({_ps_literal(cmd)} + "`n`$__duckyOk = `$?")'
            # "$LASTEXITCODE__" inside a string is a variable named LASTEXITCODE__ (an
            # underscore is a name character), so the marker printed no code and every
            # PowerShell command waited until it timed out. A cmdlet sets no
            # $LASTEXITCODE at all: report $? then, and clear a stale code first.
            # Enter in a PowerShell console is a bare carriage return; "\r\n" left a
            # ">>" continuation prompt behind.
            return (
                f'Write-Output ("__DUCKY_{{0}}__" -f "BEGIN_{tag}"); '
                f"{_PS_SET_AGENT_ENV}$global:LASTEXITCODE = 0; {run}; {_PS_RESTORE_ENV}"
                f'Write-Output ("__DUCKY_DONE_{tag}__{{0}}__" -f $(if ($LASTEXITCODE) {{ $LASTEXITCODE }} '
                "elseif ($__duckyOk) { 0 } else { 1 }))\r"
            )
        if self.shell == "fish":
            return _fish_wrap(cmd, tag, background)
        # Variables in front of eval last for that command only, while a `cd` or an assignment
        # in it stays. Quoted, a trailing "# comment" or a "!" can't eat the done marker.
        # zsh reads this line the same way bash does.
        run = f"{_BASH_AGENT_ENV} eval {shlex.quote(cmd)}"
        # eval reads the command after this, so the aliases are gone for it already. Linux has
        # no winpty aliases, and its pty turns \r into Enter (so \r\n would be two).
        first = "" if self._winpty_dropped or os.name != "nt" else f"{_BASH_DROP_WINPTY}; "
        self._winpty_dropped = True
        end = "\r\n" if os.name == "nt" else "\n"
        if background:
            return f"{first}({run}) &{end}"
        return f"{first}printf '__DUCKY_%s__\\n' BEGIN_{tag}; {run}; echo __DUCKY_DONE_{tag}__$?__{end}"

    def background_alive(self, snapshot: ProcessSnapshot | None = None) -> bool:
        """Whether a background command started here still runs; once none does, the terminal
        counts as idle again."""
        if not self.ran_background or not self.is_alive():
            return False
        if self._ps_bg_tags:
            return True
        if any(pid not in self._bg_before for pid in self._descendants(snapshot)):
            return True
        self.ran_background = False
        if self._bg_idle:
            self._bg_idle = False
            self.set_idle(False)
        return False

    def _idle_for_background(self, command: str) -> None:
        """An agent's background test or build with UEFN open runs at idle priority, like a
        waited one (TerminalManager._run_watched)."""
        if not self.agent or self._bg_idle:
            return
        try:
            from frontend.ui_web.terminal import resource_guard

            if resource_guard.is_heavy(command) and resource_guard.uefn_private_mb() and self.set_idle(True):
                self._bg_idle = True
        except Exception:
            pass

    def _descendants(self, snapshot: ProcessSnapshot | None = None) -> dict[int, str]:
        """Every process under this terminal's shell: {pid: exe name}."""
        pty = self._pty
        pid = getattr(pty, "pid", None) if pty is not None else None
        if not pid:
            return {}
        try:
            children, names = (snapshot or _process_snapshot)()
        except Exception:
            return {}
        found: dict[int, str] = {}
        todo = [int(pid)]
        while todo:
            for kid in children.get(todo.pop(), []):
                if kid not in found:
                    found[kid] = names.get(kid, "")
                    todo.append(kid)
        job = self._job
        for kid in job.pids() if job is not None else ():
            if kid != int(pid) and kid not in found:
                found[kid] = names.get(kid, "")
        return found

    def _job_only(self, snapshot: ProcessSnapshot | None = None) -> dict[int, str]:
        """Processes under this shell that only its job shows (their parent is gone)."""
        job, pty = self._job, self._pty
        pid = int(getattr(pty, "pid", 0) or 0) if pty is not None else 0
        in_job = set(job.pids()) - {pid} if job is not None else set()
        if not in_job:
            return {}
        try:
            children, names = (snapshot or _process_snapshot)()
        except Exception:
            return {}
        seen, todo = {pid}, [pid]
        while todo:
            for kid in children.get(todo.pop(), []):
                if kid not in seen:
                    seen.add(kid)
                    in_job.discard(kid)
                    todo.append(kid)
        return {kid: names.get(kid, "") for kid in in_job}

    def left_running(self) -> str:
        """What a timed-out agent command left running here ('' when it has ended)."""
        if not self._timed_out and not self._timed_out_tag:
            return ""
        alive = self._descendants()
        left = {name for pid, name in self._timed_out.items() if alive.get(pid) == name}
        if self._timed_out_tag:  # still running: what it started since, or itself (a builtin)
            left |= {name for pid, name in alive.items() if pid not in self._timed_out_before and name}
            return ", ".join(sorted(left)) or "the timed-out command"
        if not left:
            self._timed_out = {}
        return ", ".join(sorted(left))

    def stop_left_running(self) -> str:
        """End what a timed-out agent command left running here (only processes still under
        this shell with the same name); returns what that was, '' when nothing was left."""
        alive = self._descendants()
        mine = {pid: name for pid, name in self._timed_out.items() if alive.get(pid) == name}
        if self._timed_out_tag:  # also what it started after it timed out
            mine.update({pid: name for pid, name in alive.items() if pid not in self._timed_out_before})
        for pid in mine:
            kill_process_tree(int(pid))
        self._timed_out = {}
        self._timed_out_tag = ""
        return ", ".join(sorted({name for name in mine.values() if name}))

    def run_command(
        self,
        command: str,
        *,
        background: bool = False,
        timeout_s: float = 300.0,
    ) -> dict[str, Any]:
        busy = {"ok": False, "error": "session busy", "hint": "Wait for the current command or open another terminal."}
        # A background command into a busy session would be typed into the running program's
        # stdin (a git credential prompt, a y/N): refused like a waited one.
        if background:
            if self.is_busy():
                return busy
        elif not self.try_set_busy():
            return busy
        left = self.left_running()
        if left:
            if not background:
                self.set_busy(False)
            # Typing on would answer whatever it waits on (a prompt, an editor), not run a command.
            return {
                "ok": False,
                "error": f"The last command in this terminal timed out and is still running ({left}).",
                "hint": "Read its output with ducky_terminal_read_output, ask the person to finish it in "
                "Ducky's Terminal tab, or close this terminal with ducky_terminal_close and open a new one.",
            }
        before = {} if background else self._descendants()
        wrapped = self._wrap_agent_command(command, background)
        if background and not self.ran_background:
            self._bg_before = set(self._descendants())
        self.ran_background = self.ran_background or background
        if background:
            self._idle_for_background(command)
        self.set_busy(not background)
        self._pending_done = None if background else threading.Event()
        self._pending_exit_code = None
        self._stopped = False
        try:
            self.write(wrapped)
        except Exception as exc:
            self.set_busy(False)
            return {"ok": False, "error": str(exc)}
        if background:
            return {"ok": True, "status": "running"}
        done = self._pending_done
        if done is None:
            return {"ok": True, "status": "running"}
        # timeout_s <= 0: wait until the shell reports done (no wall-clock kill).
        wait_timeout = None if float(timeout_s) <= 0 else max(1.0, float(timeout_s))
        from frontend.ui_web.terminal.focus_guard import no_focus_steal

        # A window the command opens (a test app, a probe) must not take the person's typing.
        with no_focus_steal():
            finished = done.wait(timeout=wait_timeout)
        if not finished:
            self.set_busy(False)
            self._timed_out = {pid: name for pid, name in self._descendants().items() if pid not in before}
            self._timed_out_tag, self._timed_out_before = self.run_tag, set(before)
            tail = self.read_output_tail(4096)  # its done mark may have landed just now
            if any(m.group(1) == self._timed_out_tag for m in _DONE_RE.finditer(tail)):
                self._timed_out_tag = ""
            return {
                "ok": False,
                "error": "command timed out",
                "output_tail": agent_command_output(self.read_output_tail(_OUTPUT_RING_CHARS), self.run_tag),
            }
        self.set_busy(False)
        if self._stopped:
            return {
                "ok": False,
                "error": "The person stopped this command (Ctrl+C in Ducky's Terminal tab) before it finished.",
                "output_tail": agent_command_output(self.read_output_tail(_OUTPUT_RING_CHARS), self.run_tag),
            }
        return {
            "ok": True,
            "exit_code": self._pending_exit_code,
            "output_tail": agent_command_output(self.read_output_tail(_OUTPUT_RING_CHARS), self.run_tag),
        }

    def to_dict(self) -> dict[str, Any]:
        return {
            "session_id": self.id,
            "shell": self.shell,
            "cwd": self.cwd,
            "title": self.title,
            "ws_url": self.ws_url,
            "busy": self.is_busy(),
            "alive": self.is_alive(),
            "exit_code": self._exit_code,
            "hidden": self.hidden,
            "owner": self.owner,
        }
