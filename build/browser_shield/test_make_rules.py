"""rules.json: big lists made into few whole-site rules, never blocking video, sign-in or pages."""

from __future__ import annotations

import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import make_rules as mr  # noqa: E402

SHIELD_RS = mr.SHIELD_RS.read_text("utf-8")
OWN = mr.OWN_LIST.read_text("utf-8")
SHIPPED = json.loads(mr.OUT.read_text("ascii"))

HOSTS_FILE = """# a hosts file
127.0.0.1 localhost
::1 localhost
0.0.0.0 ads.example-ads.com  # inline note
127.0.0.1 tracker.example.net
0.0.0.0 accounts.google.com
0.0.0.0 m.youtube.com
"""
ADBLOCK = """[Adblock Plus 2.0]
! Title: test
||adserver.example.org^
||pixel.example.io^
||youtube.com^
||gstatic.com^
||google.com^
||hcaptcha.com^
||imasdk.googleapis.com^
||bundled.example.com^$third-party
||path.example.com/ads/
news.example.com##.banner
plainword.example
@@||cdn.fixed.example^$script
||fixed.example^
||doubleclick.net^
@@||pagead2.doubleclick.net^$image
"""


def blocked_by(rules: list[dict]) -> set[str]:
    return {d for r in rules if r["action"]["type"] == "block" for d in r["condition"]["requestDomains"]}


def is_blocked(host: str, domains: set[str]) -> bool:
    return any(d in domains for d in mr.above(host))


def test_video_sign_in_and_bot_checks_are_never_blocked() -> None:
    for rules in (SHIPPED, mr.build([OWN, HOSTS_FILE, ADBLOCK], SHIELD_RS)[0]):
        domains = blocked_by(rules)
        for host in ("www.youtube.com", "youtube.com", "rr1---sn-x.googlevideo.com", "i.ytimg.com", "youtu.be",
                     "accounts.google.com", "www.gstatic.com", "gstatic.com", "hcaptcha.com", "js.hcaptcha.com",
                     "google.com", "www.google.com", "connect.facebook.net", "imasdk.googleapis.com"):
            assert not is_blocked(host, domains), host
        allow = [r for r in rules if r["action"]["type"] == "allow"]
        assert sorted(allow[0]["condition"]["requestDomains"]) == sorted(mr.rust_list(SHIELD_RS, "NEVER_BLOCK"))


def test_every_host_of_our_own_list_is_still_blocked() -> None:
    own = mr.hosts_in(OWN)
    assert len(own) > 90
    domains = blocked_by(SHIPPED)
    for host in own:
        assert is_blocked(host, domains), host


def test_a_page_address_itself_is_never_blocked() -> None:
    for rule in SHIPPED:
        if rule["action"]["type"] == "block":
            assert rule["condition"]["excludedResourceTypes"] == ["main_frame"]
            assert "resourceTypes" not in rule["condition"]
            assert set(rule["condition"]) == {"requestDomains", "excludedResourceTypes"}


def test_ids_and_priorities_stay_in_their_ranges() -> None:
    ids = [r["id"] for r in SHIPPED]
    assert len(ids) == len(set(ids))
    for rule in SHIPPED:
        kind = rule["action"]["type"]
        if kind == "allow":
            assert 1 <= rule["id"] <= 999 and rule["priority"] == 2
        elif kind == "block":
            assert 1000 <= rule["id"] <= 4999 and rule["priority"] == 1
            assert len(rule["condition"]["requestDomains"]) <= mr.DOMAINS_PER_RULE
        else:
            assert rule["id"] >= 5000 and kind in ("redirect", "modifyHeaders")
    assert sum(r["action"]["type"] == "block" for r in SHIPPED) < 50, "few rules, many sites each"


def test_tracking_keys_are_cut_and_every_request_says_do_not_sell() -> None:
    clean = next(r for r in SHIPPED if r["action"]["type"] == "redirect")
    keys = clean["action"]["redirect"]["transform"]["queryTransform"]["removeParams"]
    assert set(mr.rust_list(SHIELD_RS, "TRACKING_PARAMS")) <= set(keys)
    assert {"utm_source", "utm_medium", "utm_campaign", "utm_term", "utm_content", "utm_id"} <= set(keys)
    assert clean["condition"]["resourceTypes"] == ["main_frame"], "a page's own calls stay as they are"
    gpc = next(r for r in SHIPPED if r["action"]["type"] == "modifyHeaders")
    assert gpc["action"]["requestHeaders"] == [{"header": "Sec-GPC", "operation": "set", "value": "1"}]
    assert set(gpc["condition"]["resourceTypes"]) == set(mr.ALL_TYPES)


def test_the_file_stays_under_3_mb() -> None:
    assert mr.OUT.stat().st_size < 3 * 1024 * 1024


def test_only_whole_site_rules_are_taken() -> None:
    assert mr.hosts_in(HOSTS_FILE) == {"ads.example-ads.com", "tracker.example.net", "accounts.google.com", "m.youtube.com"}
    found = mr.hosts_in(ADBLOCK)
    assert {"adserver.example.org", "pixel.example.io", "fixed.example", "doubleclick.net"} <= found
    for host in ("bundled.example.com", "path.example.com", "news.example.com", "plainword.example", "example.com"):
        assert host not in found, host
    assert mr.hosts_in("www.shop.example\n# note\nbad host\n") == {"www.shop.example"}, "www. is not widened"


def test_what_a_list_lets_through_stays_open_unless_our_list_blocks_it() -> None:
    domains = blocked_by(mr.build([OWN, ADBLOCK], SHIELD_RS)[0])
    assert not is_blocked("cdn.fixed.example", domains)
    assert not is_blocked("fixed.example", domains), "blocking it would block the fixed host under it"
    assert is_blocked("pagead2.doubleclick.net", domains), "doubleclick.net is on our own list"


def test_covered_hosts_are_left_out_and_output_is_sorted() -> None:
    rules, sites = mr.build(["a.example\nx.a.example\nb.example\n", "y.b.example\n"], SHIELD_RS)
    block = [r for r in rules if r["action"]["type"] == "block"]
    assert sites == 2 and block[0]["condition"]["requestDomains"] == ["a.example", "b.example"]


def test_same_input_gives_the_same_bytes(tmp_path: Path) -> None:
    lists = [tmp_path / "hosts.txt", tmp_path / "easy.txt"]
    lists[0].write_text(HOSTS_FILE, encoding="utf-8")
    lists[1].write_text(ADBLOCK, encoding="utf-8")
    one, two = tmp_path / "one.json", tmp_path / "two.json"
    assert mr.main(["--from", *map(str, lists), "--out", str(one)]) == 0
    assert mr.main(["--from", *map(str, reversed(lists)), "--out", str(two)]) == 0
    assert one.read_bytes() == two.read_bytes()
    shuffled = "\n".join(reversed(OWN.splitlines()))
    assert mr.render(mr.build([OWN], SHIELD_RS)[0]) == mr.render(mr.build([shuffled], SHIELD_RS)[0])
