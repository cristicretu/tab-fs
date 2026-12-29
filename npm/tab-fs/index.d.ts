import type { ChildProcess, StdioOptions } from "node:child_process";

export interface CommonOptions {
  cwd?: string;
  env?: NodeJS.ProcessEnv;
  stdio?: StdioOptions;
  /** Extra plugin directory (or array of directories) prepended to TAB_FS_PLUGINS_DIR. */
  pluginsDir?: string | string[];
}

export interface LaunchOptions extends CommonOptions {
  port?: number;
  headless?: boolean;
  url?: string;
}

export interface ProbeOptions extends CommonOptions {
  cdpPorts?: number[];
  bidiPorts?: number[];
}

export interface MountOptions extends CommonOptions {
  cdpPorts?: number[];
  bidiPorts?: number[];
  safariWebdriverPort?: number;
  noSafari?: boolean;
  screencast?: "off" | "jpeg" | "png";
  port?: number;
  noMount?: boolean;
  verbose?: boolean;
}

export interface InitPluginOptions extends CommonOptions {
  lang?: "node" | "sh" | "python" | "rust";
  dir?: string;
  link?: boolean;
}

export interface LinkPluginOptions extends CommonOptions {
  force?: boolean;
}

export interface DiscoveredPlugin {
  name: string;
  path: string;
  source: "env" | "user" | "path";
  executable: boolean;
}

export interface CtlResult {
  ok: boolean;
  command: string;
  duration_ms: number;
  url_after?: string;
  title_after?: string;
  error?: string;
  [key: string]: unknown;
}

export function resolveBinaryPath(): string;
export function run(args: string[], opts?: CommonOptions): string;
export function spawn(args: string[], opts?: CommonOptions): ChildProcess;
export function launch(browser: string, opts?: LaunchOptions): string;
export function probe(opts?: ProbeOptions): unknown;
export function mount(mountpoint?: string, opts?: MountOptions): ChildProcess;
export function listPlugins(opts?: CommonOptions): DiscoveredPlugin[];
export function initPlugin(name: string, opts?: InitPluginOptions): string;
export function linkPlugin(name: string, binPath: string, opts?: LinkPluginOptions): string;
export function removePlugin(name: string, opts?: CommonOptions): string;
export function pluginSpec(opts?: CommonOptions): Record<string, unknown>;
export function ctl(tabDir: string, command: string): CtlResult;
