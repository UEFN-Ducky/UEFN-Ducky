import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";

import type { SavedTurn } from "../hooks/useChatTurnIndex";
import type { ChatTurn } from "../utils/chatMessageGroups";
import {
  flattenPeekText,
  indexAtOffset,
  peekLinesForTurn,
  peekTickLayout,
  turnOffsetsFromChunkHeights,
} from "../utils/chatScrollPeek";

/** Dot pitch: 8px dots with a 4px clear gap. Multiples of 4px stay on whole device pixels
 *  at 100% / 125% / 150% / 200% scaling, so each dot rasterizes as a circle, not an oval. */
const TICK_GAP = 12;
/** Room above the first and below the last dot that still belongs to them. */
const TICK_PAD = 8;
/** The strip stays this far from the pane's top and bottom. */
const EDGE_PX = 24;
/** Half the tallest card: beside the first or last dot it still fits in the pane. */
const CARD_HALF_PX = 84;
const snap4 = (v: number) => Math.round(v / 4) * 4;
/** Time to cross from the dots to the card before it closes. */
const CLOSE_DELAY_MS = 250;
/** Wheel travel that moves a strip too long for the pane by one dot. */
const WHEEL_PX_PER_DOT = 24;
const NONE: readonly SavedTurn[] = [];

/** One message the person sent. `turn` is null while its rows aren't loaded. */
type Dot = { rowId: string; text: string; turn: ChatTurn | null };

interface ConversationScrollPeekProps {
  turns: ChatTurn[];
  /** The person's messages above the loaded turns. */
  earlier?: readonly SavedTurn[];
  chunkHeights: readonly number[];
  turnsPerChunk: number;
  scroller: HTMLElement | null;
  /** Bump when measured heights change so offsets recompute. */
  heightsTick: number;
  /** Go to the message with this row id, loading up to it first when needed. */
  onJump: (rowId: string) => void;
}

/**
 * Codex-style conversation peek: a dot at the left edge for every message the person sent,
 * from the chat's first one on, + a floating snippet. Always there, however short the chat.
 * Card opens only while the pointer is on the tick strip — never on scroll.
 */
