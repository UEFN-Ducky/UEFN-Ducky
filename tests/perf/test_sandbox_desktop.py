"""Ducky's container path against a Docker Desktop reference, measured the same way (S8.51).

Different RAM limits, hot caches and background VM time can reverse a result, so a pair is
only compared when both sessions ran on the same hardware, OS image, budgets, cache state,
fixture and image. The reference is a session file (``desktop_reference.schema.json``) made
by this same runner on a separate, preconfigured Docker Desktop lab host; product code never
talks to the reference engine, installs it or reads a developer's real store.

Calculation tests (``-k calculation``) run anywhere on synthetic samples. ``test_paired_lab``
runs only on a lab host that points ``DUCKY_DESKTOP_LAB`` at a lab config file.

Reference recipe (test lab)
---------------------------
1. One PC, one OS image restored before every session (same build, same power mode, AC power,
   no other apps). Docker Desktop is preinstalled on the image only for reference sessions;
   Ducky's packaged test app only for Ducky sessions. Only one engine is running at a time
   (``other_processes`` lists the engine that must be stopped; a run fails while it is up).
2. Both engines get the same VM budget (bytes, CPUs) and service budget, and the same cache
   state (``cold``: image store wiped, so run 0's start is the download phase).
3. Lab config (JSON) per session::

       {"engine": "reference", "session": 1, "order": "second",
        "driver": ["py", "-3", "lab/driver_desktop.py"],   # actions: start rebuild recover stop
        "url": "http://127.0.0.1:18080/", "expect_sha256": "<sha256 of the test page>",
        "processes": ["com.docker.backend.exe", "vmmem"], "other_processes": ["ducky-backend.exe"],
        "app_version": "...", "engine_version": "...", "virtualization": "wsl2",
        "vm_budget_bytes": 4294967296, "vm_budget_cpus": 2, "service_budget_bytes": 536870912,
        "cache_state": "cold", "fixture": "lab/fixture", "image_digest": "sha256:<64 hex>",
        "power_mode": "balanced", "window_s": 120, "interval_s": 0.25, "runs": 20,
        "disk": "C:/", "out": "C:/lab-results", "seed": 1234,
        "reference": "C:/lab-results/reference-1.json"}       # ducky sessions only

4. Sessions alternate A B B A (Ducky, reference, reference, Ducky) and record ``order``.
5. ``py -3 -m pytest tests/perf/test_sandbox_desktop.py -k paired_lab`` with
   ``DUCKY_DESKTOP_LAB=<config>``. A Ducky session given ``reference`` writes
   ``comparison-<session>.json`` next to its samples.
"""

from __future__ import annotations

import hashlib
import http.server
import json
import math
import os
import platform
import random
import re
import socket
import statistics
import subprocess
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Callable, Iterable

import pytest

SCHEMA = json.loads(Path(__file__).with_name("desktop_reference.schema.json").read_text(encoding="utf-8"))
_SAMPLE = SCHEMA["properties"]["samples"]["items"]
CASES = tuple(_SAMPLE["properties"]["case"]["enum"])
METRICS = tuple(_SAMPLE["properties"]["metrics"]["required"])
ENV_FIELDS = tuple(SCHEMA["properties"]["environment"]["required"])
# Versions differ by design (that is what is compared); everything else must match.
MATCH_EXACT = tuple(f for f in ENV_FIELDS if f not in ("app_version", "engine_version", "host_ram_bytes"))
RAM_TOLERANCE = 0.02  # ponytail: firmware/OS reserve a little; one box reads within 2%, 2x RAM never does
RESAMPLES = 10_000
CASE_ACTION = {"http_ready": "start", "warm_rebuild": "rebuild", "recovery": "recover", "stop": "stop"}


class MismatchError(ValueError):
    """The two sessions were not measured under the same conditions."""


class MissingBaseline(FileNotFoundError):
    """No reference session to compare with."""


# --- validation ---------------------------------------------------------------------------

_TYPES = {"object": dict, "array": list, "string": str, "integer": int, "number": (int, float),
          "boolean": bool, "null": type(None)}


