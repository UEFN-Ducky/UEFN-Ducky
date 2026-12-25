// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Reply } from "./askHost";
import { noMotion } from "./fakeHost";
import { kindOf } from "./kinds";

const answer = vi.fn<(reply: Reply) => void>();

function show(kind: string, fields: Record<string, unknown> = {}) {
  const Kind = kindOf(kind)!;
  render(<Kind ask={{ id: 1, kind, ...fields }} closing={false} answer={answer} />);
  return screen.getByRole("alertdialog");
}
const title = () => screen.getByRole("heading").textContent;
const press = (name: string) => fireEvent.click(screen.getByRole("button", { name }));
const focused = () => document.activeElement?.textContent;

const MARKUP = "<img src=x onerror=alert(1)>";
const LONG = "word ".repeat(2000);

beforeEach(() => {
  answer.mockClear();
  noMotion();
});
afterEach(cleanup);

it("extension_add: icon, name, rights as a list, Cancel marked", () => {
  const card = show("extension_add", { name: "Auto Typer", icon: "data:image/png;base64,AA==", rights: ["Read and change all your data on all websites"] });
  expect(title()).toBe("Add “Auto Typer” to the Browser?");
  expect(card.querySelector("img")?.getAttribute("src")).toBe("data:image/png;base64,AA==");
  expect(card.textContent).toContain("It can:");
  expect(card.querySelectorAll("li")).toHaveLength(1);
  expect(focused()).toBe("Cancel");
  press("Add extension");
  expect(answer).toHaveBeenCalledWith({ button: "ok" });
});

it("extension_add: no rights, and a picture from the internet isn't loaded", () => {
  const card = show("extension_add", { name: "X", icon: "https://evil.example/x.png" });
  expect(card.textContent).toContain("It asks for no special rights.");
  expect(card.querySelector("img")).toBeNull();
  expect(card.querySelector(".ask-icon svg")).toBeTruthy();
});

it("a name with markup, line breaks and turned writing stays one plain line", () => {
  const card = show("extension_add", { name: `Good\n\u202e${MARKUP}\u200b`, rights: [MARKUP] });
  expect(title()).toBe(`Add “Good ${MARKUP}” to the Browser?`);
  expect(card.querySelector("img")).toBeNull();
});

it("a very long name is cut, a very long site is not", () => {
  show("extension_remove", { name: "n".repeat(500) });
  expect(title()!.length).toBeLessThan(120);
  cleanup();
  const site = `google.com.${"a".repeat(300)}.evil.example`;
  show("permission", { site, permission: "camera" });
  expect(title()).toContain(site);
});

it("extension_remove: says what goes with it", () => {
  const card = show("extension_remove", { name: "Auto Typer", lines: ["Its settings are deleted."] });
  expect(title()).toBe("Remove “Auto Typer” from the Browser?");
  expect(card.textContent).toContain("Its settings are deleted.");
  expect(focused()).toBe("Cancel");
  expect(screen.getByRole("button", { name: "Remove" }).className).toContain("is-danger");
});

it("extension_update: the version and the new rights", () => {
  const card = show("extension_update", { name: "Auto Typer", version: "2.1", rights: ["Know your location"] });
  expect(title()).toBe("Update “Auto Typer” to version 2.1?");
  expect(card.textContent).toContain("It can then also:");
  expect(card.querySelector("li")?.textContent).toBe("Know your location");
});

it("confirm: its own words, and a dangerous one marks Cancel", () => {
  const card = show("confirm", { title: "Clear cookies?", lines: ["One", "Two"], ok: "Clear", cancel: "Keep", extra: "Only today", danger: true });
  expect(title()).toBe("Clear cookies?");
  expect(card.querySelectorAll("p")).toHaveLength(2);
  expect(focused()).toBe("Keep");
  press("Only today");
  press("Clear");
  expect(answer.mock.calls).toEqual([[{ button: "extra" }], [{ button: "ok" }]]);
});

