using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Net;
using System.Text.RegularExpressions;
using System.Threading.Tasks;

namespace DuckySetup
{
    // The web installer's pure rules: the Store feed, URLs, resume, progress and
    // signer checks. No WinForms / WebView2 / Win32 / network, so host.tests can
    // compile it on its own.
    internal sealed class StoreRelease
    {
        public string Version = "";
        public string InstallerUrl = "";
        public string Sha256 = "";
        public long Size;
        public bool Paused;
        public string PauseReason = "";
    }

    // The server closed the download before the whole file came. An IOException so the
    // usual retries resume it from the bytes already on disk.
    internal sealed class ShortDownloadException : IOException
    {
        public ShortDownloadException(long got, long size)
            : base("The download stopped early (" + got.ToString(CultureInfo.InvariantCulture) + " of "
                + size.ToString(CultureInfo.InvariantCulture) + " bytes).")
        {
        }
    }

    internal static class WebRelease
    {
        public const string DefaultBaseUrl = "https://uefnducky.org";
        // Same override as the app's updater (frontend/version_check.py), for a local
        // rehearsal feed (build/upgrade_proof/serve_update_feed.py).
        public const string BaseUrlEnv = "DUCKY_UPDATE_BASE_URL";
        public const string FeedPath = "/api/v1/plugins/uefn-ducky-store/collect/app-version";
        // Only a full installer signed by this organization is ever run.
        public const string SignerOrganization = "Mindful Path Company, LLC";
        // The download is most of the wait; the install of the downloaded copy is the rest.
        public const int DownloadShare = 70;

        public static string BaseUrl(string? overrideUrl)
        {
            var text = (overrideUrl ?? "").Trim().TrimEnd('/');
            if (text.Length == 0)
                return DefaultBaseUrl;
            return Uri.TryCreate(text, UriKind.Absolute, out var uri) && Allowed(uri) ? text : DefaultBaseUrl;
        }

        public static string FeedUrl(string baseUrl) => baseUrl.TrimEnd('/') + FeedPath;

        // https anywhere; plain http only on this PC (a rehearsal feed).
        public static bool Allowed(Uri uri)
        {
            if (uri.Scheme == Uri.UriSchemeHttps)
                return true;
            return uri.Scheme == Uri.UriSchemeHttp && uri.IsLoopback;
        }

        // The feed's installer URL is relative to the Store ("/api/v1/files/<id>/content").
        public static string Absolute(string baseUrl, string url)
        {
            if (Uri.TryCreate(url, UriKind.Absolute, out var abs))
            {
                if (!Allowed(abs))
                    throw new InvalidOperationException("The Store gave an installer link that isn't https.");
                return abs.ToString();
            }
            return baseUrl.TrimEnd('/') + "/" + url.TrimStart('/');
        }

        // collect/app-version answers {"ok": true, "payload": {...}}.
        public static StoreRelease Parse(IDictionary<string, object?> envelope)
        {
            if (envelope.TryGetValue("ok", out var ok) && ok is bool b && !b)
                throw new InvalidOperationException("The UEFN Ducky Store didn't answer: " + Text(envelope, "error"));
            var payload = envelope.TryGetValue("payload", out var p) && p is IDictionary<string, object?> inner ? inner : envelope;
            var release = new StoreRelease
            {
                Version = Text(payload, "currentVersion"),
                InstallerUrl = Text(payload, "installerUrl"),
                Sha256 = Text(payload, "installerSha256").ToLowerInvariant(),
                Size = Number(payload, "size"),
                Paused = payload.TryGetValue("downloadsPaused", out var paused) && paused is bool pb && pb,
                PauseReason = Text(payload, "pauseReason"),
            };
            if (release.Paused)
                return release;
            if (release.Version.Length == 0 || release.InstallerUrl.Length == 0)
                throw new InvalidOperationException("The UEFN Ducky Store has no installer to download right now.");
            if (release.Sha256.Length != 64 || !IsHex(release.Sha256))
                throw new InvalidOperationException("The UEFN Ducky Store didn't say how to check the download.");
            if (release.Size <= 0)
                throw new InvalidOperationException("The UEFN Ducky Store didn't say how big the download is.");
            return release;
        }

