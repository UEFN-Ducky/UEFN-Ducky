const OWNER = /^ducky-(?:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[0-9a-f]{8})-(?=.)/;

/** A stack, container or network by the name its chat gave it: Ducky puts `ducky-<chat>-` in front
 *  so two chats' `shop` never meet. For reading only: actions and meters keep the engine's name. */
export function plainName(name: string, convId = ""): string {
  const own = convId ? `ducky-${convId.toLowerCase()}-` : "";
  if (own && name.startsWith(own) && name.length > own.length) return name.slice(own.length);
  return name.replace(OWNER, "");
}