it("confirm of a page: the site speaks, OK is marked", () => {
  show("confirm", { site: "example.com", text: "Really?", title: "Windows" });
  expect(title()).toBe("example.com says");
  expect(focused()).toBe("OK");
});

it("alert: the page's text as written, never as HTML, no Cancel, no switch the first time", () => {
  const text = `line 1\n${MARKUP}\n${LONG}`;
  const card = show("alert", { site: "example.com", text });
  expect(card.querySelector(".ask-text")?.textContent).toBe(text);
  expect(card.querySelector("img")).toBeNull();
  expect(screen.queryByRole("button", { name: "Cancel" })).toBeNull();
  expect(screen.queryByRole("switch")).toBeNull();
});

it("alert from the second one on: the page can be stopped", () => {
  show("alert", { site: "example.com", text: "again", again: true });
  fireEvent.click(screen.getByRole("switch", { name: "Stop this page from asking" }));
  press("OK");
  expect(answer).toHaveBeenCalledWith({ button: "ok", remember: true });
});

it("prompt: Enter in the box sends its text, Cancel sends none", () => {
  show("prompt", { site: "example.com", text: "Your name?", value: "Sam" });
  const box = screen.getByRole("textbox") as HTMLInputElement;
  expect(document.activeElement).toBe(box);
  expect(box.value).toBe("Sam");
  fireEvent.change(box, { target: { value: "Kim" } });
  fireEvent.keyDown(box, { key: "Enter" });
  press("Cancel");
  expect(answer.mock.calls).toEqual([[{ button: "ok", text: "Kim" }], [{ button: "cancel" }]]);
});

it("leave: Leave site?", () => {
  expect(show("leave", { text: MARKUP }).textContent).toContain("Changes may not be saved.");
  expect(title()).toBe("Leave site?");
  press("Leave");
  expect(answer).toHaveBeenCalledWith({ button: "ok" });
});

it.each([
  ["camera", "use your camera"],
  ["microphone", "use your microphone"],
  ["location", "know your location"],
  ["notifications", "show notifications"],
  ["clipboard", "see text and images you copied"],
  ["files", "see and change files on this PC"],
  ["screen", "see your screen"],
  ["constructor", "use: constructor"],
])("permission %s", (permission, wants) => {
  const card = show("permission", { site: "meet.google.com", permission });
  expect(title()).toBe(`meet.google.com wants to ${wants}`);
  expect(card.querySelector(".ask-icon svg")).toBeTruthy();
  fireEvent.click(screen.getByRole("switch", { name: "Remember for this site" }));
  press("Block");
  expect(answer).toHaveBeenCalledWith({ button: "cancel", remember: true });
});

it("auth: name and password go back with Sign in only", () => {
  const card = show("auth", { site: "router.local", insecure: true });
  expect(title()).toBe("Sign in to router.local");
  expect(card.textContent).toContain("not private");
  fireEvent.change(screen.getByLabelText("Name"), { target: { value: "admin" } });
  const password = screen.getByLabelText("Password") as HTMLInputElement;
  expect(password.type).toBe("password");
  fireEvent.change(password, { target: { value: "s3cret" } });
  press("Cancel");
  press("Sign in");
  expect(answer.mock.calls).toEqual([[{ button: "cancel" }], [{ button: "ok", user: "admin", password: "s3cret" }]]);
});

it("program: its name, the site that asks, Cancel marked", () => {
  const card = show("program", { name: `Zoom${MARKUP}`, site: "zoom.us" });
  expect(title()).toBe(`Open Zoom${MARKUP}?`);
  expect(card.textContent).toContain("zoom.us wants to open this program.");
  expect(focused()).toBe("Cancel");
  fireEvent.click(screen.getByRole("switch", { name: "Always for this site" }));
  press("Open");
  expect(answer).toHaveBeenCalledWith({ button: "ok", remember: true });
});
