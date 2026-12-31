// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { AskUserForm } from "./AskUserForm";
import { parseAskUserQuestions } from "./types";

const gpu = vi.hoisted(() => ({ allowed: false, call: vi.fn() }));
vi.mock("../hooks/usePanelApi", async (original) => ({
  ...(await original<object>()),
  getApi: () => ({ save_chat_file: vi.fn(async () => ({ ok: true, path: "C:/chat/a.png" })), sandbox_gpu: gpu.call }),
}));

afterEach(cleanup);

const questions = parseAskUserQuestions([
  { id: "a", prompt: "Which map?", options: [{ id: "x", label: "Desert" }, { id: "y", label: "Snow" }] },
  { id: "b", prompt: "How many players?", options: [{ id: "4", label: "Four" }] },
]);

it("shows a header bar, the question count and a checklist, then submits every answer", () => {
  const done = vi.fn();
  render(<AskUserForm questions={questions} title="" captureKeys={false} onComplete={done} />);
  expect(screen.getByText("Question")).toBeTruthy();
  expect(screen.getByLabelText("Question 1 of 2")).toBeTruthy();
  expect(screen.getByText("Agent paused")).toBeTruthy();
  // Nothing picked yet: Next waits.
  expect((screen.getByRole("button", { name: /Next/ }) as HTMLButtonElement).disabled).toBe(true);
  fireEvent.click(screen.getByRole("radio", { name: /Snow/ }));
  fireEvent.click(screen.getByRole("button", { name: /Next/ }));
  // The checklist marks the first answer and shows what was picked.
  expect(screen.getByText("Snow", { selector: ".ask-user-batch-status" })).toBeTruthy();
  fireEvent.click(screen.getByRole("radio", { name: /Four/ }));
  fireEvent.click(screen.getByRole("button", { name: /Submit/ }));
  expect(done).toHaveBeenCalledOnce();
  expect(done.mock.calls[0][0].answers).toMatchObject({ a: { selected: ["y"] }, b: { selected: ["4"] } });
});

it("names the asking ducky instead of Question, and hides Back for one question", () => {
  render(
    <AskUserForm
      questions={questions.slice(0, 1)}
      title=""
      captureKeys={false}
      author={{ name: "Verse Coder", color: "" } as never}
      onComplete={() => {}}
    />,
  );
  expect(screen.getByText("Verse Coder")).toBeTruthy();
  expect(screen.queryByText("Question")).toBeNull();
  expect(screen.queryByRole("button", { name: /Back/ })).toBeNull();
});

it("a typed answer is a textarea: Shift+Enter keeps typing, Enter sends", () => {
  const done = vi.fn();
  const solo = parseAskUserQuestions([{ id: "n", prompt: "Notes?" }]);
  render(<AskUserForm questions={solo} title="" captureKeys={false} onComplete={done} />);
  const box = screen.getByPlaceholderText("Type your answer here");
  expect(box.tagName).toBe("TEXTAREA");
  fireEvent.change(box, { target: { value: "line one" } });
  fireEvent.keyDown(box, { key: "Enter", shiftKey: true });
  expect(done).not.toHaveBeenCalled();
  fireEvent.keyDown(box, { key: "Enter" });
  expect(done).toHaveBeenCalledOnce();
});

it("Attach sits in the footer bar, not under the answer box", () => {
  const { container } = render(
    <AskUserForm questions={questions} title="" captureKeys={false} chatId="c1" onComplete={() => {}} />,
  );
  const attach = screen.getByRole("button", { name: /Attach/ });
  expect(attach.closest(".ask-user-footer")).toBeTruthy();
  expect(container.querySelector(".ask-user-options .ask-user-attach-btn")).toBeNull();
});

it("a GPU question shows the project's own switch, and only the person's Turn on answers it as on", async () => {
  gpu.call.mockImplementation(async (action: string) => {
    if (action === "on") gpu.allowed = true;
    return { ok: true, allowed: gpu.allowed, state: "ready", gpu: "NVIDIA RTX 4070" };
  });
  const done = vi.fn();
  const ask = parseAskUserQuestions([{ id: "gpu_switch", prompt: "May the desktop use your GPU?", options: [{ id: "no", label: "Not now" }] }]);
  render(<AskUserForm questions={ask} title="" captureKeys={false} chatId="c1" onComplete={done} />);
  fireEvent.click(await screen.findByRole("switch", {}, { timeout: 4000 }));
  // The switch alone asks first, in Ducky's words and not the agent's.
  expect(screen.getByRole("alertdialog").textContent).toContain("outside the sandbox's walls");
  expect(gpu.call.mock.calls.every(([action]) => action === "look")).toBe(true);
  expect(done).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Turn on" }));
  await waitFor(() => expect(done).toHaveBeenCalledOnce());
  expect(gpu.call).toHaveBeenCalledWith("on", "c1");
  expect(done.mock.calls[0][0].answers.gpu_switch).toMatchObject({ selected: ["on"], skipped: false });
});

it("any other question has no GPU switch", () => {
  render(<AskUserForm questions={questions} title="" captureKeys={false} chatId="c1" onComplete={() => {}} />);
  expect(screen.queryByLabelText("GPU access")).toBeNull();
});

it("Cancel closes a required question without an answer", () => {
  const done = vi.fn();
  render(<AskUserForm questions={questions} title="" captureKeys={false} chatId="c1" onComplete={done} />);
  fireEvent.click(screen.getByRole("radio", { name: /Snow/ }));
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  expect(done).toHaveBeenCalledOnce();
  expect(done.mock.calls[0][0]).toMatchObject({
    cancelled: true,
    skipped_all: true,
    answers: { a: { skipped: true }, b: { skipped: true } },
  });
});
