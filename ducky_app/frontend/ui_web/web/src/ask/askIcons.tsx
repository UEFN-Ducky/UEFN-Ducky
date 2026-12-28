import type { ReactNode } from "react";

/** Line icons only the launcher's dialogs and menu use, drawn like the ones in `icons/Icons.tsx`. */
const line = (paths: ReactNode) => () => (
  <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
    {paths}
  </svg>
);

export const AskIcons = {
  ArrowLeft: line(<path d="M19 12H5M12 19l-7-7 7-7" />),
  ArrowRight: line(<path d="M5 12h14M12 5l7 7-7 7" />),
  Bell: line(<path d="M18 8a6 6 0 00-12 0c0 7-3 9-3 9h18s-3-2-3-9M13.7 21a2 2 0 01-3.4 0" />),
  Clipboard: line(<><rect x="8" y="2" width="8" height="4" rx="1" /><path d="M16 4h2a2 2 0 012 2v14a2 2 0 01-2 2H6a2 2 0 01-2-2V6a2 2 0 012-2h2" /></>),
  Cut: line(<><circle cx="6" cy="6" r="3" /><circle cx="6" cy="18" r="3" /><path d="M20 4L8.1 15.9M14.5 14.5L20 20M8.1 8.1L12 12" /></>),
  Inspect: line(<path d="M16 18l6-6-6-6M8 6l-6 6 6 6" />),
  Link: line(<path d="M10 13a5 5 0 007.5.5l3-3a5 5 0 00-7-7l-1.7 1.7M14 11a5 5 0 00-7.5-.5l-3 3a5 5 0 007 7l1.7-1.7" />),
  NewTab: line(<path d="M18 13v6a2 2 0 01-2 2H5a2 2 0 01-2-2V8a2 2 0 012-2h6M15 3h6v6M10 14L21 3" />),
  Pin: line(<><path d="M20 10c0 6-8 12-8 12s-8-6-8-12a8 8 0 0116 0z" /><circle cx="12" cy="10" r="3" /></>),
  Print: line(<><path d="M6 9V2h12v7M6 18H4a2 2 0 01-2-2v-5a2 2 0 012-2h16a2 2 0 012 2v5a2 2 0 01-2 2h-2" /><rect x="6" y="14" width="12" height="8" /></>),
  SelectAll: line(<path d="M5 3a2 2 0 00-2 2M19 3a2 2 0 012 2M21 19a2 2 0 01-2 2M5 21a2 2 0 01-2-2M9 3h1M14 3h1M9 21h1M14 21h1M3 9v1M3 14v1M21 9v1M21 14v1M8 8h8v8H8z" />),
  Smile: line(<><circle cx="12" cy="12" r="10" /><path d="M8 14s1.5 2 4 2 4-2 4-2M9 9h.01M15 9h.01" /></>),
};
