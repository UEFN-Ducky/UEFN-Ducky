// Follows a cluster's start that answered early, for the Kubernetes page and its options card.
import type { KubeAnswer, KubeApi } from "./KubernetesPane";

/** How often a start that goes on by itself is asked after. */
export const START_POLL_MS = 3000;

export const STARTING_TEXT =
  "The cluster is starting. The first start makes a Linux VM of its own and downloads Kubernetes, which can take many minutes. It goes on when you leave this page.";
export const SETTING_UP_TEXT = "Ducky's Linux VM is being set up first, which takes a few minutes. The cluster starts by itself after it.";

/** Follows a start that answered early to its end and answers how it ended. `again` asks for the same
 *  start: while the VM is set up it has no job yet, and a second ask starts no second one. */
export async function followStart(
  api: Pick<KubeApi, "job">,
  first: KubeAnswer,
  again: () => Promise<KubeAnswer>,
  say: (text: string) => void,
  signal: AbortSignal,
): Promise<KubeAnswer> {
  /** False once the page is closed; a hidden window waits without asking. */
  const pause = async () => {
    do await new Promise((done) => setTimeout(done, START_POLL_MS));
    while (!signal.aborted && document.hidden);
    return !signal.aborted;
  };
  let answer = first;
  while (answer.ok && answer.state === "setting_up") {
    say(SETTING_UP_TEXT);
    if (!(await pause())) return answer;
    answer = await again();
  }
  if (!answer.ok || answer.state !== "starting" || !answer.job || !api.job) return answer;
  say(STARTING_TEXT);
  const id = String(answer.job.id);
  while (await pause()) {
    const now = await api.job(id).catch(() => null);
    if (now?.ok) {
      const { state, error, lines } = now.job;
      if (state === "done") return answer;
      if (state !== "queued" && state !== "running") return { ok: false, code: "invalid", error: error || "The cluster did not start." };
      const last = lines?.[lines.length - 1]?.trim();
      say(last ? `${STARTING_TEXT} Now: ${last}` : STARTING_TEXT);
    } else if (now?.code === "not_found") return answer; // Ducky was restarted: the overview says what there is
  }
  return answer;
}
