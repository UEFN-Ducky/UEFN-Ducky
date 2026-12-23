/**
 * Shown once, right after the first-run setup is finished: "How was getting started?" with
 * 1–5 stars. Picking a star opens an optional suggestions box below it; under 5 stars it also
 * asks what could be better, with quick picks (optional too). Submit (enabled once a star is
 * picked) is the only way on, and it hands over to the welcome ducky.
 */
import { useEffect, useRef, useState, type KeyboardEvent } from "react";
import { createPortal } from "react-dom";

const WORDS = ["Pick 1 to 5 stars", "Not good", "Okay", "Good", "Great", "Loved it"];
export const SUGGESTION_MAX = 2000;

/** The `why` words `setup.rating` accepts; a word not on the counter's list is dropped. */
export type SetupRatingWhy = "ai" | "slow" | "steps" | "broke" | "other";

export const WHY_LABELS: Record<SetupRatingWhy, string> = {
  ai: "connecting an AI",
  slow: "slow",
  steps: "too many steps",
  broke: "something broke",
  other: "other",
};

const WHY_ORDER: SetupRatingWhy[] = ["ai", "slow", "steps", "broke", "other"];

/** The system feedback names: the backend sends that system's version with every message. */
export function systemName(agent: string = typeof navigator === "undefined" ? "" : navigator.userAgent): string {
  if (/Mac OS X|Macintosh/i.test(agent)) return "macOS";
  if (/Linux|X11/i.test(agent) && !/Android/i.test(agent)) return "Linux";
  return "Windows";
}

/** What goes with any feedback, said where it is sent (Settings → Support, the setup rating). */
export function feedbackSendsText(system: string = systemName()): string {
  return `Sent with your app version, ${system} version, memory use and how the last start went. Never your chats, files or folders.`;
}

/** The setup screens cover the header: this strip where it was still moves the window. */
export function SetupDragBand() {
  return (
    <div
      className="setup-wizard-drag drag-region"
      aria-hidden
      style={{ position: "absolute", top: 0, left: 0, right: 0, height: 40 }}
    />
  );
}

function Star({ on }: { on: boolean }) {
  return (
    <svg viewBox="0 0 24 24" width="32" height="32" aria-hidden>
      <path
        d="M12 2.8l2.8 5.7 6.3.9-4.6 4.4 1.1 6.2L12 17l-5.6 3 1.1-6.2-4.6-4.4 6.3-.9z"
        className={on ? "setup-rating-star is-on" : "setup-rating-star"}
      />
    </svg>
  );
}

export function SetupRatingModal({
  onSubmit,
}: {
  onSubmit: (stars: number, suggestion: string, why?: SetupRatingWhy) => void;
}) {
  const [stars, setStars] = useState(0);
  const [hover, setHover] = useState(0);
  const [suggestion, setSuggestion] = useState("");
  const [why, setWhy] = useState<SetupRatingWhy | null>(null);
  const group = useRef<HTMLDivElement>(null);
  const more = useRef<HTMLDivElement>(null);
  const shown = hover || stars;
  const picked = stars > 0;
  // A free word like "lag" can't be acted on; a pick says where to look. Full marks asks nothing.
  const askWhy = picked && stars < 5;

  useEffect(() => {
    group.current?.querySelector<HTMLButtonElement>("button")?.focus();
  }, []);

  // The suggestions box slides open under the stars the first time one is picked.
  useEffect(() => {
    if (picked) more.current?.scrollIntoView?.({ behavior: "smooth", block: "nearest" });
  }, [picked]);

  const onKey = (e: KeyboardEvent<HTMLDivElement>) => {
    const step = e.key === "ArrowRight" || e.key === "ArrowUp" ? 1 : e.key === "ArrowLeft" || e.key === "ArrowDown" ? -1 : 0;
    if (!step) return;
    e.preventDefault();
    const next = Math.max(1, Math.min(5, stars + step));
    setStars(next);
    group.current?.querySelectorAll<HTMLButtonElement>("button")[next - 1]?.focus();
  };

  return createPortal(
    <div className="setup-wizard-backdrop">
      <SetupDragBand />
      <section className="setup-wizard setup-rating no-drag" role="dialog" aria-modal="true" aria-labelledby="setup-rating-title">
        <div className="setup-rating-body">
          <img className="setup-rating-duck" src="./OnlineMCPIcon.png" alt="" draggable={false} />
          <h2 id="setup-rating-title">How was getting started?</h2>
          <p className="setup-wizard-lead">Rate the setup you just went through.</p>
          <div
            ref={group}
            className="setup-rating-stars"
            role="radiogroup"
            aria-label="Stars"
            onKeyDown={onKey}
            onMouseLeave={() => setHover(0)}
          >
            {[1, 2, 3, 4, 5].map((n) => (
              <button
                key={n}
                type="button"
                role="radio"
                aria-checked={stars === n}
                aria-label={`${n} star${n === 1 ? "" : "s"}`}
                tabIndex={stars === n || (!picked && n === 1) ? 0 : -1}
                className="setup-rating-btn"
                onMouseEnter={() => setHover(n)}
                onClick={() => setStars(n)}
              >
                <Star on={n <= shown} />
              </button>
            ))}
          </div>
          <p className="setup-rating-word" aria-live="polite">
            {shown ? `${shown} of 5 · ` : ""}
            {WORDS[shown]}
          </p>
          {picked && (
            <div ref={more} className="setup-rating-more">
              {askWhy && (
                <div className="setup-rating-why">
                  <p id="setup-rating-why-title">
                    What could be better? <span className="setup-rating-optional">Optional</span>
                  </p>
                  <div
                    className="setup-rating-why-picks"
                    role="group"
                    aria-labelledby="setup-rating-why-title"
                    style={{ display: "flex", flexWrap: "wrap", gap: 6, marginBottom: 12 }}
                  >
                    {WHY_ORDER.map((w) => (
                      <button
                        key={w}
                        type="button"
                        className={why === w ? "setup-wizard-btn setup-rating-why-pick is-primary" : "setup-wizard-btn setup-rating-why-pick"}
                        aria-pressed={why === w}
                        onClick={() => setWhy(why === w ? null : w)}
                      >
                        {WHY_LABELS[w][0]!.toUpperCase() + WHY_LABELS[w].slice(1)}
                      </button>
                    ))}
                  </div>
                </div>
              )}
              <label htmlFor="setup-rating-suggestion">
                Any suggestions? <span className="setup-rating-optional">Optional</span>
              </label>
              <textarea
                id="setup-rating-suggestion"
                className="setup-rating-text"
                rows={4}
                maxLength={SUGGESTION_MAX}
                placeholder="What would have made getting started better?"
                value={suggestion}
                onChange={(e) => setSuggestion(e.target.value)}
              />
              <p className="setup-rating-optional">{feedbackSendsText()}</p>
            </div>
          )}
        </div>
        <footer className="setup-wizard-foot">
          <span />
          <button
            type="button"
            className="setup-wizard-btn is-primary"
            disabled={!picked}
            title={picked ? undefined : "Pick 1 to 5 stars first"}
            onClick={() => picked && onSubmit(stars, suggestion.trim(), (askWhy && why) || undefined)}
          >
            Submit
          </button>
        </footer>
      </section>
    </div>,
    document.body,
  );
}
