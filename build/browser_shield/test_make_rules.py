"""The Browser's blocker as built: ads and trackers stopped, pages, video and sign-in never.

`decide` stands in for how the browser reads the rules, so a test says what loads, not how the
file looks. `test_in_a_real_browser` runs the hiding part in Edge where Playwright is installed.
"""

from __future__ import annotations

import json
import re
import sys
from collections import defaultdict
from pathlib import Path
from urllib.parse import urlsplit

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import make_rules as mr  # noqa: E402

PARAMS = mr.rust_list(mr.SHIELD_RS.read_text("utf-8"), "TRACKING_PARAMS")
OWN = mr.OWN_LIST.read_text("utf-8")
RULES = mr.OWN_RULES.read_text("utf-8")
SHIPPED = json.loads((mr.OUT / "rules.json").read_text("ascii"))
STYLE = (mr.OUT / "hide.css").read_text("utf-8")
SCRIPT = (mr.OUT / "hide.js").read_text("ascii")
MANIFEST = json.loads((mr.OUT / "manifest.json").read_text("ascii"))

HOSTS_FILE = """# a hosts file
127.0.0.1 localhost
::1 localhost
0.0.0.0 ads.example-ads.com  # inline note
127.0.0.1 tracker.example.net
0.0.0.0 heatmaps.example
0.0.0.0 api.heatmaps.example
0.0.0.0 heatmaps.co.uk
0.0.0.0 accounts.google.com
0.0.0.0 m.youtube.com
"""
ADBLOCK = """[Adblock Plus 2.0]
! Title: test
||adserver.example.org^
||youtube.com^
||google.com^
||hcaptcha.com^
||imasdk.googleapis.com^
||connect.facebook.net^
||connect.facebook.net/signals/
||bundled.example^$third-party
||pictures.example^$image
||path.example/ads/
||only-here.example^$script,domain=shop.example|~safe.shop.example
-ad-sidebar.$image
/banner/*/ad_$~stylesheet
/^https?:\\/\\/[a-z]{10,}\\.click\\/x$/$script
/.{100,}ads/
||youtube.com/pagead/
@@||path.example/ads/fine.js$script
@@||adserver.example.org^$domain=works.example
||loud.example/track$important
@@||loud.example^
@@||social.example^$generichide
||pixel.social.example^
||cookies.example/x.js$redirect=noop.js,script
||dead.example/a.js$script
||dead.example/a.js$badfilter,script
||tricky.example^$domain=name.*
||pops.example^$popup
||lands.example^$document
||shows.example^$popup,script
||ok-window.example^$popup
@@||ok-window.example^$popup
||0.0.0.0^$third-party,domain=~127.0.0.1|~localhost|~[::1]|~edu
"""


def _pattern(text: str) -> re.Pattern[str]:
    """A `urlFilter` as the browser reads it: `||` a (sub)domain, `|` an end, `^` a separator."""
    start, text = (r"^[a-z][a-z0-9+.-]*://([^/?#]*\.)?", text[2:]) if text.startswith("||") else ("^", text[1:]) if text.startswith("|") else ("", text)
    end, text = ("$", text[:-1]) if text.endswith("|") else ("", text)
    parts = {"*": ".*", "^": r"([^\w.%-]|$)"}
    return re.compile(start + "".join(parts.get(c, re.escape(c)) for c in text) + end, re.I)


def _on(host: str, sites: list[str]) -> bool:
    return any(host == s or host.endswith("." + s) for s in sites)


def _site(host: str) -> str:
    return ".".join(host.split(".")[-2:])


def decide(rules: list[dict], url: str, by: str = "news.example", kind: str = "script") -> str:
    """`block` or `allow` for a request of a page on `by`: the highest priority wins, allowing first."""
    host = urlsplit(url).netloc.split("@")[-1].rsplit(":", 1)[0].lower() if "[" not in url else "[::1]"
    best = (0, 1, "allow")
    for r in rules:
        what, c = r["action"]["type"], r["condition"]
        if what not in ("block", "allow"):
            continue
        if "resourceTypes" in c and kind not in c["resourceTypes"]:
            continue
        if kind in c.get("excludedResourceTypes", [] if "resourceTypes" in c else ["main_frame"]):
            continue
        if "requestDomains" in c and not _on(host, c["requestDomains"]) or _on(host, c.get("excludedRequestDomains", [])):
            continue
        if "initiatorDomains" in c and not _on(by, c["initiatorDomains"]) or _on(by, c.get("excludedInitiatorDomains", [])):
            continue
        if "domainType" in c and (c["domainType"] == "thirdParty") == (_site(host) == _site(by)):
            continue
        if "urlFilter" in c and not _pattern(c["urlFilter"]).search(url) or "regexFilter" in c and not re.search(c["regexFilter"], url, re.I):
            continue
        best = max(best, (r["priority"], what == "allow", what))
    return best[2]


