import { lazy, Suspense, useCallback, useEffect, useState } from "react";

import { useLatestRequest } from "../hooks/useLatestRequest";
import { onApiReady } from "../hooks/onApiReady";
import {
  resolvePluginEditorForFile,
  usePluginContributions,
} from "../hooks/usePluginContributions";
import { useWatchProjectFile } from "../hooks/useWatchProjectFile";
import { requestOpenStore } from "../navigation/deepLinks";
import { PluginFilePane } from "../plugin-ui/PluginFilePane";
import { DuckyParadeOverlay } from "./DuckyParade";

import {
  isVerseFile,
  isEditableTextFile,
  isPanelReadOnlyFile,
  isExtEncodedPath,
  isBinaryProjectFile,
} from "../verse-editor";
import {
  classifyFilePath,
  isAudioFilePath,
  isImageFilePath,
  isModelFilePath,
  isVideoFilePath,
} from "../verse-editor/utils/fileKind";
import { useContentRoot } from "../verse-editor/hooks/useContentRoot";

import { AudioFilePane } from "./AudioFilePane";
import { CtrlWheelZoomRoot } from "./CtrlWheelZoomRoot";
import { ImageFilePane } from "./ImageFilePane";
import { VideoFilePane } from "./VideoFilePane";

const TextEditorHost = lazy(() =>
  import("../verse-editor/TextEditorHost").then((m) => ({ default: m.TextEditorHost })),
);

const VerseEditorHost = lazy(() =>
  import("../verse-editor/VerseEditorHost").then((m) => ({ default: m.VerseEditorHost })),
);

interface FileEditorPaneProps {
  relativePath: string;
  variant?: "default" | "focus";
}

function ReadOnlyFilePane({ relativePath }: FileEditorPaneProps) {
  const [content, setContent] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const beginRequest = useLatestRequest(relativePath);

  const loadContent = useCallback(
    (options?: { showLoading?: boolean }) => {
      const showLoading = options?.showLoading ?? true;
      const isCurrent = beginRequest();
      return onApiReady((api) => {
        if (!isCurrent()) return;
        if (showLoading) setLoading(true);
        setError(null);
        void api
          .read_project_file(relativePath)
          .then((result) => {
            if (!isCurrent()) return;
            if (result.kind === "image" || result.media_url) {
              setError("This file is an image — reopen the tab to preview it.");
              setContent(null);
              return;
            }
            if (result.binary_preview === "true") {
              setContent(result.content);
              return;
            }
            setContent(result.content);
          })
          .catch((e: unknown) => {
            if (!isCurrent()) return;
            setContent(null);
            setError(e instanceof Error ? e.message : "Failed to read file");
          })
          .finally(() => {
            if (isCurrent()) setLoading(false);
          });
      });
    },
    [relativePath, beginRequest],
  );

  useEffect(() => {
    const stop = loadContent();
    return () => {
      stop();
    };
  }, [loadContent]);

  useWatchProjectFile(
    relativePath,
    () => {
      void loadContent({ showLoading: false });
    },
    { enabled: !loading },
  );

  if (loading) {
    return <DuckyParadeOverlay size="sm" label="Loading" />;
  }

  if (error) {
    return <div className="ui-status-error">{error}</div>;
  }

  return (
    <div className="selectable-text file-editor-pane file-editor-pane-layout">
      <div data-no-translate className="file-editor-source">
        <CtrlWheelZoomRoot
          className="file-editor-pre"
          storageKey={`uefn-panel-file-zoom:${relativePath}`}
        >
          {content}
        </CtrlWheelZoomRoot>
      </div>
    </div>
  );
}

/** Store slug that can preview .uasset / 3D models when installed. */
const UASSET_PREVIEW_STORE_SLUG = "uefn-asset-viewer";

function wantsAssetPreviewPlugin(relativePath: string, kindHint?: string): boolean {
  if (kindHint === "unreal_asset" || kindHint === "model") return true;
  const kind = classifyFilePath(relativePath);
  return kind === "unreal_asset" || kind === "model" || isModelFilePath(relativePath);
}

