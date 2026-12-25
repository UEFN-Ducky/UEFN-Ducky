/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import SignatureChip, { type SignatureAnswer, type SignatureChipApi, type SignatureState } from "./SignatureChip";

afterEach(cleanup);

const WHO = { identity: "https://github.com/org/app/.github/workflows/release.yml@refs/tags/v1", issuer: "https://token.actions.githubusercontent.com" };
const OTHER = { ...WHO, identity: "https://github.com/evil/app/.github/workflows/release.yml@refs/tags/v1" };
const flush = () => act(async () => {});
const answer = (state: SignatureState, more: object = {}): SignatureAnswer => ({ ok: true, state, digest: "sha256:1111", signers: [], ...more });
const signed = (more: object = {}) => answer("signed", { ...WHO, signers: [WHO], ...more });
const fake = (first: SignatureAnswer) => ({
  check: vi.fn<SignatureChipApi["check"]>(async () => first),
  expect: vi.fn<SignatureChipApi["expect"]>(async () => ({ ok: true })),
  forget: vi.fn<SignatureChipApi["forget"]>(async () => ({ ok: true })),
});
const show = async (api: SignatureChipApi) => {
  render(<SignatureChip api={api} />);
  await flush();
};
const chip = () => screen.getByRole("button", { expanded: false });
const color = () => chip().dataset.tone;

describe("SignatureChip", () => {
  it("signed is green, and a click shows who, by whom and the digest", async () => {
    await show(fake(signed()));
    expect(chip().textContent).toBe("signed");
    expect(color()).toBe("green");
    expect(chip().title).toBe(WHO.identity);
    fireEvent.click(chip());
    for (const text of [WHO.identity, WHO.issuer, "sha256:1111"]) expect(screen.getByText(text)).toBeTruthy();
  });

  it("not signed is grey, no alarm", async () => {
    await show(fake(answer("unsigned", { why: "The maker didn't sign this image." })));
    expect(chip().textContent).toBe("not signed");
    expect(color()).toBe("grey");
    fireEvent.click(chip());
    expect(screen.getByText("The maker didn't sign this image.")).toBeTruthy();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.queryByText("Expect this signer")).toBeNull();
  });

  it("wrong is red, and names the signer found and the one expected", async () => {
    await show(fake(answer("wrong", { ...OTHER, signers: [OTHER], expected: WHO, why: "Signed by somebody else." })));
    expect(chip().textContent).toBe("signature wrong");
    expect(color()).toBe("red");
    fireEvent.click(chip());
    expect(screen.getByText(OTHER.identity)).toBeTruthy();
    expect(screen.getByText(WHO.identity)).toBeTruthy();
    expect(screen.queryByText("Expect this signer")).toBeNull();
  });

  it("not checked is grey, and can be asked again", async () => {
    const api = fake(answer("unknown", { digest: "", why: "The registry couldn't be reached." }));
    await show(api);
    expect(chip().textContent).toBe("not checked");
    expect(color()).toBe("grey");
    fireEvent.click(chip());
    api.check.mockResolvedValueOnce(signed());
    fireEvent.click(screen.getByText("Check again"));
    await flush();
    expect(screen.getByRole("button", { expanded: true }).textContent).toBe("signed");
  });

  it("a check that fails stays 'not checked' and says why", async () => {
    await show(fake({ ok: false, code: "invalid", error: "The rules can't be read." }));
    expect(chip().textContent).toBe("not checked");
    expect(color()).toBe("grey");
    fireEvent.click(chip());
    expect(screen.getByRole("alert").textContent).toBe("The rules can't be read.");
  });

  it("'Expect this signer' saves the rule, and it can be taken back", async () => {
    const api = fake(signed());
    await show(api);
    fireEvent.click(chip());
    api.check.mockResolvedValueOnce(signed({ expected: WHO }));
    fireEvent.click(screen.getByText("Expect this signer"));
    await flush();
    expect(api.expect).toHaveBeenCalledWith(WHO.identity);
    expect(screen.queryByText("Expect this signer")).toBeNull();
    fireEvent.click(screen.getByText("Accept any signer"));
    await flush();
    expect(api.forget).toHaveBeenCalled();
    expect(screen.getByText("Expect this signer")).toBeTruthy();
  });

  it("is not shown on a Ducky that can't do it", async () => {
    await show(fake({ ok: false, code: "unsupported", error: "Not here yet." }));
    expect(screen.queryByRole("button")).toBeNull();
  });
});
