// window.pywebview.api for Ducky's page inside the native launcher's WebView2.
// Injected with AddScriptToExecuteOnDocumentCreated, before any page script runs.
(function () {
  "use strict";
  if (window.__duckyShim) return;
  var host = window.chrome && window.chrome.webview;
  if (!host) return;

  var pending = new Map();
  var seq = 0;
  var names = null; // optional allow-list sent by the launcher ({t:"names"})

  function call(name, args) {
    return new Promise(function (resolve, reject) {
      var id = "js-" + ++seq;
      pending.set(id, { resolve: resolve, reject: reject });
      try {
        host.postMessage(JSON.stringify({ t: "call", id: id, name: name, args: args }));
      } catch (err) {
        pending.delete(id);
        reject(err instanceof Error ? err : new Error(String(err)));
      }
    });
  }

  function settle(msg) {
    var p = pending.get(msg.id);
    if (!p) return;
    pending.delete(msg.id);
    if (msg.ok) {
      p.resolve(msg.value === undefined ? null : msg.value);
    } else {
      var err = new Error(String(msg.error == null ? "call failed" : msg.error));
      err.name = "PyWebviewApiError";
      p.reject(err);
    }
  }

  host.addEventListener("message", function (ev) {
    var msg = ev.data;
    if (typeof msg === "string") {
      try { msg = JSON.parse(msg); } catch (_) { return; }
    }
    if (!msg || typeof msg !== "object") return;
    if (msg.t === "result") settle(msg);
    else if (msg.t === "names" && Array.isArray(msg.names)) names = new Set(msg.names);
    else if (msg.t === "event" && typeof msg.name === "string") {
      // startup-refresh ({stale:[names]}) is handled in place by the page (hooks/startupRefresh.ts).
      window.dispatchEvent(new CustomEvent("ducky-native-" + msg.name, { detail: msg.data || {} }));
    }
  });

  var fnCache = Object.create(null);
  var api = new Proxy(Object.create(null), {
    get: function (_t, name) {
      // Never look like a thenable or a primitive, or `await api` would hang.
      if (typeof name !== "string" || name === "then" || name === "toJSON") return undefined;
      if (names && !names.has(name)) return undefined;
      var fn = fnCache[name];
      if (!fn) {
        fn = function () { return call(name, Array.prototype.slice.call(arguments)); };
        fnCache[name] = fn;
      }
      return fn;
    },
    has: function (_t, name) {
      return typeof name === "string" && (!names || names.has(name));
    },
    ownKeys: function () { return names ? Array.from(names) : []; },
    getOwnPropertyDescriptor: function (_t, name) {
      if (!names || !names.has(name)) return undefined;
      return { configurable: true, enumerable: true, writable: false, value: api[name] };
    },
    set: function () { return false; },
  });

  window.__duckyShim = { settle: settle, pendingCount: function () { return pending.size; } };
  window.pywebview = window.pywebview || {};
  window.pywebview.api = api;
  window.pywebview.platform = "edgechromium";
  window.pywebview.native = true;

  // pywebview's sync bridge: the page moves, resizes and opens the caption menu through
  // it while the mouse button is still down (utils/windowDrag.ts, nativeWindowChrome.ts).
  // Without it the window could not be dragged or resized from the top.
  var bridge = {
    uefnNativeWindowMove: function () { return ["begin_native_window_move", []]; },
    uefnNativeWindowResize: function (p) { return ["begin_native_window_resize", [p[0], p[1] === true]]; },
    uefnNativeWindowMenu: function () { return ["uefnNativeWindowMenu", []]; },
  };
  window.pywebview._jsApiCallback = function (funcName, params, _id) {
    var p = Array.isArray(params) ? params : [];
    var mapped = bridge[funcName] ? bridge[funcName](p) : [String(funcName), p];
    call(mapped[0], mapped[1]).catch(function () {});
  };

  // Files dropped from Explorer or the file manager: only the launcher sees their real
  // paths (WebView2 reads them from the File objects posted with the message; Mac and Linux
  // from the window's own drop). It answers this id as a file_drop_import call: copied into
  // the tree folder the drag was over, opened in the editor, or nothing (the chat attached
  // them). Capture phase: posted before any page handler, after the dragover that set the
  // folder.
  function droppedFiles(files) {
    var id = "js-" + ++seq;
    var text = JSON.stringify({ t: "drop", id: id });
    new Promise(function (resolve, reject) {
      pending.set(id, { resolve: resolve, reject: reject });
      try {
        if (typeof host.postMessageWithAdditionalObjects === "function") host.postMessageWithAdditionalObjects(text, files);
        else host.postMessage(text);
      } catch (err) {
        pending.delete(id);
        reject(err);
      }
    }).then(function (out) {
      if (!out || typeof out !== "object") return;
      var name = out.action === "imported" ? "ducky:project-files-imported" : out.action === "open_external" ? "ducky:external-files-open" : "";
      if (!name) return;
      var detail = out.action === "imported" ? { paths: out.paths || [], errors: out.errors || [] } : { paths: out.paths || [] };
      window.dispatchEvent(new CustomEvent(name, { detail: detail }));
    }, function () {});
  }
  window.addEventListener("drop", function (ev) {
    var list = ev.dataTransfer && ev.dataTransfer.files;
    if (list && list.length) droppedFiles(Array.prototype.slice.call(list));
  }, true);

  function ready() { window.dispatchEvent(new CustomEvent("pywebviewready")); }
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", ready, { once: true });
  } else {
    setTimeout(ready, 0);
  }
})();
