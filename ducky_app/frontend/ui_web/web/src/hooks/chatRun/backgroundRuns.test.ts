import { describe, expect, it } from "vitest";
import { getCachedChatMessages, setCachedChatMessages } from "../chatMessagesCache";
import { settleMissedStops, snapshotOf } from "./backgroundRuns";
import { chatRunReducer, initialRunState } from "./chatRunReducer";

describe("settleMissedStops", () => {
  it("a background chat that missed its stop goes idle when the running set no longer has it", () => {
    const running = [
      { type: "send", text: "hi" } as const,
      { type: "sendAccepted", runId: "r1" } as const,
    ].reduce(chatRunReducer, initialRunState);
    setCachedChatMessages("c-missed", snapshotOf(running));
    setCachedChatMessages("c-live", snapshotOf(running));
    expect(getCachedChatMessages("c-missed")?.optimisticRunning).toBe(true);
    settleMissedStops(new Set(["c-live"]));
    expect(getCachedChatMessages("c-missed")?.optimisticRunning).toBe(false);
    expect(getCachedChatMessages("c-live")?.optimisticRunning).toBe(true);
  });
});
