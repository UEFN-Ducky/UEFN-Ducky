import { useLayoutEffect, useRef, useState } from "react";

import { ContextMenu, type ContextMenuItem } from "../ContextMenu";
import { useMenuPop } from "../DropdownPanel";
import { Icons } from "../../icons/Icons";

interface EditorTabBarMenuProps {
  hasDirtyTabs: boolean;
  groupLocked?: boolean;
  onSaveAll?: () => void;
  onCloseAll?: () => void;
  onCloseSaved?: () => void;
  onToggleGroupLock?: () => void;
}

/** The tab bar's actions, also on a right-click beside a focus window's tabs (FocusHeaderBar). */
export function editorTabBarItems({
  hasDirtyTabs,
  groupLocked = false,
  onSaveAll,
  onCloseAll,
  onCloseSaved,
  onToggleGroupLock,
}: EditorTabBarMenuProps): ContextMenuItem[] {
  return [
    {
      id: "save-all",
      label: "Save All",
      disabled: !hasDirtyTabs || !onSaveAll,
      onClick: onSaveAll,
    },
    { id: "sep-1", label: "", separator: true },
    {
      id: "close-all",
      label: "Close All",
      onClick: onCloseAll,
    },
    {
      id: "close-saved",
      label: "Close Saved",
      onClick: onCloseSaved,
    },
    { id: "sep-2", label: "", separator: true },
    {
      id: "lock-group",
      label: "Lock Group",
      checked: groupLocked,
      keepOpen: true,
      disabled: !onToggleGroupLock,
      onClick: onToggleGroupLock,
    },
  ];
}

export function EditorTabBarMenu({
  hasDirtyTabs,
  groupLocked = false,
  onSaveAll,
  onCloseAll,
  onCloseSaved,
  onToggleGroupLock,
}: EditorTabBarMenuProps) {
  const [open, setOpen] = useState(false);
  const [menuPos, setMenuPos] = useState<{ x: number; y: number; from: { x: number; y: number } } | null>(null);
  const buttonRef = useRef<HTMLButtonElement>(null);
  const pop = useMenuPop(open);

  // Closing keeps the last spot so the menu zooms back into the button.
  useLayoutEffect(() => {
    if (!open || !buttonRef.current) return;
    const rect = buttonRef.current.getBoundingClientRect();
    const panelW = 220;
    let left = rect.right - panelW;
    if (left < 8) left = 8;
    setMenuPos({ x: left, y: rect.bottom + 4, from: { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 } });
  }, [open]);

  const items = editorTabBarItems({ hasDirtyTabs, groupLocked, onSaveAll, onCloseAll, onCloseSaved, onToggleGroupLock });

  return (
    <>
      <button
        ref={buttonRef}
        type="button"
        className={`icon-btn no-drag editor-tab-bar-menu-btn${groupLocked ? " is-locked" : ""}`}
        title="Tab actions"
        aria-label="Tab actions"
        aria-haspopup="menu"
        aria-expanded={open}
        onClick={(e) => {
          e.stopPropagation();
          setOpen((prev) => !prev);
        }}
      >
        {groupLocked ? <Icons.Lock /> : <Icons.MoreHorizontal />}
      </button>
      {pop.mounted && menuPos ? (
        <ContextMenu x={menuPos.x} y={menuPos.y} from={menuPos.from} items={items} onClose={() => setOpen(false)} closing={pop.closing} />
      ) : null}
    </>
  );
}
