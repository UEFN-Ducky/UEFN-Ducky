"""A search question read before it is asked: its operators (``site:``, ``-word``,
``"a phrase"``), the words that carry it, and whether a result row fits it. Engines answer
a program with rows for the first word alone, so no row is handed on unread.

The Rust backend does the same in ``tools_web/question.rs``.
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field
from urllib.parse import unquote, urlsplit

# Words that say nothing about the subject, and the parts of a web address.
_SMALL = frozenset(
    "a an the and or not for of in on at to by as is are was were be been do does did has have "
    "had how what when where which who whom whose why with from into over under about than that "
    "this these those it its i you your we our they their he she can could should would will may "
    "might must if then there here any all some most more very just also please tell show find me "
    "my last latest current today der die das den dem des ein eine einen und oder ist sind wie wer "
    "wo wann warum welche welcher mit von für auf im zu le la les un une du et est sont pour dans "
    "sur avec quel quelle que qui comment el los las una y es para con por del como cual qué cuál "
    "cómo www http https html htm php com org net edu gov io co".split()
)
_PARTS = re.compile(r'(-?)(?:([A-Za-z]+):)?(?:"([^"]*)"|([^\s"]+))')
_TOKENS = re.compile(r"[^\W_]+")
_UNSPACED = re.compile("[\u3040-\u30ff\u4e00-\u9fff\uac00-\ud7af]")


def tokens(text: str) -> list[str]:
    """The runs of letters and digits, lowercased."""
    return _TOKENS.findall(text.lower())


def joined(text: str) -> str:
    """Tokens with a space at each end, for word_in and phrases."""
    return f" {' '.join(tokens(text))} "


def word_in(word: str, text: str) -> bool:
    """``word`` is in ``text``, which is ``joined``."""
    if _UNSPACED.search(word):
        return word in text
    if len(word) < 4:
        return f" {word} " in text
    stem = word.removesuffix("s") if len(word) > 4 else word
    # A long word may end a compound ("Hochspannungsleitung"); a short one must start a word.
    return f" {stem}" in text or (len(word) >= 7 and stem in text)


def _site_value(raw: str) -> str:
    value = raw.strip().lower()
    value = value.split("://", 1)[-1]
    while value.startswith("*."):
        value = value[2:]
    while value.startswith("www."):
        value = value[4:]
    return value.strip("./,)")


def _add_words(out: list[str], text: str, every: bool = False) -> None:
    for token in tokens(text):
        pieces = [token]
        if _UNSPACED.search(token) and len(token) >= 3:
            pieces = [token[i:i + 2] for i in range(len(token) - 1)]
        for piece in pieces:
            carries = every or _UNSPACED.search(piece) or (len(piece) >= 2 and piece not in _SMALL)
            if carries and piece not in out:
                out.append(piece)


def carrying(text: str) -> list[str]:
    """The words of ``text`` that say what it is about, each once."""
    out: list[str] = []
    _add_words(out, text)
    return out


@dataclass
class Question:
    sites: list[str] = field(default_factory=list)
    not_sites: list[str] = field(default_factory=list)
    minus: list[str] = field(default_factory=list)
    phrases: list[str] = field(default_factory=list)
    quoted: list[str] = field(default_factory=list)  # the same phrases as they were written
    words: list[str] = field(default_factory=list)

    def site_fits(self, url: str) -> bool:
        """The link is inside a ``site:`` of the question, and in none it leaves out."""
        parts = urlsplit(url)
        host = (parts.hostname or "").lower()

        def inside(site: str) -> bool:
            want, _, path = site.partition("/")
            return (host == want or host.endswith("." + want)) and (
                not path or parts.path.lower().lstrip("/").startswith(path)
            )

        return (not self.sites or any(map(inside, self.sites))) and not any(map(inside, self.not_sites))

    def fit(self, title: str, snippet: str, url: str) -> tuple[bool, int] | None:
        """(loose, score), or None for a row that doesn't fit: every quoted phrase, or
        loose; without all of them, at least half of the words."""
        if not self.site_fits(url):
            return None
        head = joined(title)
        blob = joined(f"{title} {snippet} {unquote(url.split('://', 1)[-1])}")
        if any(f" {m} " in blob for m in self.minus):
            return None
        loose = any(f" {p} " not in blob for p in self.phrases)
        wanted = list(self.words)
        if loose:
            for phrase in self.phrases:
                _add_words(wanted, phrase)
        hits = sum(word_in(w, blob) for w in wanted)
        if (loose or not self.phrases) and hits * 2 < len(wanted):
            return None
        return loose, hits * 10 + 3 * sum(word_in(w, head) for w in wanted)

    def looser(self, query: str) -> str:
        """A wider question to try when nothing fits, or ''."""
        if self.phrases:
            return " ".join(query.replace('"', "").split())
        if self.sites:
            return " ".join(self.words)
        return " ".join(self.words[:4]) if len(self.words) > 4 else ""


def read_question(query: str) -> Question:
    q = Question()
    plain: list[str] = []
    for part in _PARTS.finditer(query):
        quoted = part[3]
        value = quoted if quoted is not None else (part[4] or "")
        operator = (part[2] or "").lower()
        # "-5 degrees" is a number, not a word to leave out.
        minus = part[1] == "-" and not re.match("[0-9]", value)
        if operator == "site":
            site = _site_value(value)
            if site:
                (q.not_sites if minus else q.sites).append(site)
            continue
        if operator in ("filetype", "ext", "lang", "loc", "before", "after"):
            continue
        if operator not in ("", "intitle", "inurl", "intext") and not minus and quoted is None:
            plain.append(part[2])  # "Verse:persistence" is two words, not an operator
        phrase = " ".join(tokens(value))
        if not phrase:
            continue
        if minus:
            q.minus.append(phrase)
        elif quoted is not None:
            q.phrases.append(phrase)
            q.quoted.append(value.strip())
        else:
            plain.append(value)
    _add_words(q.words, " ".join(plain))
    if not q.words and not q.phrases:
        _add_words(q.words, " ".join(plain), every=True)  # only small words: then they are the question
    return q


_DE = "der die das und ist wie wer für nicht wo wann ein eine welche von mit auf zum zur".split()
_FR = "le la les des est pour quel quelle comment où dans sur avec une du".split()
_ES = "el los las qué cómo para cuál dónde del una por con es".split()


def market(query: str) -> tuple[str, str]:
    """The language and market an engine is asked with, from the question itself."""
    for signs, found in (
        ("[\u3040-\u30ff]", ("ja", "ja-JP")),
        ("[\uac00-\ud7af]", ("ko", "ko-KR")),
        ("[\u4e00-\u9fff]", ("zh-hans", "zh-CN")),
        ("[\u0400-\u04ff]", ("ru", "ru-RU")),
    ):
        if re.search(signs, query):
            return found
    words = set(tokens(query))
    if "ß" in query or sum(w in words for w in _DE) >= 2:
        return "de", "de-DE"
    if sum(w in words for w in _FR) >= 2:
        return "fr", "fr-FR"
    if sum(w in words for w in _ES) >= 2:
        return "es", "es-ES"
    return "en", "en-US"
