import type { ReactNode } from "react";
import { Icons } from "../icons/Icons";

export type SelectionAction = {
  id: string;
  label: string;
  title?: string;
  danger?: boolean;
  /** Shown instead of the label; the label stays the button's name and tooltip. */
  icon?: ReactNode;
  onClick: () => void;
};

/** "N selected · actions · ✕" on one row at the bottom of a tree, for touch where there is no right-click. */
export function SelectionActionBar({
  count,
  actions,
  onClear,
}: {
  count: number;
  actions: SelectionAction[];
  onClear: () => void;
}) {
  return (
    <div className="selection-action-bar" role="toolbar" aria-label="Selection actions">
      <span className="selection-action-bar-count">{`${count} selected`}</span>
      {actions.map((action) => (
        <button
          key={action.id}
          type="button"
          className={`selection-action-bar-btn${action.icon ? " is-icon" : ""}${action.danger ? " is-danger" : ""}`}
          title={action.title ?? action.label}
          aria-label={action.icon ? action.label : undefined}
          onClick={action.onClick}
        >
          {action.icon ?? action.label}
        </button>
      ))}
      <button
        type="button"
        className="icon-btn selection-action-bar-clear"
        aria-label="Clear selection"
        title="Clear selection"
        onClick={onClear}
      >
        <Icons.Close />
      </button>
    </div>
  );
}
