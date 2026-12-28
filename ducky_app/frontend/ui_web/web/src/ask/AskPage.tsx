import { useCallback, useEffect, useRef, useState } from "react";
import { onAsk, post, type Ask, type Reply } from "./askHost";
import { kindOf } from "./kinds";

/** `menu-pop-out` in global.css. */
const OUT_MS = 150;

function still(): boolean {
  return window.matchMedia?.("(prefers-reduced-motion: reduce)").matches ?? false;
}

/** One dialog at a time, each answered once. `ready`: the person's theme is known. */
export function AskPage({ ready = true }: { ready?: boolean }) {
  const [ask, setAsk] = useState<Ask | null>(null);
  const [closing, setClosing] = useState(false);
  /** The question on screen that has no answer yet. */
  const open = useRef<Ask | null>(null);
  /** An answer given, sent once the card has zoomed out. */
  const leaving = useRef<(() => void) | null>(null);

  const answer = useCallback((reply: Reply) => {
    const cur = open.current;
    if (!cur) return;
    open.current = null;
    let timer = 0;
    const send = () => {
      window.clearTimeout(timer);
      leaving.current = null;
      post({ id: cur.id, ...reply });
      setAsk((now) => (now === cur ? null : now));
      setClosing(false);
    };
    if (still()) return send();
    leaving.current = send;
    setClosing(true);
    timer = window.setTimeout(send, OUT_MS);
  }, []);

  useEffect(
    () =>
      onAsk((next) => {
        if (!kindOf(next.kind)) {
          post({ id: next.id, button: "cancel" });
          return;
        }
        if (open.current?.id === next.id) return;
        leaving.current?.();
        // The launcher asks one at a time: a new question means the old one is over.
        if (open.current) post({ id: open.current.id, button: "cancel" });
        open.current = next;
        setClosing(false);
        setAsk(next);
        // This window hides between questions and may have missed a change of the theme.
        window.__uefnPanelPush?.({ type: "appearance_changed" });
      }),
    [],
  );

  const Kind = ask ? kindOf(ask.kind) : undefined;
  if (!ask || !Kind || !ready) return null;
  return <Kind key={ask.id} ask={ask} closing={closing} answer={answer} />;
}
