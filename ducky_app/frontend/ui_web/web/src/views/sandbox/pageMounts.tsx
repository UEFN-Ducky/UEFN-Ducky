// The dashboard's pages beside the Sandboxes list: each mounts lazily through `definePage` with
// its own API object, and PageHost shows the open one.
import { Suspense, lazy, useCallback, useEffect, useState, type ComponentType } from "react";
import { getFocusedChatForAsk } from "../../ask-user/focusedChatForAsk";
import type { SandboxOverview, SandboxRow } from "../../types/panel";
import { setVisibleInterval } from "../../utils/visibleInterval";
import type { AllLogsPageApi } from "./AllLogsPage";
import type { BuildsPageProps } from "./BuildsPage";
import type { ComposeProjectProps } from "./ComposeProject";
import { PageBoundary } from "./detailCards";
import type { SandboxImageRow } from "./ImagesPage";
import type { ModelProject, ModelsPageApi } from "./ModelsPage";
import type { Later, SandboxOsInfo } from "./OsPicker";
import {
  EMPTY_ROW_STATE,
  captureFocusReturn,
  definePage,
  pageClass,
  reconcileRowState,
  withPending,
  type LoadState,
  type RowState,
  type SandboxPageContext,
  type SandboxPageMount,
  type SandboxPageProps,
  type SandboxRow as SandboxContractRow,
  type SandboxTransport,
} from "./pageContract";
import { BETWEEN, commandsFor, projectEngine, projectSetup, type ShellEnv } from "./pageTransport";
import { plainName } from "./plainName";
import type { ProjectListProps } from "./ProjectList";
import type { RunImageProps } from "./RunImage";
import {
  CallError,
  NO_CHAT_FOR_COMPOSE,
  allLogsApi,
  buildInsightApi,
  checkDockerfile,
  devicesOf,
  isRunning,
  kubeChats,
  makeBuildFields,
  makeBuildsApi,
  makeClusterOptionsApi,
  makeComposeApi,
  makeHelmApi,
  makeImageDetailApi,
  makeImagesApi,
  makeInitProjectApi,
  makeRunImageApi,
  makeScanApi,
  makeSignatureApi,
  makeStorageApi,
  makeTemplatesApi,
  makeVolumesApi,
  panelCall,
  panelMetrics,
  panelPods,
  plainFailure,
  refused,
  systemApi,
  watchingApi,
  type Refused,
} from "./sandboxApi";
import type { SettingsShellProps } from "./SettingsShell";
import type { ChatChoice, ImagesShellProps } from "./shellPages";
import type { StorageApi } from "./StoragePage";
import type { TemplatesPageApi } from "./TemplatesPage";
import type { UsagePageApi, UsageRow } from "./UsagePage";
import { LIFECYCLE, POLL_MS, chatTitle, meterName, withMeters, type MetricsNow } from "./viewModel";
import type { VolumesApi } from "./VolumesPage";

/** Every chat with a sandbox, by its title. */
const chatChoices = (rows: readonly SandboxRow[]): ChatChoice[] =>
  rows.flatMap((r) => (r.kind === "sandbox" && r.conv_id ? [{ id: r.conv_id, title: chatTitle(r) ?? "Chat sandbox" }] : []));

/** The object `make` gives for a chat and project, the same one until either changes: pages load in effects keyed on it. */
function keptFor<T>(make: (chat: string, project: string) => T): (chat: string, project?: string) => T {
  let last: { chat: string; project: string; made: T } | null = null;
  return (chat, project = "") => {
    if (!last || last.chat !== chat || last.project !== project) last = { chat, project, made: make(chat, project) };
    return last.made;
  };
}

// ── Page host: one lazy page with its rows, load state, cancellation and focus return ──

interface PageHostProps {
  mount: SandboxPageMount;
  transport: SandboxTransport;
  overview: SandboxOverview | null;
  narrow: boolean;
  /** Rises when the shell's saved rows change or it reconnects: the page lists again. */
  revision: number;
  /** The header's search: only rows whose name has it. */
  query: string;
}

