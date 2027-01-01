"""Reach the internet the way the PC's browser does.

Python's urllib ignores Windows' proxy auto-config (a PAC script or WPAD, common on
school and work networks) and tries a host's addresses one after another with the
whole timeout each, IPv6 first. Edge does both right, so on those PCs the site opened
in the browser while the app timed out. ``install()`` (launcher, once) fixes both for
every urllib call in the process:

- ``PacProxyHandler`` asks WinHTTP which proxy a URL takes (what Edge asks), per host,
  cached; anything that fails means direct, never an error.
- ``socket.create_connection`` gets a short first try per address and alternates IPv6
  and IPv4, so a PC with dead IPv6 connects over IPv4 in about 2 s.

Off Windows there is no WinHTTP: the config is empty, so every URL takes the environment's
proxy (``https_proxy`` / ``http_proxy`` / ``no_proxy``, what curl and most Linux apps use) or
goes direct. PAC/WPAD needs a JavaScript engine, so Linux has no equivalent of it here.
macOS: no WinHTTP and no Defender either; ``urllib.request.getproxies()`` there also reads the
System Settings proxies (``_scproxy``), so a Mac's manual proxy is followed with no code here.
"""
from __future__ import annotations

import http.client
import socket
import sys
import threading
import time
import urllib.request
from typing import Any
from urllib.parse import urlsplit

# A non-final address gets this long before the next one is tried (browsers use ~0.3 s;
# 2 s still lets a slow-but-working link through).
FIRST_TRY_S = 2.0
PAC_CACHE_S = 300.0
# WPAD/PAC lookups can hang on a broken network; past this the request goes direct.
PAC_WAIT_S = 3.0

_LOOPBACK = ("localhost", "127.0.0.1", "::1")
_installed = False
_orig_create_connection = socket.create_connection


# ----------------------------------------------------------------------------- fast fallback


# An address that took the connection and then cut the secure handshake is tried last this
# long. Nov 13 2026: update downloads kept failing with "SSL: UNEXPECTED_EOF_WHILE_READING"
# on PCs where plugins (served by the site itself) installed fine. The storage host has an
# IPv6 and an IPv4 address; a connect that works never moved on to the other one, so five
# retries were five handshakes with the same address.
TLS_CUT_S = 600.0
_tls_cut: dict[tuple[str, int], float] = {}  # (address, port) -> tried last until
_tls_cut_lock = threading.Lock()


def _key(sockaddr: Any) -> tuple[str, int]:
    return str(sockaddr[0]), int(sockaddr[1])


def note_tls_cut(sockaddr: Any) -> None:
    """This address took a connection and cut its secure handshake: the host's others go first."""
    with _tls_cut_lock:
        _tls_cut[_key(sockaddr)] = time.monotonic() + TLS_CUT_S


def _is_cut(sockaddr: Any) -> bool:
    key = _key(sockaddr)
    with _tls_cut_lock:
        until = _tls_cut.get(key)
        if until is None:
            return False
        if time.monotonic() >= until:
            _tls_cut.pop(key, None)
            return False
        return True


def _ordered(infos: list[tuple]) -> list[tuple]:
    """Alternate families, keeping the resolver's order inside each one; addresses that cut
    a secure handshake a moment ago go last."""
    first = infos[0][0]
    a = [i for i in infos if i[0] == first]
    b = [i for i in infos if i[0] != first]
    out: list[tuple] = []
    for i in range(max(len(a), len(b))):
        out += a[i:i + 1] + b[i:i + 1]
    return [i for i in out if not _is_cut(i[4])] + [i for i in out if _is_cut(i[4])]


