// Chats in the sidebar, their messages, tool calls and attachments.
import type { ChatTab, MessageAuthorDto } from "./tabs";

export interface FolderItem {
  id: string;
  name: string;
  parentId: string;
  sortOrder: number;
  expanded: boolean;
  chats: ChatTab[];
  children: FolderItem[];
  /** When set, clicking the folder opens this group hub chat. */
  groupHubId?: string;
  /** The group hub is muted: the folder is one progress row that never expands. */
  muted?: boolean;
  /** Home project slug for synthetic all-projects wraps and their children. */
  projectSlug?: string;
}

export interface FolderDto {
  id: string;
  name: string;
  parent_id: string;
  sort_order: number;
  group_hub_id?: string;
  project_slug?: string;
  project_name?: string;
}

export interface SidebarChatLayout {
  id: string;
  folder_id: string;
  sort_order: number;
}

export interface SidebarLayoutPatch {
  folders: Array<{ id: string; parent_id: string; sort_order: number }>;
  chats: SidebarChatLayout[];
  /** Which project this layout belongs to (Global Agents is "_no_project"). Empty: the open one. */
  project_slug?: string;
}

export interface ToolCallData {
  id?: string;
  startedAt?: number;
  exitCode?: number;
  name: string;
  arguments: Record<string, unknown>;
  status?: "pending" | "success" | "error" | "cancelled" | string;
  durationMs?: number;
  result?: string;
  /** `load_messages` cut `result` (the card asks `load_tool_result` for the rest). */
  resultTruncated?: boolean;
  /** The whole result's size in bytes, when it was cut. */
  resultBytes?: number;
  /** The page kept only the first lines of a long argument (hooks/chatRun/shortRows). */
  argumentsCut?: boolean;
  llmTokens?: number;
  hint?: string;
  fileEdit?: FileEditData;
  /** Every changed file, grouped under the tool that changed it. */
  fileEdits?: FileEditData[];
  /** The quick helper this call sent. */
  helper?: QuickHelperDto;
}

export interface QuickHelperStep {
  tool: string;
  arguments?: Record<string, unknown>;
}

/** A quick helper: a small agent a Claude Code turn sent to look something up. */
export interface QuickHelperDto {
  id: string;
  /** The agent's call that sent it. */
  call_id: string;
  task: string;
  /** The whole question. */
  prompt?: string;
  model?: string;
  /** partial: it reached its step limit and answered with what it had. */
  state: "working" | "done" | "partial" | "stopped" | "failed";
  /** What it does now, and its last steps. */
  now?: QuickHelperStep | null;
  trail?: QuickHelperStep[];
  steps?: number;
  tokens?: number;
  /** Epoch seconds. */
  started?: number;
  /** How long it took, once it ended. */
  seconds?: number;
  answer?: string;
}

export interface FileEditData {
  path: string;
  before: string;
  after: string;
  linesAdded: number;
  linesRemoved: number;
  kind: "write" | "create";
  /** `load_messages` left `before` / `after` out of a big edit (the card asks
   *  `load_tool_file_edits` for them when its diff is opened). */
  contentOmitted?: boolean;
}

export interface ChatMessage {
  run_id?: string;
  checkpoint?: boolean;
  live_run?: boolean;
  id: number | string;
  role: "user" | "assistant" | "tool" | "success" | "error";
  text: string;
  tool?: ToolCallData;
  attachments?: MessageAttachmentDto[];
  thinking?: string;
  /** Duration of the thinking step in milliseconds (live or persisted). */
  thinkingDurationMs?: number;
  /** True when the turn crashed/stalled mid-stream and this is the kept partial. */
  incomplete?: boolean;
  /** Error text for an interrupted message (shown as a footer on the bubble). */
  error?: string;
  /** Group-chat speaker metadata (name/color/voice). */
  author?: MessageAuthorDto;
  /** Walkthrough ids this message offers as Start buttons (the welcome ducky). */
  tours?: string[];
  /** A user message sent into a running turn (Send now): it sits inside that turn, not before it. */
  steered?: boolean;
  /** When it was sent or saved, epoch seconds (the bubble shows the time). */
  ts?: number;
}

