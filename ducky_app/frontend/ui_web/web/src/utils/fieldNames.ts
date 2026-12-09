/**
 * Every input, textarea and select on the page gets a `name` when it has neither an id nor a
 * name: DevTools flags each such field ("A form field element should have an id or name
 * attribute"), and plugin panels and new components keep adding them.
 * ponytail: one guard for the whole page instead of a name on each of 200+ fields; a field
 * that needs a meaningful name for autofill still sets its own.
 */
const UNNAMED = ["input", "textarea", "select"].map((tag) => `${tag}:not([id]):not([name])`).join(",");

let count = 0;

/** Names the unnamed fields in `root` (itself included). Each name is unique, so radios never group by it. */
export function nameFields(root: Element | Document): void {
  if (root instanceof Element && root.matches(UNNAMED)) root.setAttribute("name", `ducky-field-${++count}`);
  root.querySelectorAll(UNNAMED).forEach((field) => field.setAttribute("name", `ducky-field-${++count}`));
}

/** Names the page's fields now and every field added later. */
export function installFieldNames(doc: Document = document): MutationObserver {
  nameFields(doc);
  const watch = new MutationObserver((records) => {
    for (const record of records) {
      record.addedNodes.forEach((node) => {
        if (node instanceof Element) nameFields(node);
      });
    }
  });
  watch.observe(doc.documentElement, { childList: true, subtree: true });
  return watch;
}
