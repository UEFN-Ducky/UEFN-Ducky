// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ChatCollapseScopeProvider } from "../hooks/useChatCollapseState";
import type { ChatMessage } from "../types/panel";
import type { ActivityItem } from "../utils/chatMessageGroups";
import { formatLineRange, toolCardDetail } from "../utils/agentActivity";
import { ToolExecutionCard } from "./ToolExecutionCard";
import { ThinkingBlock } from "./ThinkingBlock";
import { ThoughtText, formatThoughtLabel } from "./ThoughtText";
import { AgentActivityGroup } from "./AgentActivityGroup";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("toolCardDetail & formatLineRange", () => {
  it("formats file reads with short filename and #Lstart-end ranges", () => {
    expect(
      toolCardDetail("workspace_read_file", {
        path: "C:/repo/src/components/Header.tsx",
        start_line: 1,
        end_line: 450,
      }),
    ).toBe("Header.tsx #L1-450");

    expect(
      toolCardDetail("Read", {
        file_path: "src/verse_editor/fileDiagnosticRegistry.ts",
        StartLine: 451,
        EndLine: 829,
      }),
    ).toBe("fileDiagnosticRegistry.ts #L451-829");

    expect(
      toolCardDetail("read", {
        Path: "src/App.tsx",
        offset: 10,
        limit: 40,
      }),
    ).toBe("App.tsx #L10-49");

    expect(formatLineRange({ start_line: 42 })).toBe("#L42");
  });

  it("formats multi-file reads, searches, globs, shells, view_image, skills, plans, and sandboxes", () => {
    expect(
      toolCardDetail("workspace_read_files", {
        paths: ["src/Header.tsx", "src/App.tsx", "src/index.ts"],
      }),
    ).toBe("Header.tsx +2 more");

    expect(
      toolCardDetail("workspace_search", {
        pattern: "applyScanProgress",
        path: "src/verse_editor",
      }),
    ).toBe('"applyScanProgress" in verse_editor');

    expect(
      toolCardDetail("Grep", {
        Query: "tool-execution-card-toggle-detail",
      }),
    ).toBe('"tool-execution-card-toggle-detail"');

    expect(
      toolCardDetail("Glob", {
        pattern: "**/*.tsx",
        path: "src/components",
      }),
    ).toBe("**/*.tsx in components");

    expect(
      toolCardDetail("Bash", {
        command: "powershell.exe -NoProfile -Command \"npx vitest run ToolExecutionCard\"",
      }),
    ).toBe("npx vitest run ToolExecutionCard");

    expect(
      toolCardDetail("ducky_terminal_run", {
        command: "cargo test view_image",
        description: "Run view_image tests",
      }),
    ).toBe("Run view_image tests");

    expect(
      toolCardDetail("mcp__uefn__view_image", {
        path: "C:/Users/me/attachments/media_123.png",
      }),
    ).toBe("media_123.png");

    expect(
      toolCardDetail("skill_read_subskill", {
        pack_id: "ducky",
        subskill_id: "sandbox",
        section: "worktrees",
      }),
    ).toBe("ducky / sandbox / worktrees");

    expect(
      toolCardDetail("sandbox_worktree", {
        repo_path: "C:/GitHub/UEFN-Ducky-Release",
        name: "uefn-ducky",
        commit: "origin/main",
      }),
    ).toBe("uefn-ducky @ origin/main");
  });
});

