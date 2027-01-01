// The types the window and the backend share: one file per area in ./panel/, all importable
// from here. A new type goes in its area's file, a new method in its area's file in ./panel/api/.
import type { AgentEvent } from "./panel/agents";
import type { AgentsApi } from "./panel/api/agents";
import type { FilesApi } from "./panel/api/files";
import type { LibraryApi } from "./panel/api/library";
import type { PluginsApi } from "./panel/api/plugins";
import type { SandboxApi } from "./panel/api/sandbox";
import type { SystemApi } from "./panel/api/system";
import type { ToolsApi } from "./panel/api/tools";
import type { WindowApi } from "./panel/api/window";
import type { PanelPushEvent } from "./panel/events";
import type { EditorLayoutState } from "./panel/tabs";

export type * from "./panel/agents";
export type * from "./panel/app";
export type * from "./panel/appData";
export type * from "./panel/chat";
export type * from "./panel/events";
export type * from "./panel/files";
export type * from "./panel/mcp";
export type * from "./panel/plans";
export type * from "./panel/projects";
export type * from "./panel/sandbox";
export type * from "./panel/settings";
export type * from "./panel/skills";
export type * from "./panel/store";
export type * from "./panel/tabs";
export type * from "./panel/team";
export type * from "./panel/usage";
export type * from "./panel/verse";
export type * from "./panel/workflows";

// Runtime helpers live in ./panelTabs (this file is types only); re-exported for old imports.
export {
  nextChatLayoutMode,
  chatTabId,
  fileTabId,
  terminalTabId,
  planTabId,
  usageTabId,
  usageProviderIdFromTab,
  settingsTabId,
  changesTabId,
  workflowsTabId,
  isLegacyWorkflowsTabId,
  discordTabId,
  discordBotIdFromTab,
  duckyProfileTabId,
  duckyProfileIdFromTab,
} from "./panelTabs";

/** Plugin webview tab id — re-exported from plugin-ui for callers that already import panel helpers. */
export { pluginUiTabId, parsePluginUiTabId } from "../plugin-ui/types";

/** Every method the page can call on the app. */
export interface PanelApi
  extends WindowApi,
    LibraryApi,
    FilesApi,
    AgentsApi,
    SystemApi,
    PluginsApi,
    SandboxApi,
    ToolsApi {}

declare global {
  interface Window {
    pywebview?: { api: PanelApi };
    __uefnPushEvent?: (event: AgentEvent) => void;
    __uefnPanelPush?: (event: PanelPushEvent) => void;
    __uefnFocusTabOpen?: (event: { focus_id: string; title: string }) => void;
    __uefnFocusTabActivate?: (event: { focus_id: string; title: string }) => void;
    __uefnFocusTabClose?: (event: { focus_id: string; title: string }) => void;
    __uefnFocusTabReturn?: (event: { focus_id: string; title: string }) => void;
    __uefnFocusTabActive?: (event: { focus_id: string; title: string }) => void;
    __uefnFocusRestoreLayout?: (event: { layout: EditorLayoutState }) => void;
  }
}
