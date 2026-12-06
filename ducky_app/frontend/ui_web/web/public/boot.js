// Runs before the app's script, from a file (the site's plugin CSP allows no inline script).

// Send Ducky whatever stops the app's script from starting (a stuck-launch crash report).
window.addEventListener(
  "error",
  function (e) {
    if (window.__duckyStarted || location.protocol !== "http:") return;
    var t = e.target;
    var msg = t && t !== window && (t.src || t.href) ? "Could not load " + (t.src || t.href) : e.message || "Script error";
    fetch("/__panel_boot", { method: "POST", body: JSON.stringify({ error: String(msg).slice(0, 300) }) }).catch(function () {});
  },
  true
);

// The phone panel sits under the site's own Remote View loading screen: no second logo.
if (/[?&]direct=/.test(location.search)) document.documentElement.classList.add("boot-direct");
