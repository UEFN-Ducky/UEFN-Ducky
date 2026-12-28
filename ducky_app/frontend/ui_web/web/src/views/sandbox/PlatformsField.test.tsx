/** @vitest-environment jsdom */
import { useState } from "react";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import PlatformsField, { type BuildPlatform } from "./PlatformsField";

afterEach(cleanup);

/** The field in a form that keeps its value. */
function setup(start: BuildPlatform[] = [], host?: BuildPlatform) {
  const sent = vi.fn();
  function Form() {
    const [value, setValue] = useState<BuildPlatform[]>(start);
    return (
      <PlatformsField
        api={{}}
        host={host}
        value={value}
        onChange={(next) => {
          sent(next);
          setValue(next);
        }}
      />
    );
  }
  render(<Form />);
  return sent;
}

const chip = (name: RegExp) => screen.getByRole("button", { name });
const pressed = (name: RegExp) => chip(name).getAttribute("aria-pressed");

describe("PlatformsField", () => {
  it("starts with this PC's platform and says nothing about emulation", () => {
    setup();
    expect(pressed(/^x64/)).toBe("true");
    expect(pressed(/^ARM64/)).toBe("false");
    expect(screen.queryByRole("status")).toBeNull();
  });

  it("sends two names with both chips on", () => {
    const sent = setup();
    fireEvent.click(chip(/^ARM64/));
    expect(sent).toHaveBeenLastCalledWith(["linux/amd64", "linux/arm64"]);
    const note = screen.getByRole("status").textContent ?? "";
    expect(note).toContain("ARM64: emulated, several times slower");
    expect(note).toContain("QEMU");
    expect(note).toContain("WSL");
  });

  it("keeps the order whichever chip comes first", () => {
    const sent = setup(["linux/arm64"]);
    fireEvent.click(chip(/^x64/));
    expect(sent).toHaveBeenLastCalledWith(["linux/amd64", "linux/arm64"]);
  });

  it("can't turn the last chip off", () => {
    const sent = setup();
    fireEvent.click(chip(/^x64/));
    expect(sent).not.toHaveBeenCalled();
    expect(pressed(/^x64/)).toBe("true");
    expect(chip(/^x64/).getAttribute("aria-disabled")).toBe("true");
  });

  it("calls x64 the emulated one on an ARM PC", () => {
    setup(["linux/amd64", "linux/arm64"], "linux/arm64");
    expect(screen.getByRole("status").textContent).toContain("x64: emulated");
  });
});