def create_connection(address: tuple, timeout: Any = socket._GLOBAL_DEFAULT_TIMEOUT,  # type: ignore[attr-defined]
                      source_address: Any = None, **kwargs: Any) -> socket.socket:
    host, port = address[0], address[1]
    try:
        infos = socket.getaddrinfo(host, port, 0, socket.SOCK_STREAM)
    except OSError:
        return _orig_create_connection(address, timeout, source_address, **kwargs)
    one_family = len({i[0] for i in infos}) < 2
    if len(infos) < 2 or (one_family and not any(_is_cut(i[4]) for i in infos)):
        return _orig_create_connection(address, timeout, source_address, **kwargs)
    order = _ordered(infos)
    short = FIRST_TRY_S if not isinstance(timeout, (int, float)) else min(float(timeout), FIRST_TRY_S)
    err: OSError | None = None
    for n, info in enumerate(order):
        last = n == len(order) - 1
        try:
            sock = _orig_create_connection(info[4][:2], timeout if last else short, source_address)
        except OSError as exc:
            err = exc
            continue
        if not last:
            # The short timeout is for connecting only. Left on the socket, every TLS
            # handshake and read on it gave up after 2 s (1.2.464: update ranges, slow
            # Store answers and long polls failed while the browser was fine).
            sock.settimeout(socket.getdefaulttimeout() if timeout is socket._GLOBAL_DEFAULT_TIMEOUT else timeout)  # type: ignore[attr-defined]
        return sock
    raise err  # type: ignore[misc]


# ----------------------------------------------------------------------------- proxy auto-config


def _winhttp_config() -> dict[str, Any]:
    """The user's Internet Options proxy settings (what Edge uses): auto, url, proxy."""
    if sys.platform != "win32":
        return {}
    import ctypes
    from ctypes import wintypes

    class Cfg(ctypes.Structure):
        _fields_ = [("fAutoDetect", wintypes.BOOL), ("lpszAutoConfigUrl", wintypes.LPWSTR),
                    ("lpszProxy", wintypes.LPWSTR), ("lpszProxyBypass", wintypes.LPWSTR)]

    cfg = Cfg()
    winhttp = ctypes.WinDLL("winhttp")
    if not winhttp.WinHttpGetIEProxyConfigForCurrentUser(ctypes.byref(cfg)):
        return {}
    out = {"auto": bool(cfg.fAutoDetect), "url": cfg.lpszAutoConfigUrl or "", "proxy": cfg.lpszProxy or ""}
    for p in (cfg.lpszAutoConfigUrl, cfg.lpszProxy, cfg.lpszProxyBypass):
        if p:
            ctypes.windll.kernel32.GlobalFree(ctypes.cast(p, ctypes.c_void_p))
    return out


def _winhttp_proxy_for(url: str, cfg: dict[str, Any]) -> str:
    """WinHTTP's answer for one URL ("host:port;..." or "" for direct)."""
    import ctypes
    from ctypes import wintypes

    class Opts(ctypes.Structure):
        _fields_ = [("dwFlags", wintypes.DWORD), ("dwAutoDetectFlags", wintypes.DWORD),
                    ("lpszAutoConfigUrl", wintypes.LPCWSTR), ("lpvReserved", ctypes.c_void_p),
                    ("dwReserved", wintypes.DWORD), ("fAutoLogonIfChallenged", wintypes.BOOL)]

    class Info(ctypes.Structure):
        _fields_ = [("dwAccessType", wintypes.DWORD), ("lpszProxy", wintypes.LPWSTR),
                    ("lpszProxyBypass", wintypes.LPWSTR)]

    winhttp = ctypes.WinDLL("winhttp")
    winhttp.WinHttpOpen.restype = ctypes.c_void_p
    winhttp.WinHttpGetProxyForUrl.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR, ctypes.c_void_p, ctypes.c_void_p]
    winhttp.WinHttpCloseHandle.argtypes = [ctypes.c_void_p]
    session = winhttp.WinHttpOpen("UEFN-Ducky", 1, None, None, 0)  # WINHTTP_ACCESS_TYPE_NO_PROXY
    if not session:
        return ""
    try:
        opts = Opts()
        if cfg.get("url"):
            opts.dwFlags, opts.lpszAutoConfigUrl = 2, cfg["url"]  # WINHTTP_AUTOPROXY_CONFIG_URL
        else:
            opts.dwFlags, opts.dwAutoDetectFlags = 1, 3  # AUTO_DETECT via DHCP | DNS_A
        opts.fAutoLogonIfChallenged = True
        info = Info()
        if not winhttp.WinHttpGetProxyForUrl(session, url, ctypes.byref(opts), ctypes.byref(info)):
            return ""
        proxy = info.lpszProxy or "" if info.dwAccessType == 3 else ""  # WINHTTP_ACCESS_TYPE_NAMED_PROXY
        for p in (info.lpszProxy, info.lpszProxyBypass):
            if p:
                ctypes.windll.kernel32.GlobalFree(ctypes.cast(p, ctypes.c_void_p))
        return proxy
    finally:
        winhttp.WinHttpCloseHandle(session)


