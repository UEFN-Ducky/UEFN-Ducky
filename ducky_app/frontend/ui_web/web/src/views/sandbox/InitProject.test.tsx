/** @vitest-environment jsdom */
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import InitProject, { type InitProjectApi } from "./InitProject";

afterEach(cleanup);

const VITE = { folder: "work/shop", label: "Node (Vite)", start: "npx vite preview --host 0.0.0.0 --port 4173", port: 4173, database: "none", existing: [] };
const API = { folder: "work/api", label: "Go", start: "app", port: 8080, database: "postgres", existing: ["Dockerfile"] };

function makeApi(over: Partial<InitProjectApi> = {}): InitProjectApi {
  return {
    look: vi.fn().mockResolvedValue({ projects: [VITE, API], databases: ["none", "postgres"] }),
    preview: vi.fn().mockResolvedValue({
      files: [
        { name: "Dockerfile", text: "FROM node:24-alpine AS build", exists: false },
        { name: ".dockerignore", text: ".env", exists: false },
        { name: "compose.yaml", text: "services:", exists: true },
      ],
      notes: ["compose.yaml is there already and stays as it is."],
      token: "t1",
    }),
    write: vi.fn().mockResolvedValue({ written: ["Dockerfile", ".dockerignore"], kept: ["compose.yaml"] }),
    ...over,
  };
}

describe("InitProject", () => {
  it("shows the files before it writes them, then writes what was shown", async () => {
    const api = makeApi();
    render(<InitProject api={api} />);
    expect(((await screen.findByLabelText("Port")) as HTMLInputElement).value).toBe("4173");
    fireEvent.click(screen.getByRole("button", { name: "Show the files" }));
    expect(await screen.findByText("FROM node:24-alpine AS build")).toBeTruthy();
    expect(screen.getByText("yours stays")).toBeTruthy();
    expect(api.write).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Write 2 files" }));
    expect((await screen.findByRole("status")).textContent).toBe("Written in work/shop: Dockerfile, .dockerignore. Left as they were: compose.yaml.");
    expect(api.write).toHaveBeenCalledWith({ folder: "work/shop", start: "", port: 4173, database: "none", token: "t1" });
  });

  it("a changed answer takes the shown files away and is sent", async () => {
    const api = makeApi();
    render(<InitProject api={api} />);
    fireEvent.click(await screen.findByRole("button", { name: "Show the files" }));
    await screen.findByRole("button", { name: "Write 2 files" });
    fireEvent.change(screen.getByLabelText("Start command"), { target: { value: "node server.js" } });
    fireEvent.change(screen.getByLabelText("Port"), { target: { value: "5000" } });
    expect(screen.queryByRole("button", { name: "Write 2 files" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Show the files" }));
    await screen.findByRole("button", { name: "Write 2 files" });
    expect(api.preview).toHaveBeenLastCalledWith({ folder: "work/shop", start: "node server.js", port: 5000, database: "none" });
  });

  it("another project brings its own answers and names the files that stay", async () => {
    render(<InitProject api={makeApi()} />);
    fireEvent.change(await screen.findByLabelText("Project"), { target: { value: "work/api" } });
    expect((screen.getByLabelText("Port") as HTMLInputElement).value).toBe("8080");
    expect((screen.getByLabelText("Database") as HTMLSelectElement).value).toBe("postgres");
    expect(screen.getByText("Dockerfile stays")).toBeTruthy();
  });

  it("a port the app may not open is not sent", async () => {
    render(<InitProject api={makeApi()} />);
    fireEvent.change(await screen.findByLabelText("Port"), { target: { value: "80" } });
    expect((screen.getByRole("button", { name: "Show the files" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("shows a refusal, and says when there is no project", async () => {
    const { unmount } = render(<InitProject api={makeApi({ preview: vi.fn().mockRejectedValue(new Error("Not a folder.")) })} />);
    fireEvent.click(await screen.findByRole("button", { name: "Show the files" }));
    expect((await screen.findByRole("alert")).textContent).toContain("Not a folder.");
    unmount();
    render(<InitProject api={makeApi({ look: vi.fn().mockResolvedValue({ projects: [], databases: [] }) })} />);
    expect(await screen.findByText(/No project found/)).toBeTruthy();
  });
});
