/**
 * A key that starts and stops dictation in the chat you used last (Ctrl+Space, or what
 * Settings → Audio says; kept on this device, as the keyboard is).
 *
 * Every open chat has its own mic button, on screen or in a hidden tab, but the window has
 * one listener: it picks ONE chat, so a press never starts two microphones or a hidden one.
 */

import { useEffect, useRef, useSyncExternalStore, type RefObject } from "react";
import { isTextEditingContext } from "../navigation/useUndoShortcuts";

export type DictationShortcut = "ctrl+space" | "ctrl+shift+space" | "off";

export const DICTATION_SHORTCUT_OPTIONS: { value: DictationShortcut; label: string }[] = [
  { value: "ctrl+space", label: "Ctrl+Space" },
  { value: "ctrl+shift+space", label: "Ctrl+Shift+Space" },
  { value: "off", label: "Off" },
];

const STORE_KEY = "ducky.voice.dictationShortcut";
const listeners = new Set<() => void>();

/** Ctrl+Space turns a Chinese input method on and off: there the default leaves it alone. */
function defaultShortcut(): DictationShortcut {
  const languages = typeof navigator === "undefined" ? [] : (navigator.languages ?? []);
  return languages.some((language) => /^zh\b/i.test(language)) ? "ctrl+shift+space" : "ctrl+space";
}

export function getDictationShortcut(): DictationShortcut {
  let saved: string | null = null;
  try {
    saved = localStorage.getItem(STORE_KEY);
  } catch {
    /* storage blocked: the default */
  }
  return DICTATION_SHORTCUT_OPTIONS.find((option) => option.value === saved)?.value ?? defaultShortcut();
}

export function setDictationShortcut(value: DictationShortcut): void {
  try {
    localStorage.setItem(STORE_KEY, value);
  } catch {
    /* storage blocked: the default stays */
  }
  for (const changed of listeners) changed();
}

function subscribe(changed: () => void): () => void {
  listeners.add(changed);
  return () => listeners.delete(changed);
}

/** The shortcut as people read it, "" when it is off. */
export function useDictationShortcutLabel(): string {
  const value = useSyncExternalStore(subscribe, getDictationShortcut, getDictationShortcut);
  return value === "off" ? "" : DICTATION_SHORTCUT_OPTIONS.find((option) => option.value === value)!.label;
}

type Mic = {
  /** This chat's microphone is on (or starting): the next press stops it, wherever you are. */
  recording: boolean;
  /** What the mic button does; null while it is switched off. */
  press: (() => void) | null;
};
type Chat = { box: RefObject<HTMLElement | null>; mic: RefObject<Mic>; usedAt: number };

const chats = new Set<Chat>();
let uses = 0;

function paneOf(chat: Chat): Element | null {
  const box = chat.box.current;
  return box?.closest(".chat-pane-root") ?? box;
}

function onScreen(chat: Chat): boolean {
  const pane = paneOf(chat);
  if (!pane || pane.closest(".chat-pane-root--hidden, [inert]")) return false;
  return pane.checkVisibility?.({ visibilityProperty: true }) ?? true;
}

function chatAt(target: Element | null): Chat | undefined {
  return target ? [...chats].find((chat) => paneOf(chat)?.contains(target)) : undefined;
}

/** The one chat a press is for: the one recording, the one you are in, else the one on screen you used last. */
function pick(target: Element | null): Chat | undefined {
  const recording = [...chats].find((chat) => chat.mic.current.recording);
  if (recording) return recording;
  const here = chatAt(target);
  if (here) return here;
  const shown = [...chats].filter(onScreen).sort((a, b) => b.usedAt - a.usedAt);
  // None used yet: only a lone chat is meant for sure.
  return shown[0]?.usedAt || shown.length === 1 ? shown[0] : undefined;
}

function isShortcut(e: KeyboardEvent): boolean {
  if (e.code !== "Space" || !e.ctrlKey || e.altKey || e.metaKey) return false;
  const wanted = getDictationShortcut();
  return wanted !== "off" && e.shiftKey === (wanted === "ctrl+shift+space");
}

/** Keys that belong to somebody else: a terminal, a code editor, a dialog, a field outside the chats. */
function isTaken(target: Element | null): boolean {
  if (!target) return false;
  if (target.closest('.xterm, .monaco-editor, [aria-modal="true"]')) return true;
  return isTextEditingContext(target) && !chatAt(target);
}

function onKeyDown(e: KeyboardEvent): void {
  // While an input method composes, the key is its own (Chromium reports 229 for it).
  if (e.defaultPrevented || e.isComposing || e.keyCode === 229 || !isShortcut(e)) return;
  const target = e.target instanceof Element ? e.target : null;
  if (isTaken(target)) return;
  const press = pick(target)?.mic.current.press;
  if (!press) return;
  e.preventDefault();
  if (!e.repeat) press();
}

function onUse(e: Event): void {
  const chat = chatAt(e.target instanceof Element ? e.target : null);
  if (chat) chat.usedAt = ++uses;
}

function join(chat: Chat): () => void {
  if (!chats.size) {
    window.addEventListener("keydown", onKeyDown);
    window.addEventListener("pointerdown", onUse, true);
    window.addEventListener("focusin", onUse, true);
  }
  chats.add(chat);
  return () => {
    chats.delete(chat);
    if (chats.size) return;
    window.removeEventListener("keydown", onKeyDown);
    window.removeEventListener("pointerdown", onUse, true);
    window.removeEventListener("focusin", onUse, true);
  };
}

/** Put this chat's mic on the shortcut; `box` is any element inside the chat. */
export function useDictationShortcut(box: RefObject<HTMLElement | null>, mic: Mic): void {
  const latest = useRef(mic);
  latest.current = mic;
  useEffect(() => join({ box, mic: latest, usedAt: 0 }), [box]);
}
