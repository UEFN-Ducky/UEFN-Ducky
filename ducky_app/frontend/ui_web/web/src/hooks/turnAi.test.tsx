// @vitest-environment jsdom
import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

const contrib = vi.hoisted(() => ({
  llm_providers: [
    { id: "openai", label: "OpenAI", plugin_id: "openai", icon_data_url: "data:image/png;base64,T1BFTkFJ" },
    { id: "anthropic", label: "Anthropic", plugin_id: "anthropic", icon_data_url: "data:image/png;base64,QU5USA==" },
  ],
  llm_coding_agents: [
    { id: "codex", label: "Codex", plugin_id: "openai" },
    { id: "claude_code", label: "Claude Code", plugin_id: "anthropic" },
  ],
}));
vi.mock("./usePluginContributions", () => ({ usePluginContributions: () => contrib }));

import { AgentActivityPanel } from "../components/AgentActivityPanel";
import { installBackgroundRuns } from "./chatRun/backgroundRuns";
import { getTurnAi, setTurnAi } from "./turnAi";
import { pushLocalAgentEvent } from "./useAgentEventBus";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

it("keeps the AI each chat's turn runs on, from its turn_ai event", () => {
  vi.useFakeTimers();
  installBackgroundRuns();
  pushLocalAgentEvent({ type: "turn_ai", conv_id: "bus-chat", run_id: "r1", coding_agent: "codex", model: "gpt-5.2", provider: "" });
  vi.advanceTimersByTime(500);
  expect(getTurnAi("bus-chat")).toEqual({ codingAgent: "codex", model: "gpt-5.2", provider: "" });
  expect(getTurnAi("other-chat")).toBeUndefined();
});

it("the working row shows the logo of the AI that runs the turn, not of the one picked", () => {
  // Dec 13 2026: Claude Code was picked in the composer while a Codex turn ran, and the row
  // showed a ducky that told neither.
  render(
    <AgentActivityPanel lines={[]} isWaitingOnLinked={false} waitingCount={0} chatId="mix-chat"
      chatCodingAgent="claude_code" chatModel="claude-fable-5-2" statusText="Codex is working…" />,
  );
  // Until the turn says which AI runs it: the chat's own.
  expect(screen.getByRole("img").getAttribute("src")).toBe(contrib.llm_providers[1].icon_data_url);
  act(() => setTurnAi("mix-chat", { coding_agent: "codex", model: "gpt-5.2" }));
  const logo = screen.getByRole("img");
  expect(logo.getAttribute("src")).toBe(contrib.llm_providers[0].icon_data_url);
  expect(logo.getAttribute("alt")).toBe("Codex · gpt-5.2");
  expect(document.querySelector(".agent-activity-panel-duck")?.getAttribute("title")).toBe("Codex · gpt-5.2");
});

it("an AI whose gateway has no logo keeps the ducky", () => {
  render(<AgentActivityPanel lines={[]} isWaitingOnLinked={false} waitingCount={0} chatId="plain-chat" chatCodingAgent="ducky" />);
  expect(document.querySelector(".agent-activity-panel-ai")).toBeNull();
  expect(document.querySelector(".agent-activity-panel-duck")?.childElementCount).toBe(1);
});