def _check(node: Any, schema: dict, where: str, errors: list[str]) -> None:
    # ponytail: the subset of JSON Schema the session schema uses; jsonschema if it grows
    types = schema.get("type")
    types = types if isinstance(types, list) else [types] if types else []
    if types and not any(isinstance(node, _TYPES[t]) and not (t in ("integer", "number") and isinstance(node, bool))
                         for t in types):
        errors.append(f"{where}: expected {'/'.join(types)}")
        return
    if node is None:
        return
    if "enum" in schema and node not in schema["enum"]:
        errors.append(f"{where}: {node!r} not in {schema['enum']}")
    if "pattern" in schema and not re.fullmatch(schema["pattern"], node):
        errors.append(f"{where}: {node!r} does not match {schema['pattern']}")
    if "minimum" in schema and node < schema["minimum"]:
        errors.append(f"{where}: below {schema['minimum']}")
    if isinstance(node, dict):
        props = schema.get("properties", {})
        errors.extend(f"{where}.{k}: missing" for k in schema.get("required", ()) if k not in node)
        for k, v in node.items():
            if k in props:
                _check(v, props[k], f"{where}.{k}", errors)
            elif schema.get("additionalProperties") is False:
                errors.append(f"{where}.{k}: unknown field")
    if isinstance(node, list):
        for i, item in enumerate(node):
            _check(item, schema.get("items", {}), f"{where}[{i}]", errors)


def validate(doc: Any) -> None:
    errors: list[str] = []
    _check(doc, SCHEMA, "$", errors)
    if errors:
        raise ValueError("invalid session: " + "; ".join(errors))


def load_reference(path: str | os.PathLike | None) -> dict:
    if not path or not Path(path).is_file():
        raise MissingBaseline(f"no reference session at {path!r}")
    doc = json.loads(Path(path).read_text(encoding="utf-8"))
    validate(doc)
    return doc


def mismatches(a: dict, b: dict) -> list[str]:
    out = [f"{f}: {a[f]!r} != {b[f]!r}" for f in MATCH_EXACT if a[f] != b[f]]
    ram_a, ram_b = a["host_ram_bytes"], b["host_ram_bytes"]
    if abs(ram_a - ram_b) > RAM_TOLERANCE * max(ram_a, ram_b):
        out.append(f"host_ram_bytes: {ram_a} != {ram_b}")
    return out


# --- statistics ---------------------------------------------------------------------------


def percentile(values: Iterable[float], q: float) -> float | None:
    """Linear interpolation between closest ranks (numpy's default)."""
    s = sorted(values)
    if not s:
        return None
    pos = (len(s) - 1) * q
    lo, hi = math.floor(pos), math.ceil(pos)
    return s[lo] + (s[hi] - s[lo]) * (pos - lo)


def bootstrap_ci(diffs: list[float], seed: int, resamples: int = RESAMPLES) -> tuple[float, float]:
    """95% interval of the median paired difference: resample whole pairs, keep the pairing."""
    rng = random.Random(seed)
    meds = sorted(statistics.median(rng.choices(diffs, k=len(diffs))) for _ in range(resamples))
    return percentile(meds, 0.025), percentile(meds, 0.975)


def compare(ducky: dict, reference: dict | None, seed: int, resamples: int = RESAMPLES) -> dict:
    """Pair samples by (case, phase, run); stats per metric on pairs where both sides passed."""
    if reference is None:
        raise MissingBaseline("no reference session to compare with")
    validate(ducky)
    validate(reference)
    if (ducky["engine"], reference["engine"]) != ("ducky", "reference"):
        raise MismatchError(f"expected ducky vs reference, got {ducky['engine']} vs {reference['engine']}")
    bad = mismatches(ducky["environment"], reference["environment"])
    if bad:
        raise MismatchError("sessions are not comparable: " + "; ".join(bad))

    def keyed(doc: dict) -> dict:
        return {(s["case"], s["phase"], s["run"]): s for s in doc["samples"]}

    d, r = keyed(ducky), keyed(reference)
    groups: dict[str, dict] = {}
    for key in sorted(d.keys() | r.keys()):
        g = groups.setdefault(f"{key[0]}/{key[1]}", {"pairs": [], "unmeasured": 0,
                                                     "failures": {"ducky": [], "reference": []}})
        a, b = d.get(key), r.get(key)
        if a is None or b is None:
            g["unmeasured"] += 1  # missing inputs stay unmeasured, never a win or a loss
            continue
        for name, s in (("ducky", a), ("reference", b)):
            if not s["ok"]:
                g["failures"][name].append({"run": key[2], "error": s["error"]})
        if a["ok"] and b["ok"]:
            g["pairs"].append((a["metrics"], b["metrics"]))

    result: dict[str, Any] = {"seed": seed, "resamples": resamples,
                              "environment": {"ducky": ducky["environment"], "reference": reference["environment"]},
                              "groups": {}}
    for name, g in groups.items():
        metrics = {}
        for m in METRICS:
            pairs = [(x[m], y[m]) for x, y in g["pairs"] if x[m] is not None and y[m] is not None]
            if not pairs:
                metrics[m] = "unmeasured"
                continue
            xs, ys = [p[0] for p in pairs], [p[1] for p in pairs]
            diffs = [x - y for x, y in pairs]
            metrics[m] = {"n": len(pairs),
                          "ducky": {"median": statistics.median(xs), "p95": percentile(xs, 0.95)},
                          "reference": {"median": statistics.median(ys), "p95": percentile(ys, 0.95)},
                          "diff_median": statistics.median(diffs),
                          "ci95": list(bootstrap_ci(diffs, seed, resamples))}
        result["groups"][name] = {"unmeasured": g["unmeasured"], "failures": g["failures"], "metrics": metrics}
    return result