describe("ToolExecutionCard target detail rendering", () => {
  it("renders target filename and line range on both running and finished non-web tool cards", () => {
    const intent: ChatMessage = {
      id: 1,
      role: "tool",
      text: "",
      tool: {
        name: "workspace_read_file",
        arguments: { path: "src/components/Header.tsx", start_line: 1, end_line: 450 },
        status: "pending",
      },
    };
    const done: ChatMessage = {
      id: 2,
      role: "success",
      text: "",
      tool: {
        name: "workspace_read_file",
        arguments: { path: "src/components/Header.tsx", start_line: 1, end_line: 450 },
        status: "success",
        durationMs: 145,
        result: "ok",
      },
    };

    const runningView = render(
      <ChatCollapseScopeProvider scope="detail-running">
        <ToolExecutionCard intent={intent} result={null} externalAgent />
      </ChatCollapseScopeProvider>,
    );
    expect(runningView.container.querySelector(".tool-execution-card-toggle-detail")?.textContent).toBe(
      "Header.tsx #L1-450",
    );
    runningView.unmount();

    const finishedView = render(
      <ChatCollapseScopeProvider scope="detail-finished">
        <ToolExecutionCard intent={intent} result={done} externalAgent />
      </ChatCollapseScopeProvider>,
    );
    expect(finishedView.container.querySelector(".tool-execution-card-toggle-detail")?.textContent).toBe(
      "Header.tsx #L1-450",
    );
    expect(finishedView.container.querySelector(".tool-execution-card-toggle-status")?.textContent).toBe("145ms");
  });

  it("shows image filename even on a failed view_image card", () => {
    const intent: ChatMessage = {
      id: 10,
      role: "tool",
      text: "",
      tool: { name: "view_image", arguments: { path: "C:/caps/broken_shot.png" }, status: "pending" },
    };
    const done: ChatMessage = {
      id: 11,
      role: "error",
      text: "",
      tool: {
        name: "view_image",
        arguments: { path: "C:/caps/broken_shot.png" },
        status: "error",
        durationMs: 82,
        result: "Error executing tool view_image: Not a picture",
      },
    };
    const { container } = render(
      <ChatCollapseScopeProvider scope="detail-view-img-err">
        <ToolExecutionCard intent={intent} result={done} externalAgent />
      </ChatCollapseScopeProvider>,
    );
    expect(container.querySelector(".tool-execution-card-toggle-detail")?.textContent).toBe("broken_shot.png");
    expect(container.querySelector(".tool-execution-card-toggle-status")?.textContent).toContain("failed");
  });
});

