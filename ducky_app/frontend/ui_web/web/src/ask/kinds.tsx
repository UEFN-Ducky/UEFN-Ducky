import { useRef, type ComponentType, type ReactNode } from "react";
import { Icons } from "../icons/Icons";
import { AskFrame } from "./AskFrame";
import { linesOf, plainName, shortName, textOf, type Ask, type KindProps } from "./askHost";
import { AskIcons } from "./askIcons";
import { AskMenu } from "./AskMenu";

const STOP_ASKING = "Stop this page from asking";

/** The whole address: cutting it would let a long one hide its real end. */
function Site({ ask }: { ask: Ask }) {
  return <bdi>{plainName(ask.site) || "This page"}</bdi>;
}

function Lines({ rows }: { rows: string[] }) {
  return rows.map((row, i) => <p key={i}>{row}</p>);
}

function Rights({ intro, rights }: { intro: string; rights: string[] }) {
  return (
    <>
      <p>{intro}</p>
      <ul className="ask-list">
        {rights.map((right, i) => <li key={i}>{right}</li>)}
      </ul>
    </>
  );
}

/** Only a picture that came with the question: nothing is fetched for a stranger's extension. */
function extensionIcon(ask: Ask): ReactNode {
  const src = textOf(ask.icon);
  return src.startsWith("data:image/") ? <img src={src} alt="" /> : <Icons.Puzzle />;
}

function ExtensionName({ ask }: { ask: Ask }) {
  return <>“<bdi>{shortName(ask.name) || "Extension"}</bdi>”</>;
}

function ExtensionAdd({ ask, ...rest }: KindProps) {
  const rights = linesOf(ask.rights);
  return (
    <AskFrame {...rest} icon={extensionIcon(ask)} title={<>Add <ExtensionName ask={ask} /> to the Browser?</>} ok="Add extension" marked="cancel">
      {rights.length ? <Rights intro="It can:" rights={rights} /> : <p>It asks for no special rights.</p>}
      <Lines rows={linesOf(ask.lines)} />
    </AskFrame>
  );
}

function ExtensionRemove({ ask, ...rest }: KindProps) {
  const lines = linesOf(ask.lines);
  return (
    <AskFrame {...rest} icon={extensionIcon(ask)} title={<>Remove <ExtensionName ask={ask} /> from the Browser?</>} ok="Remove" danger marked="cancel">
      <Lines rows={lines.length ? lines : ["What it saved in the Browser is deleted too."]} />
    </AskFrame>
  );
}

function ExtensionUpdate({ ask, ...rest }: KindProps) {
  const version = shortName(ask.version);
  return (
    <AskFrame {...rest} icon={extensionIcon(ask)} title={<>Update <ExtensionName ask={ask} />{version ? ` to version ${version}` : ""}?</>} ok="Update" marked="cancel">
      <Rights intro="It can then also:" rights={linesOf(ask.rights)} />
      <Lines rows={linesOf(ask.lines)} />
    </AskFrame>
  );
}

/** A page's own words, as written and never as HTML. */
function PageText({ ask }: { ask: Ask }) {
  const text = textOf(ask.text);
  // tabIndex: a long text scrolls with the keyboard too.
  return text ? <div className="ask-text" dir="auto" tabIndex={text.length > 600 ? 0 : undefined}>{text}</div> : null;
}

const says = (ask: Ask) => <><Site ask={ask} /> says</>;
const stopSwitch = (ask: Ask) => (ask.again === true ? STOP_ASKING : undefined);

/** Ducky's own question, or with `site` a page's `confirm()`. */
function Confirm({ ask, ...rest }: KindProps) {
  if (ask.site) {
    return (
      <AskFrame {...rest} title={says(ask)} ok="OK" remember={stopSwitch(ask)}>
        <PageText ask={ask} />
      </AskFrame>
    );
  }
  const danger = ask.danger === true;
  const lines = linesOf(ask.lines ?? ask.text);
  return (
    <AskFrame
      {...rest}
      title={plainName(ask.title) || "Are you sure?"}
      ok={plainName(ask.ok) || "OK"}
      cancel={plainName(ask.cancel) || "Cancel"}
      extra={plainName(ask.extra)}
      danger={danger}
      marked={danger ? "cancel" : "ok"}
    >
      {lines.length ? <Lines rows={lines} /> : null}
    </AskFrame>
  );
}

