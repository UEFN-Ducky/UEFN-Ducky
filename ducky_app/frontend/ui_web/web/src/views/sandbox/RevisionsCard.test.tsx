// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import RevisionsCard, { type Revision, type RevisionsCardApi } from "./RevisionsCard";

const rev = (n: number, tag: string, over: Partial<Revision> = {}): Revision => ({
  id: `r${n}`,
  chat_id: "chat-1",
  project: "shop",
  row_project: "ducky-1-shop",
  generation: n,
  newest: false,
  at: 1_797_000_000 + n * 60,
  summary: `rev ${n} summary`,
  state: "done",
  services: ["db"],
  images: { [`postgres:${tag}`]: `sha256:${tag}` },
  fields: { "db.image": `postgres:${tag}`, "db.environment.MODE": "fast", "db.environment.POSTGRES_PASSWORD": `hidden #${n}` },
  ...over,
});

const NEWEST = rev(2, "18.0", { newest: true, state: "unhealthy", summary: "postgres 17.2 → 18.0" });
const OLD = rev(1, "17.2", { state: "healthy" });
const spec = (image: string) => ({ image, memory_mb: 512, cpus: 1 });

function fakeApi(items: Revision[] = [NEWEST, OLD], healthy = "docker.io/library/postgres:17.2") {
  return {
    revisions: vi.fn<RevisionsCardApi["revisions"]>(async () => ({ ok: true, generation: 1, items, next_cursor: null })),
    propose: vi.fn<RevisionsCardApi["propose"]>(async (_project, service) => ({
      ok: true,
      service,
      writes: false,
      preview: { id: 7, field: "image", from: spec("postgres:18.0"), to: spec(healthy) },
    })),
    apply: vi.fn<RevisionsCardApi["apply"]>(async () => ({ ok: true, spec: spec(healthy) })),
  };
}

afterEach(cleanup);

it("lists what changed with a state chip", async () => {
  render(<RevisionsCard api={fakeApi()} />);
  expect(await screen.findByText("postgres 17.2 → 18.0")).toBeTruthy();
  expect(screen.getByText("Not healthy")).toBeTruthy();
  expect(screen.getByText("Healthy")).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Go back to shop rev 2" })).toBeNull(); // it runs now
});

it("compare needs two", async () => {
  render(<RevisionsCard api={fakeApi()} />);
  fireEvent.click(await screen.findByLabelText("Compare shop rev 2"));
  expect(screen.queryByRole("table", { name: "Difference" })).toBeNull();
  fireEvent.click(screen.getByLabelText("Compare shop rev 1"));
  const table = screen.getByRole("table", { name: "Difference" });
  const row = within(table).getByText("db.image").closest("tr")!;
  // Older on the left, though it was ticked last.
  expect([...row.cells].map((c) => c.textContent)).toEqual(["db.image", "postgres:17.2", "postgres:18.0"]);
  expect(within(table).getByText("hidden #1")).toBeTruthy();
  expect(within(table).queryByText("db.environment.MODE")).toBeNull(); // the same in both
});

it("two projects are not compared", async () => {
  render(<RevisionsCard api={fakeApi([NEWEST, rev(1, "17.2", { id: "x", project: "blog" })])} />);
  fireEvent.click(await screen.findByLabelText("Compare shop rev 2"));
  fireEvent.click(screen.getByLabelText("Compare blog rev 1"));
  expect(screen.queryByRole("table")).toBeNull();
  expect(screen.getByText(/different projects/)).toBeTruthy();
});

it("going back shows the preview first", async () => {
  const api = fakeApi();
  render(<RevisionsCard api={api} />);
  fireEvent.click(await screen.findByRole("button", { name: "Go back to shop rev 1" }));
  const preview = within(await screen.findByRole("group", { name: "Go back preview" }));
  expect(preview.getByText("postgres:18.0 → docker.io/library/postgres:17.2")).toBeTruthy();
  expect(preview.getByText(/Nothing changes until you apply/)).toBeTruthy();
  expect(api.propose).toHaveBeenCalledWith("ducky-1-shop", "db", "image");
  expect(api.apply).not.toHaveBeenCalled();
  fireEvent.click(preview.getByRole("button", { name: "Apply to db" }));
  expect(await preview.findByText("Applied")).toBeTruthy();
  expect(api.apply).toHaveBeenCalledWith("ducky-1-shop", "db", 7);
});

it("never applies another image than the revision's, and shows a refusal", async () => {
  const api = fakeApi(undefined, "postgres:16.1");
  const { unmount } = render(<RevisionsCard api={api} />);
  fireEvent.click(await screen.findByRole("button", { name: "Go back to shop rev 1" }));
  expect(await screen.findByText(/isn't this revision \(postgres:17.2\)/)).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Apply to db" })).toBeNull();
  unmount();

  const refused = fakeApi();
  refused.propose.mockResolvedValue({ ok: false, code: "invalid", error: "No healthy run to return to." });
  render(<RevisionsCard api={refused} />);
  fireEvent.click(await screen.findByRole("button", { name: "Go back to shop rev 1" }));
  expect((await screen.findByRole("alert")).textContent).toBe("No healthy run to return to.");
});