def built(*lists: str) -> list[dict]:
    return mr.blocking([OWN, *lists], PARAMS)[0]


BY_SITE: dict[str, list[dict]] = defaultdict(list)
BY_WORD: list[tuple[str, dict]] = []
ANY_ADDRESS = [r for r in SHIPPED if not {"requestDomains", "urlFilter"} & set(r["condition"])]
for _rule in SHIPPED:
    for _site_name in _rule["condition"].get("requestDomains", ()):
        BY_SITE[_site_name].append(_rule)
    if "urlFilter" in _rule["condition"]:
        BY_WORD.append((max(re.split(r"[*^|]", _rule["condition"]["urlFilter"].lower()), key=len), _rule))


def shipped_for(url: str) -> list[dict]:
    """The shipped rules that can matter for `url`: asking all 13,000 each time is slow."""
    host, low = urlsplit(url).netloc.rsplit(":", 1)[0], url.lower()
    labels = host.split(".")
    named = [r for i in range(len(labels)) for r in BY_SITE.get(".".join(labels[i:]), ())]
    return named + [r for word, r in BY_WORD if word in low] + ANY_ADDRESS


# --- What never loads --------------------------------------------------------------------------

def test_each_kind_of_rule_means_what_the_lists_mean() -> None:
    rules = built(HOSTS_FILE, ADBLOCK)
    for url, by, kind, want in (
        ("https://x.adserver.example.org/a", "news.example", "image", "block"),
        ("https://adserver.example.org/a", "works.example", "image", "allow"),  # an exception for one site
        ("https://tracker.example.net/t", "news.example", "ping", "block"),
        ("https://tracker.example.net/t", "www.example.net", "ping", "block"),  # a site's own tracker too
        ("https://api.heatmaps.example/t", "news.example", "ping", "block"),
        ("https://api.heatmaps.example/t", "app.heatmaps.example", "ping", "allow"),  # its customers sign in there
        ("https://heatmaps.co.uk/t", "news.example", "ping", "block"),
        ("https://bundled.example/a.js", "news.example", "script", "block"),
        ("https://cdn.bundled.example/a.js", "www.bundled.example", "script", "allow"),  # its own pages work
        ("https://pictures.example/a.png", "news.example", "image", "block"),
        ("https://pictures.example/a.js", "news.example", "script", "allow"),
        ("https://path.example/ads/a.js", "news.example", "script", "block"),
        ("https://path.example/ads/fine.js", "news.example", "script", "allow"),
        ("https://path.example/news/a.js", "news.example", "script", "allow"),
        ("https://only-here.example/a.js", "www.shop.example", "script", "block"),
        ("https://only-here.example/a.js", "safe.shop.example", "script", "allow"),
        ("https://only-here.example/a.js", "news.example", "script", "allow"),
        ("https://any.example/img/top-ad-sidebar.png", "news.example", "image", "block"),
        ("https://any.example/banner/7/ad_1", "news.example", "xmlhttprequest", "block"),
        ("https://any.example/banner/7/ad_1.css", "news.example", "stylesheet", "allow"),
        ("https://abcdefghijkl.click/x", "news.example", "script", "block"),
        ("https://loud.example/track?1", "news.example", "xmlhttprequest", "block"),  # above the exception
        ("https://loud.example/other", "news.example", "xmlhttprequest", "allow"),
        ("https://shows.example/a.js", "news.example", "script", "block"),
        ("https://shows.example/a.png", "news.example", "image", "allow"),
        ("https://pops.example/a.js", "news.example", "script", "allow"),  # only its windows are ads
        ("http://0.0.0.0:8000/api", "news.example", "xmlhttprequest", "block"),
        ("http://0.0.0.0:8000/api", "localhost", "xmlhttprequest", "allow"),  # someone's own work
        ("http://0.0.0.0:8000/api", "www.school.edu", "xmlhttprequest", "allow"),
        # What the browser's rules can't do is left out, never made wider.
        ("https://cookies.example/x.js", "news.example", "script", "allow"),
        ("https://dead.example/a.js", "news.example", "script", "allow"),
        ("https://tricky.example/a.js", "news.example", "script", "allow"),
    ):
        assert decide(rules, url, by, kind) == want, (url, by, kind)
    assert not any(".{100" in r["condition"].get("regexFilter", "") for r in rules)