# --- measurement --------------------------------------------------------------------------


def account(*sources: Iterable[dict]) -> dict:
    """Sum processes once each: the VM can show up under the backend, a helper and a scan."""
    seen = {(p["pid"], p["create_time"]): p for src in sources for p in src}
    return {"processes": len(seen), "rss_bytes": sum(p["rss"] for p in seen.values()),
            "cpu_s": sum(p["cpu_s"] for p in seen.values())}


def _snapshot(names: set[str]) -> list[dict]:
    import psutil

    out = []
    # ponytail: a process that exits between samples takes its CPU time with it; ok for
    # long-lived backend/helper/VM processes, use job accounting if short helpers matter
    for p in psutil.process_iter(["pid", "name", "create_time", "memory_info", "cpu_times"]):
        i = p.info
        if (i["name"] or "").lower() in names and i["memory_info"] and i["cpu_times"]:
            out.append({"pid": i["pid"], "create_time": i["create_time"], "rss": i["memory_info"].rss,
                        "cpu_s": i["cpu_times"].user + i["cpu_times"].system})
    return out


def _busy_cpu_s() -> float:
    import psutil

    t = psutil.cpu_times()
    return sum(t) - t.idle - getattr(t, "iowait", 0.0)


def fetch_status(url: str, expect_sha256: str, timeout: float) -> str:
    """``ok`` only for the verified test page; a wrong page is never a success."""
    try:
        with urllib.request.urlopen(url, timeout=timeout) as resp:
            body = resp.read()
    except (urllib.error.URLError, OSError, TimeoutError):
        return "down"
    return "ok" if hashlib.sha256(body).hexdigest() == expect_sha256 else "wrong_response"


def poll_case(url: str, expect_sha256: str, want_up: bool, deadline: float, interval: float,
              on_tick: Callable[[], None] | None = None) -> str:
    """Wait (monotonic) until the page is verified up (or gone, for stop); else why not."""
    last = "down"
    while time.monotonic() < deadline:
        if on_tick:
            on_tick()
        last = fetch_status(url, expect_sha256, max(0.05, min(1.0, deadline - time.monotonic())))
        if (last == "ok") if want_up else (last == "down"):
            return "ok"
        time.sleep(interval)
    return "wrong_response" if want_up and last == "wrong_response" else "timeout"


