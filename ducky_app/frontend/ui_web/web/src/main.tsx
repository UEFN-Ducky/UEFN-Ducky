// First: a window showing another of your UEFN Duckies gets its own localStorage before
// any module reads it.
import "./remote/remoteDuckyStorage";
import React from "react";
import ReactDOM from "react-dom/client";
// The app's fonts ship inside it (nothing is fetched from the internet at runtime).
import "@fontsource/inter/400.css";
import "@fontsource/inter/500.css";
import "@fontsource/inter/600.css";
import "@fontsource/jetbrains-mono/400.css";
import "@fontsource/jetbrains-mono/500.css";
import "./theme/styles/index.css";
import App from "./App";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { dismissBootSplashAfterPaint } from "./bootSplash";
import {
  directConfigFromLocation,
  hideDesktopBridge,
  isDirectMode,
  isRemoteDuckyWindow,
  serviceWorkerControl,
  startDirectTransport,
} from "./remote/directTransport";
import { RemoteDuckyBar } from "./components/RemoteDuckyBar";
import { installAnimationBeat } from "./utils/animationBeat";
import { installAppIdle } from "./utils/appIdle";
import { installChunkReload } from "./utils/chunkReload";
import { installFieldNames } from "./utils/fieldNames";
import { installLightDraw } from "./utils/lightDraw";
import { installNoLoopEvents } from "./utils/noLoopEvents";
import { installStartupRefresh } from "./hooks/startupRefresh";

const remoteDucky = isRemoteDuckyWindow();
// Phone panel on the panel host, or a window showing another of your UEFN Duckies:
// bring up the WebRTC transport before React mounts so the first PanelApi call
// already has somewhere to go.
if (isDirectMode()) {
  if (remoteDucky) hideDesktopBridge();
  startDirectTransport(directConfigFromLocation(__PANEL_VERSION__));
} else {
  // Tell Ducky the page started: a window whose page never gets here is reported
  // as stuck on its loading screen (frontend/boot_report.py).
  (window as Window & { __duckyStarted?: boolean }).__duckyStarted = true;
  void fetch("/__panel_boot", { method: "POST", body: '{"started":true}' }).catch(() => undefined);
}

// Before React mounts: its root would listen for every loop of every endless animation, and
// the browser would wake the page thread to send each one.
installNoLoopEvents();
// Endless glows hold still while the window sits in the background.
installAppIdle();
// Stepped indicators step together, so many agents redraw the window no more often than one.
installAnimationBeat();
// No form field without an id or name (DevTools warns on each one).
installFieldNames();
// No blur and stepped animations while this PC's graphics card is full. A phone or another
// PC looking in draws on its own card, so it never follows.
if (!isDirectMode()) installLightDraw();
// Native launcher: start-up values that came from its cache and changed refresh in place.
installStartupRefresh();
// A lazy chunk another build named is missing (an update under an open window): reload once.
installChunkReload();

function render() {
  ReactDOM.createRoot(document.getElementById("root")!).render(
    <React.StrictMode>
      {remoteDucky ? (
        <RemoteDuckyBar
          name={directConfigFromLocation(__PANEL_VERSION__).name || "UEFN Ducky"}
          chat={new URLSearchParams(window.location.search).get("chat") || ""}
        />
      ) : null}
      <ErrorBoundary label="App">
        <App />
      </ErrorBoundary>
    </React.StrictMode>
  );
  // Keep the HTML splash up until the app shell has painted (the desktop also holds it a
  // moment so the logo reads); the phone panel drops it at once (bootSplash.ts).
  dismissBootSplashAfterPaint();
}

// Direct mode: the first pictures must go through the Service Worker (registered by the
// transport above), so the app draws once it controls the page, or after 3 s anyway.
if (isDirectMode()) void serviceWorkerControl().then(render);
else render();
