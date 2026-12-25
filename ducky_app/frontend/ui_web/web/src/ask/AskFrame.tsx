import { useEffect, useId, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { ModalActions } from "../components/Modal";
import { useFocusTrap } from "../hooks/useFocusTrap";
import type { KindProps, Reply } from "./askHost";
import { useReportSize } from "./useReportSize";

interface AskFrameProps extends Pick<KindProps, "closing" | "answer"> {
  icon?: ReactNode;
  title: ReactNode;
  children?: ReactNode;
  ok: string;
  /** Empty: no such button (an alert). */
  cancel?: string;
  extra?: string;
  danger?: boolean;
  /** The button Enter presses. "cancel" where a key held down on a page must not say yes. */
  marked?: "ok" | "cancel";
  /** Label of the switch above the buttons; its state goes back as `remember`. */
  remember?: string;
  /** What goes back with OK besides the button. */
  values?: () => Partial<Reply>;
}

/** Ducky's dialog as a whole page: the card fills the launcher's small window. */
export function AskFrame({
  closing, answer, icon, title, children, ok, cancel = "Cancel", extra = "", danger = false, marked = "ok", remember, values,
}: AskFrameProps) {
  const card = useRef<HTMLDivElement>(null);
  const [on, setOn] = useState(false);
  const titleId = useId();
  const bodyId = useId();
  const press = (button: Reply["button"]) =>
    answer({ button, ...(remember ? { remember: on } : {}), ...(button === "ok" ? values?.() : {}) });

  useReportSize(card);
  useFocusTrap(card, true, { onEscape: () => press("cancel") });
  // After the trap, which takes the first button.
  useEffect(() => {
    const field = card.current?.querySelector<HTMLInputElement>("input");
    if (field) {
      field.focus();
      field.select();
      return;
    }
    const button = marked === "ok" ? ".modal-confirm-btn" : ".modal-actions-row button";
    card.current?.querySelector<HTMLButtonElement>(button)?.focus();
  }, [marked]);

  const onKeyDown = (e: KeyboardEvent) => {
    if (e.key !== "Enter" || e.nativeEvent.isComposing) return;
    // A button in the row presses itself; a key still held down from the page presses nothing.
    if (!e.repeat && (e.target as Element).closest(".modal-actions-row")) return;
    e.preventDefault();
    if (!e.repeat) press(marked);
  };

  return (
    <div
      ref={card}
      className={`modal-panel ask-card${closing ? " menu-pop is-closing" : ""}`}
      role="alertdialog"
      aria-modal="true"
      aria-labelledby={titleId}
      aria-describedby={children ? bodyId : undefined}
      onKeyDown={onKeyDown}
    >
      <div className="modal-header ask-header">
        {icon ? <span className="ask-icon" aria-hidden="true">{icon}</span> : null}
        <h2 className="modal-title ask-title" id={titleId}>{title}</h2>
      </div>
      {children ? <div className="modal-body ask-body" id={bodyId}>{children}</div> : null}
      <div className="modal-footer ask-footer">
        {remember ? (
          <button type="button" role="switch" aria-checked={on} className={`ask-switch${on ? " is-on" : ""}`} onClick={() => setOn(!on)}>
            <span className="ask-switch-track" aria-hidden="true"><span /></span>
            {remember}
          </button>
        ) : null}
        <ModalActions
          onCancel={() => press("cancel")}
          onConfirm={() => press("ok")}
          onExtra={() => press("extra")}
          confirmLabel={ok}
          cancelLabel={cancel}
          extraLabel={extra}
          hideCancel={!cancel}
          danger={danger}
        />
      </div>
    </div>
  );
}
