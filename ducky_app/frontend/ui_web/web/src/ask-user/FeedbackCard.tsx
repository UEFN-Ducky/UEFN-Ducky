/**
 * A bug, an idea or a note for the UEFN Ducky team, written by the person's ducky or by
 * themselves (/suggest, /bug, `ducky_feedback_card`). Every word can be changed, the ducky can
 * write it again, and only Send sends it: to the same form as Settings → Feedback.
 */
import { useEffect, useReducer, useRef, useState } from "react";

import { feedbackSendsText } from "../components/SetupRatingModal";
import { SWARM_CARD_EVENT } from "../components/tool-presenters/SwarmCard";
import { getApi } from "../hooks/usePanelApi";
import { Icons } from "../icons/Icons";
import type { MessageAuthorDto } from "../types/panel";
import { FEEDBACK_KINDS, feedbackPrompt, feedbackText } from "./feedback";
import type { AskUserAnswer, AskUserQuestion, AskUserResult, FeedbackDraft } from "./types";

type CardState = {
  draft: FeedbackDraft;
  wish: string;
  email: string;
  errors: boolean;
  log: boolean;
  more: boolean;
  writing: boolean;
  sending: boolean;
  error: string;
};

/** What stands on each open card: it outlives a switch to another chat and back. */
const cards = new WeakMap<AskUserQuestion, CardState>();

function cardOf(question: AskUserQuestion): CardState {
  const known = cards.get(question);
  if (known) return known;
  const { kind = "idea", title = "", message = "", writing = false } = question.feedback ?? {};
  const fresh: CardState = {
    draft: { kind, title, message }, wish: "", email: "", errors: false, log: false, more: false, writing, sending: false, error: "",
  };
  cards.set(question, fresh);
  return fresh;
}

type Props = {
  question: AskUserQuestion;
  author?: MessageAuthorDto;
  late?: boolean;
  onComplete: (result: AskUserResult) => void;
};