function Alert({ ask, ...rest }: KindProps) {
  return (
    <AskFrame {...rest} title={says(ask)} ok="OK" cancel="" remember={stopSwitch(ask)}>
      <PageText ask={ask} />
    </AskFrame>
  );
}

function Prompt({ ask, ...rest }: KindProps) {
  const field = useRef<HTMLInputElement>(null);
  return (
    <AskFrame {...rest} title={says(ask)} ok="OK" remember={stopSwitch(ask)} values={() => ({ text: field.current?.value ?? "" })}>
      <PageText ask={ask} />
      <input ref={field} className="settings-input" name="answer" aria-label="Your answer" defaultValue={textOf(ask.value)} autoComplete="off" spellCheck={false} />
    </AskFrame>
  );
}

function Leave(props: KindProps) {
  return (
    <AskFrame closing={props.closing} answer={props.answer} title="Leave site?" ok="Leave">
      <p>Changes may not be saved.</p>
    </AskFrame>
  );
}

const PERMISSIONS = new Map<string, { icon: ComponentType; wants: string }>(Object.entries({
  camera: { icon: Icons.Camera, wants: "use your camera" },
  microphone: { icon: Icons.Mic, wants: "use your microphone" },
  location: { icon: AskIcons.Pin, wants: "know your location" },
  notifications: { icon: AskIcons.Bell, wants: "show notifications" },
  clipboard: { icon: AskIcons.Clipboard, wants: "see text and images you copied" },
  files: { icon: Icons.Folder, wants: "see and change files on this PC" },
  screen: { icon: Icons.Monitor, wants: "see your screen" },
}));

function Permission({ ask, ...rest }: KindProps) {
  const name = shortName(ask.permission);
  const known = PERMISSIONS.get(name);
  const Icon = known?.icon ?? Icons.Shield;
  return (
    <AskFrame
      {...rest}
      icon={<Icon />}
      title={<><Site ask={ask} /> wants to {known?.wants ?? `use: ${name || "something Ducky doesn't know"}`}</>}
      ok="Allow"
      cancel="Block"
      marked="cancel"
      remember="Remember for this site"
    />
  );
}

function Auth({ ask, ...rest }: KindProps) {
  const user = useRef<HTMLInputElement>(null);
  const password = useRef<HTMLInputElement>(null);
  return (
    <AskFrame
      {...rest}
      icon={<Icons.Key />}
      title={<>Sign in to <Site ask={ask} /></>}
      ok="Sign in"
      values={() => ({ user: user.current?.value ?? "", password: password.current?.value ?? "" })}
    >
      {ask.insecure === true ? <p className="ask-warning">Your connection to this site is not private.</p> : null}
      <label className="ask-field">
        Name
        <input ref={user} className="settings-input" name="user" defaultValue={textOf(ask.user)} autoComplete="off" spellCheck={false} />
      </label>
      <label className="ask-field">
        Password
        <input ref={password} className="settings-input" name="password" type="password" autoComplete="off" />
      </label>
    </AskFrame>
  );
}

function Program({ ask, ...rest }: KindProps) {
  return (
    <AskFrame {...rest} icon={<AskIcons.NewTab />} title={<>Open <bdi>{shortName(ask.name) || "another program"}</bdi>?</>} ok="Open" marked="cancel" remember="Always for this site">
      <p><Site ask={ask} /> wants to open this program.</p>
    </AskFrame>
  );
}

const KINDS = new Map<string, ComponentType<KindProps>>(Object.entries({
  extension_add: ExtensionAdd,
  extension_remove: ExtensionRemove,
  extension_update: ExtensionUpdate,
  confirm: Confirm,
  alert: Alert,
  prompt: Prompt,
  leave: Leave,
  permission: Permission,
  auth: Auth,
  program: Program,
  menu: AskMenu,
}));

/** The dialog of a kind, undefined for one this page doesn't know. */
export function kindOf(kind: string): ComponentType<KindProps> | undefined {
  return KINDS.get(kind);
}
