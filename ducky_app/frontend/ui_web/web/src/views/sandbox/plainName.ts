const OWNER = /^ducky-(?:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[0-9a-f]{8})-(?=.)/;

/** A stack, container or network by the name its chat gave it: Ducky puts `ducky-<chat>-` in front
 *  so two chats' `shop` never meet. For reading only: actions and meters keep the engine's name. */
export function plainName(name: string, convId = ""): string {
  const own = convId ? `ducky-${convId.toLowerCase()}-` : "";
  if (own && name.startsWith(own) && name.length > own.length) return name.slice(own.length);
  return name.replace(OWNER, "");
}

/** The row a log is asked by: one service of a stack's or pod's own row is `<row id>/<service>`. */
export const logRow = ({ rowId, service }: { rowId: string; service?: string }): string =>
  service && /^(stack|pod):/.test(rowId) ? `${rowId}/${service}` : rowId;

/** An image without the `localhost/ducky-<chat>/` in front of what a chat builds, one that has no
 *  name but its id (or Ducky's own mark on a build) as just that, a digest by its first letters.
 *  For reading only. */
export function plainImage(name: string): string {
  if (/^(?:sha256:)?[0-9a-f]{64}$/.test(name)) return `image without a name (${name.replace("sha256:", "").slice(0, 12)})`;
  const mark = /^(?:localhost\/)?ducky-image-.+-([0-9a-f]{12})[0-9a-f]{20}(?::latest)?$/.exec(name);
  if (mark) return `built image (${mark[1]})`;
  return name.replace(/^(?:localhost\/)?ducky-[^/]+\/(?=.)/, "").replace(/@sha256:([0-9a-f]{12})[0-9a-f]{52}$/, "@$1");
}

/** The containers in a sentence like `in use by ducky-<chat>-shop-web-1`, by the names a person knows. */
export const plainUsers = (text: string): string =>
  text.replace(/\bducky-[^\s,]+/g, (name) =>
    name.startsWith("ducky-box-port-") ? "an opened port" : /^ducky-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(name) ? "a chat's sandbox" : plainName(name),
  );

/** A chat has one cluster, and its engine name (`ducky-<chat>-<hash>`) says nothing to a person. */
export const plainCluster = (name: string): string => (/^ducky-[a-z0-9-]+-[0-9a-f]{8}$/.test(name) ? "cluster" : name);
