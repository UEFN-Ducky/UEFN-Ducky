"""Builds the Browser's blocker (`native_launcher/app/src/browser_shield/`) from block lists.

    py -3 build/browser_shield/make_rules.py [--from LIST ...] [--out FOLDER]

Each LIST is a file kept on this PC (a hosts file or an Adblock list); the app never downloads
lists. Our own two always come first: `browser_blocklist.txt` (whole sites) and `own_rules.txt`
beside this file (single rules). Written are:

* rules.json    what never loads, as rules of the browser itself (declarativeNetRequest); for
                private pages `browser_shield_rules.rs` reads them
* hide.css      the boxes ads leave behind, on every site
* hide.js       the same for single sites, and what must stay visible on some
* popups.txt    sites that open only as ads: no window of theirs opens
* manifest.json its two lists of pages where nothing is hidden

The address a person opens is never blocked, and nothing on NEVER_BLOCK is touched. The same
input gives the same bytes.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import defaultdict
from dataclasses import dataclass
from functools import cache
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
SRC = ROOT / "native_launcher" / "app" / "src"
SHIELD_RS = SRC / "browser_shield.rs"
OWN_LIST = SRC / "browser_blocklist.txt"
OWN_RULES = HERE / "own_rules.txt"
HIDE_TEMPLATE = HERE / "hide_template.js"
OUT = SRC / "browser_shield"

# Video, sign-in and the bot checks sites need. Big lists name some of them, but pages break without
# them (video players wait for imasdk).
NEVER_BLOCK = (
    "youtube.com", "youtu.be", "youtube-nocookie.com", "googlevideo.com", "ytimg.com", "ggpht.com",
    "accounts.google.com", "gstatic.com", "recaptcha.net", "challenges.cloudflare.com", "hcaptcha.com",
    "imasdk.googleapis.com", "arkoselabs.com", "funcaptcha.com", "arkoselabs.cn",
    "login.microsoftonline.com", "login.live.com", "appleid.apple.com", "idmsa.apple.com",
)
# Pages on this PC: someone's own work, where a file may well be called ads.js.
THIS_PC = ("localhost", "127.0.0.1", "[::1]")
# Its sign-in button must load, its tracking files needn't: only single files are blocked.
FILES_ONLY = ("connect.facebook.net",)
# Under a site that is never blocked, and no video or sign-in needs it: YouTube's page for advertisers.
NOT_NEEDED = ("ads.youtube.com",)
SPARED = {*NEVER_BLOCK, *FILES_ONLY}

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
# The lists' words for kinds of requests, and the browser's.
TYPES = {
    "script": "script", "image": "image", "stylesheet": "stylesheet", "object": "object", "font": "font",
    "media": "media", "ping": "ping", "websocket": "websocket", "other": "other", "subdocument": "sub_frame",
    "xmlhttprequest": "xmlhttprequest",
}
# What wins over what. The rule for sites with the shield off (`off_rules` in browser_shield.rs)
# has CLEAN's.
BLOCK, ALLOW, IMPORTANT, NEVER, CLEAN = 1, 2, 3, 4, 5
DOMAINS_PER_RULE = 5000
# What every browser takes of one extension.
MAX_RULES = 30_000
MAX_REGEX = 1000
MAX_BYTES = 6 * 1024 * 1024
SELECTORS_PER_RULE = 50

HOST = re.compile(r"^(?=.{1,253}$)([a-z0-9_](?:[a-z0-9_-]{0,61}[a-z0-9])?\.)+[a-z][a-z0-9-]{0,62}$")
NO_NAME = re.compile(r"^(?:[a-z0-9-]+|\d+(?:\.\d+){3}|\[[0-9a-f:]+\])$")
HOSTS_LINE = re.compile(r"^(?:0\.0\.0\.0|127\.0\.0\.1|::1?|::)\s+(\S+)")
WHOLE_SITE = re.compile(r"^\|\|([^/^$*|]+)\^$")
# `shop.com` and `shop.co.uk` are all of a site, `ads.shop.com` is a part of one.
WHOLE_NAME = re.compile(r"^[^.]+\.(?:[^.]+|(?:ac|co|com|edu|go|gov|ne|net|or|org)\.[a-z]{2})$")
SITE_START = re.compile(r"^\|\|([a-z0-9._-]+)[\^/:?]")
OPTION = re.compile(r"^~?[a-z0-9-]+(=.*)?$")
HIDING = re.compile(r"^([^#$/\"'\[(]*)#(@?)(\??)#(.+)$")
# Programs, styles and tests only other blockers know, no selectors.
OTHER_BLOCKERS = re.compile(r"^[+^]|\{|:(?:style|remove|upward|xpath|matches-[a-z-]+|-abp-[a-z]+)\(")
HAS_TEXT = ":has-text("
SEP = "\x01"

GOOGLE = """ad ae al am as at az ba be bf bg bi bj bs bt by ca cat cd cf cg ch ci cl cm cn co.ao co.bw co.ck co.cr co.id
co.il co.in co.jp co.ke co.kr co.ls co.ma co.mz co.nz co.th co.tz co.ug co.uk co.uz co.ve co.vi co.za co.zm co.zw com
com.af com.ag com.ar com.au com.bd com.bh com.bn com.bo com.br com.bz com.co com.cu com.cy com.do com.ec com.eg com.et
com.fj com.gh com.gi com.gt com.hk com.jm com.kh com.kw com.lb com.ly com.mm com.mt com.mx com.my com.na com.ng com.ni
com.np com.om com.pa com.pe com.pg com.ph com.pk com.pr com.py com.qa com.sa com.sb com.sg com.sl com.sv com.tj com.tr
com.tw com.ua com.uy com.vc com.vn cv cz de dj dk dm dz ee es fi fm fr ga ge gg gl gm gr gy hn hr ht hu ie im iq is it
je jo kg ki kz la li lk lt lu lv md me mg mk ml mn mu mv mw ne nl no nr nu pl pn ps pt ro rs ru rw sc se sh si sk sm sn
so sr st td tg tl tm tn to tt vu ws""".split()
AMAZON = """ae ca cn co.jp co.uk com com.au com.be com.br com.mx com.tr de eg es fr ie in it nl pl sa se sg""".split()
# A page address in the lists may leave the country open; the browser wants each one written out.
COUNTRIES = {"google": GOOGLE, "amazon": AMAZON}


def rust_list(source: str, name: str) -> list[str]:
    """The strings of the `const NAME: &[&str] = &[...]` array in `source`."""
    found = re.search(rf"const {name}: &\[&str\] = &\[(.*?)\];", source, re.S)
    if not found:
        raise SystemExit(f"{name} is missing from browser_shield.rs")
    return re.findall(r'"([^"]+)"', found.group(1))


def clean_host(text: str) -> str | None:
    host = text.strip().strip(".").lower()
    return host if HOST.match(host) else None


def page_host(text: str) -> str | None:
    """The same for a page a rule names, which may also be `edu`, `localhost` or an address."""
    return clean_host(text) or (text if NO_NAME.match(text) else None)


def above(host: str) -> list[str]:
    """`host` and every domain above it that still has a dot."""
    parts = host.split(".")
    return [".".join(parts[i:]) for i in range(len(parts) - 1)]


def covered(host: str, sites: set[str]) -> bool:
    return any(d in sites for d in above(host))


def keep_out(hosts: set[str], spared: set[str]) -> set[str]:
    """`hosts` without anything on, under or above a spared host."""
    over = {d for s in spared for d in above(s)}
    return {h for h in hosts if h not in over and not covered(h, spared)}


def fewest(hosts: set[str]) -> list[str]:
    """Sorted hosts without those a listed domain above them already covers."""
    return sorted(h for h in hosts if not any(d in hosts for d in above(h)[1:]))


# --- Reading the lists -------------------------------------------------------------------------

@dataclass(frozen=True)
class Rule:
    """One line about requests in an Adblock list."""

    allow: bool
    pattern: str
    types: frozenset[str] = frozenset()  # only these kinds of requests, when any
    not_types: frozenset[str] = frozenset()
    party: str = ""  # "thirdParty": only when another site asks; "firstParty": only when it asks itself
    on: tuple[str, ...] = ()  # only on pages of these sites, when any
    not_on: tuple[str, ...] = ()
    important: bool = False
    requests: bool = True  # False: only about windows or whole pages
    popup: bool = False
    page: bool = False
    no_generic_hiding: bool = False


def is_adblock(text: str) -> bool:
    return text.lstrip().startswith("[Adblock") or "\n||" in text or text.startswith(("!", "||"))


def hosts_in(text: str) -> set[str]:
    """Whole-site hosts of a hosts file or a list of bare hosts."""
    found = set()
    for raw in text.splitlines():
        line = raw.strip()
        named = HOSTS_LINE.match(line)
        if named:
            line = named.group(1)
        elif line.startswith("#") or any(c in line for c in " /^$*|=#!@["):
            continue
        host = clean_host(line)
        if host:
            found.add(host)
    return found


def split_options(line: str) -> tuple[str, list[str]]:
    """The pattern and its options: `||a.com^$script,domain=b.com`."""
    pattern, dollar, options = line.rpartition("$")
    parts = options.split(",")
    if dollar and all(OPTION.match(p) for p in parts):
        return pattern, parts
    return line, []


def sites_of(value: str) -> tuple[tuple[str, ...], tuple[str, ...]]:
    """`a.com|~b.a.com` as (on, not on)."""
    names = [n for n in value.lower().split("|") if n]
    on = sorted({h for n in names if not n.startswith("~") and (h := page_host(n))})
    off = sorted({h for n in names if n.startswith("~") and (h := page_host(n[1:]))})
    return tuple(on), tuple(off)


def read_rule(line: str) -> Rule | None:
    """`line` as a rule; None for one that needs what the browser's rules can't do."""
    allow = line.startswith("@@")
    pattern, options = split_options(line[2:] if allow else line)
    types: set[str] = set()
    not_types: set[str] = set()
    party, on, not_on = "", (), ()
    flags = {"important": False, "popup": False, "page": False, "no_generic_hiding": False}
    for option in options:
        name, _, value = option.partition("=")
        word = name.lstrip("~")
        if word in TYPES:
            (not_types if name.startswith("~") else types).add(TYPES[word])
        elif word == "third-party":
            party = "firstParty" if name.startswith("~") else "thirdParty"
        elif name == "domain":
            on, not_on = sites_of(value)
            if not on and any(not n.startswith("~") for n in value.split("|")):
                return None  # only for sites this can't name: never for all of them
        elif name in ("important", "popup"):
            flags[name] = True
        elif name == "document":
            flags["page"] = True
        elif name == "generichide":
            flags["no_generic_hiding"] = True
        elif name not in ("~popup", "~document"):
            return None
    special = flags["popup"] or flags["page"] or flags["no_generic_hiding"]
    return Rule(
        allow=allow, pattern=pattern, types=frozenset(types), not_types=frozenset() if types else frozenset(not_types),
        party=party, on=on, not_on=not_on, requests=bool(types or not_types or not special), **flags,
    )


@dataclass(frozen=True)
class Hide:
    """One line about boxes on a page."""

    keep: bool  # `#@#`: this one stays visible
    selector: str  # with SEP + text (+ SEP + inner selector) when only the words tell
    on: tuple[str, ...] = ()  # sites, or `name.*` in any country; none: everywhere
    not_on: tuple[str, ...] = ()


def balanced(text: str) -> bool:
    depth = 0
    for c in text:
        depth += (c == "(") - (c == ")")
        if depth < 0:
            return False
    return depth == 0


def nested_has(selector: str) -> bool:
    """A `:has()` inside another one: no browser takes that."""
    open_ones: list[bool] = []
    for i, c in enumerate(selector):
        if c == "(":
            has = selector[:i].endswith(":has")
            if has and any(open_ones):
                return True
            open_ones.append(has)
        elif c == ")" and open_ones:
            open_ones.pop()
    return False


def by_words(selector: str) -> str | None:
    """`.box:has-text(Sponsored)` as the page's script wants it, or None for a form it can't do."""
    if selector.count(HAS_TEXT) != 1 or not selector.endswith(")") or SEP in selector:
        return None
    outer, words = selector[:-1].split(HAS_TEXT)
    outer = re.sub(r"(^|[>+~\s(])$", r"\1*", outer)  # `.box > :has-text(Ad)`: any element in there
    if balanced(outer) and balanced(words) and words:
        return SEP.join((outer, words))
    # `.card:has(.label:has-text(Ad))`: the card whose label says so.
    if words.endswith(")") and balanced(words[:-1]) and ":has(" in outer:
        box, inner = outer.rsplit(":has(", 1)
        if box and words[:-1] and balanced(box) and balanced(inner):
            return SEP.join((box, words[:-1], inner))
    return None


def read_hide(line: str) -> Hide | None | bool:
    """`line` as a hiding rule; False when it isn't one, None when it can't be done."""
    found = HIDING.match(line)
    if not found:
        return False
    sites, keep, special, selector = found.groups()
    names = [n.strip().lower() for n in sites.split(",") if n.strip()]
    good = lambda n: n if n.endswith(".*") and clean_host(n[:-2] + ".com") else page_host(n)  # noqa: E731
    on = tuple(sorted({h for n in names if not n.startswith("~") and (h := good(n))}))
    not_on = tuple(sorted({h for n in names if n.startswith("~") and (h := good(n[1:]))}))
    if (names and not on and not not_on) or OTHER_BLOCKERS.search(selector) or nested_has(selector):
        return None
    if special or HAS_TEXT in selector:
        selector = by_words(selector) or ""
    if not selector or not selector.isprintable() and SEP not in selector:
        return None
    return Hide(bool(keep), selector, on, not_on)


@cache
def read_list(text: str) -> tuple[list[Rule], list[Hide]]:
    """What an Adblock list says, without the lines nothing here can do."""
    lines = [raw.strip() for raw in text.splitlines()]
    lines = [line for line in lines if line and not line.startswith(("!", "[Adblock"))]
    dead = set()
    for line in lines:
        pattern, options = split_options(line)
        if "badfilter" in options:
            dead |= {line, _joined(pattern, [o for o in options if o != "badfilter"])}
    rules, hides = [], []
    for line in lines:
        hide = read_hide(line)
        if hide:
            hides.append(hide)
        elif hide is False and _joined(*split_options(line)) not in dead and line not in dead:
            rule = read_rule(line)
            if rule:
                rules.append(rule)
    return rules, hides


def _joined(pattern: str, options: list[str]) -> str:
    return f"{pattern}${','.join(sorted(options))}" if options else pattern


# --- What never loads --------------------------------------------------------------------------

def site_named(pattern: str) -> str | None:
    """The host when `pattern` is a whole site."""
    found = WHOLE_SITE.match(pattern)
    return clean_host(found.group(1)) if found else None


def address(pattern: str) -> dict | None:
    """The part of a condition that reads the address; None when the browser can't."""
    if len(pattern) > 2 and pattern.startswith("/") and pattern.endswith("/") and re.search(r"[\\^$()\[\]{}+]", pattern):
        regex = pattern[1:-1]
        # The browser refuses what takes long to match: big repeats, looking ahead or back.
        if not regex.isascii() or "(?" in regex or any(int(n) > 45 for n in re.findall(r"\{(\d+)", regex)):
            return None
        return {"regexFilter": regex}
    pattern = pattern.strip("*")
    if not pattern.isascii() or pattern.startswith("||*") or pattern in ("|", "||"):
        return None
    return {"urlFilter": pattern} if pattern else {}