def measure_case(lab: dict, case: str, run: int) -> dict:
    import psutil

    names = {n.lower() for n in lab["processes"]}
    window, interval = float(lab["window_s"]), float(lab["interval_s"])
    phase = "download" if case == "http_ready" and run == 0 and lab["cache_state"] == "cold" else "warm"
    empty = {m: None for m in METRICS}
    if account(_snapshot({n.lower() for n in lab["other_processes"]}))["processes"]:
        return {"run": run, "case": case, "phase": phase, "ok": False, "error": "other_engine_active", "metrics": empty}

    before = account(_snapshot(names))
    host0, cpu0, disk0 = psutil.virtual_memory().used, _busy_cpu_s(), psutil.disk_usage(lab["disk"]).used
    peak = [before["rss_bytes"]]

    def tick() -> None:
        peak[0] = max(peak[0], account(_snapshot(names))["rss_bytes"])

    t0 = time.monotonic()
    deadline = t0 + window
    driver = subprocess.Popen([*lab["driver"], CASE_ACTION[case]])
    status = poll_case(lab["url"], lab["expect_sha256"], case != "stop", deadline, interval, tick)
    wall = time.monotonic() - t0
    try:
        if driver.wait(timeout=max(1.0, deadline - time.monotonic())) != 0 and status == "ok":
            status = f"driver_exit_{driver.returncode}"
    except subprocess.TimeoutExpired:
        driver.kill()
        status = "timeout" if status == "ok" else status
    if status != "ok":
        return {"run": run, "case": case, "phase": phase, "ok": False, "error": status, "metrics": empty}

    after = account(_snapshot(names))
    metrics = {"wall_s": wall, "cpu_s": _busy_cpu_s() - cpu0, "overhead_cpu_s": after["cpu_s"] - before["cpu_s"],
               "working_set_bytes": after["rss_bytes"], "peak_bytes": max(peak[0], after["rss_bytes"]),
               "disk_growth_bytes": psutil.disk_usage(lab["disk"]).used - disk0,
               "host_delta_bytes": psutil.virtual_memory().used - host0,
               "overhead_bytes": after["rss_bytes"] - before["rss_bytes"], "idle_release_s": None}
    # Idle release: back to within 5% (+16 MB) of where this case started, same sampling.
    idle_deadline = time.monotonic() + window
    t1 = time.monotonic()
    while time.monotonic() < idle_deadline:
        if account(_snapshot(names))["rss_bytes"] <= before["rss_bytes"] * 1.05 + 16 * 2**20:
            metrics["idle_release_s"] = time.monotonic() - t1
            break
        time.sleep(interval)
    return {"run": run, "case": case, "phase": phase, "ok": True, "error": None, "metrics": metrics}


def digest_path(path: str | os.PathLike) -> str:
    p, h = Path(path), hashlib.sha256()
    for f in sorted([p] if p.is_file() else (x for x in p.rglob("*") if x.is_file())):
        h.update(f.relative_to(p.parent if p.is_file() else p).as_posix().encode() + b"\0" + f.read_bytes())
    return "sha256:" + h.hexdigest()


def lab_environment(lab: dict) -> dict:
    import psutil

    return {"app_version": lab["app_version"], "engine_version": lab["engine_version"],
            "os_build": f"{platform.system()} {platform.release()} {platform.version()}",
            "cpu_arch": platform.machine().lower(), "host_ram_bytes": psutil.virtual_memory().total,
            "virtualization": lab["virtualization"], "vm_budget_bytes": int(lab["vm_budget_bytes"]),
            "vm_budget_cpus": int(lab["vm_budget_cpus"]), "service_budget_bytes": int(lab["service_budget_bytes"]),
            "cache_state": lab["cache_state"], "fixture_digest": digest_path(lab["fixture"]),
            "image_digest": lab["image_digest"], "measurement_window_s": float(lab["window_s"]),
            "sample_interval_s": float(lab["interval_s"]), "power_mode": lab["power_mode"]}


LAB_REQUIRED = ("engine", "session", "order", "driver", "url", "expect_sha256", "processes", "other_processes",
                "app_version", "engine_version", "virtualization", "vm_budget_bytes", "vm_budget_cpus",
                "service_budget_bytes", "cache_state", "fixture", "image_digest", "power_mode", "out")


@pytest.mark.slow
def test_paired_lab() -> None:
    cfg = os.environ.get("DUCKY_DESKTOP_LAB")
    if not cfg:
        pytest.skip("unmeasured: DUCKY_DESKTOP_LAB is not set (lab hosts only)")
    lab = {"window_s": 120, "interval_s": 0.25, "runs": 20, "disk": os.getcwd(),
           **json.loads(Path(cfg).read_text(encoding="utf-8"))}
    missing = [k for k in LAB_REQUIRED if k not in lab]
    if missing:
        pytest.skip(f"unmeasured: lab config lacks {', '.join(missing)}")
    seed = int(lab.get("seed", random.SystemRandom().randrange(2**31)))
    doc = {"schema_version": 1, "engine": lab["engine"], "session": int(lab["session"]), "order": lab["order"],
           "seed": seed, "environment": lab_environment(lab),
           "samples": [measure_case(lab, case, run) for run in range(int(lab["runs"])) for case in CASES]}
    validate(doc)
    out = Path(lab["out"])
    out.mkdir(parents=True, exist_ok=True)
    (out / f"{lab['engine']}-{lab['session']}.json").write_text(json.dumps(doc, indent=1), encoding="utf-8")
    if lab["engine"] == "ducky" and lab.get("reference"):
        result = compare(doc, load_reference(lab["reference"]), seed)
        (out / f"comparison-{lab['session']}.json").write_text(json.dumps(result, indent=1), encoding="utf-8")


