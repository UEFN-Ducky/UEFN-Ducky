import type { EditorTab } from "../types/panel";

/** A tab was grabbed, or its menu opened: have a hidden focus window loaded for it, so it is
 *  there when the tab is let go. */
export function prepareFocusWindow(): void {}

/** A focus window tells Ducky when it takes tabs ("hooks") and when its first tab is drawn
 *  ("shown"). Called after the window's tab hooks are in place. */
export function useSpareWindow(_openTabs: readonly EditorTab[]): void {}