def condition(rule: Rule) -> dict:
    """When `rule` counts, apart from the address."""
    out: dict = {}
    if rule.types:
        out["resourceTypes"] = sorted(rule.types)
    elif rule.not_types:
        out["excludedResourceTypes"] = sorted({*rule.not_types, "main_frame"})
    if rule.party:
        out["domainType"] = rule.party
    if rule.on:
        out["initiatorDomains"] = list(rule.on)
    if rule.not_on:
        out["excludedInitiatorDomains"] = list(rule.not_on)
    return out


def chunks(sites: list[str]) -> list[list[str]]:
    return [sites[i:i + DOMAINS_PER_RULE] for i in range(0, len(sites), DOMAINS_PER_RULE)]


def blocking(lists: list[str], tracking_params: list[str]) -> tuple[list[dict], dict[str, int]]:
    """rules.json, and how much is in it."""
    named: set[str] = set()
    rules: list[Rule] = []
    for text in lists:
        if is_adblock(text):
            rules += read_list(text)[0]
        else:
            named |= hosts_in(text)
    rules = [r for r in rules if r.requests or (r.allow and r.page)]
    # A list of bare names can't say "but not on its own pages", where a service's customers sign in
    # (hotjar.com). What a site keeps under a name of its own (events.reddit.com) is stopped there too.
    whole = {h for h in named if WHOLE_NAME.match(h)}
    plain = {h for h in named - whole if not covered(h, whole)}

    # Whole sites with the same conditions share one rule; everything else is a rule of its own.
    shared: dict[str, set[str]] = defaultdict(set)
    shared[json.dumps([BLOCK, "block", {"domainType": "thirdParty"}], sort_keys=True)] = whole
    single: set[str] = set()
    for r in rules:
        action = "allow" if r.allow else "block"
        level = IMPORTANT if r.important else ALLOW if r.allow else BLOCK
        when = condition(r)
        if r.allow and r.page:
            action, when = "allowAllRequests", {**when, "resourceTypes": ["main_frame", "sub_frame"]}
        host = site_named(r.pattern)
        if host:
            if not r.allow and not when and level == BLOCK:
                plain.add(host)
            else:
                shared[json.dumps([level, action, when], sort_keys=True)].add(host)
            continue
        where = address(r.pattern)
        if where is not None and (where or when):
            single.add(json.dumps([level, action, {**where, **when}], sort_keys=True))

    sites = set(fewest(keep_out(plain, SPARED)))
    # Above every list. Tracking keys and Sec-GPC above that: sign-in and video pages get them too.
    # Only page addresses are cleaned: a page's own calls may be signed with every key they carry.
    top = [
        {"priority": NEVER, "action": {"type": "allow"}, "condition": {
            "requestDomains": sorted({*NEVER_BLOCK, *THIS_PC}), "excludedRequestDomains": sorted(NOT_NEEDED),
            "resourceTypes": list(ALL_TYPES)}},
        {"priority": CLEAN, "condition": {"resourceTypes": ["main_frame"]}, "action": {
            "type": "redirect", "redirect": {"transform": {"queryTransform": {
                "removeParams": sorted({*tracking_params, *UTM_NAMES})}}}}},
        {"priority": CLEAN, "condition": {"resourceTypes": list(ALL_TYPES)}, "action": {
            "type": "modifyHeaders", "requestHeaders": [{"header": "Sec-GPC", "operation": "set", "value": "1"}]}},
    ]
    rest = [(BLOCK, "block", {"requestDomains": part}) for part in chunks(sorted(sites))]
    count = len(sites)
    for key, hosts in shared.items():
        level, action, when = json.loads(key)
        if action == "block":
            hosts = keep_out(hosts, SPARED) | hosts & {*NOT_NEEDED}
            if level == BLOCK:
                hosts = {h for h in hosts if not covered(h, sites)}
            count += len(hosts)
        rest += [(level, action, {**when, "requestDomains": part}) for part in chunks(fewest(hosts))]
    for key in single:
        level, action, when = json.loads(key)
        start = SITE_START.match(when.get("urlFilter", ""))
        if action == "block" and level == BLOCK and start and covered(start.group(1), sites):
            continue  # nothing of that site loads anyway
        rest.append((level, action, when))
    rest.sort(key=lambda r: (r[0], r[1], json.dumps(r[2], sort_keys=True)))
    out = top + [{"priority": level, "action": {"type": action}, "condition": when} for level, action, when in rest]
    out = [{"id": i, **rule} for i, rule in enumerate(out, 1)]
    regexes = sum("regexFilter" in r["condition"] for r in out)
    if len(out) > MAX_RULES or regexes > MAX_REGEX:
        raise SystemExit(f"{len(out)} rules, {regexes} of them patterns: more than every browser takes")
    return out, {"sites": count, "rules": len(out), "exceptions": sum(r["action"]["type"].startswith("allow") for r in out)}