# --- calculation tests (synthetic) --------------------------------------------------------

_SHA = "sha256:" + "a" * 64


def _env(**over: Any) -> dict:
    env = {"app_version": "1.2.600", "engine_version": "x", "os_build": "Windows 11 10.0.26300",
           "cpu_arch": "amd64", "host_ram_bytes": 32 * 2**30, "virtualization": "wsl2",
           "vm_budget_bytes": 4 * 2**30, "vm_budget_cpus": 2, "service_budget_bytes": 2**29,
           "cache_state": "warm", "fixture_digest": _SHA, "image_digest": "sha256:" + "b" * 64,
           "measurement_window_s": 120.0, "sample_interval_s": 0.25, "power_mode": "balanced"}
    env.update(over)
    return env


def _doc(engine: str, walls: list[float | None], case: str = "http_ready", phase: str = "warm",
         errors: dict[int, str] | None = None, **env: Any) -> dict:
    errors = errors or {}
    samples = []
    for run, w in enumerate(walls):
        if w is None:
            continue  # this run was never measured
        m = {k: 1.0 for k in METRICS}
        m["wall_s"] = w
        err = errors.get(run)
        samples.append({"run": run, "case": case, "phase": phase, "ok": err is None, "error": err,
                        "metrics": {k: None for k in METRICS} if err else m})
    return {"schema_version": 1, "engine": engine, "session": 0 if engine == "ducky" else 1,
            "order": "first" if engine == "ducky" else "second", "seed": 7, "environment": _env(**env),
            "samples": samples}


def test_calculation_synthetic_pairs_are_reproducible() -> None:
    noise = random.Random(1)
    ref = [10 + noise.uniform(-0.5, 0.5) for _ in range(20)]
    duck = [r - 2 + noise.uniform(-0.2, 0.2) for r in ref]
    a, b = _doc("ducky", duck), _doc("reference", ref)
    res = compare(a, b, seed=42, resamples=2000)
    wall = res["groups"]["http_ready/warm"]["metrics"]["wall_s"]
    assert wall["n"] == 20 and -2.3 < wall["diff_median"] < -1.7
    lo, hi = wall["ci95"]
    assert lo <= wall["diff_median"] <= hi < 0
    assert compare(a, b, seed=42, resamples=2000) == res  # same seed, same interval
    assert res["seed"] == 42 and res["resamples"] == 2000


def test_calculation_p95_and_median() -> None:
    vals = list(range(1, 21))
    assert percentile(vals, 0.95) == pytest.approx(19.05)
    assert percentile([5.0], 0.95) == 5.0 and percentile([], 0.95) is None
    res = compare(_doc("ducky", vals), _doc("reference", vals), seed=1, resamples=100)
    wall = res["groups"]["http_ready/warm"]["metrics"]["wall_s"]
    assert wall["ducky"] == {"median": 10.5, "p95": pytest.approx(19.05)}
    assert wall["diff_median"] == 0 and wall["ci95"] == [0, 0]


def test_calculation_invalid_digest_is_rejected() -> None:
    with pytest.raises(ValueError, match="image_digest"):
        validate(_doc("reference", [1.0], image_digest="sha256:xyz"))
    with pytest.raises(ValueError, match="fixture_digest"):
        compare(_doc("ducky", [1.0], fixture_digest="md5:00"), _doc("reference", [1.0]), seed=1)


