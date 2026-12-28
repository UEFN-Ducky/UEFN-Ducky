// The question before a download under a publisher's own terms. Asked once per PC.
import type { SandboxTerms } from "../../types/panel";
import { ConfirmBox } from "./EngineBar";

interface TermsAskProps {
  terms: SandboxTerms;
  /** The button that asked: a no gives it the focus back. */
  from: Element | null;
  onAgree(): void;
  onCancel(): void;
}

export default function TermsAsk({ terms, from, onAgree, onCancel }: TermsAskProps) {
  const cancel = () => {
    onCancel();
    if (from instanceof HTMLElement) from.focus();
  };
  return (
    <ConfirmBox title="Do you agree to these terms?" confirmLabel="Agree and download" onConfirm={onAgree} onCancel={cancel}>
      {terms.text}{" "}
      <a href={terms.url} target="_blank" rel="noreferrer">
        {terms.url}
      </a>
    </ConfirmBox>
  );
}
