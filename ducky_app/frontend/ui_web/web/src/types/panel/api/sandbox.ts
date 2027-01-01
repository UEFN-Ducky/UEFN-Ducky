// Type-only: the sandbox pages own their reply shapes; this names the methods they call.
import type {
  Comparison,
  DiagnosticPreview,
  NoticesReply,
  RecoveryField,
  RecoveryPreview,
  RecoveryResult,
  TimelineFilter,
  TimelineReply,
} from "../../../views/sandbox/ActivityPane";
import type { AllLogsReply } from "../../../views/sandbox/AllLogsPage";
import type { AllowedImagesAnswer } from "../../../views/sandbox/AllowedImagesCard";
import type { BuildCacheAnswer } from "../../../views/sandbox/BuildCacheField";
import type { InsightReply } from "../../../views/sandbox/BuildInsight";
import type { BuildRecord, BuildRequest } from "../../../views/sandbox/BuildsPage";
import type { CheckApi } from "../../../views/sandbox/CheckDialog";
import type { ClusterAnswer, ClusterChoice, ClusterGiven, ClusterPort, ClusterThing } from "../../../views/sandbox/ClusterOptions";
import type { ActionResult, ComposeInputs, ComposePreview, ServiceAction } from "../../../views/sandbox/ComposeProject";
import type { ConnectionsAnswer, ExtraFolderAnswer, KeysAnswer, WouldAnswer } from "../../../views/sandbox/ConnectionsCard";
import type { SandboxRules } from "../../../views/sandbox/DetailsPane";
import type { DevicesAnswer } from "../../../views/sandbox/DevicesCard";
import type { EditorDoor } from "../../../views/sandbox/DevToolsCard";
import type { OwnDistro } from "../../../views/sandbox/DistroPicker";
import type { SavedFile } from "../../../views/sandbox/FileEditor";
import type { GpuReply } from "../../../views/sandbox/GpuCard";
import type { ImageFacts, ImageTagAnswer } from "../../../views/sandbox/ImageDetail";
import type { BaseUpdates, ImageContents } from "../../../views/sandbox/ImagesPage";
import type { InitProjectChoices, InitProjectFound, InitProjectPreview } from "../../../views/sandbox/InitProject";
import type { CopyResult, InspectDir, InspectFile } from "../../../views/sandbox/InspectPane";
import type { KubeApi } from "../../../views/sandbox/KubernetesPane";
import type { BudgetPatch, SetLimits } from "../../../views/sandbox/LimitsPopover";
import type { MoveAction, MoveReply } from "../../../views/sandbox/MoveDialog";
import type { PortAction, PortsReply } from "../../../views/sandbox/PortsCard";
import type { CertsState, MirrorsState, MirrorValues, ProxyPlace, ProxyState, ProxyValues } from "../../../views/sandbox/ProxyCard";
import type { ResetPreview, ResetRefusal } from "../../../views/sandbox/ResetDialog";
import type { OwnMachineInfo } from "../../../views/sandbox/OsPicker";
import type { Revision } from "../../../views/sandbox/RevisionsCard";
import type { RunImageApi } from "../../../views/sandbox/RunImage";
import type { RuntimesList } from "../../../views/sandbox/RuntimesCard";
import type { ScanReport } from "../../../views/sandbox/ScanPane";
import type { BackupRule, VolumeSchedule } from "../../../views/sandbox/BackupSchedule";
import type { CleanupLast, CleanupNow, CleanupRule, StartProject } from "../../../views/sandbox/ScheduleCard";
import type { ImageSigner, SignatureAnswer } from "../../../views/sandbox/SignatureChip";
import type { SlowVmAnswer } from "../../../views/sandbox/SlowVmNotice";
import type { VmSnapshots } from "../../../views/sandbox/SnapshotsCard";
import type { MetricsFetch, PodFigure } from "../../../views/sandbox/StatsPane";
import type { StorageApi } from "../../../views/sandbox/StoragePage";
import type { SyncAnswer, SyncRemoved } from "../../../views/sandbox/SyncCard";
import type { OpenSandboxShell } from "../../../views/sandbox/TerminalTab";
import type { VolumeAt, VolumeFacts, VolumeToolJob } from "../../../views/sandbox/VolumeFiles";
import type { VolumesApi } from "../../../views/sandbox/VolumesPage";
import type {
  SandboxActionName,
  SandboxAnswer,
  SandboxApp,
  SandboxArgs,
  SandboxBackup,
  SandboxBakeTarget,
  SandboxBuildCheck,
  SandboxCheck,
  SandboxClockJob,
  SandboxComposeKube,
  SandboxDevcontainer,
  SandboxDone,
  SandboxFileChanges,
  SandboxFileCount,
  SandboxHealth,
  SandboxHelmRelease,
  SandboxHubImage,
  SandboxInspection,
  SandboxJob,
  SandboxJobAnswer,
  SandboxKit,
  SandboxLogLine,
  SandboxModels,
  SandboxNetRule,
  SandboxOs,
  SandboxOverview,
  SandboxPage,
  SandboxPlace,
  SandboxPreview,
  SandboxRecoveryState,
  SandboxRefusal,
  SandboxReply,
  SandboxRow,
  SandboxRowKind,
  SandboxRunFiles,
  SandboxRunReading,
  SandboxSettings,
  SandboxStackRun,
  SandboxStatus,
  SandboxSwitch,
  SandboxTemplate,
  SandboxTerminal,
  SandboxUsage,
  SandboxVariables,
  SandboxVmDisk,
  SandboxWatch,
} from "../sandbox";

