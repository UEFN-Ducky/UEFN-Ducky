import { useMemo } from "react";
import GpuCard from "../views/sandbox/GpuCard";
import { makeGpuApi } from "../views/sandbox/sandboxApi";

/** The GPU switch of the asking chat's project, as its Details have it: the person reads what it
 *  opens and turns it on here. The agent only asked; it can't press it. */
export default function AskGpu({ chatId, onAllowed }: { chatId: string; onAllowed: () => void }) {
  const api = useMemo(() => {
    const own = makeGpuApi(chatId, "this project");
    return {
      ...own,
      set: async (on: boolean) => {
        const reply = await own.set(on);
        if (on && reply.ok) onAllowed();
        return reply;
      },
    };
    // Not `onAllowed`: a new callback must not look for the card again.
  }, [chatId]);
  return <GpuCard api={api} />;
}
