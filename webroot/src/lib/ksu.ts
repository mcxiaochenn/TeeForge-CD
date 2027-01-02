/**
 * KernelSU WebUI 桥接层 [KernelSU WebUI bridge]
 *
 * 只暴露最小能力：执行命令、流式执行、读取应用信息。
 * 所有调用都先判断宿主是否存在，并附带超时与回调清理保护，避免异常宿主导致泄漏或永久挂起。
 */

export const MODDIR = '/data/adb/modules/teeforge_cd';
export const DATA_DIR = '/data/adb/teeforge';
export const CONFIG = DATA_DIR + '/config.conf';
// v0.8.0 起二进制由安装脚本扁平化到 runtime/ 根，WebUI 必须调用同一路径。
// Since v0.8.0 the installer flattens binaries into runtime/; the WebUI must use that path.
export const TEEFORGE = MODDIR + '/runtime/teeforge';

export const DEFAULT_EXEC_TIMEOUT_MS = 60_000;

export interface ExecResult {
  code: number;
  stdout: string;
  stderr: string;
}

interface KsuHost {
  exec(command: string, options: string, callback: string): void;
  spawn?(command: string, options?: { cwd?: string }): SpawnChild;
  listPackages?(type: string): string[];
  getPackagesInfo?(packages: string[]): { packageName: string; appLabel: string }[];
}

export interface SpawnChild {
  stdout: { on(event: 'data', cb: (data: string) => void): void };
  stderr: { on(event: 'data', cb: (data: string) => void): void };
  on(event: 'exit', cb: (code: number) => void): void;
  on(event: 'error', cb: (error: unknown) => void): void;
}

function host(): KsuHost | null {
  const candidate = (window as unknown as { ksu?: KsuHost }).ksu;
  return candidate && typeof candidate.exec === 'function' ? candidate : null;
}

export function hasHost(): boolean {
  return host() !== null;
}

let callbackSeq = 0;

export function exec(
  command: string,
  options = '{}',
  timeoutMs = DEFAULT_EXEC_TIMEOUT_MS,
): Promise<ExecResult> {
  return new Promise((resolve, reject) => {
    const bridge = host();
    if (!bridge) {
      reject(new Error('bridge-unavailable'));
      return;
    }
    const effectiveTimeoutMs = timeoutMs > 0 ? timeoutMs : DEFAULT_EXEC_TIMEOUT_MS;
    const callback = `tf_cb_${Date.now()}_${++callbackSeq}`;
    let settled = false;
    const win = window as unknown as Record<string, unknown>;
    const cleanup = () => {
      window.clearTimeout(timer);
      delete win[callback];
    };
    const timer = window.setTimeout(() => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(
        new Error(
          `命令执行超时 [exec timed out after ${Math.round(effectiveTimeoutMs / 1000)}s]`,
        ),
      );
    }, effectiveTimeoutMs);

    win[callback] = (code: number, stdout: string, stderr: string) => {
      if (settled) return;
      settled = true;
      cleanup();
      resolve({ code, stdout: stdout || '', stderr: stderr || '' });
    };
    try {
      bridge.exec(command, options, callback);
    } catch (error) {
      if (!settled) {
        settled = true;
        cleanup();
        reject(error instanceof Error ? error : new Error(String(error)));
      }
    }
  });
}

export function spawn(command: string): SpawnChild | null {
  const bridge = host();
  if (!bridge || typeof bridge.spawn !== 'function') return null;
  try {
    return bridge.spawn(command, { cwd: MODDIR });
  } catch {
    return null;
  }
}

/** 应用名与图标的可选增强；接口不存在时由调用方回退到包名。 */
export async function appLabels(packages: string[]): Promise<Record<string, string>> {
  const bridge = host();
  if (!bridge?.getPackagesInfo || packages.length === 0) return {};
  try {
    const info = bridge.getPackagesInfo(packages);
    const map: Record<string, string> = {};
    for (const item of info) {
      if (item.appLabel) map[item.packageName] = item.appLabel;
    }
    return map;
  } catch {
    return {};
  }
}

export function iconUrl(packageName: string): string {
  return `ksu://icon/${packageName}`;
}
