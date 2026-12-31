// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const api = vi.hoisted(() => ({
  submit_feedback: vi.fn(async (): Promise<{ ok: boolean; error?: string }> => ({ ok: true })),
  get_log_counts: vi.fn(async () => ({ errors: 3, log: 0 })),
  answer_late_question: vi.fn(async () => ({ ok: true })),
}));
vi.mock("../hooks/usePanelApi", async (original) => ({ ...(await original<object>()), getApi: () => api }));

import { SLASH_COMMANDS, type SlashCommandContext } from "../components/slashCommands";
import { SWARM_CARD_EVENT } from "../components/tool-presenters/SwarmCard";
import { AskUserForm } from "./AskUserForm";
import { FEEDBACK_QUESTION } from "./feedback";
import {
  _resetAskUserForTests,
  answerAskUserWithMessage,
  getAskUserSessionForConv,
  listAskUserSessions,
  markAskUserLate,
  runAskUser,
  settleAskUser,
} from "./runAskUser";

beforeEach(() => vi.clearAllMocks());
afterEach(() => {
  cleanup();
  _resetAskUserForTests();
});

const draft = { kind: "bug", title: "Stop does nothing", message: "I pressed Stop and it kept running." };
const fromDucky = () => runAskUser([{ id: FEEDBACK_QUESTION, prompt: "Feedback", feedback: draft }], "", "c1", { requestId: "r1" });

function show() {
  const session = getAskUserSessionForConv("c1")!;
  return render(
    <AskUserForm questions={session.questions} title="" captureKeys={false} chatId="c1" onComplete={(r) => settleAskUser(r, session.id)} />,
  );
}

function command(name: string, argument = "") {
  const ctx = { chatId: "c1", argument, send: vi.fn(), report: vi.fn() } as unknown as SlashCommandContext;
  void SLASH_COMMANDS.find((c) => c.name === name)!.run(ctx);
  return ctx as unknown as { send: ReturnType<typeof vi.fn>; report: ReturnType<typeof vi.fn> };
}

const field = (name: string) => screen.findByLabelText(name) as Promise<HTMLInputElement>;
const button = (name: string | RegExp) => screen.getByRole("button", { name }) as HTMLButtonElement;

it("the ducky's card is filled in, and what the person changed is what goes to the form", async () => {
  const done = fromDucky();
  show();
  expect((await field("Title")).value).toBe("Stop does nothing");
  fireEvent.change(await field("Message"), { target: { value: "Stop needs a second press." } });
  expect(api.submit_feedback).not.toHaveBeenCalled();
  fireEvent.click(button("Send"));
  const result = (await done) as { answers: Record<string, unknown> };
  expect(api.submit_feedback).toHaveBeenCalledExactlyOnceWith({
    message: "[Bug] Stop does nothing\n\nStop needs a second press.", email: "", include_errors: false, include_log: false,
  });
  expect(result.answers[FEEDBACK_QUESTION]).toMatchObject({ selected: ["sent"], feedback: { message: "Stop needs a second press." } });
});

it("a failed send keeps the card and the words", async () => {
  api.submit_feedback.mockResolvedValueOnce({ ok: false, error: "Too many submissions" });
  void fromDucky();
  show();
  await field("Title");
  fireEvent.click(button("Send"));
  expect((await screen.findByRole("alert")).textContent).toBe("Too many submissions");
  expect((await field("Message")).value).toBe(draft.message);
  expect(getAskUserSessionForConv("c1")).not.toBeNull();
});

it("Rewrite hands the ducky the wish and the text as it stands, and sends nothing", async () => {
  const done = fromDucky();
  show();
  fireEvent.change(await field("Title"), { target: { value: "Stop is slow" } });
  fireEvent.change(await field("What your ducky should change"), { target: { value: "shorter" } });
  fireEvent.click(button("Rewrite"));
  expect(((await done) as { answers: Record<string, unknown> }).answers[FEEDBACK_QUESTION]).toMatchObject({
    selected: ["rewrite"], text: "shorter", feedback: { title: "Stop is slow" },
  });
  expect(api.submit_feedback).not.toHaveBeenCalled();
});

it("Cancel sends nothing", async () => {
  const done = fromDucky();
  show();
  await field("Title");
  fireEvent.click(button("Cancel"));
  expect(await done).toMatchObject({ cancelled: true, skipped_all: true });
  expect(api.submit_feedback).not.toHaveBeenCalled();
});