export default function FeedbackCard({ question, author, late = false, onComplete }: Props) {
  const [, redraw] = useReducer((n: number) => n + 1, 0);
  const [counts, setCounts] = useState<{ errors: number; log: number } | null>(null);
  const cardRef = useRef<HTMLFormElement>(null);
  const own = Boolean(question.feedback?.own);
  const { draft, wish, email, errors, log, more, writing, sending, error } = cardOf(question);
  const written = Boolean(draft.title.trim() || draft.message.trim());

  const set = (change: Partial<CardState>) => {
    cards.set(question, { ...cardOf(question), ...change });
    redraw();
  };
  const edit = (change: Partial<FeedbackDraft>) => set({ draft: { ...cardOf(question).draft, ...change }, error: "" });

  useEffect(() => {
    if (!more || counts) return;
    void getApi()?.get_log_counts?.()
      .then((c) => setCounts({ errors: Number(c?.errors) || 0, log: Number(c?.log) || 0 }))
      .catch(() => {});
  }, [more, counts]);

  const answer = (given: Partial<AskUserAnswer>, rest: Partial<AskUserResult> = {}) =>
    onComplete({
      ok: true,
      answers: { [question.id]: { selected: [], text: "", skipped: false, ...given } },
      skipped_all: false,
      ...rest,
    });

  const cancel = () => answer({ skipped: true }, { skipped_all: true, cancelled: true });

  const rewrite = () => {
    if (!own) {
      answer({ selected: ["rewrite"], text: wish.trim(), feedback: draft });
      return;
    }
    // This chat's own pane sends it, as a swarm card's button does.
    const text = feedbackPrompt(draft, wish);
    set({ writing: true, wish: "", error: "" });
    cardRef.current?.dispatchEvent(new CustomEvent(SWARM_CARD_EVENT, { detail: { text }, bubbles: true }));
  };

  const send = async () => {
    if (sending || !written) return;
    const api = getApi();
    if (!api?.submit_feedback) {
      set({ error: "Feedback isn't available in this build." });
      return;
    }
    set({ sending: true, error: "" });
    let failed = "";
    try {
      const out = await api.submit_feedback({
        message: feedbackText(draft),
        email: email.trim(),
        include_errors: errors,
        include_log: log,
      });
      if (!out?.ok) failed = String(out?.error || "Couldn't send it.");
    } catch (err) {
      failed = err instanceof Error ? err.message : "Couldn't send it.";
    }
    set({ sending: false, error: failed });
    if (!failed) answer({ selected: ["sent"], feedback: draft });
  };

  const logRow = (label: string, count: number | undefined, checked: boolean, change: (on: boolean) => void) => (
    <label className="feedback-card-check">
      <input type="checkbox" checked={checked} disabled={!count} onChange={(e) => change(e.target.checked)} />
      {label}
      {count === undefined ? "" : count ? ` (${count})` : " (empty)"}
    </label>
  );

  return (
    <form
      ref={cardRef}
      className="ask-user-body feedback-card"
      aria-label="Feedback for UEFN Ducky"
      onSubmit={(e) => {
        e.preventDefault();
        void send();
      }}
    >
      <div className="ask-user-top">
        <span className="ask-user-badge" aria-hidden="true">
          <Icons.Chat />
        </span>
        <span className="ask-user-heading">Feedback for UEFN Ducky</span>
        {own ? null : (
          <span className="ask-user-pause-hint">
            {late ? null : <Icons.Pause />}
            {late ? "Your ducky moved on" : `${author?.name?.trim() || "Your ducky"} waits`}
          </span>
        )}
        <button type="button" className="icon-btn ask-user-dismiss" aria-label="Close without sending" title="Close without sending" onClick={cancel}>
          <Icons.Close />
        </button>
      </div>

      <div className="feedback-card-kinds" role="radiogroup" aria-label="What it is">
        {FEEDBACK_KINDS.map(({ id, label }) => (
          <button
            key={id}
            type="button"
            role="radio"
            aria-checked={draft.kind === id}
            className={`feedback-card-kind${draft.kind === id ? " is-on" : ""}`}
            onClick={() => edit({ kind: id })}
          >
            {label}
          </button>
        ))}
      </div>
      <input
        className="settings-input feedback-card-title"
        aria-label="Title"
        placeholder={draft.kind === "bug" ? "What goes wrong, in a few words" : "Your idea in a few words"}
        maxLength={120}
        value={draft.title}
        onChange={(e) => edit({ title: e.target.value })}
      />
      <textarea
        className="settings-input feedback-card-message"
        aria-label="Message"
        placeholder={draft.kind === "bug" ? "What you did, what happened, and what should have happened" : "What should Ducky do, and what would it help you with?"}
        rows={6}
        maxLength={7000}
        value={draft.message}
        onChange={(e) => edit({ message: e.target.value })}
      />

      <div className="feedback-card-rewrite">
        <input
          className="settings-input"
          aria-label="What your ducky should change"
          placeholder={written ? "What to change, e.g. shorter" : "What it is about, or leave empty: your ducky takes it from this chat"}
          maxLength={500}
          value={wish}
          onChange={(e) => set({ wish: e.target.value })}
          onKeyDown={(e) => {
            if (e.key !== "Enter" || e.nativeEvent.isComposing) return;
            e.preventDefault();
            rewrite();
          }}
        />
        <button type="button" className="settings-btn" onClick={rewrite}>
          <Icons.Sparkles />
          {written ? "Rewrite" : "Write it for me"}
        </button>
      </div>
      {writing ? (
        <p className="feedback-card-note" role="status">
          Your ducky is writing it up. Its version replaces this one; you can also send this one now.
        </p>
      ) : null}

      <button type="button" className="feedback-card-more" aria-expanded={more} onClick={() => set({ more: !more })}>
        <Icons.ChevronRight />
        Add your email or logs
      </button>
      {more ? (
        <div className="feedback-card-extra">
          <input
            className="settings-input"
            type="email"
            aria-label="Email (optional)"
            placeholder="Your email, if you'd like a reply"
            autoComplete="email"
            value={email}
            onChange={(e) => set({ email: e.target.value })}
          />
          {logRow("Error log", counts?.errors, errors, (on) => set({ errors: on }))}
          {logRow("App log", counts?.log, log, (on) => set({ log: on }))}
        </div>
      ) : null}
      <p className="feedback-card-note">Only what you see here goes out. {feedbackSendsText()}</p>
      {error ? (
        <p className="ask-user-attach-error feedback-card-error" role="alert">
          {error}
        </p>
      ) : null}

      <div className="ask-user-footer">
        <div className="ask-user-footer-left" />
        <div className="ask-user-footer-right">
          <button type="button" className="settings-btn ask-user-cancel" onClick={cancel}>
            Cancel
          </button>
          <button type="submit" className="settings-btn modal-confirm-btn ask-user-submit" disabled={sending || !written}>
            {sending ? "Sending…" : "Send"}
          </button>
        </div>
      </div>
    </form>
  );
}
