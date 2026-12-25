// First import of the dialog page: a page without `focus` in its address counts as the app's
// main window (usePanelPushBus, AppearanceContext) and would write the appearance back.
const params = new URLSearchParams(window.location.search);
if (!params.get("focus")) {
  params.set("focus", "ask");
  window.history.replaceState(null, "", `${window.location.pathname}?${params}`);
}

export {};