def popups(lists: list[str]) -> list[str]:
    """Sites whose windows are ads; `-site` lines are the ones a list says are fine."""
    bad: set[str] = set()
    fine: set[str] = set()
    for text in lists:
        for r in read_list(text)[0] if is_adblock(text) else []:
            host = site_named(r.pattern)
            if host and (r.popup or r.page) and not r.on:
                (fine if r.allow else bad).add(host)
    bad = set(fewest(keep_out(bad, SPARED)))
    return sorted(bad) + [f"-{h}" for h in sorted(h for h in fine if covered(h, bad))]


# --- The boxes ads leave -----------------------------------------------------------------------

def hiding(lists: list[str]) -> tuple[str, str, list[str], dict[str, int]]:
    """hide.css, hide.js, the page addresses where only a site's own rules hide, and how much."""
    everywhere: set[str] = set()
    # selector -> site -> hidden there (True) or kept (False)
    by_site: dict[str, dict[str, bool]] = defaultdict(dict)
    quiet: set[str] = set()  # sites without the rules for every site
    pages: set[str] = set()  # the same for single pages
    for text in lists:
        if not is_adblock(text):
            continue
        rules, hides = read_list(text)
        for r in rules:
            if r.allow and r.no_generic_hiding:
                host = site_named(r.pattern)
                if host:
                    quiet.add(host)
                elif not r.pattern:
                    quiet |= set(r.on)
                else:
                    pages |= set(page_matches(r.pattern))
        for h in hides:
            if h.keep:
                by_site[h.selector].update(dict.fromkeys(h.on, False))
                continue
            if not h.on:
                everywhere.add(h.selector)
            for site in h.on:
                by_site[h.selector].setdefault(site, True)
            by_site[h.selector].update(dict.fromkeys(h.not_on, False))
    # Kept somewhere, or known by its words: the script decides, page by page.
    common = sorted(s for s in everywhere if SEP in s or not all(by_site.get(s, {}).values()))
    css = sorted(everywhere - set(common))
    own = sorted(s for s, sites in by_site.items() if s not in everywhere and any(sites.values()))
    number = {s: i + 1 for i, s in enumerate(common + own)}
    sites: dict[str, list[str]] = defaultdict(list)
    for selector, where in by_site.items():
        if selector in number:
            for site, hidden in where.items():
                sites[site].append(str(number[selector] if hidden else -number[selector]))
    for site in quiet:
        sites[site].append("!")
    table = "\n".join(f"{site}\t{','.join(sorted(sites[site], key=lambda n: (n == '!', n)))}" for site in sorted(sites))
    groups = [",\n".join(css[i:i + SELECTORS_PER_RULE]) for i in range(0, len(css), SELECTORS_PER_RULE)]
    style = "".join(f"{g}{{display:none!important}}\n" for g in groups)
    text = HIDE_TEMPLATE.read_text("utf-8")
    for name, value in (("SITES", f"\n{table}\n"), ("COMMON", "\n".join(common)), ("OWN", "\n".join(own))):
        text = text.replace(f'"{{{name}}}"', json.dumps(value), 1)
    counts = {"boxes everywhere": len(css) + len(common), "boxes on single sites": len(own), "sites": len(sites)}
    return style, text, sorted({f"*://*.{s}/*" for s in quiet} | pages), counts