def test_a_note_about_boxes_is_no_exception() -> None:
    """Until Dec 2026 `@@||reddit.com^$generichide` let every tracker under reddit.com load."""
    assert decide(built(ADBLOCK), "https://pixel.social.example/p") == "block"
    for host in ("events.reddit.com", "log.pinterest.com", "metrics.icloud.com", "iadsdk.apple.com"):
        assert decide(shipped_for(f"https://{host}/"), f"https://{host}/", kind="xmlhttprequest") == "block", host


# What adblock.turtlecute.org asks for and the Browser let through until Dec 2026.
MISSED = """adtech.yahooinc.com an.facebook.com analytics-sg.tiktok.com analytics.google.com analytics.s3.amazonaws.com
analyticsengine.s3.amazonaws.com api-adservices.apple.com api.bugsnag.com app.bugsnag.com app.getsentry.com
adfstat.yandex.ru ads-api.tiktok.com ads-api.twitter.com ads-sg.tiktok.com ads.pinterest.com ads.tiktok.com ads.youtube.com
appmetrica.yandex.ru bdapi-ads.realmemobile.com bdapi-in-ads.realmemobile.com books-analytics-events.apple.com
browser.sentry-cdn.com business-api.tiktok.com ck.ads.oppomobile.com claritybt.freshmarketer.com click.googleanalytics.com
cs.luckyorange.net data.mistat.india.xiaomi.com data.mistat.rus.xiaomi.com data.mistat.xiaomi.com events.reddit.com
freshmarketer.com fwtracks.freshmarketer.com grs.hicloud.com iadsdk.apple.com iot-eu-logser.realme.com log.byteoversea.com
log.pinterest.com metrics.data.hicloud.com metrics.icloud.com metrics2.data.hicloud.com metrika.yandex.ru
notes-analytics-events.apple.com notify.bugsnag.com pixel.facebook.com samsung-com.112.2o7.net sessions.bugsnag.com
settings.luckyorange.net trk.pinterest.com udcm.yahoo.com upload.luckyorange.net weather-analytics-events.apple.com""".split()


def test_what_a_blocker_test_page_found_open_is_blocked() -> None:
    assert len(MISSED) == 52
    for host in MISSED:
        url = f"https://{host}/"
        assert decide(shipped_for(url), url, "adblock.turtlecute.org", "xmlhttprequest") == "block", host
    for url in ("https://adblock.turtlecute.org/js/pagead.js", "https://adblock.turtlecute.org/js/widget/ads.js"):
        assert decide(shipped_for(url), url, "adblock.turtlecute.org") == "block", url


# Pages of ad and analytics services where their customers sign in. The lists name most of them.
DASHBOARDS = """ads.google.com ads.pinterest.com ads.reddit.com ads.snapchat.com ads.tiktok.com ads.x.com ads.yahoo.com ads.youtube.com
analytics.google.com analytics.twitter.com app.adjust.com app.amplitude.com app.bugsnag.com app.mixpanel.com app.optimizely.com app.segment.com
business.facebook.com chartboost.com dash.applovin.com dashboard.branch.io dashboard.mgid.com go.gameanalytics.com hq1.appsflyer.com
insights.hotjar.com login.flurry.com my.outbrain.com publisher.vungle.com publishers.monetag.com ssp.propellerads.com ui.ads.microsoft.com""".split()