export function PageHost({ mount, transport, overview, narrow, revision, query }: PageHostProps) {
  const [Page, setPage] = useState<ComponentType<SandboxPageContext> | null>(null);
  const [loadError, setLoadError] = useState("");
  const [rows, setRows] = useState<readonly SandboxContractRow[]>([]);
  const [load, setLoad] = useState<LoadState>("loading");
  const [error, setError] = useState<string>();
  const [rowState, setRowState] = useState<RowState>(EMPTY_ROW_STATE);
  const [gen, setGen] = useState(0);
  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    let live = true;
    setPage(null);
    setLoadError("");
    mount.load().then(
      (C) => live && setPage(() => C),
      (e: Error) => live && setLoadError(e.message || "The page didn't load."),
    );
    return () => void (live = false);
  }, [mount, attempt]);

  useEffect(() => {
    const ac = new AbortController();
    transport.list(mount.id, ac.signal).then(
      (next) => {
        if (ac.signal.aborted) return;
        setRows(next);
        setRowState((s) => reconcileRowState(s, next));
        setLoad("ready");
        setError(undefined);
      },
      (raw: unknown) => {
        if (ac.signal.aborted) return;
        const e = plainFailure(raw) as CallError;
        setLoad(/answer|offline|disconnected/i.test(e.message) ? "offline" : "error");
        setError(e.fix ? `${e.message} ${e.fix}` : e.message);
      },
    );
    return () => ac.abort();
  }, [transport, mount, gen, revision]);

  const runCommand = useCallback(
    async (commandId: string, rowIds: readonly string[]) => {
      setRowState((s) => withPending(s, rowIds, commandId));
      try {
        await transport.run(mount.id, commandId, rowIds, new AbortController().signal);
      } finally {
        setRowState((s) => withPending(s, rowIds, null));
        setGen((g) => g + 1);
      }
    },
    [transport, mount],
  );
  const onSelect = useCallback((ids: readonly string[]) => setRowState((s) => ({ selected: new Set(ids), pending: s.pending })), []);

  if (loadError) {
    return (
      <div role="alert" className="sandbox-tab__error">
        <span>{mount.title} didn't load: {loadError}</span>
        <button type="button" onClick={() => setAttempt((a) => a + 1)}>Retry</button>
      </div>
    );
  }
  if (!Page) return <p className="sandbox-tab__muted" role="status">Loading {mount.title}…</p>;
  const found = query ? rows.filter((r) => String((r as { name?: string }).name ?? "").toLowerCase().includes(query)) : rows;
  return (
    <div className={pageClass(mount.id)}>
      <PageBoundary name={mount.title}>
        <Page id={mount.id} rows={found} load={load} error={error} rowState={rowState} onSelect={onSelect}
          commands={commandsFor(mount.id, overview)} runCommand={runCommand} narrow={narrow}
          captureFocus={captureFocusReturn} transport={transport} />
      </PageBoundary>
    </div>
  );
}

const StatsPane = lazy(() => import("./StatsPane"));
const InitProject = lazy(() => import("./InitProject"));

/** What this Ducky leaves out (`sandbox_os_get` says; it needs no chat and no engine). `null` while it is asked. */
function useLater(): Later | null {
  const [later, setLater] = useState<Later | null>(null);
  useEffect(() => {
    let live = true;
    void panelCall<({ ok: true } & SandboxOsInfo) | Refused>("sandbox_os_get", "").then(
      (r) => live && setLater(refused(r) ? {} : r.not_in_this_version ?? {}),
      () => live && setLater({}),
    );
    return () => void (live = false);
  }, []);
  return later;
}

/** The sentences for the features in `keys` this Ducky leaves out, shown in place of their controls. */
function LaterNotice({ said }: { said: string[] }) {
  return (
    <div className="sandbox-tab__muted" role="status">
      {said.map((s) => <p key={s}>{s}</p>)}
    </div>
  );
}