def pick_proxy(answer: str, scheme: str) -> str:
    """First proxy for ``scheme`` from a WinHTTP list ("p:80", "http=p:80;https=q:443", "a:1 b:2")."""
    for part in answer.replace(" ", ";").split(";"):
        part = part.strip()
        if not part:
            continue
        if "=" in part:
            key, _, part = part.partition("=")
            if key.strip().lower() != scheme:
                continue
        return part if "://" in part else f"http://{part}"
    return ""


class PacProxyHandler(urllib.request.ProxyHandler):
    """Per-URL proxy from the PC's auto-config; Internet Options' fixed proxy otherwise."""

    handler_order = 100

    def __init__(self, resolve: Any = None, config: Any = None) -> None:
        super().__init__({})  # no fixed proxies here: every request asks pick() below
        self._resolve = resolve or _winhttp_proxy_for
        self._config = config or _winhttp_config
        self._cache: dict[tuple[str, str], tuple[float, str]] = {}
        self._lock = threading.Lock()
        self._cfg: dict[str, Any] | None = None

    def config(self) -> dict[str, Any]:
        if self._cfg is None:
            try:
                self._cfg = self._config() or {}
            except Exception:
                self._cfg = {}
        return self._cfg

    def proxy_for(self, url: str) -> str:
        parts = urlsplit(url)
        scheme, host = parts.scheme.lower(), (parts.hostname or "").lower()
        if not host or host in _LOOPBACK or host.startswith("127."):
            return ""
        key, now = (scheme, host), time.monotonic()
        with self._lock:
            hit = self._cache.get(key)
            if hit and now - hit[0] < PAC_CACHE_S:
                return hit[1]
        proxy = ""
        cfg = self.config()
        if cfg.get("auto") or cfg.get("url"):
            got: list[str] = []
            worker = threading.Thread(target=lambda: got.append(self._safe_resolve(url, cfg)), daemon=True)
            worker.start()
            worker.join(PAC_WAIT_S)
            proxy = pick_proxy(got[0], scheme) if got else ""
        if not proxy and not urllib.request.proxy_bypass(host):
            proxy = urllib.request.getproxies().get(scheme, "")
        with self._lock:
            self._cache[key] = (now, proxy)
        return proxy

    def _safe_resolve(self, url: str, cfg: dict[str, Any]) -> str:
        try:
            return self._resolve(url, cfg) or ""
        except Exception:
            return ""

    def _apply(self, req: urllib.request.Request) -> urllib.request.Request:
        if not req.has_proxy():
            proxy = self.proxy_for(req.full_url)
            if proxy:
                # The proxy's own scheme: an https request through an http proxy tunnels (CONNECT).
                p = urlsplit(proxy)
                req.set_proxy(p.netloc or proxy, p.scheme or "http")
        return req

    http_request = _apply
    https_request = _apply