def test_services_work_on_their_own_pages() -> None:
    for host in DASHBOARDS:
        for kind, path in (("script", "/static/app.js"), ("stylesheet", "/main.css"), ("xmlhttprequest", "/api/v1/me"), ("image", "/logo.png")):
            url = f"https://{host}{path}"
            assert decide(shipped_for(url), url, host, kind) == "allow", url
    for host, page in (("business-api.tiktok.com", "ads.tiktok.com"), ("ads-api.twitter.com", "ads.twitter.com"), ("trk.pinterest.com", "ads.pinterest.com")):
        assert decide(shipped_for(f"https://{host}/a"), f"https://{host}/a", page, "xmlhttprequest") == "allow", host
    assert decide(shipped_for("https://trk.pinterest.com/a"), "https://trk.pinterest.com/a", "www.pinterest.com") == "block"
    text = RULES
    loads, hides = (re.search(rf"^@@\${option},domain=(.+)$", text, re.M).group(1) for option in ("~third-party", "generichide"))
    assert loads == hides


def test_video_sign_in_bot_checks_and_this_pc_are_never_blocked() -> None:
    nothing = ("www.youtube.com", "youtube.com", "rr1---sn-x.googlevideo.com", "i.ytimg.com", "youtu.be", "accounts.google.com",
               "www.gstatic.com", "hcaptcha.com", "js.hcaptcha.com", "imasdk.googleapis.com", "login.live.com", "localhost", "127.0.0.1:5173")
    rules = built(HOSTS_FILE, ADBLOCK)
    for host in nothing:
        for path in ("/", "/pagead/x", "/js/widget/ads.js", "/pagead.js"):
            assert decide(rules, f"http://{host}{path}") == "allow", host + path
            assert decide(shipped_for(f"http://{host}{path}"), f"http://{host}{path}") == "allow", host + path
    for host in ("google.com", "www.google.com", "connect.facebook.net"):
        assert decide(rules, f"https://{host}/en_US/sdk.js") == "allow", host
        assert decide(shipped_for(f"https://{host}/en_US/sdk.js"), f"https://{host}/en_US/sdk.js") == "allow", host
    assert decide(rules, "https://connect.facebook.net/signals/config/1") == "block", "its tracking files are"
    for page in ("localhost", "127.0.0.1"):
        assert decide(shipped_for("http://0.0.0.0:8000/api"), "http://0.0.0.0:8000/api", page, "xmlhttprequest") == "allow"
    assert sorted(SHIPPED[0]["condition"]["requestDomains"])[:3] == ["127.0.0.1", "[::1]", "accounts.google.com"]


def test_every_host_of_our_own_list_is_still_blocked() -> None:
    own = mr.hosts_in(OWN)
    assert len(own) > 90
    for host in own:
        assert decide(shipped_for(f"https://{host}/x"), f"https://{host}/x", kind="xmlhttprequest") == "block", host


def test_a_page_address_itself_is_never_blocked() -> None:
    for rule in SHIPPED:
        if rule["action"]["type"] == "block":
            when = rule["condition"]
            assert "main_frame" not in when.get("resourceTypes", []), rule
            assert "main_frame" in when.get("excludedResourceTypes", ["main_frame"]), rule


def test_the_browser_takes_the_file() -> None:
    assert [r["id"] for r in SHIPPED] == list(range(1, len(SHIPPED) + 1)) and len(SHIPPED) <= mr.MAX_RULES
    assert len(BY_SITE) > 90_000
    assert sum("regexFilter" in r["condition"] for r in SHIPPED) <= mr.MAX_REGEX
    known = {"requestDomains", "excludedRequestDomains", "initiatorDomains", "excludedInitiatorDomains", "domainType",
             "resourceTypes", "excludedResourceTypes", "urlFilter", "regexFilter"}
    for r in SHIPPED:
        when = r["condition"]
        assert set(when) <= known and all(when.values()), r
        assert not ("resourceTypes" in when and "excludedResourceTypes" in when), r
        assert not when.get("urlFilter", "").startswith(("||*", "*")), r
        assert mr.BLOCK <= r["priority"] <= mr.CLEAN, r
    assert (mr.OUT / "rules.json").stat().st_size < mr.MAX_BYTES


