"""A page as ``web_fetch`` hands it on: the readable part of an HTML page as lines (headings,
lists and table rows kept), a PDF's text page by page, a part of it, and the places where
some words stand. The Rust backend does the same in ``tools_web/reader.rs``.
"""

from __future__ import annotations

import io
import re
import unicodedata
from dataclasses import dataclass, field
from html.parser import HTMLParser
from typing import Any
from urllib.parse import urljoin, urlsplit, urlunsplit

from backend.tools.core.web_question import carrying, joined, tokens, word_in

PART = 20_000
MAX_PDF_PAGES = 300
_MAX_PDF_BYTES = 10_000_000
TOO_MUCH = "This PDF is too big or too deep to read safely."
_MAX_PLACES = 12
_MAX_PLACE = 600
_MAX_LINKS = 400
_NOISE = frozenset(
    ("script", "style", "noscript", "template", "svg", "nav", "footer", "aside", "iframe",
     "button", "select", "textarea", "dialog", "object")
)
_NOISE_ROLES = frozenset(("navigation", "banner", "contentinfo", "dialog", "alertdialog", "search"))
_BLOCKS = frozenset(
    ("p", "div", "br", "section", "ul", "ol", "dl", "dt", "dd", "table", "tbody", "thead",
     "blockquote", "pre", "figure", "figcaption", "caption", "hr", "main", "article", "header", "details")
)
_HEADINGS = frozenset(("h1", "h2", "h3", "h4", "h5", "h6"))
_DATE_NAMES = frozenset(
    ("article:published_time", "article:modified_time", "og:updated_time", "date", "datepublished",
     "dc.date", "citation_publication_date", "last-modified")
)
_CONSENT = re.compile(
    r"cookie[-_]?(?:banner|consent|notice|bar|popup|modal|law)|onetrust|gdpr|didomi|usercentrics"
    r"|consent[-_]?(?:banner|manager|modal|popup)",
    re.I,
)
_DAY = re.compile(r"\d{4}-\d{2}-\d{2}")


def clean_web_text(text: str) -> str:
    """NFC, then drop controls and format characters. Keep newline and tab."""
    if not text:
        return ""
    text = unicodedata.normalize("NFC", text.replace("\r\n", "\n").replace("\r", "\n"))
    out: list[str] = []
    for ch in text:
        if ch in "\n\t":
            out.append(ch)
            continue
        if unicodedata.category(ch) in ("Cc", "Cf"):
            continue
        o = ord(ch)
        if 0x202A <= o <= 0x202E or 0x2066 <= o <= 0x2069:
            continue
        out.append(ch)
    return re.sub(r"\n{3,}", "\n\n", "".join(out)).strip()


@dataclass
class Line:
    text: str
    heading: bool = False
    main: bool = False
    page: int = 0  # a PDF's page number; 0 for a web page


@dataclass
class Link:
    text: str
    url: str
    main: bool = False


@dataclass
class Read:
    title: str = ""
    date: str = ""
    lines: list[Line] = field(default_factory=list)
    links: list[Link] = field(default_factory=list)


class _Open:
    """The element being passed over, or the page's main part: its tag and how often it is open."""

    def __init__(self) -> None:
        self.tag = ""
        self.depth = 0

    def set(self, tag: str) -> None:
        self.tag, self.depth = tag, 1

    def start(self, tag: str) -> None:
        if self.tag == tag:
            self.depth += 1

    def end(self, tag: str) -> None:
        if self.tag == tag:
            self.depth -= 1
            if self.depth == 0:
                self.tag = ""


