/** A panel call that answered `{ok: false}` or threw: its reason, else "" (it worked). */
export async function callFailure(call: () => Promise<unknown> | undefined): Promise<string> {
  try {
    const res = (await call()) as { ok?: boolean; error?: string } | undefined | null;
    return res && typeof res === "object" && res.ok === false ? res.error || "It didn't work." : "";
  } catch (err) {
    return err instanceof Error ? err.message : String(err);
  }
}