def test_tracking_keys_are_cut_and_every_request_says_do_not_sell() -> None:
    clean = next(r for r in SHIPPED if r["action"]["type"] == "redirect")
    keys = clean["action"]["redirect"]["transform"]["queryTransform"]["removeParams"]
    assert set(PARAMS) <= set(keys)
    assert {"utm_source", "utm_medium", "utm_campaign", "utm_term", "utm_content", "utm_id"} <= set(keys)
    assert clean["condition"]["resourceTypes"] == ["main_frame"], "a page's own calls stay as they are"
    gpc = next(r for r in SHIPPED if r["action"]["type"] == "modifyHeaders")
    assert gpc["action"]["requestHeaders"] == [{"header": "Sec-GPC", "operation": "set", "value": "1"}]
    assert set(gpc["condition"]["resourceTypes"]) == set(mr.ALL_TYPES)
    assert clean["priority"] == gpc["priority"] > max(r["priority"] for r in SHIPPED if r["action"]["type"] in ("allow", "block"))


def test_only_hosts_are_read_from_a_hosts_file() -> None:
    found = mr.hosts_in("127.0.0.1 localhost\n::1 localhost\n0.0.0.0 ads.shop.example # note\n127.0.0.1 m.youtube.com\n")
    assert found == {"ads.shop.example", "m.youtube.com"}
    assert mr.hosts_in("www.shop.example\n# note\nbad host\n") == {"www.shop.example"}, "www. is not widened"


def test_windows_that_are_ads() -> None:
    assert mr.popups([OWN, ADBLOCK]) == ["lands.example", "ok-window.example", "pops.example", "shows.example", "-ok-window.example"]
    shipped = (mr.OUT / "popups.txt").read_text("ascii").splitlines()
    assert len(shipped) > 2000 and not {"youtube.com", "google.com", "accounts.google.com"} & set(shipped)


# --- The boxes ads leave -----------------------------------------------------------------------

BOXES = """[Adblock Plus 2.0]
##.top-ad
###side_ad
##.shy-ad
shop.example##.promo
shop.example,news.*##.wide
shop.example,~quiet.shop.example##.loud
blog.example#@#.shy-ad
news.example#?#.post:has-text(Sponsored)
news.example#?#li:has(> .tag:has-text(/^(Ad|Anzeige)$/i))
news.example#?#.x:has-text(a) + ul
news.example##.gone {remove: true;}
@@||calm.example^$generichide
@@||www.google.*/search?$generichide
@@$generichide,domain=soft.example|mild.example
"""


def test_boxes_are_sorted_into_everywhere_and_by_site() -> None:
    style, script, quiet, counts = mr.hiding([RULES, BOXES])
    assert style == "###side_ad,\n.top-ad{display:none!important}\n".replace("###", "#")
    own = len(re.search(r"^@@\$generichide,domain=(.+)$", RULES, re.M).group(1).split("|"))
    assert counts == {"boxes everywhere": 3, "boxes on single sites": 5, "sites": 8 + own}
    assert "*://*.calm.example/*" in quiet and "*://*.mild.example/*" in quiet
    assert "*://*.www.google.com/search*" in quiet and "*://*.www.google.co.uk/search*" in quiet
    for text in ("remove", " + ul", ':has-text'):
        assert text not in script.split("let host", 1)[0], text


def test_no_shipped_style_can_break_out_of_its_rule() -> None:
    assert STYLE.count("{") == STYLE.count("}") == STYLE.count("{display:none!important}") > 100
    assert "/*" not in STYLE and "+js(" not in STYLE + SCRIPT


def test_nothing_is_hidden_on_video_sign_in_and_this_pcs_pages() -> None:
    for part in MANIFEST["content_scripts"]:
        for page in ("*://*.youtube.com/*", "*://*.accounts.google.com/*", "*://localhost/*", "*://127.0.0.1/*"):
            assert page in part["exclude_matches"]
    style, script = MANIFEST["content_scripts"]
    assert "*://*.reddit.com/*" in style["exclude_matches"] and "*://*.reddit.com/*" not in script["exclude_matches"]


PAGE = """<!doctype html><body><div id="side_ad">x</div><div class="top-ad">x</div><div class="shy-ad">x</div>
<div class="promo">x</div><div class="wide">x</div><div class="loud">x</div><p class="post">Sponsored by A</p>
<p class="post">News</p><ul><li><b class="tag">Anzeige</b></li><li><b class="tag">Ade</b></li></ul></body>"""


