/**
 * Open a terminal session as a tab (the workflow card's Open terminal, anything that only
 * knows the session id). Same singleton pattern as the Workflows tab: ChatView registers.
 */

type OpenTerminal = (sessionId: string) => Promise<boolean>;

let openTerminalFn: OpenTerminal | null = null;

export function registerOpenTerminalTab(fn: OpenTerminal): () => void {
  openTerminalFn = fn;
  return () => {
    if (openTerminalFn === fn) openTerminalFn = null;
  };
}

/** False when that terminal is gone (or nothing here can show it): the caller says so. */
export async function requestOpenTerminalTab(sessionId: string): Promise<boolean> {
  if (!sessionId || !openTerminalFn) return false;
  return openTerminalFn(sessionId).catch(() => false);
}
