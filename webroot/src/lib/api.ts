/**
 * 命令封装 [Command wrappers]
 *
 * 所有后端调用都走 `--json`，统一解析 `{ok,data}` / `{ok,error}`。
 * 前端不拼业务逻辑，只做参数与错误搬运。
 */

import {
  CONFIG,
  DATA_DIR,
  MODDIR,
  TEEFORGE,
  exec,
  hasHost,
  spawn,
} from './ksu';

export interface ApiErrorPayload {
  stage?: string;
  code?: string;
  message?: string;
  hint?: string;
  raw?: unknown;
}

export class ApiError extends Error {
  stage?: string;
  code?: string;
  hint?: string;
  raw?: unknown;

  constructor(payload: ApiErrorPayload, fallback = 'command failed') {
    super(payload.message || fallback);
    this.name = 'ApiError';
    this.stage = payload.stage;
    this.code = payload.code;
    this.hint = payload.hint;
    this.raw = payload.raw;
  }
}

interface Envelope<T> {
  ok: boolean;
  data?: T;
  error?: ApiErrorPayload;
}

function command(args: string): string {
  return `${TEEFORGE} --config ${CONFIG} ${args} --json`;
}

function parseEnvelope<T>(stdout: string, exitCode: number): T {
  const text = stdout.trim();
  const start = text.indexOf('{');
  const end = text.lastIndexOf('}');
  if (start < 0 || end <= start) {
    throw new ApiError(
      { message: text || `命令无输出 [no output], exit ${exitCode}` },
      'invalid response',
    );
  }
  let envelope: Envelope<T>;
  try {
    envelope = JSON.parse(text.slice(start, end + 1)) as Envelope<T>;
  } catch {
    throw new ApiError({ message: text.slice(0, 400) }, 'invalid JSON');
  }
  if (!envelope.ok) {
    throw new ApiError(envelope.error ?? { message: 'unknown error' });
  }
  return envelope.data as T;
}

/** 一次性执行，等待结果。 */
export async function call<T>(args: string): Promise<T> {
  if (!hasHost()) throw new ApiError({ message: 'bridge-unavailable' });
  const result = await exec(command(args), JSON.stringify({ cwd: MODDIR }));
  return parseEnvelope<T>(result.stdout, result.code);
}

/**
 * 流式执行：stderr 是进度日志，stdout 最后输出 JSON 信封。
 * 宿主没有 spawn 时退回一次性执行（没有实时日志，但结果一致）。
 */
export async function callStream<T>(
  args: string,
  onLog?: (chunk: string) => void,
): Promise<T> {
  if (!hasHost()) throw new ApiError({ message: 'bridge-unavailable' });
  const child = spawn(command(args));
  if (!child) return call<T>(args);

  return new Promise<T>((resolve, reject) => {
    let stdout = '';
    child.stdout.on('data', (chunk) => {
      stdout += chunk;
    });
    child.stderr.on('data', (chunk) => {
      onLog?.(chunk);
    });
    child.on('exit', (code) => {
      try {
        resolve(parseEnvelope<T>(stdout, code));
      } catch (error) {
        reject(error);
      }
    });
    child.on('error', (error) => {
      reject(new ApiError({ message: String(error) }));
    });
  });
}

// ---------------------------------------------------------------- 数据类型

export interface Bootstrap {
  device: {
    brand: string;
    model: string;
    name: string;
    android: string;
    sdk: string;
    security_patch: string;
    abi: string;
    soc_model: string;
    soc_manufacturer: string;
    verified_boot: string;
  };
  system: { kernel: string; selinux: string };
  module: { version: string; version_code: number };
  root: { method: string; version: string };
  config: { keybox_source: 'remote' | 'rkp'; keybox_remote_slot: 1 | 2 | 3; target_mode: 'auto' | 'manual' };
  capabilities: { rkp_platform: boolean; rkp_supported: boolean; rkp_artifacts: boolean };
  paths: { rkp_dir: string; keybox_dir: string };
}

export interface TargetList {
  mode: 'auto' | 'manual';
  backends: string[];
  packages: { name: string; uids: number[]; selected: boolean }[];
  counts: { installed: number; selected: number };
}

export interface ApplyResult {
  mode: string;
  selected: number;
  outcome: { state: string; packages?: number; backends?: number };
}

export type RkpState = 'Qualcomm' | 'Other' | 'Unknown' | 'Conflicting';