/** Binary / Unreal asset files. Opt-in "View raw" shows the hex head, VS Code style. */
function BinaryFilePane({
  relativePath,
  suggestStorePlugin,
}: FileEditorPaneProps & { suggestStorePlugin?: string | null }) {
  const [showRaw, setShowRaw] = useState(false);
  const storeSlug = suggestStorePlugin || null;

  if (showRaw) {
    return <ReadOnlyFilePane key={relativePath} relativePath={relativePath} />;
  }

  return (
    <div className="file-editor-pane file-editor-pane-layout binary-file-pane">
      <div className="ui-status-muted">This file can’t be opened in the editor.</div>
      {storeSlug ? (
        <div className="ui-status-muted binary-file-pane-hint">
          Check the Store for a plugin that can preview this file type.
        </div>
      ) : null}
      <div className="binary-file-pane-actions">
        {storeSlug ? (
          <button
            type="button"
            className="settings-btn general-tab-btn-primary"
            onClick={() => requestOpenStore({ slug: storeSlug })}
          >
            Open Store
          </button>
        ) : null}
        <button type="button" className="settings-btn" onClick={() => setShowRaw(true)}>
          View raw
        </button>
      </div>
    </div>
  );
}

/** Loads once to catch backend binary_preview for extensionless / mislabeled files. */
function GuardedTextEditor({
  relativePath,
  projectRoot,
  readOnly,
}: {
  relativePath: string;
  projectRoot: string;
  readOnly: boolean;
}) {
  const contrib = usePluginContributions();
  const [gate, setGate] = useState<
    "loading" | "text" | "binary" | "image" | "model" | "audio" | "video"
  >("loading");

  useEffect(() => {
    let cancelled = false;
    const stop = onApiReady((api) => {
      void api
        .read_project_file(relativePath)
        .then((result) => {
          if (cancelled) return;
          if (result.kind === "model") {
            setGate("model");
          } else if (result.kind === "image" && result.media_url) {
            setGate("image");
          } else if (result.kind === "audio" && result.media_url) {
            setGate("audio");
          } else if (result.kind === "video" && result.media_url) {
            setGate("video");
          } else if (result.binary_preview === "true" || result.kind === "binary" || result.kind === "unreal_asset") {
            setGate("binary");
          } else {
            setGate("text");
          }
        })
        .catch(() => {
          if (!cancelled) setGate("text");
        });
    });
    return () => {
      cancelled = true;
      stop();
    };
  }, [relativePath]);

  if (gate === "loading") {
    return <DuckyParadeOverlay size="sm" label="Loading" />;
  }
  if (gate === "model") {
    const claimed = resolvePluginEditorForFile(contrib, relativePath, "model");
    if (claimed) {
      return (
        <PluginFilePane
          pluginId={claimed.pluginId}
          panelId={claimed.panelId}
          relativePath={relativePath}
        />
      );
    }
    return (
      <BinaryFilePane
        key={relativePath}
        relativePath={relativePath}
        suggestStorePlugin={UASSET_PREVIEW_STORE_SLUG}
      />
    );
  }
  if (gate === "image") {
    return <ImageFilePane key={relativePath} relativePath={relativePath} />;
  }
  if (gate === "audio") {
    return <AudioFilePane key={relativePath} relativePath={relativePath} />;
  }
  if (gate === "video") {
    return <VideoFilePane key={relativePath} relativePath={relativePath} />;
  }
  if (gate === "binary") {
    return (
      <BinaryFilePane
        key={relativePath}
        relativePath={relativePath}
        suggestStorePlugin={
          wantsAssetPreviewPlugin(relativePath) ? UASSET_PREVIEW_STORE_SLUG : null
        }
      />
    );
  }
  return (
    <Suspense fallback={<DuckyParadeOverlay size="sm" label="Loading" />}>
      <div className="file-editor-pane file-editor-pane-layout">
        {/* Source only — toolbar/chrome outside monaco may translate visually. */}
        <div data-no-translate className="file-editor-source">
          <TextEditorHost relativePath={relativePath} projectRoot={projectRoot} readOnly={readOnly} />
        </div>
      </div>
    </Suspense>
  );
}