def page_matches(pattern: str) -> list[str]:
    """`||www.google.*/search?` as the browser names pages; empty for this PC's own."""
    found = re.match(r"^\|\|([a-z0-9.-]+?)(\.\*)?([/?].*|\.)$", pattern)
    if not found:
        return []
    host, open_end, path = found.groups()
    if path == ".":  # `||music.amazon.$…`: any country
        open_end, path = ".*", "/"
    names = [f"{host}.{end}" for end in COUNTRIES.get(host.rsplit(".", 1)[-1], [])] if open_end else [host]
    return [f"*://*.{n}{path.replace('?', '*').rstrip('*')}*" for n in names if clean_host(n)]


# --- Writing -----------------------------------------------------------------------------------

def render(rules: list[dict]) -> bytes:
    lines = ",\n".join(json.dumps(r, sort_keys=True, separators=(",", ":")) for r in rules)
    data = f"[\n{lines}\n]\n".encode("ascii")
    if len(data) > MAX_BYTES:
        raise SystemExit(f"rules.json would be {len(data)} bytes, over {MAX_BYTES}")
    return data


def manifest_with(manifest: dict, quiet: list[str]) -> bytes:
    """`manifest` with the pages its style (everywhere) and its script (by site) leave alone."""
    alone = sorted({f"*://*.{h}/*" for h in NEVER_BLOCK} | {f"*://{h}/*" for h in THIS_PC})
    style, script = manifest["content_scripts"]
    style["exclude_matches"] = sorted({*alone, *quiet})
    script["exclude_matches"] = alone
    return (json.dumps(manifest, indent=2) + "\n").encode("ascii")