export interface RkpStatus {
  supported: boolean;
  platform: { os: string; arch: string; arm64_android: boolean };
  root: { method: string; version: string };
  soc: { state: RkpState; manufacturer: string; model: string; evidence: string[] };
  library: { path: string; present: boolean };
  device: { path: string; present: boolean };
  fingerprint: string;
  server: string;
  blockers: { id: string; detail: string }[];
  artifacts: { exists: boolean; dir: string; meta: Record<string, unknown> | null };
}

export interface RkpArtifacts {
  exists: boolean;
  dir: string;
  keybox: { path: string; size: number; mtime: number | null } | null;
  chain: { path: string; size: number; mtime: number | null } | null;
  meta_file: { path: string; size: number; mtime: number | null } | null;
  meta: Record<string, unknown> | null;
}

// ---------------------------------------------------------------- 具体命令

let stagingSeq = 0;
// 24 KiB（4 的倍数），远低于 Linux 单参数 MAX_ARG_STRLEN（128 KiB）。
const BASE64_CHUNK_SIZE = 24_000;

function toBase64Utf8(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let binary = '';
  const step = 0x8000;
  for (let i = 0; i < bytes.length; i += step) {
    binary += String.fromCharCode(...bytes.subarray(i, i + step));
  }
  return btoa(binary);
}

export const api = {
  bootstrap: () => call<Bootstrap>('--bootstrap'),

  targetList: () => call<TargetList>('--target-list'),
  targetMode: (mode: 'auto' | 'manual') => call<ApplyResult>(`--target-mode ${mode}`),

  rkpStatus: () => call<RkpStatus>('--rkp-status'),
  rkpIssue: (onLog?: (chunk: string) => void) => callStream<Record<string, unknown>>('--rkp-issue', onLog),
  rkpArtifacts: () => call<RkpArtifacts>('--rkp-artifacts'),
  rkpDelete: () => call<{ deleted: boolean; freed_bytes: number }>('--rkp-delete'),

  keybox: (source: 'remote' | 'rkp', slot: 1 | 2 | 3, force: boolean, onLog?: (chunk: string) => void) =>
    callStream<{ source: string; remote_slot: 1 | 2 | 3 | null; targets: { path: string; changed: boolean }[] }>(
      `--keybox --source ${source} --save-selection${source === 'remote' ? ` --remote-slot ${slot}${force ? ' --force' : ''}` : ''}`,
      onLog,
    ),

  /**
   * 手动选择集合：不直接覆写正式 target-selection.json，避免校验或写入失败破坏旧配置；
   * 小负载直接走 stdin，大负载分块写入临时文件后通过 stdin 传给 `--target-apply -` 并清理。
   */
  async targetApply(packages: string[]): Promise<ApplyResult> {
    if (!hasHost()) throw new ApiError({ message: 'bridge-unavailable' });
    const payload = JSON.stringify({ version: 1, packages }, null, 0);
    const encoded = toBase64Utf8(payload);
    const applyCmd = command('--target-apply -');
    const execOptions = JSON.stringify({ cwd: MODDIR });

    if (encoded.length <= BASE64_CHUNK_SIZE) {
      const result = await exec(`printf '%s' '${encoded}' | base64 -d | ${applyCmd}`, execOptions);
      return parseEnvelope<ApplyResult>(result.stdout, result.code);
    }

    const tmp = `${DATA_DIR}/.target-selection.${Date.now()}.${++stagingSeq}.b64`;
    try {
      const init = await exec(`mkdir -p '${DATA_DIR}' && : > '${tmp}'`, execOptions);
      if (init.code !== 0) {
        throw new ApiError({ message: init.stderr || '无法创建临时选择文件 [cannot create staging selection]' });
      }
      for (let offset = 0; offset < encoded.length; offset += BASE64_CHUNK_SIZE) {
        const chunk = encoded.slice(offset, offset + BASE64_CHUNK_SIZE);
        const append = await exec(`printf '%s' '${chunk}' >> '${tmp}'`, execOptions);
        if (append.code !== 0) {
          throw new ApiError({ message: append.stderr || '无法写入临时选择文件 [cannot write staging selection]' });
        }
      }
      const result = await exec(`base64 -d < '${tmp}' | ${applyCmd}`, execOptions);
      return parseEnvelope<ApplyResult>(result.stdout, result.code);
    } finally {
      await exec(`rm -f '${tmp}'`, execOptions).catch(() => {});
    }
  },
};