@pytest.fixture(scope="module")
def edge():
    sync_api = pytest.importorskip("playwright.sync_api")
    with sync_api.sync_playwright() as pw:
        try:
            browser = pw.chromium.launch(channel="msedge")
        except Exception as exc:  # no Edge on this machine
            pytest.skip(f"no browser: {exc}")
        yield browser
        browser.close()


@pytest.mark.parametrize("url, hidden", [
    ("https://shop.example/", ["side_ad", "top-ad", "shy-ad", "promo", "wide", "loud"]),
    ("https://quiet.shop.example/", ["side_ad", "top-ad", "shy-ad", "promo", "wide"]),
    ("https://blog.example/", ["side_ad", "top-ad"]),
    ("https://calm.example/", []),
    ("https://news.example/", ["side_ad", "top-ad", "shy-ad", "wide", "post", "li"]),
    ("https://news.co.uk/", ["side_ad", "top-ad", "shy-ad", "wide"]),
    ("https://other.example/", ["side_ad", "top-ad", "shy-ad"]),
])
def test_in_a_real_browser(edge, url: str, hidden: list[str]) -> None:
    style, script, quiet, _ = mr.hiding([BOXES])
    page = edge.new_page()
    try:
        page.route("**/*", lambda route: route.fulfill(content_type="text/html", body=PAGE))
        page.goto(url)
        if not any(urlsplit(url).netloc.endswith(q.split("*.")[1].split("/")[0]) for q in quiet if q.endswith("/*")):
            page.add_style_tag(content=style)
        page.evaluate(f"() => {{ {script} }}")
        page.evaluate("document.dispatchEvent(new Event('DOMContentLoaded'))")
        gone = page.eval_on_selector_all("body *", "els => els.filter(e => getComputedStyle(e).display === 'none').map(e => e.id || e.className || e.localName)")
        assert gone == hidden
    finally:
        page.close()


def test_every_shipped_selector_is_one_the_browser_knows(edge) -> None:
    page = edge.new_page()
    try:
        rules = page.evaluate("css => { const s = new CSSStyleSheet(); s.replaceSync(css); return s.cssRules.length; }", STYLE)
        assert rules == STYLE.count("{display:none!important}"), "one unknown selector drops its whole group"
        data = {name: json.loads(re.search(rf'const {name} = (".*");', SCRIPT).group(1)) for name in ("COMMON", "OWN")}
        boxes = [b for text in data.values() for b in text.split("\n") if b]
        bad = page.evaluate("""boxes => boxes.filter((b) => {
          const [box, words, inner] = b.split("\\x01");
          try {
            document.querySelector(box);
            if (inner) document.querySelector(":scope " + inner);
            const re = words && words.match(/^\\/(.+)\\/([imsu]*)$/);
            if (re) new RegExp(re[1], re[2]);
            return false;
          } catch { return true; }
        })""", boxes)
        assert len(boxes) > 10_000
        assert not bad, "\n".join(bad)
    finally:
        page.close()


# --- The files ---------------------------------------------------------------------------------

def test_same_input_gives_the_same_bytes(tmp_path: Path) -> None:
    lists = [tmp_path / "hosts.txt", tmp_path / "easy.txt", tmp_path / "boxes.txt"]
    for path, text in zip(lists, (HOSTS_FILE, ADBLOCK, BOXES), strict=True):
        path.write_text(text, encoding="utf-8")
    one, two = tmp_path / "one", tmp_path / "two"
    assert mr.main(["--from", *map(str, lists), "--out", str(one)]) == 0
    assert mr.main(["--from", *map(str, reversed(lists)), "--out", str(two)]) == 0
    names = sorted(p.name for p in one.iterdir())
    assert names == ["hide.css", "hide.js", "manifest.json", "popups.txt", "rules.json"]
    for name in names:
        assert (one / name).read_bytes() == (two / name).read_bytes(), name


def test_covered_hosts_are_left_out_and_output_is_sorted() -> None:
    rules = mr.blocking(["a.shop.example\nx.a.shop.example\nb.shop.example\n", "y.b.shop.example\nc.example\nz.c.example\n"], PARAMS)[0]
    named = [r["condition"] for r in rules if r["action"]["type"] == "block"]
    assert named == [{"domainType": "thirdParty", "requestDomains": ["c.example"]}, {"requestDomains": ["a.shop.example", "b.shop.example"]}]
