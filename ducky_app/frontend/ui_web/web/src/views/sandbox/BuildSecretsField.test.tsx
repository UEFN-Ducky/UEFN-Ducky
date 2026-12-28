/** @vitest-environment jsdom */
import { useState } from "react";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import BuildSecretsField, { type BuildSecretsFieldApi } from "./BuildSecretsField";

const VALUE = "npm_CANARY-0123456789";

afterEach(cleanup);

const flush = () => act(async () => {});

function fakeApi(names: string[] = ["npm"]) {
  const saved = new Set(names);
  const reply = () => ({ ok: true as const, secrets: [...saved] });
  return {
    list: vi.fn<BuildSecretsFieldApi["list"]>(async () => reply()),
    add: vi.fn<BuildSecretsFieldApi["add"]>(async (name) => {
      saved.add(name);
      return reply();
    }),
    remove: vi.fn<BuildSecretsFieldApi["remove"]>(async (name) => {
      saved.delete(name);
      return reply();
    }),
  };
}

async function show(api: BuildSecretsFieldApi) {
  const picked = vi.fn();
  function Form() {
    const [value, setValue] = useState<string[]>([]);
    return (
      <BuildSecretsField
        api={api}
        value={value}
        onChange={(names) => {
          picked(names);
          setValue(names);
        }}
      />
    );
  }
  const view = render(<Form />);
  await flush();
  return { picked, view };
}

const valueInput = () => screen.getByLabelText("Secret value") as HTMLInputElement;

async function save(name: string) {
  fireEvent.change(screen.getByLabelText("Secret name"), { target: { value: name } });
  fireEvent.change(valueInput(), { target: { value: VALUE } });
  fireEvent.click(screen.getByText("Save"));
  await flush();
}

describe("BuildSecretsField", () => {
  it("puts a ticked name into the request and shows its line", async () => {
    const { picked, view } = await show(fakeApi());
    fireEvent.click(screen.getByRole("button", { name: "npm" }));
    expect(picked).toHaveBeenLastCalledWith(["npm"]);
    expect(view.container.textContent).toContain("RUN --mount=type=secret,id=npm");
    fireEvent.click(screen.getByRole("button", { name: "npm" }));
    expect(picked).toHaveBeenLastCalledWith([]);
  });

  it("sends a value once and forgets it after saving", async () => {
    const api = fakeApi([]);
    const { picked, view } = await show(api);
    expect(valueInput().type).toBe("password");
    await save("pypi");
    expect(api.add).toHaveBeenCalledTimes(1);
    expect(api.add).toHaveBeenCalledWith("pypi", VALUE);
    expect(valueInput().value).toBe("");
    expect(view.container.innerHTML).not.toContain(VALUE);
    expect(JSON.stringify(picked.mock.calls)).toBe('[[["pypi"]]]');
  });

  it("forgets the value after a refusal too, and says why", async () => {
    const api = fakeApi([]);
    api.add.mockResolvedValueOnce({ ok: false, code: "invalid", error: "Clone it first." });
    const { picked } = await show(api);
    await save("GIT_AUTH_TOKEN");
    expect(screen.getByRole("alert").textContent).toContain("Clone it first.");
    expect(valueInput().value).toBe("");
    expect(picked).not.toHaveBeenCalled();
  });

  it("unticks a removed secret", async () => {
    const api = fakeApi();
    const { picked } = await show(api);
    fireEvent.click(screen.getByRole("button", { name: "npm" }));
    fireEvent.click(screen.getByRole("button", { name: "Remove npm" }));
    await flush();
    expect(api.remove).toHaveBeenCalledWith("npm");
    expect(picked).toHaveBeenLastCalledWith([]);
    expect(screen.queryByRole("button", { name: "npm" })).toBeNull();
  });

  it("takes no name the builder can't use", async () => {
    await show(fakeApi());
    fireEvent.change(screen.getByLabelText("Secret name"), { target: { value: "a,src=/etc" } });
    fireEvent.change(valueInput(), { target: { value: VALUE } });
    expect((screen.getByText("Save") as HTMLButtonElement).disabled).toBe(true);
  });
});
