import type { ChatRow } from "./chatMessageGroups";

/** What a turn the person stopped carries: "Stopped" from this window's Stop, "Cancelled"
 *  once the saved copy is loaded. */
export function stoppedByPerson(error?: string | null): boolean {
  return error === "Stopped" || error === "Cancelled";
}

/** The word under the last turn once it is over: a reply an error cut off never ends in "Done". */
export function turnEndLabel(rows: ChatRow[]): "Done" | "Stopped" | "Interrupted" {
  for (let i = rows.length - 1; i >= 0; i--) {
    const row = rows[i];
    if (row.kind !== "bubble") continue;
    if (row.role === "user" || !row.incomplete || row.isStreaming) return "Done";
    return stoppedByPerson(row.error) ? "Stopped" : "Interrupted";
  }
  return "Done";
}