class _Reader(HTMLParser):
    def __init__(self, base: str) -> None:
        super().__init__(convert_charrefs=True)
        self.base = base
        self.out = Read()
        self.skip, self.region = _Open(), _Open()
        self.line = ""
        self.heading = 0
        self.main = False
        self.in_title = False
        self.cells = 0
        self.in_cell = False
        self.pre = 0
        self.link: list[str] | None = None

    def write(self, data: str) -> None:
        for i, piece in enumerate(re.split(r"\s", data)):
            if i and self.line and not self.line.endswith(" "):
                self.line += " "
            self.line += piece

    def end_line(self) -> None:
        text, self.line = clean_web_text(self.line), ""
        if not re.sub(r"[-|\s]", "", text):
            return
        if self.heading:
            text = f"{'#' * self.heading} {text}"
        self.out.lines.append(Line(text, self.heading > 0, self.main))

    def _block(self) -> None:
        if self.in_cell:
            self.write(" ")
        else:
            self.end_line()

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if self.skip.tag:
            self.skip.start(tag)
            return
        self.region.start(tag)
        got: dict[str, str] = {}
        for k, v in attrs:
            got.setdefault(k, v or "")
        role = got.get("role", "").lower()
        if tag == "meta":
            name = (got.get("property", "") + got.get("name", "") + got.get("itemprop", "")).lower()
            day = _DAY.match(got.get("content", ""))
            if not self.out.date and name in _DATE_NAMES and day:
                self.out.date = day[0]
        named = f"{got.get('id', '')} {got.get('class', '')}"
        if (
            tag in _NOISE
            or (tag == "header" and not self.region.tag)
            or (tag in ("div", "section", "form", "ul") and (role in _NOISE_ROLES or _CONSENT.search(named)))
        ):
            self.skip.set(tag)
            return
        if not self.region.tag and (tag in ("main", "article") or role == "main"):
            self.end_line()
            self.region.set(tag)
            self.main = True
        if tag == "title":
            self.in_title = not self.out.title
        elif tag == "time" and not self.out.date and _DAY.match(got.get("datetime", "")):
            self.out.date = got["datetime"][:10]
        elif tag == "a":
            self.link = [got.get("href", ""), ""]
        elif tag in _HEADINGS:
            if not self.in_cell:
                self.end_line()
                self.heading = int(tag[1])
        elif tag == "li":
            if not self.in_cell:
                self.end_line()
                self.line += "- "
        elif tag == "tr":
            self.end_line()
            self.cells = 0
        elif tag in ("td", "th"):
            if self.cells:
                self.line = self.line.rstrip() + " | "
            self.cells += 1
            self.in_cell = True
        elif tag in _BLOCKS:
            self.pre += tag == "pre"
            if tag == "table":
                self.in_cell = False  # a table inside a cell has lines of its own
            self._block()

    def handle_endtag(self, tag: str) -> None:
        if self.skip.tag:
            self.skip.end(tag)
            return
        if tag == "title":
            self.in_title = False
        elif tag == "a":
            if self.link is not None:
                self._keep_link(*self.link)
                self.link = None
        elif tag in _HEADINGS:
            if self.heading:
                self.end_line()
                self.heading = 0
        elif tag in ("td", "th"):
            self.in_cell = False
        elif tag in ("tr", "li"):
            if not self.in_cell:
                self.end_line()
        elif tag in _BLOCKS:
            self.pre = max(0, self.pre - (tag == "pre"))
            if tag == "table":
                self.in_cell = False
            self._block()
        if self.region.tag:
            self.region.end(tag)
            if not self.region.tag:
                self.end_line()
                self.main = False

    def _keep_link(self, href: str, text: str) -> None:
        href = href.strip()
        if not href or href.startswith("#") or len(self.out.links) >= _MAX_LINKS:
            return
        try:
            parts = urlsplit(urljoin(self.base, href))
        except ValueError:
            return
        if parts.scheme not in ("http", "https") or parts.username or parts.password:
            return
        url = urlunsplit((parts.scheme, parts.netloc.lower(), parts.path or "/", parts.query, ""))
        if all(link.url != url for link in self.out.links):
            self.out.links.append(Link(" ".join(clean_web_text(text).split())[:120], url, bool(self.region.tag)))

    def handle_data(self, data: str) -> None:
        if self.skip.tag:
            return
        if self.in_title:
            self.out.title += data
            return
        if self.link is not None:
            self.link[1] += data
        if self.pre and not self.in_cell:
            for i, row in enumerate(data.split("\n")):
                if i:
                    self.end_line()
                self.line += row
        else:
            self.write(data)


def _length(lines: list[Line]) -> int:
    return sum(len(line.text) for line in lines)


def plain_lines(text: str) -> list[Line]:
    return [Line(row.rstrip()) for row in clean_web_text(text).split("\n") if row.strip()]


def readable(html: str, base: str) -> Read:
    """A page's title, date, text lines and links, without menus, footers and cookie boxes."""
    reader = _Reader(base)
    reader.feed(html)
    reader.close()
    reader.end_line()
    out = reader.out
    out.title = clean_web_text(out.title)
    inside = [line for line in out.lines if line.main]
    if _length(inside) >= 500 or _length(inside) * 2 >= max(1, _length(out.lines)):
        out.lines = inside
    # A menu that never closes would swallow the page: then all of its text is better than none.
    if _length(out.lines) < 200:
        from backend.tools.core.web_lookup import extract_html_text

        body = (extract_html_text(html) or ("", ""))[1]
        if len(body) > 3 * max(100, _length(out.lines)):
            out.lines = plain_lines(body)
    return out