def handshake_cut(exc: BaseException) -> bool:
    """The other end took the connection and closed it during the secure handshake (nothing
    about a certificate): "SSL: UNEXPECTED_EOF_WHILE_READING", or a reset at that point."""
    import ssl

    if isinstance(exc, (ssl.SSLEOFError, ssl.SSLZeroReturnError, ConnectionResetError, ConnectionAbortedError)):
        return True
    return isinstance(exc, ssl.SSLError) and "UNEXPECTED_EOF" in str(getattr(exc, "reason", "") or exc).upper()


# A host's addresses tried for one connection before the cut is reported.
MAX_ADDRESS_TRIES = 4


class FallbackHTTPSConnection(http.client.HTTPSConnection):
    """HTTPS that moves on to the host's next address when the secure handshake is cut on
    one (a browser does the same). The certificate is checked the same on every address."""

    def connect(self) -> None:
        if getattr(self, "_tunnel_host", None):
            super().connect()  # through a proxy: its one route
            return
        tried: set[tuple[str, int]] = set()
        while True:
            http.client.HTTPConnection.connect(self)
            try:
                peer: tuple[str, int] | None = _key(self.sock.getpeername())
            except (OSError, AttributeError, IndexError, TypeError, ValueError):
                peer = None
            try:
                self.sock = self._context.wrap_socket(self.sock, server_hostname=self.host)
                return
            except OSError as exc:
                if not handshake_cut(exc):
                    raise
                try:
                    self.sock.close()
                except OSError:
                    pass
                self.sock = None
                # The same address again means the host has no other one left to try.
                if peer is None or peer in tried or len(tried) + 1 >= MAX_ADDRESS_TRIES:
                    raise
                tried.add(peer)
                note_tls_cut(peer)


class WindowsTrustHTTPSHandler(urllib.request.HTTPSHandler):
    """HTTPS verified by Windows' certificate store on every connection (frontend/ssl_boot.py),
    whether or not the process-wide truststore patch has run."""

    def https_open(self, req: urllib.request.Request) -> Any:
        from frontend.ssl_boot import https_context

        return self.do_open(FallbackHTTPSConnection, req, context=https_context())


class _ContentCheckedHTTPSHandler(urllib.request.HTTPSHandler):
    """Encrypted but unverified: only for urlopen(content_checked=True)."""

    def https_open(self, req: urllib.request.Request) -> Any:
        import ssl

        return self.do_open(FallbackHTTPSConnection, req, context=ssl._create_unverified_context())


def content_checked_opener() -> urllib.request.OpenerDirector:
    return urllib.request.build_opener(proxy_handler(), _ContentCheckedHTTPSHandler())


# ---- resumable downloads (the Store's plugin zips)

DOWNLOAD_ATTEMPTS = 5
# A try that moved the file forward never counts against DOWNLOAD_ATTEMPTS, so a link that
# drops every few hundred KB still finishes; this caps the total so it can't loop forever.
DOWNLOAD_MAX_TRIES = 200


def retryable(exc: BaseException) -> bool:
    """A dropped or timed-out connection, or a busy server: worth another try. Certificate
    failures never are."""
    import errno
    import ssl
    import urllib.error

    if isinstance(exc, urllib.error.HTTPError):
        return exc.code in (408, 429, 500, 502, 503, 504)
    if isinstance(exc, urllib.error.URLError):
        return retryable(exc.reason) if isinstance(exc.reason, BaseException) else False
    if isinstance(exc, (ssl.SSLEOFError, ssl.SSLZeroReturnError)):
        return True  # The connection dropped mid-TLS; nothing about the certificate failed.
    if isinstance(exc, ssl.SSLError):
        return False
    if isinstance(exc, OSError) and (
        exc.errno in (errno.ECONNRESET, errno.ECONNABORTED, errno.ETIMEDOUT, 10053, 10054, 10060)
        or getattr(exc, "winerror", None) in (10053, 10054, 10060)
    ):
        return True
    return isinstance(exc, (ConnectionError, TimeoutError, http.client.IncompleteRead, http.client.RemoteDisconnected))


