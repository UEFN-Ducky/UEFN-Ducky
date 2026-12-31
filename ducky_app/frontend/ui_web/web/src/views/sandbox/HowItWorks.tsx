// How sandboxes work, in one line of pictures with this PC's own numbers in it: a chat, its
// sandbox, where things run, and how to open them. Closed once, it stays closed until asked for.
import { useCallback, useState, type ReactNode } from "react";
import { Icons } from "../../icons/Icons";

const KEY = "ducky.sandbox.howItWorks";

/** Whether the picture is shown: until it is closed, and again after its button. */
export function useHowItWorks(): [boolean, (on: boolean) => void] {
  const [on, setOn] = useState(() => {
    try {
      return window.localStorage.getItem(KEY) !== "0";
    } catch {
      return true;
    }
  });
  const set = useCallback((next: boolean) => {
    setOn(next);
    try {
      window.localStorage.setItem(KEY, next ? "1" : "0");
    } catch {
      /* private mode */
    }
  }, []);
  return [on, set];
}

export interface HowItWorksProps {
  /** Chats that have a sandbox. */
  chats: number;
  /** Apps and containers that run now. */
  apps: number;
  containers: number;
  /** The first open port, to show what an address looks like. */
  port?: number;
  /** Not on Linux: there containers need no machine of their own. */
  vm: boolean;
  /** None: it is the empty tab's own content. */
  onClose?: () => void;
}

function Step({ icon, title, now, children }: { icon: keyof typeof Icons; title: string; now?: string; children: ReactNode }) {
  const Icon = Icons[icon];
  return (
    <li className="sandbox-how__step">
      <span className="sandbox-how__icon" aria-hidden="true"><Icon /></span>
      <span className="sandbox-how__title">{title}{now ? <span className="sandbox-how__now">{now}</span> : null}</span>
      <span className="sandbox-how__text">{children}</span>
    </li>
  );
}

export function HowItWorks({ chats, apps, containers, port, vm, onClose }: HowItWorksProps) {
  return (
    <section className="sandbox-how" aria-label="How sandboxes work">
      <ol className="sandbox-how__steps">
        <Step icon="Chat" title="A chat tries something" now={chats ? `${chats} so far` : undefined}>
          It installs, builds or runs code to see if it works.
        </Step>
        <Step icon="Shield" title="It gets a sandbox">
          A walled folder of its own. Your projects and files stay out of reach.
        </Step>
        <Step icon="Layers" title="Things run in there" now={apps + containers ? `${apps + containers} now` : undefined}>
          Apps on this PC, containers in {vm ? "Ducky's Linux VM" : "their own walls"}.
        </Step>
        <Step icon="Globe" title="You open them here" now={port ? `:${port}` : undefined}>
          Click a port to see it. Clear a sandbox and all of it is gone.
        </Step>
      </ol>
      {onClose ? (
        <button type="button" className="icon-btn" title="Close" aria-label="Close how sandboxes work" onClick={onClose}><Icons.Close /></button>
      ) : null}
    </section>
  );
}