        // "UEFN-Ducky-Setup-1.2.417.exe"; anything but digits, letters, dots and dashes is dropped.
        public static string FileName(string version)
        {
            var safe = new System.Text.StringBuilder();
            foreach (var c in version)
            {
                if (char.IsLetterOrDigit(c) || c == '.' || c == '-')
                    safe.Append(c);
            }
            return "UEFN-Ducky-Setup-" + (safe.Length > 0 ? safe.ToString() : "latest") + ".exe";
        }

        // Where a partial download carries on from: its length, unless it is already
        // longer than the file (a different file of the same name), then from scratch.
        public static long ResumeFrom(long partLength, long expectedSize)
        {
            if (partLength <= 0 || partLength > expectedSize)
                return 0;
            return partLength;
        }

        // Copies a download body after the first `from` bytes. A body that ends before `size`
        // throws ShortDownloadException: a cut stream ends like a finished one, so only the
        // byte count tells them apart. onBytes(got) runs after each write.
        public static long CopyBody(Stream src, Stream dst, long from, long size, Action<long>? onBytes = null, Action? beforeRead = null)
        {
            var buf = new byte[1 << 20];
            var got = from;
            while (true)
            {
                beforeRead?.Invoke();
                var n = src.Read(buf, 0, buf.Length);
                if (n <= 0)
                    break;
                if (got + n > size)
                    throw new IOException("The download is bigger than the Store said.");
                dst.Write(buf, 0, n);
                got += n;
                onBytes?.Invoke(got);
            }
            if (got < size)
                throw new ShortDownloadException(got, size);
            return got;
        }

        public static int DownloadPercent(long got, long total)
        {
            if (total <= 0)
                return 0;
            var fraction = Math.Max(0.0, Math.Min(1.0, (double)got / total));
            return (int)Math.Floor(fraction * DownloadShare);
        }

        public static int InstallPercent(int enginePercent)
        {
            var p = Math.Max(0, Math.Min(100, enginePercent));
            return DownloadShare + (int)Math.Round(p * (100 - DownloadShare) / 100.0);
        }

        public static string DownloadStatus(long got, long total)
        {
            return "Downloading UEFN Ducky · " + Megabytes(got) + " of " + Megabytes(total) + " MB";
        }

        static string Megabytes(long bytes) =>
            ((long)Math.Round(bytes / (1024.0 * 1024.0))).ToString(CultureInfo.InvariantCulture);

        // X509Certificate.Subject, e.g. CN="Mindful Path Company, LLC", O="Mindful Path Company, LLC", L=Hull, ...
        public static bool SignerOk(string subject)
        {
            if (string.IsNullOrEmpty(subject))
                return false;
            return subject.IndexOf("O=\"" + SignerOrganization + "\"", StringComparison.Ordinal) >= 0
                || subject.IndexOf("O=" + SignerOrganization + ",", StringComparison.Ordinal) >= 0
                || subject.EndsWith("O=" + SignerOrganization, StringComparison.Ordinal);
        }

        // WinVerifyTrust's answers when revocation can't be looked up (offline, a proxy), which
        // is not a bad signature: CERT_E_REVOCATION_FAILURE, CRYPT_E_REVOCATION_OFFLINE,
        // CRYPT_E_NO_REVOCATION_CHECK. A revoked certificate (CERT_E_REVOKED) is none of them.
        public static bool RevocationUnknown(int hresult) =>
            hresult == unchecked((int)0x800B010E)
            || hresult == unchecked((int)0x80092013)
            || hresult == unchecked((int)0x80092012);

        // Cancel ends a Setup-engine only when it runs from our own engine folder: the name
        // alone is generic, and another program's Setup-engine.exe was killed with ours.
        public static bool OurEngine(string imagePath, string engineDir)
        {
            if (string.IsNullOrEmpty(imagePath) || string.IsNullOrEmpty(engineDir))
                return false;
            var dir = engineDir.TrimEnd('\\', '/') + "\\";
            return imagePath.Replace('/', '\\').StartsWith(dir.Replace('/', '\\'), StringComparison.OrdinalIgnoreCase);
        }

        // Seconds between tries of the Store's version request: 4 tries in all.
        public static readonly int[] StoreRetryWaits = { 1, 3, 9 };