/** The Sandbox tab and the walls around a chat's programs. */
export interface SandboxApi {
  /** The chat's sandbox (programs, size, evidence pictures) for its context panel. */
  sandbox_status?(conv_id: string): Promise<SandboxStatus>;
  sandbox_stop_program?(conv_id: string, pid?: number): Promise<{ ok: boolean; error?: string }>;
  sandbox_delete?(conv_id: string): Promise<{ ok: boolean; error?: string }>;
  sandbox_apps?(): Promise<{ ok: boolean; apps?: SandboxApp[]; error?: string }>;
  sandbox_relaunch?(conv_id: string, name: string): Promise<{ ok: boolean; pid?: number; error?: string }>;
  sandbox_open_folder?(conv_id: string): Promise<{ ok: boolean; path?: string; error?: string }>;
  // Sandbox dashboard (S8.4–S8.52). Optional until Ducky-Backend serves each; names and
  // parameters: SANDBOX_PANEL_METHODS in types/sandboxFixtures.ts.
  sandbox_overview?(): Promise<SandboxReply<SandboxOverview>>;
  sandbox_rows?(cursor?: string, limit?: number, kind?: SandboxRowKind | ""): Promise<SandboxReply<SandboxPage<SandboxRow>>>;
  sandbox_settings_get?(): Promise<SandboxReply<{ settings: SandboxSettings }>>;
  sandbox_settings_set?(settings: Partial<SandboxSettings>, generation: number): Promise<SandboxReply<{ settings: SandboxSettings }>>;
  sandbox_checks?(): Promise<SandboxReply<{ checks: SandboxCheck[] }>>;
  sandbox_logs?(row_id: string, cursor?: string, limit?: number, since?: string, until?: string): Promise<SandboxReply<SandboxPage<SandboxLogLine>>>;
  sandbox_terminals?(row_id?: string): Promise<SandboxReply<{ terminals: SandboxTerminal[] }>>;
  /** `range` is 10m, 1h or 24h (StatsPane); the reply's `history_note` says how long history is kept. */
  sandbox_metrics?: MetricsFetch;
  sandbox_pods?(row_id: string): Promise<SandboxReply<{ pods: PodFigure[] }>>;
  sandbox_action?(row_id: string, action: SandboxActionName, generation: number): Promise<SandboxReply<{ job: SandboxJob }>>;
  sandbox_preview?(row_id: string): Promise<SandboxReply<{ preview: SandboxPreview }>>;
  sandbox_transfer?(row_id: string, direction: "in" | "out", host_path: string, guest_path: string, replace?: boolean, chat_id?: string): Promise<SandboxReply<{ job: SandboxJob }>>;
  sandbox_backup?(row_id: string, label?: string): Promise<SandboxReply<{ job: SandboxJob }>>;
  sandbox_backups?(row_id: string, cursor?: string, chat_id?: string): Promise<SandboxReply<SandboxPage<SandboxBackup>>>;
  sandbox_restore?(backup_id: string, generation: number): Promise<SandboxReply<{ job: SandboxJob }>>;
  sandbox_inspect?(row_id: string): Promise<SandboxInspection | { unavailable: string } | SandboxRefusal>;
  sandbox_jobs?(cursor?: string, limit?: number): Promise<SandboxReply<SandboxPage<SandboxJob>>>;
  sandbox_revisions?(cursor?: string, limit?: number, project?: string, compare?: unknown): Promise<SandboxReply<SandboxPage<Revision>>>;
  sandbox_recovery?(): Promise<SandboxReply<{ recovery: SandboxRecoveryState }>>;
  sandbox_recover?(action: "adopt" | "stop_all" | "forget", generation: number): Promise<SandboxReply<{ job: SandboxJob }>>;
  // Methods the sandbox pages call, under the pages' own names (SANDBOX_PANEL_METHODS has the params).
  sandbox_kube_overview?: KubeApi["overview"];
  sandbox_kube_action?: KubeApi["action"];
  sandbox_image_preview?: RunImageApi["sandbox_image_preview"];
  sandbox_image_transfer?: RunImageApi["sandbox_image_transfer"];
  sandbox_registry_connect?: RunImageApi["sandbox_registry_connect"];
  sandbox_registry_revoke?: RunImageApi["sandbox_registry_revoke"];
  sandbox_container_create?: RunImageApi["sandbox_container_create"];
  sandbox_job?: RunImageApi["sandbox_job"];
  sandbox_job_cancel?: RunImageApi["sandbox_job_cancel"];
  sandbox_shell?: OpenSandboxShell;
  sandbox_stop_container?(conv_id: string, name: string): Promise<{ ok: boolean; error?: string }>;
  sandbox_build_history?(cursor?: string, limit?: number): Promise<SandboxReply<SandboxPage<BuildRecord>>>;
  sandbox_build_start?(request: BuildRequest, chat_id?: string): Promise<SandboxReply<{ build: BuildRecord }>>;
  sandbox_build_cancel?(job_id: string): Promise<SandboxReply<{ build: BuildRecord }>>;
  /** `cursor` is the last answer's `next_cursor`: only newer log lines come back. */
  sandbox_build_watch?(job_id: string, cursor?: string): Promise<SandboxReply<{ build: BuildRecord; next_cursor?: string | null }>>;
  sandbox_check?: CheckApi["start"];
  sandbox_check_result?: CheckApi["result"];
  sandbox_rules?(conv_id: string): Promise<SandboxAnswer<SandboxRules>>;
  sandbox_set_budget?(patch: BudgetPatch): Promise<SandboxAnswer<object>>;
  sandbox_vm_remove?(): Promise<SandboxAnswer<object>>;
  sandbox_image_remove?(id: string, force?: boolean): Promise<{ ok: boolean; error?: string }>;
  sandbox_timeline?(job_id: string, filter?: TimelineFilter): Promise<SandboxAnswer<TimelineReply>>;
  sandbox_diagnostic_preview?(): Promise<SandboxAnswer<DiagnosticPreview>>;
  sandbox_compose_preview?(inputs: ComposeInputs, chat_id?: string): Promise<SandboxAnswer<ComposePreview>>;
  sandbox_service_action?(service: string, action: ServiceAction, chat_id?: string, project?: string, request_id?: string, generation?: number): Promise<ActionResult | SandboxRefusal>;
  sandbox_files?(row_id: string, path: string): Promise<SandboxAnswer<InspectDir | InspectFile>>;
  sandbox_file_open?(row_id: string, path: string): Promise<SandboxAnswer<Record<string, unknown>>>;
  sandbox_copy_out?(row_id: string, path: string, dry_run?: boolean): Promise<SandboxAnswer<CopyResult>>;
  sandbox_storage_preview?: StorageApi["storage_preview"];
  sandbox_storage_apply?: StorageApi["storage_apply"];
  sandbox_storage_usage?: StorageApi["storage_usage"];
  // Last-healthy comparison (ActivityPane's RecoveryApi, served by changes.rs): this PC's only.
  sandbox_change_compare?(project: string, service: string): Promise<SandboxAnswer<Comparison>>;
  sandbox_change_propose?(project: string, service: string, field: RecoveryField): Promise<SandboxAnswer<RecoveryPreview>>;
  /** Refused with `stale_preview` when the preview no longer matches. */
  sandbox_change_apply?(project: string, service: string, preview_id: number): Promise<SandboxAnswer<RecoveryResult>>;
  sandbox_change_undo?(project: string, service: string): Promise<SandboxAnswer<RecoveryResult>>;
  sandbox_restore_copy?: VolumesApi["restore_copy"];
  // The mounted tab's calls (panel.rs; SandboxView's panelCall looks them up by name).
  sandbox_vm_start?(): Promise<SandboxAnswer<object>>;
  sandbox_vm_stop?(): Promise<SandboxAnswer<object>>;
  sandbox_volumes?: VolumesApi["inventory"];
  sandbox_volume_cutover?: VolumesApi["cutover"];
  sandbox_volume_remove?: VolumesApi["remove"];
  sandbox_volume_attach?: NonNullable<VolumesApi["attach"]>;
  sandbox_volume_detach?: NonNullable<VolumesApi["detach"]>;
  sandbox_delete_volumes?(row_ids: string[], generation: number): Promise<SandboxReply<object>>;
  sandbox_compose_apply?(token: string, chat_id?: string): Promise<SandboxAnswer<Record<string, unknown>>>;
  sandbox_compose_services?(): Promise<SandboxAnswer<Record<string, unknown>>>;
  /** The chat's compose files, as paths from its sandbox folder (`work/page/compose.yaml`). */
  sandbox_compose_files?(chat_id?: string): Promise<SandboxAnswer<{ files: { path: string }[]; truncated: boolean }>>;
  sandbox_service_publish?(row_ids: string[], generation: number): Promise<SandboxReply<object>>;
  sandbox_network_join?(row_ids: string[], generation: number): Promise<SandboxReply<object>>;
  sandbox_network_leave?(row_ids: string[], generation: number): Promise<SandboxReply<object>>;
  sandbox_processes?(row_id: string, cursor?: string): Promise<SandboxAnswer<Record<string, unknown>>>;
  sandbox_clear?(row_ids: string[], generation: number): Promise<SandboxReply<object>>;
  sandbox_os_get?(chat_id?: string): Promise<SandboxAnswer<SandboxOs>>;
  sandbox_os_set?(os: string, chat_id?: string): Promise<SandboxAnswer<{ os: string }>>;
  /** Per-row caps; a refusal with `ask` is confirmed and sent again with force. */
  sandbox_set_limits?: SetLimits;
  // One feature file each (sandbox/tab/*.rs hands the call on). An `action` a feature doesn't
  // know is refused with the ones it does.
  sandbox_debug_shell?(row_id: string): ReturnType<OpenSandboxShell>;
  sandbox_gpu?(action: string, chat_id?: string, project?: string): Promise<GpuReply>;
  sandbox_devices?(action: "list" | "allow" | "take_back", device?: string, chat_id?: string): Promise<DevicesAnswer>;
  sandbox_image_search?(query: string): Promise<SandboxAnswer<{ rows: SandboxHubImage[] }>>;
  /** `running` while the scan goes on: ask again. */
  sandbox_image_scan?(image: string): Promise<SandboxAnswer<ScanReport | { running: true }>>;
  sandbox_image_sbom?(image: string, save_to?: string): Promise<SandboxAnswer<ImageContents>>;
  sandbox_image_signature?(image: string): Promise<SignatureAnswer>;
  /** `check` answers the signature against this project's rule. */
  sandbox_signature_rules?(action: "list" | "check" | "expect" | "forget", image?: string, identity?: string, chat_id?: string): Promise<SignatureAnswer | SandboxAnswer<{ rules: Record<string, ImageSigner> | unknown[] }>>;
  sandbox_allowed_images?(action: "list" | "add" | "remove", pattern?: string, chat_id?: string): Promise<AllowedImagesAnswer>;
  sandbox_base_updates?(refresh?: boolean): Promise<SandboxAnswer<BaseUpdates>>;
  /** `value` is sent once and never comes back: the answer has names only. */
  sandbox_build_secrets?(action: string, name?: string, value?: string): Promise<SandboxAnswer<{ secrets: string[] }>>;
  sandbox_build_ssh?(action: string, path?: string): Promise<SandboxAnswer<{ keys: string[]; name?: string }>>;
  sandbox_build_cache?(action: string, repo?: string, chat_id?: string): Promise<BuildCacheAnswer>;
  /** `on` null only reads; no project = every stack of the chat. */
  sandbox_watch?(project: string, on: boolean | null, chat_id?: string): Promise<SandboxAnswer<{ projects: SandboxWatch[] }>>;
  sandbox_helm?(action: string, args: SandboxArgs, chat_id?: string): Promise<SandboxAnswer<{ releases?: SandboxHelmRelease[]; job?: { id: string } }>>;
  sandbox_place?(action: string, folder?: string): Promise<SandboxAnswer<SandboxPlace>>;
  sandbox_vm_disk?(action: string, gb?: number): Promise<SandboxAnswer<SandboxVmDisk | { started: boolean; note?: string }>>;
  sandbox_sync?(action: string, folder?: string, chat_id?: string): Promise<SyncAnswer | SyncRemoved>;
  sandbox_project_move?(action: MoveAction, project: string, target?: string): Promise<MoveReply>;
  sandbox_schedule?(action: "get" | "set" | "preview", rule?: CleanupRule | null): Promise<SandboxAnswer<{ rule: CleanupRule; start: CleanupRule; last: CleanupLast | null } | CleanupNow>>;
  /** `get` with no volume answers every one that ever had a schedule; `try` makes the scheduled backup now. */
  sandbox_backup_schedule?(action: "get" | "set" | "try", volume_id?: string, rule?: BackupRule | null): Promise<SandboxAnswer<{ schedule: VolumeSchedule } | { schedules: VolumeSchedule[] }>>;
  /** No project = only the list. */
  sandbox_autostart?(project: string, on: boolean): Promise<SandboxAnswer<{ projects: StartProject[] }>>;
  /** `list` answers `projects` and `ready`, `check` whether a name may be reached, a change its project. */
  sandbox_net_rules?(action: "list" | "set" | "allow" | "block" | "check", rules?: SandboxArgs, chat_id?: string): Promise<SandboxAnswer<{ projects: SandboxNetRule[]; ready: { id: string; label: string; names: string[] }[] } | { project: SandboxNetRule } | { name: string; allowed: boolean; why: string }>>;
  /** `on` null only looks. */
  sandbox_slow_vm?(on?: boolean | null): Promise<SlowVmAnswer>;
  sandbox_own_distro?(action: string, distro?: string): Promise<SandboxAnswer<{ distros: OwnDistro[] } | { linked: boolean; line?: string }>>;
  /** Whether a chat has a Linux machine of its own; only the person sets it. `remove` takes one a deleted chat left and answers its job. */
  sandbox_own_machine?(action: "get" | "set" | "remove", chat_id?: string, own?: boolean | null): Promise<SandboxAnswer<OwnMachineInfo> | SandboxJobAnswer>;
  sandbox_models?(action: string, args?: SandboxArgs): Promise<SandboxAnswer<SandboxModels>>;
  sandbox_vm_migrate?(): Promise<SandboxJobAnswer>;
  sandbox_all_logs?(cursor?: string, limit?: number, filter?: SandboxArgs): Promise<AllLogsReply>;
  /** Answers its job at once (the Save window may stay open); `options {job}` asks how it goes. */
  sandbox_log_save?(row_id: string, options?: SandboxArgs): Promise<SandboxAnswer<{ job: { id: string; state: "running" | "done" | "cancelled" | "failed"; path?: string; lines?: number; bytes?: number; error?: string } }>>;
  /** `seen` comes from the read or the save before: a file that changed since is a `conflict`. */
  sandbox_file_write?(row_id: string, path: string, text: string, seen?: string): Promise<SavedFile>;
  sandbox_file_delete?(row_id: string, path: string, confirm?: string): Promise<SandboxAnswer<SandboxFileCount>>;
  sandbox_file_mkdir?(row_id: string, path: string): Promise<SandboxAnswer<{ path: string }>>;
  sandbox_folder_copy?(row_id: string, direction: "in" | "out" | "status" | "cancel", host_path: string, guest_path: string, confirm?: string, chat_id?: string): Promise<SandboxAnswer<SandboxFileCount | { job: { id: string; state: string; text: string; bytes: number; done_bytes: number; result: unknown } }>>;
  sandbox_file_changes?(row_id: string): Promise<SandboxAnswer<SandboxFileChanges>>;
  sandbox_container_state?(row_id: string, action: "pause" | "resume" | "kill", signal?: string): Promise<SandboxAnswer<{ name: string; row_id: string; state: "running" | "paused" | "stopped"; containers: string[]; text: string; memory_mb?: number | null; signal?: string }>>;
  sandbox_container_rename?(row_id: string, name: string): Promise<SandboxAnswer<{ name: string; row_id: string; container: string; text: string }>>;
  sandbox_container_save_image?(row_id: string, tag: string, changes?: SandboxArgs): Promise<SandboxAnswer<{ name: string; row_id: string; not_in_it: string[]; env_left_out: string[]; warning: string; image?: string; check?: boolean }>>;
  sandbox_container_edit?(row_id: string, spec: Record<string, unknown>, generation: number): Promise<SandboxDone>;
  sandbox_run_line?(line: string): Promise<SandboxAnswer<{ reading: SandboxRunReading }>>;
  /** One path per line, a later file wins. The values fill the form, which shows names only. */
  sandbox_env_file?(path: string, chat_id?: string): Promise<SandboxAnswer<{ variables: { name: string; value: string; secret: boolean }[]; problems: unknown[] }>>;
  sandbox_volume_create?(name: string, project: string, chat_id?: string, note?: string): Promise<SandboxAnswer<{ volume: string; id: string }>>;
  sandbox_volume_clone?(volume_id: string, name: string): Promise<SandboxAnswer<{ job: VolumeToolJob }>>;
  sandbox_volume_empty?(volume_id: string, identity: string, backup?: boolean): Promise<SandboxAnswer<{ job: VolumeToolJob }>>;
  /** Without a path: who uses it, and nothing starts. */
  sandbox_volume_files?(volume_id: string, path?: string, action?: string, text?: string, seen?: string): Promise<SandboxAnswer<VolumeFacts & { at?: VolumeAt }>>;
  sandbox_volume_export?(volume_id: string): Promise<SandboxAnswer<{ job: VolumeToolJob }>>;
  sandbox_volume_import?(volume_id: string, identity: string): Promise<SandboxAnswer<{ job: VolumeToolJob }>>;
  sandbox_image_detail?(image: string): Promise<SandboxAnswer<{ image: ImageFacts }>>;
  sandbox_image_tag?(action: string, image: string, tag?: string): Promise<ImageTagAnswer>;
  sandbox_build_insight?(job_id: string): Promise<SandboxAnswer<InsightReply>>;
  sandbox_build_check?(request: Partial<BuildRequest>): Promise<SandboxAnswer<SandboxBuildCheck>>;
  sandbox_bake?(action: string, request: Record<string, unknown>): Promise<SandboxAnswer<{ targets: SandboxBakeTarget[]; job?: { id: string } }>>;
  /** `command`: a line, or its words. Follow it with sandbox_stack_jobs `result`. */
  sandbox_stack_job?(project: string, service: string, command: string | string[], chat_id?: string, start_needed?: boolean): Promise<SandboxAnswer<{ run: SandboxStackRun }>>;
  /** For `result` and `cancel`, `job` is the run's id. */
  sandbox_stack_jobs?(action: "list" | "on" | "off" | "run" | "result" | "cancel", project: string, job?: string, chat_id?: string): Promise<SandboxAnswer<{ jobs: SandboxClockJob[] } | { run: SandboxStackRun }>>;
  sandbox_stack_scale?(project: string, service: string, copies: number, chat_id?: string): Promise<SandboxAnswer<{ stack: string; service: string; copies: number; memory_mb: number | null }>>;
  sandbox_init_project?(action: string, chat_id?: string, choices?: InitProjectChoices | null): Promise<SandboxAnswer<{ projects: InitProjectFound[]; databases: string[]; truncated: boolean } | InitProjectPreview | { written: string[]; kept: string[] }>>;
  sandbox_compose_kube?(project: string, chat_id?: string): Promise<SandboxAnswer<SandboxComposeKube>>;
  sandbox_cluster_options?(action: string, options?: ClusterGiven | null, chat_id?: string): Promise<ClusterAnswer<Partial<ClusterChoice> & { things?: ClusterThing[]; lines?: string[]; yaml?: string; loses?: string[] }>>;
  sandbox_cluster_forward?(action: "open" | "close" | "list", target?: string, chat_id?: string): Promise<ClusterAnswer<{ ports: ClusterPort[] }>>;
  /** `copy` and `add` are off until the person turns on `sandbox_own_kubectl`. */
  sandbox_kubeconfig?(action: "status" | "copy" | "add" | "remove", chat_id?: string): Promise<ClusterAnswer<{ context?: string | null; kubeconfig?: string; file?: string; note?: string }>>;
  /** A name or range that is taken is a `conflict`; the answer's fields are vm/networks.rs's own. */
  sandbox_network_edit?(action: string, network: string, options?: SandboxArgs): Promise<SandboxAnswer<Record<string, unknown>>>;
  sandbox_proxy?(action: "get" | "save" | "test", values?: ProxyValues | { place: ProxyPlace } | null): Promise<SandboxAnswer<ProxyState | { seconds: number; via: string }>>;
  sandbox_certs?(action: "list" | "add" | "on" | "off" | "remove", id?: string): Promise<SandboxAnswer<CertsState>>;
  sandbox_mirrors?(action: "list" | "save" | "remove" | "limit", values?: MirrorValues | null): Promise<SandboxAnswer<MirrorsState | { limit: number | null; left: number | null; hours?: number }>>;
  /** Every action answers the whole list. `lan_open` is off until the person turns on `sandbox_home_ports`. */
  sandbox_open_port?(action: PortAction, row_id: string, port?: number): Promise<PortsReply>;
  sandbox_usage?(range?: string): Promise<SandboxAnswer<SandboxUsage>>;
  sandbox_notices?(action: string, values?: SandboxArgs): Promise<SandboxAnswer<Partial<NoticesReply>>>;
  sandbox_diagnostics_save?(parts: string[]): Promise<SandboxAnswer<{ path: string; bytes?: number }>>;
  sandbox_templates?(action: string, args?: SandboxArgs, chat_id?: string): Promise<SandboxAnswer<{ templates: SandboxTemplate[]; default: string; not_in_it: unknown } | { job: Partial<SandboxJob> } | Record<string, unknown>>>;
  sandbox_kit?(action: string, args?: SandboxArgs, chat_id?: string): Promise<SandboxAnswer<SandboxKit>>;
  /** The person's alone: no agent tool reaches it. */
  sandbox_snapshots?(action: string, id?: string, label?: string): Promise<SandboxAnswer<VmSnapshots | { job: Partial<SandboxJob> }>>;
  sandbox_keys?(action: "list" | "save" | "allow" | "remove", args?: SandboxArgs, chat_id?: string): Promise<KeysAnswer>;
  sandbox_connections?(chat_id?: string, cursor?: string, check?: string): Promise<ConnectionsAnswer | WouldAnswer>;
  sandbox_extra_folders?(action: "get" | "allow" | "take_back", folder?: string, chat_id?: string): Promise<ExtraFolderAnswer>;
  sandbox_env?(action: "list" | "set" | "from_file" | "remove", args?: SandboxArgs, chat_id?: string): Promise<SandboxAnswer<SandboxVariables>>;
  sandbox_run_files?(chat_id?: string): Promise<SandboxAnswer<SandboxRunFiles>>;
  sandbox_runtimes?(action: string, language?: string, version?: string): Promise<SandboxAnswer<RuntimesList | { language?: string; version?: string; adding?: boolean }>>;
  sandbox_devcontainer?(action: string, args?: SandboxArgs, chat_id?: string): Promise<SandboxAnswer<{ items: unknown[] } | SandboxDevcontainer | { job_id: string; name: string }>>;
  /** Off until the person turns on `sandbox_engine_door`. */
  sandbox_engine_door?(action: string): Promise<SandboxAnswer<SandboxSwitch & { address?: string }>>;
  sandbox_ssh_door?(action: string, chat_id?: string): Promise<SandboxAnswer<EditorDoor>>;
  sandbox_health?(): Promise<SandboxAnswer<SandboxHealth>>;
  sandbox_reset?(action: string): Promise<ResetPreview | ResetRefusal | SandboxAnswer<{ job: Partial<SandboxJob> }>>;
  // The person's own clicks (S8.5, S5.4, S3.13, S8.35): panel methods, never agent tools.
  walls_enable_wsl?(): Promise<{ ok: boolean; restart_needed?: boolean; error?: string }>;
  walls_allow_apparmor?(): Promise<{ ok: boolean; error?: string }>;
  walls_allow_local?(conv_id: string, on: boolean): Promise<{ ok: boolean; local_servers?: boolean; restart?: string[]; error?: string }>;
  walls_update_wsl?(): Promise<SandboxAnswer<object>>;
  /** A `not_found` refusal means WSL Settings isn't installed. */
  wsl_open_settings?(): Promise<SandboxAnswer<object>>;
}