export interface VideoFrameDto {
  path?: string;
  t_s: number;
  abs_path?: string;
  media_url?: string;
}

/** `send_message` / `resend_last_user_message`'s answer. An empty `run_id`: nothing started.
 *  `refused`: why the files or pictures can't go to this model; nothing of the send was kept. */
export interface SendReply {
  run_id: string;
  refused?: string;
  held_for_model?: string;
  queued?: boolean;
  note?: string;
}

export interface MessageAttachmentDto {
  /** Persisted image reference; resolved with account/path checks on resend. */
  stored_conv_id?: string;
  /** audio / motion (an HTML scene whose render(t) draws frame t) come from generated media. */
  kind: "image" | "file" | "video" | "audio" | "motion";
  name: string;
  mime?: string;
  data_base64?: string;
  /** Generated media: the file name in Ducky's generated folder, and its absolute path. */
  generated?: string;
  path?: string;
  /** Generated media: its own file name, and where it is on the PC while it is still there. */
  title?: string;
  source?: string;
  text?: string;
  /** Project Saved/DuckyCaptures path when the snip was mirrored there. */
  project_path?: string;
  /** Video: composer upload id (staging dir). */
  staged_id?: string;
  /** Video: bytes on disk. */
  size_bytes?: number;
  /** Video: absolute file once persisted in a chat (resend). */
  abs_path?: string;
  /** Video: local playback URL (/chat-attachments/...). */
  media_url?: string;
  /** Video: frames the AI saw (non-Gemini recipients). */
  frames?: VideoFrameDto[];
  /** File: how the model got it — pasted "whole", or saved for it to read in "parts". */
  sent?: "whole" | "parts";
}

export interface VideoPrepStatusDto {
  state: "queued" | "preparing_ffmpeg" | "extracting" | "transcribing" | "ready" | "error";
  frames_done: number;
  frames_total: number;
  transcript: "ok" | "none" | "skipped";
  transcript_note: string;
  error: string;
  /** Frames are ready, so the message can be sent even while the transcript is still running. */
  sendable?: boolean;
}

export type VideoAttachmentStatus = "uploading" | "preparing" | "ready" | "error";

export type ComposerAttachment =
  | { id: string; kind: "image"; name: string; mime: string; dataUrl: string; projectPath?: string; storedConvId?: string; storedPath?: string }
  | { id: string; kind: "file"; name: string; mime: string; text: string }
  | {
      id: string;
      kind: "video";
      name: string;
      mime: string;
      sizeBytes: number;
      status: VideoAttachmentStatus;
      progress?: number;
      error?: string;
      stagedId?: string;
      absPath?: string;
      previewUrl?: string;
      /** Background frames/transcript preparation (set once staged). */
      prep?: VideoPrepStatusDto;
    };

export interface FfmpegStatusDto {
  state: "missing" | "installing" | "ready" | "error";
  progress: number;
  error: string;
  version: string;
  bundled?: boolean;
}

export interface VideoSettingsDto {
  ok?: boolean;
  video_max_mb: number;
  video_frames_per_video: number;
  max_images_per_message: number;
  /** Values 0 (= Auto) resolves to for a provider-agnostic caller. */
  auto?: {
    frames_per_video: number;
    max_images_per_message: number;
    /** The picked model's context window as its API reports it; 0 when unknown. */
    context_tokens?: number;
    /** Tokens of attached file text one message may carry (0 = no cap; the API decides). */
    file_max_tokens?: number;
    /** A file over this many tokens is saved and read in parts by the agent (0 = always pasted whole). */
    file_inline_tokens?: number;
  };
  ffmpeg: FfmpegStatusDto;
}