export function ConversationScrollPeek({
  turns,
  earlier = NONE,
  chunkHeights,
  turnsPerChunk,
  scroller,
  heightsTick,
  onJump,
}: ConversationScrollPeekProps) {
  const rootRef = useRef<HTMLDivElement>(null);
  const trackRef = useRef<HTMLDivElement>(null);
  const floatRef = useRef<HTMLDivElement>(null);
  const closeTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [open, setOpen] = useState(false);
  const [index, setIndex] = useState(0);
  const [anchorY, setAnchorY] = useState(0);
  const [trackH, setTrackH] = useState(480);
  const [current, setCurrent] = useState(0);
  /** Where the strip starts while the pointer is on it; else it follows the reader. */
  const [heldFirst, setHeldFirst] = useState<number | null>(null);

  const dots = useMemo<Dot[]>(
    () => [
      ...earlier.map((one) => ({ rowId: String(one.id), text: one.text, turn: null })),
      ...turns.flatMap((turn) =>
        turn.query ? [{ rowId: turn.query.id, text: turn.query.kind === "bubble" ? turn.query.text : "", turn }] : [],
      ),
    ],
    [earlier, turns],
  );

  const layout = useMemo(() => {
    const room = Math.max(TICK_GAP, trackH - 2 * (EDGE_PX + TICK_PAD));
    const fits = Math.floor(room / TICK_GAP) + 1;
    const fit = peekTickLayout(dots.length, room, TICK_GAP, heldFirst ?? current - Math.floor(fits / 2));
    return { ...fit, start: fit.start + (trackH - room) / 2 };
  }, [dots.length, trackH, heldFirst, current]);
  const layoutRef = useRef(layout);
  layoutRef.current = layout;

  // The dot of the message the reader is at.
  const offsets = useMemo(
    () => turnOffsetsFromChunkHeights(chunkHeights, turnsPerChunk, turns.length),
    // heightsTick is the signal that chunkHeights contents changed (same array ref).
    [chunkHeights, turnsPerChunk, turns, heightsTick],
  );
  useEffect(() => {
    if (!scroller) return;
    let frame = 0;
    const read = () => {
      frame = 0;
      if (scroller.clientHeight <= 0) return;
      const atEnd = scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < 24;
      const at = atEnd ? turns.length - 1 : indexAtOffset(offsets, scroller.scrollTop + scroller.clientHeight / 3);
      let asked = 0;
      for (let i = 0; i <= at; i++) if (turns[i].query) asked++;
      setCurrent(Math.max(0, earlier.length + asked - 1));
    };
    const onScroll = () => {
      if (!frame) frame = requestAnimationFrame(read);
    };
    read();
    scroller.addEventListener("scroll", onScroll, { passive: true });
    return () => {
      scroller.removeEventListener("scroll", onScroll);
      if (frame) cancelAnimationFrame(frame);
    };
  }, [scroller, offsets, turns, earlier.length]);

  const cancelClose = useCallback(() => {
    if (closeTimer.current) clearTimeout(closeTimer.current);
    closeTimer.current = null;
  }, []);

  const close = useCallback(() => {
    cancelClose();
    setOpen(false);
    setHeldFirst(null);
  }, [cancelClose]);

  const scheduleClose = useCallback(() => {
    cancelClose();
    closeTimer.current = setTimeout(close, CLOSE_DELAY_MS);
  }, [cancelClose, close]);

  useEffect(() => cancelClose, [cancelClose]);

  /** The dot under the pointer, with the strip starting at `first`. */
  const slotAt = useCallback((clientY: number): number => {
    const { shown, stackH } = layoutRef.current;
    const box = trackRef.current?.getBoundingClientRect();
    if (!box || shown === 0) return -1;
    const y = ((clientY - box.top) / Math.max(1, box.height)) * (stackH + 2 * TICK_PAD);
    return Math.min(shown - 1, Math.max(0, Math.round((y - TICK_PAD) / TICK_GAP)));
  }, []);

  const point = useCallback(
    (clientY: number, first = layoutRef.current.first): number => {
      const slot = slotAt(clientY);
      if (slot < 0) return -1;
      cancelClose();
      const h = rootRef.current?.clientHeight ?? 0;
      const y = layoutRef.current.start + slot * TICK_GAP;
      setHeldFirst(first);
      setIndex(first + slot);
      setAnchorY(h > 0 ? Math.min(h - CARD_HALF_PX, Math.max(CARD_HALF_PX, y)) : y);
      setOpen(true);
      return first + slot;
    },
    [slotAt, cancelClose],
  );

  // More dots than fit: the wheel over them moves the strip (React's own wheel listener is
  // passive, so the page under it can't be kept still from there).
  const hasDots = dots.length > 0;
  useEffect(() => {
    const track = trackRef.current;
    if (!track) return;
    let travel = 0;
    const onWheel = (event: WheelEvent) => {
      const { first, maxFirst } = layoutRef.current;
      if (event.ctrlKey || maxFirst === 0) return;
      event.preventDefault();
      travel += event.deltaMode === 0 ? event.deltaY : event.deltaY * WHEEL_PX_PER_DOT;
      const steps = Math.trunc(travel / WHEEL_PX_PER_DOT);
      if (!steps) return;
      travel -= steps * WHEEL_PX_PER_DOT;
      point(event.clientY, Math.min(maxFirst, Math.max(0, first + steps)));
    };
    track.addEventListener("wheel", onWheel, { passive: false });
    return () => track.removeEventListener("wheel", onWheel);
  }, [hasDots, point]);

  useLayoutEffect(() => {
    const root = rootRef.current;
    if (!root) return;
    const read = () => setTrackH(root.clientHeight);
    read();
    let ro: ResizeObserver | undefined;
    if (typeof ResizeObserver !== "undefined") {
      ro = new ResizeObserver(read);
      ro.observe(root);
    }
    return () => ro?.disconnect();
  }, [hasDots]);

  // A press anywhere else, or Escape, closes the card (a click on a tick opened it and the
  // pointer leaving the strip was the only way out).
  useEffect(() => {
    if (!open) return;
    const onPress = (e: PointerEvent) => {
      const target = e.target as Node;
      if (!trackRef.current?.contains(target) && !floatRef.current?.contains(target)) close();
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") close();
    };
    document.addEventListener("pointerdown", onPress, true);
    document.addEventListener("keydown", onKey, true);
    return () => {
      document.removeEventListener("pointerdown", onPress, true);
      document.removeEventListener("keydown", onKey, true);
    };
  }, [open, close]);

  if (!hasDots) return null;

  const dot = dots[index];
  const lines = dot?.turn ? peekLinesForTurn(dot.turn) : { query: flattenPeekText(dot?.text ?? ""), reply: "", more: "" };
  const showCard = open && !!dot;
  const last = layout.first + layout.shown - 1;

  return (
    <div
      ref={rootRef}
      className={`chat-scroll-peek${showCard ? " is-open" : ""}`}
      data-chat-scroll-peek
      aria-hidden={!showCard}
    >
      <div
        ref={trackRef}
        className="chat-scroll-peek-track"
        data-chat-scroll-peek-track
        style={{ top: snap4(layout.start - TICK_PAD), height: layout.stackH + 2 * TICK_PAD }}
        onPointerEnter={(e) => point(e.clientY)}
        onPointerMove={(e) => point(e.clientY)}
        onPointerLeave={scheduleClose}
        onClick={(e) => {
          const at = point(e.clientY);
          if (dots[at]) onJump(dots[at].rowId);
        }}
      >
        {dots.slice(layout.first, last + 1).map((one, slot) => {
          const i = layout.first + slot;
          const more = (slot === 0 && i > 0) || (i === last && i < dots.length - 1);
          return (
            <span
              key={one.rowId}
              className={`chat-scroll-peek-tick${i === index && open ? " is-active" : ""}${i === current ? " is-current" : ""}${more ? " has-more" : ""}`}
              style={{ top: TICK_PAD + slot * TICK_GAP }}
            />
          );
        })}
      </div>
      {showCard ? (
        <div
          ref={floatRef}
          className="chat-scroll-peek-float"
          style={{ ["--peek-y" as string]: `${anchorY}px` }}
          data-chat-scroll-peek-card
        >
          <div
            className="chat-scroll-peek-card"
            onPointerEnter={cancelClose}
            onPointerLeave={scheduleClose}
            onClick={() => onJump(dot.rowId)}
          >
            {lines.query ? <div className="chat-scroll-peek-query">{lines.query}</div> : null}
            {lines.reply ? <div className="chat-scroll-peek-reply">{lines.reply}</div> : null}
            {lines.more ? <div className="chat-scroll-peek-more">{lines.more}</div> : null}
            <div className="chat-scroll-peek-more">
              {index + 1} of {dots.length}
            </div>
          </div>
        </div>
      ) : null}
    </div>
  );
}
