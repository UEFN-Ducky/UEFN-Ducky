// The selected sandbox's operating system (OS14): this PC's own, or a Linux distribution in Ducky's VM.
import { useEffect, useId, useRef, useState, type KeyboardEvent } from "react";
import { rovingIndex } from "./pageContract";
import { refused, type Refused } from "./sandboxApi";

/** Feature → the backend's sentence; a feature it offers has no key. */
export type Later = Partial<Record<"os" | "stacks" | "kube" | "cluster", string>>;

export interface SandboxOsInfo {
  /** "" = this PC. */
  os: string;
  choices: { id: string; label: string }[];
  pc: string;
  vm_ready: boolean;
  /** Set while this Ducky leaves a Linux OS out: its one sentence (with the way back when one is saved). */
  note?: string;
  not_in_this_version?: Later;
}

const PC_NAMES: Record<string, string> = { windows: "Windows", macos: "macOS", linux: "Linux" };
export const OS_HELP = "Linux runs in Ducky's Linux VM. Files in work stay; programs installed in the old one are gone. It applies to the next command.";
export const VM_NOT_READY = "Ducky's Linux VM isn't set up on this PC yet.";

/** The calls this component makes; its adapter stands in sandboxApi.ts (`makeOsPickerApi`), bound to
 *  one chat. The picker reads again when the object changes: keep one per chat. */
export interface OsPickerApi {
  get(): Promise<({ ok: true } & SandboxOsInfo) | Refused>;
  set(os: string): Promise<{ ok: true; os: string } | Refused>;
}

/** A machine a deleted chat left: it holds saved data, or nobody could tell. */
export interface LeftMachine {
  chat_id: string;
  title: string;
  volumes: string[];
  why: string;
}

export interface OwnMachineInfo {
  own: boolean;
  /** What a machine of its own means on this PC, in the backend's words (Windows shares one kernel). */
  text: string;
  left: LeftMachine[];
}

type OwnMachineAnswer = Promise<({ ok: true } & OwnMachineInfo) | Refused>;

/** `sandbox_own_machine(action, chat_id, own)`, bound to one chat like OsPickerApi. */
export interface OwnMachineApi {
  get(): OwnMachineAnswer;
  set(own: boolean): OwnMachineAnswer;
  /** Another chat's: one that was deleted and left its machine. */
  remove(chatId: string): Promise<{ ok: true } | Refused>;
}

const words = (r: Refused) => [r.error ?? "Nothing was changed.", r.fix].filter(Boolean).join(" ");

/** One switch: this sandbox's own Linux machine instead of the shared one. */
function OwnMachine({ api }: { api: OwnMachineApi }) {
  const [info, setInfo] = useState<OwnMachineInfo | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [asking, setAsking] = useState("");
  const helpId = useId();

  useEffect(() => {
    let live = true;
    void api.get().then(
      (r) => {
        if (!live) return;
        if (!refused(r)) return setInfo(r);
        // A Ducky without it shows no switch.
        if (r.code !== "unsupported") setError(words(r));
      },
      () => live && setError("Couldn't read whether this sandbox has its own machine."),
    );
    return () => void (live = false);
  }, [api]);

  const run = async <T,>(call: () => Promise<T | Refused>, done: (r: T) => void) => {
    setBusy(true);
    setError("");
    try {
      const r = await call();
      if (refused(r)) setError(words(r));
      else done(r as T);
    } catch (e) {
      setError((e as Error).message || "Nothing was changed.");
    } finally {
      setBusy(false);
    }
  };
  const remove = (gone: LeftMachine) =>
    run(() => api.remove(gone.chat_id), () => {
      setAsking("");
      setInfo((now) => now && { ...now, left: now.left.filter((m) => m.chat_id !== gone.chat_id) });
    });

  if (!info) return error ? <p className="sandbox-tab__os-error" role="alert">{error}</p> : null;
  return (
    <div>
      <label>
        <input type="checkbox" role="switch" checked={info.own} disabled={busy} aria-describedby={helpId}
          onChange={() => void run(() => api.set(!info.own), setInfo)} />{" "}
        Own machine
      </label>
      <p id={helpId} className="sandbox-tab__muted">{info.text}</p>
      {error ? <span className="sandbox-tab__os-error" role="alert">{error}</span> : null}
      {info.left.map((m) => (
        <p key={m.chat_id} className="sandbox-tab__muted">
          The machine of the deleted chat {m.title || m.chat_id} is still there: {m.volumes.length ? `it holds ${m.volumes.join(", ")}` : m.why}.{" "}
          {asking === m.chat_id ? (
            <>
              Its data is gone for good then.{" "}
              <button type="button" className="sandbox-tab__back" disabled={busy} onClick={() => void remove(m)}>Remove it with its data</button>{" "}
              <button type="button" className="sandbox-tab__back" onClick={() => setAsking("")}>Keep it</button>
            </>
          ) : (
            <button type="button" className="sandbox-tab__back" disabled={busy} onClick={() => setAsking(m.chat_id)}>Remove</button>
          )}
        </p>
      ))}
    </div>
  );
}