def test_calculation_mismatched_hardware_is_rejected_even_when_ducky_looks_faster() -> None:
    fast, slow = _doc("ducky", [1.0] * 5), _doc("reference", [9.0] * 5, host_ram_bytes=64 * 2**30)
    with pytest.raises(MismatchError, match="host_ram_bytes"):
        compare(fast, slow, seed=1)
    with pytest.raises(MismatchError, match="vm_budget_bytes"):
        compare(fast, _doc("reference", [9.0] * 5, vm_budget_bytes=8 * 2**30), seed=1)
    with pytest.raises(MismatchError, match="cache_state"):
        compare(fast, _doc("reference", [9.0] * 5, cache_state="cold"), seed=1)
    # Same box reading a few MB differently is still a pair; versions may differ.
    ok = compare(fast, _doc("reference", [9.0] * 5, host_ram_bytes=32 * 2**30 - 2**24, engine_version="y"),
                 seed=1, resamples=10)
    assert ok["groups"]["http_ready/warm"]["metrics"]["wall_s"]["n"] == 5


def test_calculation_missing_baseline_stays_unmeasured(tmp_path: Path) -> None:
    with pytest.raises(MissingBaseline):
        load_reference(tmp_path / "absent.json")
    with pytest.raises(MissingBaseline):
        compare(_doc("ducky", [1.0]), None, seed=1)
    res = compare(_doc("ducky", [1.0, 2.0, 3.0]), _doc("reference", [1.0, None, 3.0]), seed=1, resamples=10)
    g = res["groups"]["http_ready/warm"]
    assert g["unmeasured"] == 1 and g["metrics"]["wall_s"]["n"] == 2
    only_ref = compare(_doc("ducky", [None]), _doc("reference", [1.0]), seed=1)
    assert only_ref["groups"]["http_ready/warm"]["metrics"]["wall_s"] == "unmeasured"
    path = tmp_path / "ref.json"
    path.write_text(json.dumps(_doc("reference", [1.0])), encoding="utf-8")
    assert load_reference(path)["engine"] == "reference"


def test_calculation_vm_counted_once() -> None:
    vm = {"pid": 40, "create_time": 100.0, "rss": 4 * 2**30, "cpu_s": 30.0}
    backend = [{"pid": 10, "create_time": 99.0, "rss": 2**27, "cpu_s": 2.0}, vm]
    helper = [{"pid": 20, "create_time": 99.5, "rss": 2**26, "cpu_s": 1.0}, dict(vm)]
    total = account(backend, helper, [dict(vm)])
    assert total == {"processes": 3, "rss_bytes": 4 * 2**30 + 2**27 + 2**26, "cpu_s": 33.0}
    # A reused pid with a new start time is a different process.
    assert account([vm], [{**vm, "create_time": 200.0}])["processes"] == 2


def test_calculation_timeout_and_wrong_response_are_failed_cases() -> None:
    body = b"not the test page"

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            self.send_response(200)
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *a: Any) -> None:
            pass

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        url = f"http://127.0.0.1:{srv.server_address[1]}/"
        good = hashlib.sha256(body).hexdigest()
        assert poll_case(url, good, True, time.monotonic() + 2, 0.05) == "ok"
        assert poll_case(url, "0" * 64, True, time.monotonic() + 0.3, 0.05) == "wrong_response"
    finally:
        srv.shutdown()
        srv.server_close()
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        closed = f"http://127.0.0.1:{s.getsockname()[1]}/"
    assert poll_case(closed, good, True, time.monotonic() + 0.3, 0.05) == "timeout"
    assert poll_case(closed, good, False, time.monotonic() + 0.3, 0.05) == "ok"  # stop: page gone

    res = compare(_doc("ducky", [1.0, 1.0, 1.0], errors={1: "timeout"}),
                  _doc("reference", [2.0, 2.0, 2.0], errors={2: "wrong_response"}), seed=1, resamples=10)
    g = res["groups"]["http_ready/warm"]
    assert g["failures"] == {"ducky": [{"run": 1, "error": "timeout"}],
                             "reference": [{"run": 2, "error": "wrong_response"}]}
    assert g["metrics"]["wall_s"]["n"] == 1  # failed runs never feed the medians


def test_calculation_downloads_are_kept_apart_from_warm_work() -> None:
    a, b = _doc("ducky", [30.0], phase="download"), _doc("reference", [60.0], phase="download")
    a["samples"] += _doc("ducky", [1.0])["samples"]
    b["samples"] += _doc("reference", [1.0])["samples"]
    groups = compare(a, b, seed=1, resamples=10)["groups"]
    assert groups["http_ready/download"]["metrics"]["wall_s"]["diff_median"] == -30.0
    assert groups["http_ready/warm"]["metrics"]["wall_s"]["diff_median"] == 0.0