it("logs go only when ticked, and an empty log can't be", async () => {
  void fromDucky();
  show();
  await field("Title");
  fireEvent.click(button("Add your email or logs"));
  const errors = (await screen.findByLabelText("Error log (3)")) as HTMLInputElement;
  expect((screen.getByLabelText("App log (empty)") as HTMLInputElement).disabled).toBe(true);
  fireEvent.click(errors);
  fireEvent.change(await field("Email (optional)"), { target: { value: "a@b.co" } });
  fireEvent.click(button("Send"));
  await waitFor(() => expect(api.submit_feedback).toHaveBeenCalledWith(expect.objectContaining({ email: "a@b.co", include_errors: true, include_log: false })));
});

it("what was changed is still there after a look at another chat", async () => {
  void fromDucky();
  const first = show();
  fireEvent.change(await field("Title"), { target: { value: "Changed" } });
  first.unmount();
  show();
  expect((await field("Title")).value).toBe("Changed");
});

it("/bug opens the card with the words at once, and the ducky's version replaces it", async () => {
  const ctx = command("bug", "stop does nothing");
  show();
  expect((await field("Message")).value).toBe("stop does nothing");
  expect(screen.getByRole("status").textContent).toContain("Your ducky is writing it up");
  expect(ctx.send).toHaveBeenCalledOnce();
  expect(ctx.send.mock.calls[0][0]).toContain("ducky_feedback_card (kind \"bug\")");
  expect(ctx.send.mock.calls[0][0]).toContain("stop does nothing");
  void fromDucky();
  const now = getAskUserSessionForConv("c1")!;
  expect(now.questions[0].feedback).toEqual(draft);
  settleAskUser({ error: "x" }, now.id);
  expect(getAskUserSessionForConv("c1")).toBeNull();
});

it("/suggest alone opens an empty card, asks no ducky, and says thanks once it is sent", async () => {
  const ctx = command("suggest");
  show();
  expect((await field("Message")).value).toBe("");
  expect(ctx.send).not.toHaveBeenCalled();
  expect(button("Send").disabled).toBe(true);
  fireEvent.change(await field("Title"), { target: { value: "Dark maps" } });
  fireEvent.click(button("Send"));
  await waitFor(() => expect(ctx.report).toHaveBeenCalledWith("Sent to the UEFN Ducky team. Thank you!"));
  expect(api.submit_feedback).toHaveBeenCalledWith(expect.objectContaining({ message: "[Idea] Dark maps" }));
});

it("'Write it for me' on the person's own card goes through this chat and keeps the card", async () => {
  command("suggest");
  const heard = vi.fn();
  window.addEventListener(SWARM_CARD_EVENT, heard);
  show();
  await field("Title");
  fireEvent.click(button("Write it for me"));
  window.removeEventListener(SWARM_CARD_EVENT, heard);
  expect((heard.mock.calls[0][0] as CustomEvent<{ text: string }>).detail.text).toContain("Take it from what we did in this chat.");
  expect(getAskUserSessionForConv("c1")).not.toBeNull();
});

it("the person's own card blocks nothing: messages go on, and an agent's question comes first", () => {
  command("suggest");
  expect(answerAskUserWithMessage("c1", "go on with the map")).toBe(false);
  expect(listAskUserSessions()).toEqual([]);
  void runAskUser([{ id: "q", prompt: "Which map?" }], "", "c1");
  expect(getAskUserSessionForConv("c1")?.questions[0].prompt).toBe("Which map?");
  expect(answerAskUserWithMessage("c1", "the desert")).toBe(true);
  expect(getAskUserSessionForConv("c1")?.questions[0].feedback?.own).toBe(true);
});

it("a card whose ducky moved on: sent needs no message, a rewrite is asked for in the chat", async () => {
  void fromDucky();
  markAskUserLate("c1");
  settleAskUser(
    { ok: true, skipped_all: false, answers: { [FEEDBACK_QUESTION]: { selected: ["sent"], text: "", skipped: false } } },
    getAskUserSessionForConv("c1")!.id,
  );
  expect(api.answer_late_question).not.toHaveBeenCalled();
  void fromDucky();
  markAskUserLate("c1");
  settleAskUser(
    { ok: true, skipped_all: false, answers: { [FEEDBACK_QUESTION]: { selected: ["rewrite"], text: "shorter", skipped: false } } },
    getAskUserSessionForConv("c1")!.id,
  );
  expect(api.answer_late_question).toHaveBeenCalledExactlyOnceWith("c1", expect.stringContaining("Change: shorter"));
});