export default function OsPicker({ api, own, setUpVm }: { api: OsPickerApi; own?: OwnMachineApi; setUpVm?: () => Promise<unknown> }) {
  const [info, setInfo] = useState<SandboxOsInfo | null>(null);
  const [value, setValue] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [reloads, setReloads] = useState(0);
  const helpId = useId();
  const chips = useRef<(HTMLButtonElement | null)[]>([]);

  useEffect(() => {
    let live = true;
    void api.get().then(
      (r) => {
        if (!live) return;
        // A Ducky without the picker (unsupported) shows nothing rather than an error.
        if (refused(r)) return setError(r.code === "unsupported" ? "" : r.error ?? "Couldn't read the sandbox's OS.");
        setInfo(r);
        setValue(r.os);
      },
      () => live && setError("Couldn't read the sandbox's OS."),
    );
    return () => void (live = false);
  }, [api, reloads]);

  const change = async (next: string) => {
    setValue(next);
    setError("");
    setBusy(true);
    let r: { ok: true; os: string } | Refused;
    try {
      r = await api.set(next);
    } catch (e) {
      r = { ok: false, error: (e as Error).message || "The OS wasn't changed." };
    } finally {
      // A call that threw used to leave the picker greyed out for good.
      setBusy(false);
    }
    if (refused(r)) {
      setError(r.error ?? "The OS wasn't changed.");
      setValue(info?.os ?? ""); // back to the saved value
      return;
    }
    setReloads((n) => n + 1);
  };

  if (!info) return error ? <p className="sandbox-tab__os-error" role="alert">{error}</p> : null;
  // A Linux OS is not in this version: no picker. A sandbox an earlier version set to Linux
  // shows the sentence and its one way on, back to this PC.
  if (info.note) {
    if (!info.os) return null;
    return (
      <div className="sandbox-tab__os">
        <p className="sandbox-tab__muted" role="status">{info.note}</p>
        <button type="button" className="sandbox-tab__back" disabled={busy} onClick={() => void change("")}>Switch back to this PC</button>
        {error ? <span className="sandbox-tab__os-error" role="alert">{error}</span> : null}
      </div>
    );
  }
  const options = [{ id: "", label: `This PC (${PC_NAMES[info.pc] ?? info.pc})` }, ...info.choices];
  const tabStop = Math.max(0, options.findIndex((o) => o.id === value));
  // Arrows only move: choosing drops the old system's programs, so it takes a press (Enter, Space or a click).
  const onKey = (e: KeyboardEvent, index: number) => {
    const next = rovingIndex(e.key, index, options.length);
    if (next === null) return;
    e.preventDefault();
    chips.current[next]?.focus();
  };
  return (
    <div className="sandbox-tab__os">
      <b aria-hidden="true">Operating system</b>
      <span role="radiogroup" aria-label="Operating system" aria-describedby={helpId} style={{ display: "inline-flex", flexWrap: "wrap", gap: 6 }}>
        {options.map((o, i) => (
          <button key={o.id} ref={(el) => void (chips.current[i] = el)} type="button" role="radio" aria-checked={value === o.id}
            tabIndex={i === tabStop ? 0 : -1} disabled={busy} className={`sandbox-tab__filter${value === o.id ? " is-active" : ""}`}
            onKeyDown={(e) => onKey(e, i)} onClick={() => void (value !== o.id && change(o.id))}>
            {o.label}
          </button>
        ))}
      </span>
      {error ? <span className="sandbox-tab__os-error" role="alert">{error}</span> : null}
      <p id={helpId} className="sandbox-tab__muted">{OS_HELP}</p>
      {info.vm_ready ? null : (
        <p className="sandbox-tab__muted">
          {VM_NOT_READY}{" "}
          {setUpVm ? (
            <button type="button" className="sandbox-tab__back"
              onClick={() => void setUpVm().then(() => setReloads((n) => n + 1), (e: Error) => setError(e.message))}>
              Set up the Linux VM
            </button>
          ) : null}
        </p>
      )}
      {own ? <OwnMachine api={own} /> : null}
    </div>
  );
}