def pdf_lines(body: bytes) -> tuple[str, list[Line], int]:
    """A PDF's title, its text line by line with the page number, and how many pages it has.
    Raises ValueError with a text that is safe to show.

    The Rust backend reads it in a process of its own. Here pypdf holds each stream to 75 MB
    and Python its stack; a whole file has no limit in pypdf, so big ones are not taken."""
    from pypdf import PdfReader
    from pypdf.errors import LimitReachedError

    if len(body) > _MAX_PDF_BYTES:
        raise ValueError(TOO_MUCH)
    try:
        doc = PdfReader(io.BytesIO(body))
        if doc.is_encrypted and not doc.decrypt(""):
            raise ValueError("this PDF is password protected")
        lines: list[Line] = []
        for at, page in enumerate(doc.pages[:MAX_PDF_PAGES], 1):
            lines += [Line(line.text, page=at) for line in plain_lines(page.extract_text() or "")]
        title = clean_web_text(str((doc.metadata and doc.metadata.title) or ""))
        return title, lines, len(doc.pages)
    except (LimitReachedError, RecursionError, MemoryError) as exc:
        raise ValueError(TOO_MUCH) from exc
    except ValueError as exc:
        if "password" in str(exc):
            raise
        raise ValueError("this PDF could not be read") from exc
    except Exception as exc:
        raise ValueError("this PDF could not be read") from exc


def whole_text(lines: list[Line]) -> str:
    """The lines as one text; a PDF's pages each begin with their number."""
    out: list[str] = []
    page = 0
    for line in lines:
        if line.page != page:
            page = line.page
            out.append(f"[page {page}]")
        out.append(line.text)
    return "\n".join(out)


def part_of(text: str, offset: int) -> tuple[str, int | None]:
    """At most PART characters from ``offset``, ending at a line's end where one is near, and
    where the next part starts."""
    rest = text[offset:]
    if len(rest) <= PART:
        return rest, None
    part = rest[:PART]
    at = part.rfind("\n")
    if at >= 0 and at + 2000 >= PART:
        part = part[:at + 1]
    return part, offset + len(part)


def _around(text: str, words: list[str], n: int) -> str:
    if len(text) <= n:
        return text
    lower = text.lower()
    at = min((lower.find(w) for w in words if w in lower), default=0)
    start = min(max(0, at - n // 3), len(text) - n)
    return f"{'…' if start else ''}{text[start:start + n].strip()}{'…' if start + n < len(text) else ''}"


def find_places(lines: list[Line], find: str) -> tuple[list[dict[str, Any]], int, str]:
    """Every place with these words (as written, else all of them in one line, else most of
    them, best first), with the lines around it, its heading and its page; how many there are
    in all; and a note when not all of the words are there."""
    words = tokens(find)
    note = f'"{find}" is nowhere on this page. Try another word, or read it without find.'
    if not words:
        return [], 0, note
    keys = [joined(line.text) for line in lines]
    # The last word may go on: "weight" also finds "weights".
    phrase = " " + " ".join(words)
    hits = [i for i, key in enumerate(keys) if phrase in key]
    if not hits:
        hits = [i for i, key in enumerate(keys) if all(word_in(w, key) for w in words)]
    telling = carrying(find)
    if hits:
        note = ""
    elif len(telling) > 1:
        held = [sum(word_in(w, key) for w in telling) for key in keys]
        hits = [i for i, n in enumerate(held) if n >= 2 and n * 2 >= len(telling)]
        hits.sort(key=lambda i: -held[i])
        there = [w for w in telling if any(word_in(w, key) for key in keys)]
        gone = [w for w in telling if w not in there]
        if there:
            note = ("No line holds all of these words; these places hold most." if hits
                    else f"No line holds most of these words. On the page, apart: {', '.join(there)}.")
            note += f" Nowhere on the page: {', '.join(gone)}." if gone else ""
        words = telling
    places: list[dict[str, Any]] = []
    shown: list[int] = []
    for hit in hits:
        # The line beside a place is in it already.
        if len(places) >= _MAX_PLACES or any(abs(s - hit) < 2 for s in shown):
            continue
        shown.append(hit)
        text = []
        for i in (hit - 1, hit, hit + 1):
            if i == hit:
                text.append(_around(lines[i].text, words, _MAX_PLACE))
            elif 0 <= i < len(lines) and not lines[i].heading and lines[i].page == lines[hit].page:
                text.append(_around(lines[i].text, words, _MAX_PLACE // 3))
        heading = next((line.text.lstrip("#").strip() for line in reversed(lines[:hit + 1]) if line.heading), "")
        places.append({"text": "\n".join(text), "heading": heading, "page": lines[hit].page or None})
    return places, len(hits), note


def links_text(links: list[Link], most: int) -> str:
    """The links of the page's own text, for the next read."""
    inside = any(link.main for link in links)
    rows = [f"- {link.text}: {link.url}" for link in links if (link.main or not inside) and len(link.text) > 3][:most]
    return "\n\nLinks on this page:\n" + "\n".join(rows) if rows else ""
