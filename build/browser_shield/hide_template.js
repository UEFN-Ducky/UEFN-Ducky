// Hides the boxes ads leave, site by site. Made by build/browser_shield/make_rules.py from
// hide_template.js; what goes on every site is in hide.css.
"use strict";
(() => {
  // A site and its rules a line: a number hides, a minus keeps, `!` is without COMMON.
  const SITES = "{SITES}";
  // Rules for every site that some site keeps, then those of single sites; numbered from 1.
  const COMMON = "{COMMON}";
  const OWN = "{OWN}";

  let host = location.hostname;
  // An empty frame a page writes into itself belongs to that page.
  try { host = host || parent.location.hostname; } catch { return; }

  let common = true;
  const said = new Map();
  const ask = (name) => {
    const at = SITES.indexOf(`\n${name}\t`);
    if (at < 0) return;
    const from = at + name.length + 2;
    for (const rule of SITES.slice(from, SITES.indexOf("\n", from)).split(",")) {
      if (rule === "!") common = false;
      else if (!said.has(Math.abs(rule))) said.set(Math.abs(rule), rule > 0);
    }
  };
  // The closest name first: what a.b.com says wins over b.com.
  const labels = host.split(".");
  labels.forEach((label, i) => {
    ask(labels.slice(i).join("."));
    if (i > labels.length - 4 && i < labels.length - 1) ask(`${label}.*`);
  });

  const all = COMMON.split("\n");
  const on = new Set(common ? all.keys() : []);
  const list = said.size ? all.concat(OWN.split("\n")) : all;
  for (const [n, hide] of said) on[hide ? "add" : "delete"](n - 1);
  const rules = [...on].map((n) => list[n]).filter(Boolean);
  if (!rules.length) return;

  const style = document.createElement("style");
  // One rule each: a browser that doesn't know one keeps the others.
  style.textContent = rules.filter((r) => !r.includes("\x01")).map((r) => `${r}{display:none!important}`).join("\n");
  let times = 0;
  // Beside <head> and <body>, and back when a page clears itself (a few times, never for ever).
  const put = () => { if (!style.isConnected && document.documentElement && times++ < 20) document.documentElement.append(style); };
  put();
  new MutationObserver(put).observe(document, { childList: true });
  if (document.documentElement) new MutationObserver(put).observe(document.documentElement, { childList: true });

  // Boxes only their words give away: "Sponsored", "Promoted".
  const byWords = rules.filter((r) => r.includes("\x01")).map((r) => {
    const [box, words, inner] = r.split("\x01");
    const regex = words.match(/^\/(.+)\/([imsu]*)$/);
    const says = regex ? ((re) => (t) => re.test(t))(new RegExp(regex[1], regex[2])) : (t) => t.includes(words);
    return { box, inner, says };
  });
  if (!byWords.length) return;
  let waiting = false;
  const look = () => {
    waiting = false;
    for (const { box, inner, says } of byWords) {
      for (const el of document.querySelectorAll(box)) {
        const told = inner ? [...el.querySelectorAll(`:scope ${inner}`)] : [el];
        if (told.some((e) => says(e.textContent))) el.style.setProperty("display", "none", "important");
      }
    }
  };
  const soon = () => { if (!waiting) { waiting = true; setTimeout(look, 300); } };
  const start = () => {
    look();
    new MutationObserver(soon).observe(document.body, { childList: true, subtree: true });
  };
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", start);
  else start();
})();