describe("ThoughtText & ThinkingBlock", () => {
  it("renders inline code pills, bold, paragraphs, and escapes raw HTML safely", () => {
    const { container } = render(
      <ThoughtText
        text={
          "Inspecting `Header.tsx` and **applyScanProgress**.\n\n- Check `fileDiagnosticRegistry`\n- Ignore <script>alert(1)</script>"
        }
      />,
    );
    const codes = Array.from(container.querySelectorAll("code.thought-inline-code")).map((el) => el.textContent);
    expect(codes).toEqual(["Header.tsx", "fileDiagnosticRegistry"]);
    expect(container.querySelector("strong")?.textContent).toBe("applyScanProgress");
    expect(container.querySelector("script")).toBeNull();
    expect(container.textContent).toContain("<script>alert(1)</script>");
  });

  it("formats Thought for Xs, Thought briefly, Thought process, and live Thinking… Xs labels", () => {
    expect(formatThoughtLabel({ durationMs: 6400 })).toBe("Thought for 6s");
    expect(formatThoughtLabel({ durationMs: 74_000 })).toBe("Thought for 1m 14s");
    expect(formatThoughtLabel({ durationMs: 420 })).toBe("Thought briefly");
    expect(formatThoughtLabel({})).toBe("Thought process");
    expect(formatThoughtLabel({ isStreaming: true, elapsedMs: 4300 })).toBe("Thinking… 4s");
  });

  it("ticks live Thinking… Xs while streaming and collapses to Thought for Xs when finished", () => {
    vi.useFakeTimers();
    const start = new Date("2026-12-06T12:00:00Z").getTime();
    vi.setSystemTime(start);

    const { rerender } = render(
      <ChatCollapseScopeProvider scope="tb-live">
        <ThinkingBlock text="Scanning `Header.tsx`" isStreaming startedAt={start} />
      </ChatCollapseScopeProvider>,
    );
    expect(screen.getByRole("button", { name: "Thinking…" }).getAttribute("aria-expanded")).toBe("true");
    expect(document.querySelector("code.thought-inline-code")?.textContent).toBe("Header.tsx");

    act(() => {
      vi.advanceTimersByTime(4000);
    });
    expect(screen.getByRole("button", { name: "Thinking… 4s" })).toBeTruthy();

    rerender(
      <ChatCollapseScopeProvider scope="tb-live">
        <ThinkingBlock text="Scanning `Header.tsx`" isStreaming={false} durationMs={6000} />
      </ChatCollapseScopeProvider>,
    );
    const btn = screen.getByRole("button", { name: "Thought for 6s" });
    expect(btn.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(btn);
    expect(btn.getAttribute("aria-expanded")).toBe("true");
    expect(document.querySelector("code.thought-inline-code")?.textContent).toBe("Header.tsx");
  });
});

describe("AgentActivityGroup Antigravity thoughts & focus", () => {
  it("renders per-step collapsible Thought for Xs rows and rich tool details when expanded", () => {
    const items: ActivityItem[] = [
      {
        kind: "thinking",
        id: "th-1",
        text: "Located `Header.tsx` and tracing `applyScanProgress`.",
        durationMs: 6000,
      },
      {
        kind: "tool",
        id: "t-1",
        intent: {
          id: "t-1",
          role: "tool",
          text: "",
          tool: { name: "workspace_read_file", arguments: { path: "src/Header.tsx", start_line: 1, end_line: 450 }, status: "pending" },
        },
        result: {
          id: "t-1-r",
          role: "success",
          text: "",
          tool: { name: "workspace_read_file", arguments: { path: "src/Header.tsx", start_line: 1, end_line: 450 }, status: "success", durationMs: 42, result: "ok" },
        },
      },
      {
        kind: "thinking",
        id: "th-2",
        text: "Found missing context menu handlers.",
        durationMs: 10_000,
      },
    ];

    const { container } = render(
      <ChatCollapseScopeProvider scope="aag-antigravity">
        <AgentActivityGroup items={items} />
      </ChatCollapseScopeProvider>,
    );

    // Header reads the first thought's first line; the tool count sits apart, on the right
    const groupBtn = screen.getByRole("button", { name: /^Located Header\.tsx and tracing applyScanProgress\./ });
    expect(container.querySelector(".agent-activity-group-meta")?.textContent).toBe("1");
    fireEvent.click(groupBtn);

    // Each thought is its own collapsible row
    const th1 = screen.getByRole("button", { name: "Thought for 6s" });
    const th2 = screen.getByRole("button", { name: "Thought for 10s" });
    expect(th1.getAttribute("aria-expanded")).toBe("false");
    expect(th2.getAttribute("aria-expanded")).toBe("false");

    // Expand the first thought — formatted inline code pills appear
    fireEvent.click(th1);
    const pills = Array.from(container.querySelectorAll("code.thought-inline-code")).map((el) => el.textContent);
    expect(pills).toEqual(["Header.tsx", "applyScanProgress"]);

    // Tool row shows rich filename + line range
    expect(container.querySelector(".tool-execution-card-toggle-detail")?.textContent).toBe("Header.tsx #L1-450");
  });

  it("shows persistent focusText header and live thinking preview even while collapsed", () => {
    const items: ActivityItem[] = [
      {
        kind: "tool",
        id: "t-done",
        intent: { id: "t-done", role: "tool", text: "", tool: { name: "Read", arguments: { path: "App.tsx" }, status: "pending" } },
        result: { id: "t-done-r", role: "success", text: "", tool: { name: "Read", arguments: { path: "App.tsx" }, status: "success", durationMs: 12, result: "ok" } },
      },
      {
        kind: "thinking",
        id: "stream",
        text: "Checking `Header.tsx` layout styles now.",
        isStreaming: true,
        startedAt: Date.now(),
      },
    ];

    const { container } = render(
      <ChatCollapseScopeProvider scope="aag-live-preview">
        <AgentActivityGroup
          items={items}
          focusText="Inspecting Verse project checker and header icon customization"
        />
      </ChatCollapseScopeProvider>,
    );

    expect(
      screen.getByRole("button", {
        name: /Inspecting Verse project checker and header icon customization/,
      }),
    ).toBeTruthy();
    const preview = container.querySelector(".agent-activity-group-live-thought");
    expect(preview).not.toBeNull();
    expect(preview?.querySelector("code.thought-inline-code")?.textContent).toBe("Header.tsx");
  });
});
