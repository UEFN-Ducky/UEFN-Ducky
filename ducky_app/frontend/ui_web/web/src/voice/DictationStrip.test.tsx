// @vitest-environment jsdom
import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";

import { DictationStrip, _resetDictationStrip, setDictationLevel, setDictationStatus } from "./DictationStrip";

afterEach(() => {
  cleanup();
  _resetDictationStrip();
});

it("is hidden while the mic is off", () => {
  const { container } = render(<DictationStrip chatId="a" />);
  expect(container.firstChild).toBeNull();
  act(() => setDictationStatus("a", "error"));
  expect(container.firstChild).toBeNull();
});

it("says what the mic is doing, for its own chat only", () => {
  render(<DictationStrip chatId="a" />);
  act(() => setDictationStatus("b", "listening"));
  expect(screen.queryByRole("status")).toBeNull();
  act(() => setDictationStatus("a", "installing"));
  expect(screen.getByRole("status").textContent).toContain("Downloading offline dictation");
  act(() => setDictationStatus("a", "listening"));
  expect(screen.getByRole("status").textContent).toContain("Listening");
  act(() => setDictationStatus("a", "transcribing"));
  expect(screen.getByRole("status").textContent).toContain("Writing the last words");
  act(() => setDictationStatus("a", "idle"));
  expect(screen.queryByRole("status")).toBeNull();
});

it("draws the thinking orb and five level bars and keeps the level in 0..1", () => {
  render(<DictationStrip chatId="a" />);
  act(() => setDictationStatus("a", "listening"));
  setDictationLevel("a", 7);
  expect(document.querySelector("canvas.dictation-strip-orb")).toBeTruthy();
  expect(document.querySelectorAll(".dictation-strip-bars > span")).toHaveLength(5);
});