/** `Page`, or the sentence of each feature in `keys` that is left out: no control that leads to a refusal. */
function laterOr<P extends object>(keys: (keyof Later)[], Page: ComponentType<P>): ComponentType<P> {
  return function LaterPage(props: P) {
    const later = useLater();
    if (!later) return <p className="sandbox-tab__muted" role="status">Loading…</p>;
    const said = keys.map((k) => later[k]).filter((s): s is string => !!s);
    return said.length ? <LaterNotice said={said} /> : <Page {...props} />;
  };
}

/** Every dashboard page but the Sandboxes list, in tab order, each with its own API props. */
export function buildPageMounts(env: ShellEnv): SandboxPageMount[] {
  const runImageApi = makeRunImageApi(env); // one object for the tab's life: RunImage keys effects on it
  // The chat Compose previews for: the selected project row's owner, else the tab's chat.
  let composeChat = "";
  const composeApi = makeComposeApi(() => composeChat); // one object: ComposeProject keys effects on it
  const volumesApi = makeVolumesApi(env.chatId);
  const storageApi = makeStorageApi(env.chatId);
  const buildFields = makeBuildFields(env.chatId);
  const buildsApi = makeBuildsApi(env.chatId);
  /** What another page asked for: the image Run image starts with, the build to do again. */
  let imageToRun = "";
  let buildAgain: string | null = null;
  const imagesApi = makeImagesApi((update) => {
    buildAgain = update.job;
    env.goTo("builds");
  });
  const templatesFor = keptFor(makeTemplatesApi);
  const starterFor = keptFor(makeInitProjectApi);
  // An image without a name is asked for by its id.
  const imageRef = (image: SandboxImageRow) => (image.name && !image.name.includes("<none>") ? image.name : image.id);
  const imageParts: Pick<ImagesShellProps, "api" | "detail" | "scan" | "signature" | "run" | "openRow"> = {
    api: imagesApi,
    detail: (image) => makeImageDetailApi(imageRef(image)),
    scan: (image) => makeScanApi(imageRef(image)),
    signature: (image) => makeSignatureApi(imageRef(image), image.conv_id || env.chatId()),
    run: (name) => {
      imageToRun = name;
      env.goTo("containers");
    },
    openRow: (rowId) => env.show(rowId, "details"),
  };
  /** The listed row a usage line is about: both go by the meter's name. */
  const rowOfUse = (u: UsageRow) => {
    const name = u.name.startsWith(`${u.sandbox}/`) ? u.name.slice(u.sandbox.length + 1) : u.name;
    return env.rows().find((r) => r.kind !== "sandbox" && (r.conv_id ?? "") === u.sandbox && meterName(r) === name);
  };
  const usageApi: UsagePageApi = {
    async usage(range) {
      const r: Awaited<ReturnType<UsagePageApi["usage"]>> = await watchingApi.usage(range);
      if (!r.ok) return r;
      // Each by the name the list gives it; a container that ended since has nothing to stop.
      const listedAs = (u: UsageRow): UsageRow => {
        const row = rowOfUse(u);
        if (!row) return u;
        const stack = row.kind !== "stack" && row.project ? `${plainName(row.project, row.conv_id)} › ` : "";
        return { ...u, title: `${stack}${row.name}`, ended: !isRunning(row) && !BETWEEN.has(row.state) };
      };
      return { ...r, rows: r.rows.map(listedAs) };
    },
    async stop(u) {
      const row = rowOfUse(u);
      if (!row) return { ok: false, error: `${u.name} is no longer listed.` };
      await env.act(row.id, "stop");
      return { ok: true };
    },
    open: (u) => {
      const row = rowOfUse(u);
      if (row) env.show(row.id, "stats");
    },
  };
  function StacksPageWith(ProjectList: ComponentType<ProjectListProps>, ComposeProject: ComponentType<ComposeProjectProps>) {
    return function StacksPage(ctx: SandboxPageProps) {
      const [starter, setStarter] = useState(false);
      const projectId = [...ctx.rowState.selected][0];
      const projectChat = projectId ? env.rows().find((r) => r.id === projectId)?.conv_id : undefined;
      composeChat = projectChat || env.chatId();
      const later = useLater();
      return (
        <>
          <ProjectList {...ctx} setup={projectSetup(env.overview())} engine={projectEngine(env.overview())} devices={devicesOf} />
          {!later ? null : later.stacks ? (
            <LaterNotice said={[later.stacks]} />
          ) : composeChat ? (
            <ComposeProject key={composeChat} api={composeApi} availableFiles={[]} availableProfiles={[]} onOpenSource={() => undefined}
              onOpenView={(view, service) => env.openByName(service, view === "limits" ? "details" : view)} />
          ) : (
            <p className="sandbox-tab__muted" role="status">{NO_CHAT_FOR_COMPOSE}</p>
          )}
          {later && !later.stacks && composeChat ? (<>
            <button type="button" className="sandbox-tab__more-rows" aria-expanded={starter} onClick={() => setStarter((s) => !s)}>
              {starter ? "Hide starter files" : "Add container files to a project that has none…"}
            </button>
            {starter ? (
              <PageBoundary name="Starter files">
                <Suspense fallback={null}><InitProject key={composeChat} api={starterFor(composeChat)} /></Suspense>
              </PageBoundary>
            ) : null}
          </>) : null}
        </>
      );
    };
  }
  function BudgetsPage() {
    const [now, setNow] = useState<MetricsNow | null>(null);
    const ov = env.overview();
    useEffect(() => {
      let live = true;
      const ask = () =>
        void panelCall<MetricsNow & { ok?: boolean }>("sandbox_metrics", [], 0, "").then((r) => live && r?.ok !== false && setNow(r), () => undefined);
      ask();
      const stop = setVisibleInterval(ask, POLL_MS);
      return () => {
        live = false;
        stop();
      };
    }, []);
    return (
      <Suspense fallback={<p className="sandbox-tab__muted" role="status">Loading…</p>}>
        <StatsPane rows={withMeters(env.rows().filter((r) => LIFECYCLE.has(r.kind)), now)} os={ov?.os} metrics={panelMetrics} pods={panelPods}
          vmMemoryMb={now?.vm?.memory_mb ?? null} pcFreeMb={now?.pc?.free_mb ?? null} onSelect={(id) => env.open(id, "stats")} />
      </Suspense>
    );
  }
  return [
    definePage<RunImageProps>({
      id: "containers",
      title: "Run image",
      load: () => import("./RunImage"),
      props: () => {
        const ov = env.overview();
        return {
          api: runImageApi, project: env.project(), permissions: ov?.permissions ?? [], supports: ov?.supports ?? [],
          initialRef: imageToRun || undefined, generation: env.generation(), onFocusRow: (id) => env.open(id, "details"), onStale: env.reload,
        };
      },
    }),
    definePage<ImagesShellProps>({
      id: "images",
      title: "Images",
      load: () => import("./shellPages").then((m) => ({ default: m.ImagesShell })),
      props: (ctx) => ({
        ...ctx, ...imageParts,
        allowed: { chats: chatChoices(env.rows()), chatId: env.chatId(), asked: env.refusedImage(), onAsked: env.settleRefused },
      }),
    }),
    definePage<SandboxPageProps>({
      id: "stacks",
      title: "Projects",
      load: async () => {
        const [list, compose] = await Promise.all([import("./ProjectList"), import("./ComposeProject")]);
        return { default: StacksPageWith(list.default, compose.default) };
      },
      props: (ctx) => ctx,
    }),
    definePage<SandboxPageProps>({
      id: "networks",
      title: "Networks",
      load: () => import("./shellPages").then((m) => ({ default: m.NetworksShell })),
      props: (ctx) => ctx,
    }),
    definePage<SandboxPageProps & { chatId?: string; chatIds?: readonly string[]; chatTitles?: Readonly<Record<string, string>>; openChatId?: string; helmApi?: typeof makeHelmApi; optionsApi?: typeof makeClusterOptionsApi }>({
      id: "clusters",
      title: "Clusters",
      load: async () => ({ default: laterOr(["cluster", "kube"], (await import("./KubernetesPane")).default) }),
      props: (ctx) => {
        const chats = kubeChats(env.rows());
        const openChatId = getFocusedChatForAsk();
        const chatTitles = Object.fromEntries(env.rows().flatMap((r) => (r.conv_id && chatTitle(r) ? [[r.conv_id, chatTitle(r)!]] : [])));
        return { ...ctx, chatId: env.chatId() || env.unlistedChat?.() || "", chatIds: chats.length ? chats : [openChatId], chatTitles, openChatId, helmApi: makeHelmApi, optionsApi: makeClusterOptionsApi };
      },
    }),
    definePage<SandboxPageProps>({ id: "budgets", title: "Use and limits", load: async () => ({ default: BudgetsPage }), props: (ctx) => ctx }),
    definePage<BuildsPageProps>({
      id: "builds",
      title: "Builds",
      load: () => import("./BuildsPage"),
      props: (ctx) => ({
        api: buildsApi, fields: buildFields, check: checkDockerfile, insight: buildInsightApi, narrow: ctx.narrow,
        retryJob: buildAgain, onRetryTaken: () => void (buildAgain = null),
        onOpenImage: () => env.goTo("images"), onConnect: () => env.goTo("containers"),
      }),
    }),
    definePage<{ api: VolumesApi }>({
      id: "volumes",
      title: "Volumes",
      load: () => import("./VolumesPage").then((m) => ({ default: m.VolumesPage })),
      props: () => ({ api: volumesApi }),
    }),
    definePage<{ api: StorageApi }>({
      id: "storage",
      title: "Storage",
      load: () => import("./shellPages").then((m) => ({ default: m.StorageShell })),
      props: () => ({ api: storageApi }),
    }),
    definePage<{ api: ModelsPageApi; projects: readonly ModelProject[] }>({
      id: "models",
      title: "Models",
      load: () => import("./ModelsPage"),
      props: () => ({
        api: systemApi,
        projects: env.rows().flatMap((r) => (r.kind === "stack" && r.conv_id && r.project ? [{ chat_id: r.conv_id, project: r.project, title: chatTitle(r) }] : [])),
      }),
    }),
    definePage<SettingsShellProps>({
      id: "settings",
      title: "Settings",
      load: () => import("./SettingsShell"),
      props: (ctx) => ({ os: env.overview()?.os, goTo: env.goTo, onReset: env.reload, narrow: ctx.narrow }),
    }),
    definePage<{ api: TemplatesPageApi; hasChat: boolean; hasProject: boolean }>({
      id: "templates",
      title: "Templates",
      load: () => import("./TemplatesPage"),
      props: () => {
        const chat = env.chatId();
        // The project of the chat's sandbox, not of a Compose row picked in it.
        const project = env.rows().find((r) => r.kind === "sandbox" && r.conv_id === chat)?.project ?? "";
        return { api: templatesFor(chat, project), hasChat: !!chat, hasProject: !!project };
      },
    }),
    definePage<{ api: UsagePageApi }>({
      id: "usage",
      title: "Usage",
      load: () => import("./shellPages").then((m) => ({ default: m.UsageShell })),
      props: () => ({ api: usageApi }),
    }),
    definePage<{ api: AllLogsPageApi }>({ id: "all-logs", title: "All logs", load: () => import("./AllLogsPage"), props: () => ({ api: allLogsApi }) }),
    definePage<{ chatId: string }>({
      id: "tools",
      title: "Developer tools",
      load: () => import("./shellPages").then((m) => ({ default: m.ToolsPage })),
      props: () => ({ chatId: env.chatId() }),
    }),
  ];
}