def urlopen(req: urllib.request.Request, *, timeout: float, content_checked: bool = False) -> Any:
    """``urllib.request.urlopen``; ``content_checked`` downloads still arrive when this PC
    can't verify the server's certificate (a root Windows hasn't fetched, a wrong clock).
    Only for files the caller checks byte for byte against a hash from a verified source."""
    import ssl
    import urllib.error

    try:
        return urllib.request.urlopen(req, timeout=timeout)
    except urllib.error.URLError as exc:
        if not (content_checked and isinstance(getattr(exc, "reason", exc), ssl.SSLCertVerificationError)):
            raise
    return content_checked_opener().open(req, timeout=timeout)


def _fetch_into(url: str, out: Any, *, headers: dict[str, str] | None, timeout: float,
                on_chunk: Any, content_checked: bool) -> None:
    """One GET that continues ``out`` from its current length with ``Range``; a server that
    ignores the range starts the file over. Raises IncompleteRead when the body ends short."""
    import urllib.error

    offset = out.tell()
    req_headers = dict(headers or {})
    if offset:
        req_headers["Range"] = f"bytes={offset}-"
    try:
        resp = urlopen(urllib.request.Request(url, headers=req_headers), timeout=timeout, content_checked=content_checked)
    except urllib.error.HTTPError as exc:
        if exc.code == 416 and offset:
            return  # nothing past what we have; callers check size and hash
        raise
    with resp:
        if offset and getattr(resp, "status", 200) != 206:
            out.seek(0)
            out.truncate()
            offset = 0
        try:
            length = int(resp.headers.get("Content-Length") or 0)
        except (TypeError, ValueError):
            length = 0
        expected = offset + length if length else 0
        while chunk := resp.read(256 * 1024):
            out.write(chunk)
            if on_chunk:
                on_chunk(out.tell(), expected)
        if expected and out.tell() != expected:
            raise http.client.IncompleteRead(b"", expected - out.tell())


def download_resumable(url: str, out: Any, *, headers: dict[str, str] | None = None, timeout: float = 120.0,
                       on_chunk: Any = None, content_checked: bool = False) -> None:
    """``url`` into ``out``, resuming after every dropped connection. Gives up after
    DOWNLOAD_ATTEMPTS tries in a row that got no new bytes, or a non-retryable error."""
    misses = 0
    for _ in range(DOWNLOAD_MAX_TRIES):
        before = out.tell()
        try:
            _fetch_into(url, out, headers=headers, timeout=timeout, on_chunk=on_chunk, content_checked=content_checked)
            return
        except Exception as exc:
            if not retryable(exc):
                raise
            misses = 0 if out.tell() > before else misses + 1
            if misses >= DOWNLOAD_ATTEMPTS:
                raise
            time.sleep(0.5 * (misses + 1))
    raise http.client.IncompleteRead(b"")


class Answer(tuple):
    """``(status, parsed, raw)`` as before, plus the answer's ``headers`` (a 429's Retry-After)."""

    headers: Any = None

    def __new__(cls, items: tuple, headers: Any = None) -> "Answer":
        out = super().__new__(cls, items)
        out.headers = headers
        return out


def build_opener(*handlers: Any) -> urllib.request.OpenerDirector:
    """urllib.request.build_opener with the PC's proxy and Windows certificate checks."""
    return urllib.request.build_opener(proxy_handler(), WindowsTrustHTTPSHandler(), *handlers)


_HANDLER: PacProxyHandler | None = None


def proxy_handler() -> PacProxyHandler:
    """The process's one handler (its cache is shared by every opener)."""
    global _HANDLER
    if _HANDLER is None:
        _HANDLER = PacProxyHandler()
    return _HANDLER


def install() -> None:
    """Once, early in the launcher: every urllib call then connects like the browser."""
    global _installed
    if _installed:
        return
    _installed = True
    socket.create_connection = create_connection  # type: ignore[assignment]
    urllib.request.install_opener(build_opener())
