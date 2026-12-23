"""Builds the Browser's blocking rules (`native_launcher/app/src/browser_shield/rules.json`).

    py -3 build/browser_shield/make_rules.py [--from LIST ...] [--out FILE]

Each LIST is a file kept on this PC (a hosts file, an Adblock list or one host per line); the
app never downloads lists. Our own `browser_blocklist.txt` always comes first. Only rules that
block a whole site are taken, never the sites on NEVER_BLOCK in `browser_shield.rs` or the
domains above them, and never the page address itself: people must be able to open any site.
The same input gives the same bytes.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SRC = ROOT / "native_launcher" / "app" / "src"
SHIELD_RS = SRC / "browser_shield.rs"
OWN_LIST = SRC / "browser_blocklist.txt"
OUT = SRC / "browser_shield" / "rules.json"

# Big lists name these, but pages break without them: sign-in buttons, video players and the
# bot checks that sign-in pages run.
LEFT_OUT = (
    "connect.facebook.net", "imasdk.googleapis.com",
    "arkoselabs.com", "funcaptcha.com", "arkoselabs.cn",
    "login.microsoftonline.com", "login.live.com", "appleid.apple.com", "idmsa.apple.com",
)
# Query keys of the utm_ family seen in the wild; the rules can only name keys one by one.
UTM_NAMES = (
    "utm_brand", "utm_campaign", "utm_cid", "utm_content", "utm_creative_format", "utm_id",
    "utm_marketing_tactic", "utm_medium", "utm_name", "utm_place", "utm_pubreferrer", "utm_reader",
    "utm_referrer", "utm_social", "utm_social-type", "utm_source", "utm_source_platform",
    "utm_swu", "utm_term", "utm_userid", "utm_viz_id",
)
ALL_TYPES = (
    "csp_report", "font", "image", "main_frame", "media", "object", "other", "ping", "script",
    "stylesheet", "sub_frame", "webbundle", "websocket", "webtransport", "xmlhttprequest",
)
ALLOW_IDS = range(1, 1000)
BLOCK_IDS = range(1000, 5000)
CLEAN_FIRST_ID = 5000
DOMAINS_PER_RULE = 5000
MAX_BYTES = 3 * 1024 * 1024

HOST = re.compile(r"^(?=.{1,253}$)([a-z0-9_](?:[a-z0-9_-]{0,61}[a-z0-9])?\.)+[a-z][a-z0-9-]{0,62}$")
HOSTS_LINE = re.compile(r"^(?:0\.0\.0\.0|127\.0\.0\.1|::1?|::)\s+(\S+)")
ADBLOCK_SITE = re.compile(r"^\|\|([^/^$*|]+)\^$")


def rust_list(source: str, name: str) -> list[str]:
    """The strings of the `const NAME: &[&str] = &[...]` array in `source`."""
    found = re.search(rf"const {name}: &\[&str\] = &\[(.*?)\];", source, re.S)
    if not found:
        raise SystemExit(f"{name} is missing from browser_shield.rs")
    return re.findall(r'"([^"]+)"', found.group(1))


def clean_host(text: str) -> str | None:
    host = text.strip().strip(".").lower()
    return host if HOST.match(host) else None


def hosts_in(text: str) -> set[str]:
    """Whole-site hosts of a hosts file, an Adblock list or a list of bare hosts."""
    # In an Adblock list a bare word matches anywhere in an address: only `||host^` is a site.
    adblock = text.lstrip().startswith("[Adblock") or "\n||" in text
    found = set()
    for raw in text.splitlines():
        line = raw.strip()
        site = ADBLOCK_SITE.match(line) or (None if adblock else HOSTS_LINE.match(line))
        if site:
            line = site.group(1)
        elif adblock or line.startswith("#") or any(c in line for c in " /^$*|=#!@["):
            continue
        host = clean_host(line)
        if host:
            found.add(host)
    return found


def excepted_in(text: str) -> set[str]:
    """Hosts an Adblock list lets through (`@@||host^`): what the list authors fixed."""
    return {h for h in (clean_host(m) for m in re.findall(r"^@@\|\|([a-z0-9.-]+)\^", text, re.M)) if h}


def above(host: str) -> list[str]:
    """`host` and every domain above it that still has a dot."""
    parts = host.split(".")
    return [".".join(parts[i:]) for i in range(len(parts) - 1)]


def keep_out(hosts: set[str], spared: set[str]) -> set[str]:
    """`hosts` without anything on, under or above a spared host."""
    over = {d for s in spared for d in above(s)}
    return {h for h in hosts if h not in over and not any(d in spared for d in above(h))}


def fewest(hosts: set[str]) -> list[str]:
    """Sorted hosts without those a listed domain above them already covers."""
    return sorted(h for h in hosts if not any(d in hosts for d in above(h)[1:]))


def build(lists: list[str], shield_rs: str) -> tuple[list[dict], int]:
    """The rules and how many sites they block; `lists[0]` is our own list."""
    never = rust_list(shield_rs, "NEVER_BLOCK")
    params = rust_list(shield_rs, "TRACKING_PARAMS")
    hosts: set[str] = set()
    fixed: set[str] = set()
    for text in lists:
        hosts |= hosts_in(text)
        fixed |= excepted_in(text)
    own = hosts_in(lists[0])
    # What a list lets through again stays open here too, unless our own list blocks it.
    fixed = {f for f in fixed if not any(d in own for d in above(f))}
    hosts = keep_out(hosts, set(never) | set(LEFT_OUT))
    hosts = keep_out(hosts - own, fixed) | (hosts & own)
    sites = fewest(hosts)
    chunks = [sites[i:i + DOMAINS_PER_RULE] for i in range(0, len(sites), DOMAINS_PER_RULE)]
    if len(chunks) > len(BLOCK_IDS):
        raise SystemExit("too many sites for the block rule ids")
    rules = [{
        "id": ALLOW_IDS[0], "priority": 2, "action": {"type": "allow"},
        "condition": {"requestDomains": sorted(never), "resourceTypes": list(ALL_TYPES)},
    }]
    rules += [{
        "id": BLOCK_IDS[i], "priority": 1, "action": {"type": "block"},
        "condition": {"requestDomains": chunk, "excludedResourceTypes": ["main_frame"]},
    } for i, chunk in enumerate(chunks)]
    # Above the allow rule on purpose: sign-in and video pages also lose tracking keys and get Sec-GPC.
    # Page addresses only: a page's own calls may be signed with every key they carry.
    rules.append({
        "id": CLEAN_FIRST_ID, "priority": 3,
        "action": {"type": "redirect", "redirect": {"transform": {"queryTransform": {
            "removeParams": sorted(set(params) | set(UTM_NAMES))}}}},
        "condition": {"resourceTypes": ["main_frame"]},
    })
    rules.append({
        "id": CLEAN_FIRST_ID + 1, "priority": 3,
        "action": {"type": "modifyHeaders", "requestHeaders": [{"header": "Sec-GPC", "operation": "set", "value": "1"}]},
        "condition": {"resourceTypes": list(ALL_TYPES)},
    })
    return rules, len(sites)


def render(rules: list[dict]) -> bytes:
    lines = ",\n".join(json.dumps(r, sort_keys=True, separators=(",", ":")) for r in rules)
    data = f"[\n{lines}\n]\n".encode("ascii")
    if len(data) > MAX_BYTES:
        raise SystemExit(f"rules.json would be {len(data)} bytes, over {MAX_BYTES}")
    return data


def main(argv: list[str] | None = None) -> int:
    args = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    args.add_argument("--from", dest="lists", nargs="*", default=[], type=Path, help="list files on this PC")
    args.add_argument("--out", type=Path, default=OUT)
    opts = args.parse_args(argv)
    texts = [OWN_LIST.read_text("utf-8")] + [p.read_text("utf-8", errors="replace") for p in opts.lists]
    rules, sites = build(texts, SHIELD_RS.read_text("utf-8"))
    opts.out.parent.mkdir(parents=True, exist_ok=True)
    opts.out.write_bytes(render(rules))
    print(f"{sites:,} sites from {len(texts)} lists, {len(rules)} rules")
    return 0


if __name__ == "__main__":
    sys.exit(main())
