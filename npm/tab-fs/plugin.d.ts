export interface TimelineClickEvent {
  t_ms: number;
  x: number;
  y: number;
  target: string;
  button: string;
}

export interface TimelineKeyEvent {
  t_ms: number;
  key: string;
  chars: number;
}

export interface TimelineShortcutEvent {
  t_ms: number;
  keys: string[];
}

export interface TimelineCueEvent {
  t_ms: number;
  kind: string;
  value: string;
  x?: number | null;
  y?: number | null;
}

export interface VideoTimeline {
  width: number;
  height: number;
  css_width: number;
  css_height: number;
  dpr: number;
  fps: number;
  duration_ms: number;
  frames_written: number;
  unique_frames: number;
  skipped_frames: number;
  cursor: boolean;
  clicks: TimelineClickEvent[];
  keys: TimelineKeyEvent[];
  shortcuts: TimelineShortcutEvent[];
  cues: TimelineCueEvent[];
}

export interface ParsedPluginArgs {
  input: string;
  timelinePath: string;
  output: string;
  captionsPath: string;
  opts: Record<string, string>;
}

export interface PluginContext extends ParsedPluginArgs {
  timeline: VideoTimeline;
}

export interface VttEntry {
  startMs: number;
  endMs: number;
  text: string;
}

export function parsePluginArgs(argv?: string[]): ParsedPluginArgs;
export function readTimeline(timelinePath: string): VideoTimeline;
export function formatVttTimestamp(ms: number): string;
export function buildWebVtt(entries: VttEntry[]): string;
export function runRecordingPlugin(
  handler: (ctx: PluginContext) => Promise<void | string | { vtt?: string }> | void | string | { vtt?: string },
  argv?: string[]
): Promise<void>;