        // The first IPv4 A record in a DNS-over-HTTPS JSON answer
        // ({"Answer":[{"type":5,"data":"cname."},{"type":1,"data":"1.2.3.4"}]}), "" when none.
        public static string DohAddress(string? json)
        {
            foreach (Match m in Regex.Matches(json ?? "", @"\{[^{}]*\}"))
            {
                if (!Regex.IsMatch(m.Value, @"""type""\s*:\s*1\s*[,}]"))
                    continue;
                var data = Regex.Match(m.Value, @"""data""\s*:\s*""([^""]*)""");
                if (data.Success && IPAddress.TryParse(data.Groups[1].Value, out var ip)
                    && ip.AddressFamily == System.Net.Sockets.AddressFamily.InterNetwork)
                    return ip.ToString();
            }
            return "";
        }

        // setup.result code when the Store stayed unreachable, named after why.
        public static string StoreErrorCode(WebExceptionStatus status, int httpStatus)
        {
            switch (status)
            {
                case WebExceptionStatus.NameResolutionFailure: return "store_unreachable.dns";
                case WebExceptionStatus.Timeout: return "store_unreachable.timeout";
                case WebExceptionStatus.TrustFailure:
                case WebExceptionStatus.SecureChannelFailure: return "store_unreachable.tls";
                case WebExceptionStatus.ProxyNameResolutionFailure:
                case WebExceptionStatus.RequestProhibitedByProxy: return "store_unreachable.proxy";
                case WebExceptionStatus.ProtocolError when httpStatus > 0:
                    return "store_unreachable.http_" + httpStatus.ToString(CultureInfo.InvariantCulture);
                default: return "store_unreachable.other";
            }
        }

        // Seconds between download tries: 6 tries, ~67 s of waiting. A try that added
        // bytes starts the waits over, so a slow but moving download keeps going.
        public static readonly int[] DownloadRetryWaits = { 2, 5, 10, 20, 30 };

        // The same download from the Store's second storage host: its download routes take
        // ?alt=1 and redirect there. Some networks cut the usual host as the connection
        // starts and still reach the other. "" for a link that is not one of those routes,
        // or that asks already.
        public static string AltUrl(string url)
        {
            if (!Uri.TryCreate(url, UriKind.Absolute, out var u))
                return "";
            if (!u.AbsolutePath.StartsWith("/api/v1/files/", StringComparison.Ordinal))
                return "";
            var query = u.Query.TrimStart('?');
            foreach (var pair in query.Split('&'))
            {
                if (pair == "alt" || pair.StartsWith("alt=", StringComparison.Ordinal))
                    return "";
            }
            return new UriBuilder(u) { Query = query.Length > 0 ? query + "&alt=1" : "alt=1" }.Uri.AbsoluteUri;
        }

        // Whether a download that gave up is worth one more pass on the second storage
        // host: its connection failed. An answer from the server (404, 403) or a full disk
        // would fail there the same way.
        public static bool WorthSecondHost(Exception? last)
        {
            if (last is ShortDownloadException)
                return true;
            if (last is WebException w)
                return w.Status != WebExceptionStatus.ProtocolError;
            return last is IOException io && io.InnerException is System.Net.Sockets.SocketException;
        }

        // The HTTP status a failed request answered with, 0 when the server said nothing.
        public static int HttpStatus(Exception? ex) =>
            (ex as WebException)?.Response is HttpWebResponse r ? (int)r.StatusCode : 0;

        // The server says the file isn't there (or not for us): asking again gets the same
        // answer, and six tries kept people waiting over a minute for it (Nov 2026).
        public static bool Missing(Exception? ex, int httpStatus) =>
            ex is WebException w && w.Status == WebExceptionStatus.ProtocolError
            && (httpStatus == 403 || httpStatus == 404 || httpStatus == 410);

        // Runs fetch until it returns; on a network / disk error waits and resumes.
        // have() is the bytes on disk. Returns null when a fetch returned, else the last error.
        // A missing file (Missing) returns at once. status reads an error's HTTP status
        // (HttpStatus when null).
        public static Exception? FetchWithRetries(Action fetch, Func<long> have, Action<int> wait, Func<Exception, int>? status = null)
        {
            var fails = 0;
            while (true)
            {
                var before = have();
                try
                {
                    fetch();
                    return null;
                }
                catch (Exception ex) when (ex is WebException || ex is IOException)
                {
                    if (Missing(ex, (status ?? HttpStatus)(ex)))
                        return ex;
                    if (have() > before)
                        fails = 0;
                    if (fails >= DownloadRetryWaits.Length)
                        return ex;
                    wait(DownloadRetryWaits[fails++]);
                }
            }
        }

        // setup.result code when the download didn't finish, named after the last error.
        public static string DownloadErrorCode(Exception? last) => DownloadErrorCode(last, HttpStatus(last));

        // A missing file's code also names the version Setup asked for, e.g.
        // "download_failed.http_404.1.2.553": which release lost its file. Fits usage_events (48).
        public static string MissingCode(string code, string version)
        {
            var v = new System.Text.StringBuilder();
            foreach (var c in version ?? "")
            {
                if ((c >= '0' && c <= '9') || c == '.')
                    v.Append(c);
            }
            var full = v.Length > 0 ? code + "." + v : code;
            return full.Length <= 48 ? full : full.Substring(0, 48);
        }

        // After a missing file, the Store's fresh answer is worth a download when it names
        // another file: a newer release, or the same one re-uploaded.
        public static bool UseFresh(StoreRelease asked, StoreRelease? fresh) =>
            fresh != null && !fresh.Paused && fresh.InstallerUrl.Length > 0
            && (!string.Equals(fresh.Version, asked.Version, StringComparison.Ordinal)
                || !string.Equals(fresh.InstallerUrl, asked.InstallerUrl, StringComparison.Ordinal)
                || !SameSha(fresh.Sha256, asked.Sha256));

        public static string DownloadErrorCode(Exception? last, int httpStatus)
        {
            switch (last)
            {
                case null: return "download_failed.short";
                case ShortDownloadException _: return "download_failed.short";
                case WebException w:
                    switch (w.Status)
                    {
                        case WebExceptionStatus.Timeout: return "download_failed.timeout";
                        case WebExceptionStatus.NameResolutionFailure: return "download_failed.dns";
                        case WebExceptionStatus.ConnectFailure:
                        case WebExceptionStatus.ConnectionClosed:
                        case WebExceptionStatus.ReceiveFailure: return "download_failed.conn";
                        case WebExceptionStatus.ProtocolError when httpStatus > 0:
                            return "download_failed.http_" + httpStatus.ToString(CultureInfo.InvariantCulture);
                        default: return "download_failed.other";
                    }
                case IOException _: return "download_failed.io";
                default: return "download_failed.other";
            }
        }

        // Try again after a failed Store request asks the Store again; a good answer is reused.
        public static bool NeedsFetch(Task? release) => release == null || release.IsFaulted || release.IsCanceled;

        public static bool SameSha(string a, string b) =>
            a.Length == 64 && string.Equals(a, b, StringComparison.OrdinalIgnoreCase);

        // Other versions' downloads in the download folder (kept: the one being installed).
        public static IEnumerable<string> Stale(IEnumerable<string> files, string keepName)
        {
            foreach (var f in files)
            {
                var name = Path.GetFileName(f);
                if (string.Equals(name, keepName, StringComparison.OrdinalIgnoreCase)
                    || string.Equals(name, keepName + ".part", StringComparison.OrdinalIgnoreCase))
                    continue;
                yield return f;
            }
        }

        static string Text(IDictionary<string, object?> d, string key) =>
            d.TryGetValue(key, out var v) && v != null ? (Convert.ToString(v, CultureInfo.InvariantCulture) ?? "").Trim() : "";

        static long Number(IDictionary<string, object?> d, string key)
        {
            if (!d.TryGetValue(key, out var v) || v == null)
                return 0;
            try { return Convert.ToInt64(v, CultureInfo.InvariantCulture); }
            catch (Exception ex) when (ex is FormatException || ex is InvalidCastException || ex is OverflowException) { return 0; }
        }

        static bool IsHex(string s)
        {
            foreach (var c in s)
            {
                if (!((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')))
                    return false;
            }
            return true;
        }
    }
}