export function FileEditorPane({ relativePath }: FileEditorPaneProps) {
  const contrib = usePluginContributions();
  const [verseEnabled, setVerseEnabled] = useState<boolean | null>(null);
  const [projectRoot, setProjectRoot] = useState("");
  // A restored tab can render before project info sets the content root; re-render then.
  useContentRoot();

  useEffect(() => {
    return onApiReady((api) => {
      void Promise.all([api.is_verse_editor_enabled(), api.get_project_info()])
        .then(([enabled, info]) => {
          setVerseEnabled(enabled);
          setProjectRoot(info.path || "");
        })
        .catch(() => {
          setVerseEnabled(false);
        });
    });
  }, []);

  const kind = classifyFilePath(relativePath);
  // No project is selected, and none is on its way: the editors need one, so a file that opens
  // without it (a chat's sandbox file) is shown read-only instead of loading forever.
  const withoutProject = verseEnabled !== null && !projectRoot;

  // Images / audio / video first — never open as hex/Monaco.
  if (kind === "image" || isImageFilePath(relativePath)) {
    return <ImageFilePane key={relativePath} relativePath={relativePath} />;
  }
  if (kind === "audio" || isAudioFilePath(relativePath)) {
    return <AudioFilePane key={relativePath} relativePath={relativePath} />;
  }
  if (kind === "video" || isVideoFilePath(relativePath)) {
    return <VideoFilePane key={relativePath} relativePath={relativePath} />;
  }

  // 3D models / Unreal assets — plugin-owned when contributed; else binary.
  if (kind === "model" || isModelFilePath(relativePath) || kind === "unreal_asset") {
    const claimed = resolvePluginEditorForFile(contrib, relativePath, kind === "unreal_asset" ? "unreal_asset" : "model");
    if (claimed) {
      return (
        <PluginFilePane
          pluginId={claimed.pluginId}
          panelId={claimed.panelId}
          relativePath={relativePath}
        />
      );
    }
    return (
      <BinaryFilePane
        key={relativePath}
        relativePath={relativePath}
        suggestStorePlugin={UASSET_PREVIEW_STORE_SLUG}
      />
    );
  }

  // Files dragged in from Explorer (ext:).
  if (isExtEncodedPath(relativePath)) {
    if (kind === "binary" || isBinaryProjectFile(relativePath)) {
      return (
        <BinaryFilePane
          key={relativePath}
          relativePath={relativePath}
          suggestStorePlugin={
            wantsAssetPreviewPlugin(relativePath, kind) ? UASSET_PREVIEW_STORE_SLUG : null
          }
        />
      );
    }
    if (withoutProject) return <ReadOnlyFilePane key={relativePath} relativePath={relativePath} />;
    if (!projectRoot) {
      return <DuckyParadeOverlay size="sm" label="Loading" />;
    }
    return (
      <GuardedTextEditor key={relativePath} relativePath={relativePath} projectRoot={projectRoot} readOnly={false} />
    );
  }

  if (verseEnabled === null) {
    return <DuckyParadeOverlay size="sm" label="Loading" />;
  }

  if (withoutProject && kind !== "binary") {
    return <ReadOnlyFilePane key={relativePath} relativePath={relativePath} />;
  }

  const readOnly = isPanelReadOnlyFile(relativePath);

  if (verseEnabled && isVerseFile(relativePath)) {
    return (
      <Suspense fallback={<DuckyParadeOverlay size="sm" label="Loading" />}>
        <div className="file-editor-pane file-editor-pane-layout">
          <VerseEditorHost relativePath={relativePath} projectRoot={projectRoot} readOnly={readOnly} />
        </div>
      </Suspense>
    );
  }

  // Text (including .gitignore / Makefile / extensionless candidates) → Monaco.
  if (verseEnabled && (isEditableTextFile(relativePath) || kind === "text")) {
    return (
      <GuardedTextEditor key={relativePath} relativePath={relativePath} projectRoot={projectRoot} readOnly={readOnly} />
    );
  }

  if (kind === "binary") {
    return (
      <BinaryFilePane
        key={relativePath}
        relativePath={relativePath}
        suggestStorePlugin={
          wantsAssetPreviewPlugin(relativePath, kind) ? UASSET_PREVIEW_STORE_SLUG : null
        }
      />
    );
  }

  return <ReadOnlyFilePane key={relativePath} relativePath={relativePath} />;
}