def main(argv: list[str] | None = None) -> int:
    args = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    args.add_argument("--from", dest="lists", nargs="*", default=[], type=Path, help="list files on this PC")
    args.add_argument("--out", type=Path, default=OUT)
    opts = args.parse_args(argv)
    texts = [OWN_LIST.read_text("utf-8"), OWN_RULES.read_text("utf-8")]
    texts += sorted(p.read_text("utf-8", errors="replace") for p in opts.lists)
    rules, blocked = blocking(texts, rust_list(SHIELD_RS.read_text("utf-8"), "TRACKING_PARAMS"))
    style, script, quiet, hidden = hiding(texts)
    windows = popups(texts)
    manifest = json.loads((OUT / "manifest.json").read_text("ascii"))
    opts.out.mkdir(parents=True, exist_ok=True)
    (opts.out / "rules.json").write_bytes(render(rules))
    (opts.out / "hide.css").write_bytes(style.encode("utf-8"))
    (opts.out / "hide.js").write_bytes(script.encode("ascii"))
    (opts.out / "popups.txt").write_bytes(("\n".join(windows) + "\n").encode("ascii"))
    (opts.out / "manifest.json").write_bytes(manifest_with(manifest, quiet))
    print(f"{len(texts)} lists; never loads: {blocked}; hidden: {hidden}; windows of {len(windows):,} sites")
    return 0


if __name__ == "__main__":
    sys.exit(main())
