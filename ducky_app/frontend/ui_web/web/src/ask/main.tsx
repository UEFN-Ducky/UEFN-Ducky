// The launcher's dialogs: Ducky's look and theme, and none of the app. Never add
// PluginShellBootBridge or UiRpcBridge here: a plugin's script could press Yes for the person.
import "./askWindow";
import React, { useEffect, useState } from "react";
import ReactDOM from "react-dom/client";
import "@fontsource/inter/400.css";
import "@fontsource/inter/500.css";
import "@fontsource/inter/600.css";
import "@fontsource/jetbrains-mono/400.css";
import "@fontsource/jetbrains-mono/500.css";
import "../theme/styles/index.css";
import "./ask.css";
import { AppearanceProvider, useAppearance } from "../theme/AppearanceContext";
import { ThemeProvider } from "../theme/ThemeProvider";
import { listenForAsks } from "./askHost";
import { AskPage } from "./AskPage";

/** A dialog waits this long for the person's theme, then shows in the standard one. */
const THEME_WAIT_MS = 600;

// Before React draws: the first question may come as soon as the page has loaded.
listenForAsks();

function ThemedAskPage() {
  const { appearanceReady } = useAppearance();
  const [waited, setWaited] = useState(false);
  useEffect(() => {
    const timer = window.setTimeout(() => setWaited(true), THEME_WAIT_MS);
    return () => window.clearTimeout(timer);
  }, []);
  return <AskPage ready={appearanceReady || waited} />;
}

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <AppearanceProvider>
      <ThemeProvider />
      <ThemedAskPage />
    </AppearanceProvider>
  </React.StrictMode>,
);
